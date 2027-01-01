use std::cell::RefCell;
use std::fmt;

use anyhow::Result;
use windows::core::{Interface, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTogglePattern, IUIAutomationValuePattern, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_InvokePatternId,
    UIA_ListControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId, UIA_TabControlTypeId,
    UIA_TabItemControlTypeId, UIA_TextControlTypeId, UIA_TogglePatternId, UIA_ValuePatternId,
    UIA_WindowControlTypeId, UIA_E_ELEMENTNOTAVAILABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindow, GetWindowTextLengthW, GetWindowThreadProcessId,
    IsWindowVisible, GW_OWNER,
};

thread_local! {
    static AUTOMATION: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
}

unsafe fn pid_for_element(raw: &IUIAutomationElement, fallback: i32) -> i32 {
    raw.CurrentProcessId()
        .ok()
        .or_else(|| {
            raw.CurrentNativeWindowHandle()
                .ok()
                .map(|hwnd| pid_for_hwnd(HWND(hwnd.0 as *mut _)))
        })
        .unwrap_or(fallback)
}

#[derive(Clone, Debug)]
pub struct AXElement {
    raw: IUIAutomationElement,
    pid: i32,
    /// 应用虚拟根：仅 `from_pid` 构造，自身不对应单个 HWND；读取 AXWindows/
    /// AXChildren 时按 PID 枚举全部顶层窗口，使多窗口应用的搜索覆盖所有窗口。
    app_root: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AXError {
    NoValue,
    AttributeUnsupported(String),
    ParameterizedAttributeUnsupported(String),
    NotImplemented,
    InvalidUIElement,
    CannotComplete,
    ActionUnsupported(String),
    Failed(String),
}

impl fmt::Display for AXError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoValue => write!(formatter, "no value"),
            Self::AttributeUnsupported(name) => write!(formatter, "attribute unsupported: {name}"),
            Self::ParameterizedAttributeUnsupported(name) => {
                write!(formatter, "parameterized attribute unsupported: {name}")
            }
            Self::NotImplemented => write!(formatter, "not implemented"),
            Self::InvalidUIElement => write!(formatter, "invalid UI element"),
            Self::CannotComplete => write!(formatter, "cannot complete"),
            Self::ActionUnsupported(action) => write!(formatter, "action unsupported: {action}"),
            Self::Failed(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for AXError {}

impl From<windows::core::Error> for AXError {
    fn from(error: windows::core::Error) -> Self {
        if error.code().0 == UIA_E_ELEMENTNOTAVAILABLE as i32 {
            Self::InvalidUIElement
        } else {
            Self::Failed(error.to_string())
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AXPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct AXSize {
    pub width: f64,
    pub height: f64,
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

thread_local! {
    static COM: RefCell<Option<ComGuard>> = const { RefCell::new(None) };
}

fn ensure_com() -> Result<(), AXError> {
    COM.with(|slot| {
        if slot.borrow().is_some() {
            return Ok(());
        }
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result.is_err() && result != RPC_E_CHANGED_MODE {
            return Err(AXError::Failed(format!("CoInitializeEx 失败: {result:?}")));
        }
        *slot.borrow_mut() = Some(ComGuard(result.is_ok()));
        Ok(())
    })
}

fn automation() -> Result<IUIAutomation, AXError> {
    ensure_com()?;
    // thread_local 缓存 IUIAutomation 实例：UIA 是单例服务，每次
    // CoCreateInstance 产生代理对象开销，高频查询下累积明显。
    // MTA 模式下 IUIAutomation 可跨调用复用，无需每次新建。
    AUTOMATION.with(|slot| {
        if let Some(uia) = slot.borrow().as_ref() {
            return Ok(uia.clone());
        }
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(AXError::from)?;
        if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
            unsafe {
                let _ = uia2.SetConnectionTimeout(500);
                let _ = uia2.SetTransactionTimeout(500);
            }
        }
        *slot.borrow_mut() = Some(uia.clone());
        Ok(uia)
    })
}

fn pid_for_hwnd(hwnd: HWND) -> i32 {
    let mut pid = 0_u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid as i32
}

unsafe extern "system" fn enum_window(hwnd: HWND, parameter: LPARAM) -> BOOL {
    let windows = &mut *(parameter.0 as *mut Vec<HWND>);
    if IsWindowVisible(hwnd).as_bool() {
        windows.push(hwnd);
    }
    BOOL(1)
}

fn windows_for_pid(pid: i32) -> Vec<HWND> {
    let mut windows = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_window),
            LPARAM(&mut windows as *mut Vec<HWND> as isize),
        );
    }
    windows
        .into_iter()
        .filter(|hwnd| pid_for_hwnd(*hwnd) == pid)
        .collect()
}

fn window_for_pid(pid: i32) -> Option<HWND> {
    let foreground = unsafe { GetForegroundWindow() };
    windows_for_pid(pid)
        .into_iter()
        .min_by_key(|hwnd| {
            // 优先级：前台窗口(0) > 有标题且无属主窗口(1) > 其他可见窗口(2)，
            // 避免把无标题工具窗/IME 候选窗当作主窗口选中。
            if *hwnd == foreground {
                0
            } else {
                let ownerless = unsafe { GetWindow(*hwnd, GW_OWNER).is_err() };
                let untitled = unsafe { GetWindowTextLengthW(*hwnd) } == 0;
                if ownerless && !untitled {
                    1
                } else {
                    2
                }
            }
        })
}

fn window_title(element: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let mut current = element.clone();
        for _ in 0..32 {
            if current.CurrentControlType().ok() == Some(UIA_WindowControlTypeId) {
                let title = current.CurrentName().ok()?.to_string();
                return (!title.is_empty()).then_some(title);
            }
            let walker = automation().ok()?.RawViewWalker().ok()?;
            current = walker.GetParentElement(&current).ok()?;
        }
        None
    }
}

fn role_name(element: &IUIAutomationElement) -> Result<String, AXError> {
    let control_type = unsafe { element.CurrentControlType() }?;
    let password = unsafe { element.CurrentIsPassword() };
    if password.as_ref().is_ok_and(|value| value.as_bool()) {
        return Ok("AXSecureTextField".to_owned());
    }
    if control_type == UIA_EditControlTypeId {
        let _ = password?;
        return Ok("AXTextField".to_owned());
    }
    // 统一引用官方 UIA_CONTROLTYPE_ID 常量，禁止再写裸数字（原表 50003 ComboBox
    // 被写成 AXRadioButton、50007 ListItem 写成 AXImage、50005 Hyperlink 写成
    // AXDocument、50037 TitleBar 写成 AXTab）；role 字符串与 macOS/Linux 对齐。
    Ok(if control_type == UIA_ButtonControlTypeId {
        "AXButton"
    } else if control_type == UIA_WindowControlTypeId {
        "AXWindow"
    } else if control_type == UIA_TextControlTypeId {
        "AXStaticText"
    } else if control_type == UIA_ListControlTypeId {
        "AXList"
    } else if control_type == UIA_CheckBoxControlTypeId {
        "AXCheckBox"
    } else if control_type == UIA_ComboBoxControlTypeId {
        "AXComboBox"
    } else if control_type == UIA_RadioButtonControlTypeId {
        "AXRadioButton"
    } else if control_type == UIA_MenuItemControlTypeId {
        "AXMenuItem"
    } else if control_type == UIA_MenuControlTypeId {
        "AXMenu"
    } else if control_type == UIA_MenuBarControlTypeId {
        "AXMenuBar"
    } else if control_type == UIA_ImageControlTypeId {
        "AXImage"
    } else if control_type == UIA_HyperlinkControlTypeId {
        "AXLink"
    } else if control_type == UIA_TabItemControlTypeId {
        "AXTab"
    } else if control_type == UIA_TabControlTypeId {
        "AXTabGroup"
    } else if control_type == UIA_DocumentControlTypeId {
        "AXDocument"
    } else {
        "AXGroup"
    }
    .to_owned())
}

impl AXElement {
    pub fn system_wide() -> Result<Self, AXError> {
        let uia = automation()?;
        let raw = unsafe { uia.GetRootElement() }?;
        Ok(Self {
            raw,
            pid: 0,
            app_root: None,
        })
    }

    pub fn from_pid(pid: i32) -> Result<Self, AXError> {
        let uia = automation()?;
        // 虚拟应用根：自身绑定该 PID 的首选窗口（无可见窗口时返回 InvalidUIElement，
        // 与 macOS/Linux 行为一致），AXWindows/AXChildren 读取时枚举该 PID 全部顶层窗口。
        let hwnd = window_for_pid(pid).ok_or(AXError::InvalidUIElement)?;
        let raw = unsafe { uia.ElementFromHandle(hwnd) }?;
        Ok(Self {
            raw,
            pid,
            app_root: Some(pid),
        })
    }

    pub fn from_point(x: f64, y: f64) -> Result<Option<Self>, AXError> {
        let uia = automation()?;
        let raw = unsafe {
            uia.ElementFromPoint(POINT {
                x: x.round() as i32,
                y: y.round() as i32,
            })
        }?;
        let pid = unsafe { pid_for_element(&raw, 0) };
        Ok(Some(Self {
            raw,
            pid,
            app_root: None,
        }))
    }

    pub fn set_timeout(&self, _seconds: f64) -> Result<(), AXError> {
        let seconds = _seconds.max(0.0);
        if seconds.is_finite() {
            let millis = (seconds * 1000.0).min(u32::MAX as f64) as u32;
            AUTOMATION.with(|slot| {
                if let Some(uia) = slot.borrow().as_ref() {
                    if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                        unsafe {
                            let _ = uia2.SetConnectionTimeout(millis);
                            let _ = uia2.SetTransactionTimeout(millis);
                        }
                    }
                }
            });
        }
        Ok(())
    }

    pub fn pid(&self) -> Result<i32, AXError> {
        Ok(self.pid)
    }

    pub fn string_attribute(&self, name: &str) -> Result<Option<String>, AXError> {
        // 虚拟应用根不对应单个 HWND：role 固定为 AXApplication，使共享层按
        // "应用 → AXWindows" 语义遍历全部顶层窗口，与 macOS/Linux 对齐。
        if self.app_root.is_some() && matches!(name, "AXRole" | "AXRoleDescription") {
            return Ok(Some("AXApplication".to_string()));
        }
        let value = unsafe {
            match name {
                "AXRole" => Some(role_name(&self.raw)?),
                "AXRoleDescription" => Some(role_name(&self.raw)?),
                // UIA 无独立 Subrole 概念：不再用 role_name 填充污染 Target.subrole 硬过滤；
                // 密码框安全语义已由 role_name 的 AXSecureTextField 承载。
                "AXSubrole" => None,
                "AXTitle" | "AXName" => Some(self.raw.CurrentName()?.to_string()),
                "AXIdentifier" => Some(self.raw.CurrentAutomationId()?.to_string()),
                "AXDescription" | "AXHelp" => {
                    Some(self.raw.CurrentHelpText().unwrap_or_default().to_string())
                }
                "AXWindowTitle" => window_title(&self.raw),
                "AXValue" => self
                    .raw
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok()
                    .map(|pattern| pattern.CurrentValue().map(|value| value.to_string()))
                    .transpose()
                    .ok()
                    .flatten(),
                _ => return Err(AXError::AttributeUnsupported(name.to_owned())),
            }
        };
        Ok(value)
    }

    pub fn point_attribute(&self, name: &str) -> Result<Option<AXPoint>, AXError> {
        if name != "AXPosition" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        let rect = unsafe { self.raw.CurrentBoundingRectangle() }?;
        Ok(Some(AXPoint {
            x: rect.left as f64,
            y: rect.top as f64,
        }))
    }

    pub fn size_attribute(&self, name: &str) -> Result<Option<AXSize>, AXError> {
        if name != "AXSize" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        let rect = unsafe { self.raw.CurrentBoundingRectangle() }?;
        Ok(Some(AXSize {
            width: (rect.right - rect.left) as f64,
            height: (rect.bottom - rect.top) as f64,
        }))
    }

    pub fn element_attribute(&self, name: &str) -> Result<Option<Self>, AXError> {
        unsafe {
            match name {
                "AXParent" => {
                    let uia = automation()?;
                    let walker = uia.RawViewWalker()?;
                    let raw = walker.GetParentElement(&self.raw)?;
                    let pid = pid_for_element(&raw, self.pid);
                    Ok(Some(Self {
                        raw,
                        pid,
                        app_root: None,
                    }))
                }
                "AXFocusedUIElement" => {
                    let uia = automation()?;
                    let raw = uia.GetFocusedElement()?;
                    let pid = pid_for_element(&raw, 0);
                    Ok(Some(Self {
                        raw,
                        pid,
                        app_root: None,
                    }))
                }
                "AXChildren" | "AXWindows" => Err(AXError::AttributeUnsupported(name.to_owned())),
                _ => Err(AXError::AttributeUnsupported(name.to_owned())),
            }
        }
    }

    pub fn attribute_value_count(&self, name: &str) -> Result<usize, AXError> {
        if name != "AXChildren" && name != "AXWindows" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        if let Some(pid) = self.app_root {
            return Ok(windows_for_pid(pid).len());
        }
        let uia = automation()?;
        let walker = unsafe { uia.RawViewWalker() }?;
        let mut current = unsafe { walker.GetFirstChildElement(&self.raw) };
        let mut count = 0;
        while let Ok(element) = current {
            count += 1;
            if count > 4_096 {
                return Err(AXError::InvalidUIElement);
            }
            current = unsafe { walker.GetNextSiblingElement(&element) };
        }
        Ok(count)
    }

    pub fn element_array_attribute_range(
        &self,
        name: &str,
        start: usize,
        count: usize,
    ) -> Result<Vec<Self>, AXError> {
        if name != "AXChildren" && name != "AXWindows" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        if let Some(pid) = self.app_root {
            let uia = automation()?;
            let mut elements = Vec::new();
            for hwnd in windows_for_pid(pid).into_iter().skip(start).take(count) {
                let raw = unsafe { uia.ElementFromHandle(hwnd) }?;
                elements.push(Self {
                    raw,
                    pid,
                    app_root: None,
                });
            }
            return Ok(elements);
        }
        let uia = automation()?;
        let walker = unsafe { uia.RawViewWalker() }?;
        let mut current = unsafe { walker.GetFirstChildElement(&self.raw) };
        let mut index = 0;
        let mut elements = Vec::new();
        while let Ok(element) = current {
            if index >= start && elements.len() < count {
                let pid = unsafe { pid_for_element(&element, self.pid) };
                elements.push(Self {
                    raw: element.clone(),
                    pid,
                    app_root: None,
                });
            }
            index += 1;
            if index >= start.saturating_add(count) {
                break;
            }
            current = unsafe { walker.GetNextSiblingElement(&element) };
        }
        Ok(elements)
    }

    pub fn action_names(&self) -> Result<Vec<String>, AXError> {
        let mut actions = Vec::new();
        let mut has_press = false;
        if unsafe {
            self.raw
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                .is_ok()
        } {
            actions.push("AXPress".to_owned());
            has_press = true;
        }
        if unsafe {
            self.raw
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .is_ok()
        } {
            if !has_press {
                actions.push("AXPress".to_owned());
            }
        }
        // 值设置需要目标值参数，perform_action 接口无法承载，故不暴露 AXSetValue。
        Ok(actions)
    }

    pub fn perform_action(&self, action: &str) -> Result<(), AXError> {
        if let Ok(pattern) = unsafe {
            self.raw
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
        } {
            if action == "AXPress" {
                return unsafe { pattern.Invoke() }.map_err(Into::into);
            }
        }
        if let Ok(pattern) = unsafe {
            self.raw
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        } {
            if action == "AXPress" {
                return unsafe { pattern.Toggle() }.map_err(Into::into);
            }
        }
        Err(AXError::ActionUnsupported(action.to_owned()))
    }

    pub fn attribute_names(&self) -> Result<Vec<String>, AXError> {
        Ok(vec![
            "AXRole".to_owned(),
            "AXTitle".to_owned(),
            "AXIdentifier".to_owned(),
            "AXDescription".to_owned(),
            "AXPosition".to_owned(),
            "AXSize".to_owned(),
            "AXWindowTitle".to_owned(),
        ])
    }
}
