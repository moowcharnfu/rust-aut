use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// 将脚本 JSON 值从旧版本迁移到当前版本。
/// 当前仅 v1，无历史版本迁移；未来版本升级时在此追加迁移步骤，
/// 避免旧脚本被直接拒绝。迁移函数为纯数据转换，无系统副作用。
fn migrate_script_value(
    mut value: serde_json::Value,
    from_version: u32,
) -> Result<serde_json::Value> {
    let mut version = from_version;
    while version < SCRIPT_VERSION {
        version += 1;
        value
            .as_object_mut()
            .context("脚本版本迁移失败：脚本 JSON 不是对象")?
            .insert("version".to_string(), serde_json::Value::from(version));
    }
    Ok(value)
}

pub const SCRIPT_VERSION: u32 = 1;
/// 当前支持的最低脚本版本。低于此版本的脚本将被拒绝并提示需要迁移工具。
pub const MIN_SUPPORTED_VERSION: u32 = 1;

pub const MAX_SCRIPT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_STEPS: usize = 10_000;
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_DELAY_MS: u64 = 120_000;
pub const MAX_TOTAL_DELAY_MS: u64 = 60 * 60 * 1000;
pub const MAX_TARGET_FIELD_BYTES: usize = 1024;
const MAX_WINDOW_COORDINATE: f64 = 1_000_000.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct Script {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(alias = "recorded_at")]
    pub recorded_at: u64,
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub action: Action,
    #[serde(default, alias = "delay_ms")]
    pub delay_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[serde(deny_unknown_fields)]
pub enum Action {
    Launch {
        app: AppRef,
        #[serde(default = "default_launch_wait", alias = "wait_ms")]
        wait_ms: u64,
    },
    Click {
        target: Target,
        #[serde(default = "default_click_count", alias = "click_count")]
        click_count: u32,
        #[serde(default)]
        button: MouseButton,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
    },
    TypeText {
        text: String,
    },
    TypeSecret {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
    },
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
    },
    RawKey {
        #[serde(alias = "key_code")]
        key_code: u16,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<Modifier>,
    },
    Wait {
        ms: u64,
    },
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<String>,
        #[serde(default = "default_scroll_amount", alias = "amount")]
        amount: u32,
    },
    Drag {
        from: [f64; 2],
        to: [f64; 2],
    },
    Assert {
        target: Target,
        #[serde(default = "default_true")]
        exists: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attribute: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        equals: Option<String>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct Target {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppRef>,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "role_description"
    )]
    pub role_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "dom_identifier"
    )]
    pub dom_identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "window_title"
    )]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<PathPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<[f64; 2]>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "window_frame"
    )]
    pub window_frame: Option<WindowFrame>,
}

/// 录制时目标所在顶层窗口的几何范围，用于把 `point` 还原到当前窗口尺寸。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct WindowFrame {
    pub origin: [f64; 2],
    pub size: [f64; 2],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct AppRef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "pid")]
    pub pid: Option<i32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "process_start"
    )]
    pub process_start: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "bundle_id")]
    pub bundle_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct PathPart {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Modifier {
    Shift,
    Control,
    Option,
    Command,
    AltGr,
}

impl Script {
    pub fn load(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("读取脚本失败: {}", path.display()))?;
        let metadata = file
            .metadata()
            .with_context(|| format!("读取脚本元数据失败: {}", path.display()))?;
        if metadata.len() > MAX_SCRIPT_BYTES {
            bail!("脚本超过最大允许大小 {} 字节", MAX_SCRIPT_BYTES);
        }
        let mut data = Vec::with_capacity((metadata.len() as usize).min(MAX_SCRIPT_BYTES as usize));
        file.take(MAX_SCRIPT_BYTES + 1)
            .read_to_end(&mut data)
            .with_context(|| format!("读取脚本失败: {}", path.display()))?;
        if data.len() as u64 > MAX_SCRIPT_BYTES {
            bail!("脚本超过最大允许大小 {} 字节", MAX_SCRIPT_BYTES);
        }
        let mut value: serde_json::Value = serde_json::from_slice(&data)
            .with_context(|| format!("解析脚本失败: {}", path.display()))?;
        if let Some(version) = value.get("version").and_then(serde_json::Value::as_u64) {
            if version < u64::from(MIN_SUPPORTED_VERSION) {
                bail!(
                    "脚本版本 {} 过低，最低支持 {}，需要使用迁移工具升级",
                    version,
                    MIN_SUPPORTED_VERSION
                );
            }
            if version > u64::from(SCRIPT_VERSION) {
                bail!(
                    "脚本版本 {} 过高，当前支持 {}，请升级 rust-aut",
                    version,
                    SCRIPT_VERSION
                );
            }
            if version < u64::from(SCRIPT_VERSION) {
                value = migrate_script_value(value, version as u32)
                    .with_context(|| format!("脚本版本 {} 迁移失败", version))?;
            }
        }
        let script: Self = serde_json::from_value(value)
            .with_context(|| format!("解析脚本失败: {}", path.display()))?;
        script.validate()?;
        Ok(script)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version < MIN_SUPPORTED_VERSION || self.version > SCRIPT_VERSION {
            bail!(
                "不支持的脚本版本 {}，支持范围 {} 至 {}",
                self.version,
                MIN_SUPPORTED_VERSION,
                SCRIPT_VERSION
            );
        }
        if self.steps.len() > MAX_STEPS {
            bail!("脚本步骤数超过上限 {}", MAX_STEPS);
        }
        if self.name.as_ref().is_some_and(|name| name.len() > 256) {
            bail!("脚本名称过长");
        }
        if self
            .platform
            .as_ref()
            .is_some_and(|platform| !matches!(platform.as_str(), "macos" | "windows" | "linux"))
        {
            bail!("脚本 platform 无效");
        }
        let mut anchored = false;
        for (index, step) in self.steps.iter().enumerate() {
            match &step.action {
                Action::Launch { .. } | Action::Click { .. } | Action::TypeSecret { .. } => {
                    anchored = true;
                }
                Action::TypeText { .. }
                | Action::Key { .. }
                | Action::RawKey { .. }
                | Action::Drag { .. }
                | Action::Scroll { .. }
                    if !anchored =>
                {
                    bail!("步骤 {} 的输入动作缺少目标应用锚点", index + 1);
                }
                _ => {}
            }
        }
        let mut total_delay = 0_u64;
        for (index, step) in self.steps.iter().enumerate() {
            let number = index + 1;
            if step.delay_ms > MAX_DELAY_MS {
                bail!("步骤 {number} 的 delayMs 超过上限 {MAX_DELAY_MS}");
            }
            total_delay = total_delay.saturating_add(step.delay_ms);
            match &step.action {
                Action::Launch { app, wait_ms } => {
                    validate_app_ref(app).with_context(|| format!("步骤 {number}"))?;
                    validate_launch_ref_format(app, self.platform.as_deref())
                        .with_context(|| format!("步骤 {number} 的 launch 应用格式无效"))?;
                    if *wait_ms > MAX_DELAY_MS {
                        bail!("步骤 {number} 的 launch waitMs 超过上限 {MAX_DELAY_MS}");
                    }
                    total_delay = total_delay.saturating_add(*wait_ms);
                }
                Action::Click {
                    target,
                    click_count,
                    button,
                    modifiers,
                    ..
                } => {
                    if !(1..=20).contains(click_count) {
                        bail!("步骤 {number} 的 clickCount 必须在 1 到 20 之间");
                    }
                    validate_modifiers(modifiers, self.platform.as_deref())
                        .with_context(|| format!("步骤 {number}"))?;
                    validate_target(target).with_context(|| format!("步骤 {number}"))?;
                    let press_duration = 50_u64;
                    let interval = 60_u64;
                    let pointer_wait = if *click_count == 1
                        && modifiers.is_empty()
                        && matches!(button, MouseButton::Left)
                    {
                        0
                    } else {
                        50
                    };
                    total_delay = total_delay.saturating_add(
                        u64::from(*click_count)
                            .saturating_mul(press_duration)
                            .saturating_add(
                                u64::from(click_count.saturating_sub(1)).saturating_mul(interval),
                            )
                            .saturating_add(pointer_wait),
                    );
                }
                Action::TypeText { text } => {
                    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
                        bail!("步骤 {number} 的文本为空或超过 {MAX_TEXT_BYTES} 字节");
                    }
                    if text.contains('\0') {
                        bail!("步骤 {number} 的文本包含空字符，拒绝保存不可回放的脚本");
                    }
                }
                Action::TypeSecret { key, target } => {
                    if key.is_empty()
                        || key.len() > 128
                        || !key
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                    {
                        bail!("步骤 {number} 的 typeSecret key 无效");
                    }
                    let target = target
                        .as_ref()
                        .context("typeSecret 必须提供目标，拒绝向未知焦点输入密码")?;
                    validate_target(target).with_context(|| format!("步骤 {number}"))?;
                    if target.role == "AXUnknown" {
                        bail!("步骤 {number} 的 typeSecret 目标不能使用 AXUnknown role");
                    }
                    let has_anchor = target
                        .identifier
                        .as_deref()
                        .is_some_and(|value| !value.is_empty())
                        || target
                            .dom_identifier
                            .as_deref()
                            .is_some_and(|value| !value.is_empty())
                        || target.point.is_some();
                    if !has_anchor {
                        bail!("步骤 {number} 的 typeSecret 目标必须提供 identifier、domIdentifier 或 point");
                    }
                }
                Action::Key { key, modifiers } => {
                    if key.len() > 32 {
                        bail!("步骤 {number} 的按键名无效");
                    }
                    crate::key::parse_key(key)
                        .with_context(|| format!("步骤 {number} 的按键名无效"))?;
                    validate_modifiers(modifiers, self.platform.as_deref())
                        .with_context(|| format!("步骤 {number}"))?;
                }
                Action::RawKey {
                    key_code,
                    modifiers,
                } => {
                    if self.platform.is_none() {
                        bail!("步骤 {number} 的 RawKey 必须提供 platform");
                    }
                    let valid = match self.platform.as_deref() {
                        Some("macos") => *key_code < 128,
                        Some("windows") => (1..=255).contains(key_code),
                        Some("linux") => (8..=255).contains(key_code),
                        _ => false,
                    };
                    if !valid {
                        bail!("步骤 {number} 的 RawKey 键码 {key_code} 超出当前平台合法范围");
                    }
                    validate_modifiers(modifiers, self.platform.as_deref())
                        .with_context(|| format!("步骤 {number}"))?;
                }
                Action::Wait { ms } => {
                    if *ms > MAX_DELAY_MS {
                        bail!("步骤 {number} 的等待时间超过上限 {MAX_DELAY_MS}");
                    }
                    total_delay = total_delay.saturating_add(*ms);
                }
                Action::Scroll { direction, amount } => {
                    if let Some(dir) = direction {
                        if !matches!(dir.as_str(), "up" | "down" | "left" | "right") {
                            bail!("步骤 {number} 的 scroll 方向无效: {dir}");
                        }
                    }
                    if *amount == 0 || *amount > 100 {
                        bail!("步骤 {number} 的 scroll amount 必须在 1 到 100 之间");
                    }
                }
                Action::Drag { from, to } => {
                    for (label, point) in [("from", from), ("to", to)] {
                        if !point
                            .iter()
                            .all(|value| value.is_finite() && value.abs() <= MAX_WINDOW_COORDINATE)
                        {
                            bail!(
                                "步骤 {number} 的 drag {label} 坐标必须是有限数值且不超过 {MAX_WINDOW_COORDINATE}"
                            );
                        }
                    }
                }
                Action::Assert {
                    target,
                    exists,
                    attribute,
                    equals,
                } => {
                    validate_target(target).with_context(|| format!("步骤 {number}"))?;
                    if target.role == "AXUnknown" {
                        bail!("步骤 {number} 的断言目标不能使用 AXUnknown role");
                    }
                    if let Some(attribute) = attribute {
                        if !matches!(
                            attribute.as_str(),
                            "AXTitle"
                                | "AXIdentifier"
                                | "AXDescription"
                                | "AXRole"
                                | "AXSubrole"
                                | "AXValue"
                        ) {
                            bail!("步骤 {number} 的断言属性不支持: {attribute}");
                        }
                    }
                    if !exists && (attribute.is_some() || equals.is_some()) {
                        bail!("步骤 {number} 的 exists=false 不能同时使用属性断言");
                    }
                    if equals.is_some() && attribute.is_none() {
                        bail!("步骤 {number} 的 equals 必须同时提供 attribute");
                    }
                }
            }
        }
        if total_delay > MAX_TOTAL_DELAY_MS {
            bail!("脚本总等待时间超过一小时上限");
        }
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败: {}", parent.display()))?;
        }
        let data = serde_json::to_vec_pretty(self).context("序列化脚本失败")?;
        if data.len() as u64 > MAX_SCRIPT_BYTES {
            bail!("序列化后的脚本超过最大允许大小 {} 字节", MAX_SCRIPT_BYTES);
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("script.json");
        // nonce 引入进程内自增计数器：纯纳秒时间戳在同进程同纳秒连续保存两个
        // 脚本时会冲突，create_new 使第二次保存直接失败。
        use std::sync::atomic::{AtomicU64, Ordering};
        static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let temporary = path.with_file_name(format!(
            ".{file_name}.{}.{nonce}.{sequence}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut created = false;
        let result = (|| -> Result<()> {
            let mut file = options
                .open(&temporary)
                .with_context(|| format!("创建临时脚本失败: {}", temporary.display()))?;
            created = true;
            #[cfg(target_os = "windows")]
            restrict_windows_acl(&temporary)?;
            file.write_all(&data)
                .with_context(|| format!("写入临时脚本失败: {}", temporary.display()))?;
            file.sync_all().context("刷新脚本到磁盘失败")?;
            drop(file);
            fs::rename(&temporary, path)
                .with_context(|| format!("替换脚本失败: {}", path.display()))?;
            #[cfg(unix)]
            {
                let parent = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let directory = File::open(parent).context("打开脚本父目录失败")?;
                directory.sync_all().context("刷新脚本父目录失败")?;
            }
            Ok(())
        })();
        if result.is_err() && created {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

fn validate_modifiers(modifiers: &[Modifier], platform: Option<&str>) -> Result<()> {
    if modifiers.len() > 5 {
        bail!("修饰键数量不能超过 5");
    }
    if modifiers.contains(&Modifier::AltGr) && platform != Some("linux") {
        bail!("altGr 修饰键仅支持 platform=linux 的脚本");
    }
    for (index, modifier) in modifiers.iter().enumerate() {
        if modifiers[..index].contains(modifier) {
            bail!("修饰键重复");
        }
    }
    Ok(())
}

fn validate_target(target: &Target) -> Result<()> {
    let app = target.app.as_ref().context("target.app 必须提供")?;
    validate_app_ref(app)?;
    if target.role.is_empty() || target.role.len() > 128 {
        bail!("target.role 无效");
    }
    if unsupported_ax_role(&target.role) {
        bail!("target.role {} 属于不兼容的菜单或状态栏目标", target.role);
    }
    if target.role == "AXUnknown" {
        bail!("target.role 不能使用 AXUnknown");
    }
    if target.path.len() > 32 {
        bail!("target.path 过长");
    }
    for value in [
        target.subrole.as_deref(),
        target.role_description.as_deref(),
        target.title.as_deref(),
        target.identifier.as_deref(),
        target.description.as_deref(),
        target.placeholder.as_deref(),
        target.dom_identifier.as_deref(),
        target.help.as_deref(),
        target.window_title.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if value.is_empty() || value.len() > MAX_TARGET_FIELD_BYTES {
            bail!("target 字段为空或超过 {MAX_TARGET_FIELD_BYTES} 字节上限");
        }
    }
    for part in &target.path {
        // 空 role 的 path 片段无法参与匹配，回放必然定位失败，直接拒绝。
        if part.role.is_empty()
            || part.role.len() > MAX_TARGET_FIELD_BYTES
            || part
                .title
                .as_ref()
                .is_some_and(|title| title.len() > MAX_TARGET_FIELD_BYTES)
        {
            bail!("target.path 字段无效或超过 {MAX_TARGET_FIELD_BYTES} 字节上限");
        }
    }
    if target
        .path
        .iter()
        .any(|part| unsupported_ax_role(&part.role))
    {
        bail!("target.path 包含不兼容的菜单或状态栏目标");
    }
    if let Some([x, y]) = target.point {
        if !x.is_finite() || !y.is_finite() {
            bail!("target.point 必须是有限数值");
        }
    }
    if let Some(frame) = &target.window_frame {
        let coordinates = [
            frame.origin[0],
            frame.origin[1],
            frame.size[0],
            frame.size[1],
        ];
        if coordinates.iter().any(|value| !value.is_finite())
            || frame
                .origin
                .iter()
                .any(|value| value.abs() > MAX_WINDOW_COORDINATE)
            || frame
                .size
                .iter()
                .any(|value| *value <= 0.0 || *value > MAX_WINDOW_COORDINATE)
        {
            bail!("target.windowFrame 坐标必须是有限数值且宽高为正数");
        }
    }
    Ok(())
}

pub(crate) fn unsupported_ax_role(role: &str) -> bool {
    role.starts_with("AXMenu") || matches!(role, "AXStatusItem" | "AXSystemMenuBar")
}

fn validate_app_ref(app: &AppRef) -> Result<()> {
    if app.name.is_empty() || app.name.len() > 256 {
        bail!("app.name 无效");
    }
    if app
        .bundle_id
        .as_ref()
        .is_some_and(|value| value.is_empty() || value.len() > 256)
    {
        bail!("app.bundleId 无效");
    }
    Ok(())
}

/// 纯字符串格式校验 Launch 应用引用，不触发任何系统查询。
/// 与 validate_app_ref 区分：本函数校验 bundle_id 字符集，保证脚本在任何
/// 时刻、任何机器上校验结果一致（纯函数，无副作用）。
/// macOS 的 bundle_id 是反向域名（alphanumeric/.-_），非 macOS 平台录制时
/// bundle_id = 可执行文件绝对路径，因此按脚本声明的 platform（而非当前宿主机 OS，
/// 避免在 macOS 上加载含 \ 和 : 的 Windows 脚本被误拒）放宽字符集；路径合法性仍由
/// 回放期 launch_target 的绝对路径/运行中匹配校验保证。
fn validate_launch_ref_format(app: &AppRef, platform: Option<&str>) -> Result<()> {
    validate_app_ref(app)?;
    if let Some(bundle_id) = app.bundle_id.as_deref() {
        let allowed = match platform.unwrap_or(std::env::consts::OS) {
            "macos" => |character: char| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '/')
            },
            // Windows/Linux 录制产物的 bundle_id 是可执行路径：
            // 允许 \ : 空格 括号（Program Files (x86)）与非 ASCII（中文用户名目录）；
            // 启动走 Command::new 不经 shell，仅需排除控制字符与文件名保留字符。
            _ => |character: char| {
                !character.is_control() && !matches!(character, '"' | '<' | '>' | '|' | '*' | '?')
            },
        };
        if bundle_id.contains('\0') || !bundle_id.chars().all(allowed) {
            bail!("app.bundleId 字符集无效");
        }
    }
    if app.name.contains('\0') || app.name.contains('/') || app.name.contains('\\') {
        bail!("app.name 字符集无效");
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn restrict_windows_acl(path: &Path) -> Result<()> {
    let user = std::env::var("USERNAME")
        .context("无法读取 Windows 用户名，拒绝保存可能含敏感文本的脚本")?;
    let system_root = std::env::var_os("SystemRoot").context("无法读取 Windows SystemRoot")?;
    let executable = std::path::PathBuf::from(system_root)
        .join("System32")
        .join("icacls.exe");
    let mut child = std::process::Command::new(executable)
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:(F)"))
        .arg("SYSTEM:(F)")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("调用 icacls 设置脚本 ACL 失败")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().context("等待 icacls 失败")? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("设置 Windows 脚本私有 ACL 超时");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    if !status.success() {
        bail!("设置 Windows 脚本私有 ACL 失败");
    }
    Ok(())
}

fn default_launch_wait() -> u64 {
    3_000
}

fn default_click_count() -> u32 {
    1
}

fn default_scroll_amount() -> u32 {
    3
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_names_are_camel_case() {
        let action: Action = serde_json::from_str(r#"{"type":"typeText","text":"hello"}"#).unwrap();
        match action {
            Action::TypeText { text } => assert_eq!(text, "hello"),
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn type_secret_uses_camel_case_and_never_serializes_value() {
        let action: Action =
            serde_json::from_str(r#"{"type":"typeSecret","key":"loginNew_password"}"#).unwrap();
        match action {
            Action::TypeSecret { key, target } => {
                assert_eq!(key, "loginNew_password");
                assert!(target.is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }
        let value = serde_json::to_value(Action::TypeSecret {
            key: "loginNew_password".to_owned(),
            target: None,
        })
        .unwrap();
        assert_eq!(value["type"], "typeSecret");
        assert_eq!(value["key"], "loginNew_password");
        assert!(value.get("text").is_none());
        assert!(value.get("value").is_none());
    }

    #[test]
    fn action_fields_are_camel_case() {
        let value = serde_json::to_value(Action::RawKey {
            key_code: 8,
            modifiers: vec![Modifier::Command],
        })
        .unwrap();
        assert_eq!(value["keyCode"], 8);
        assert!(value.get("key_code").is_none());

        let action: Action = serde_json::from_value(value).unwrap();
        match action {
            Action::RawKey {
                key_code,
                modifiers,
            } => {
                assert_eq!(key_code, 8);
                assert_eq!(modifiers, vec![Modifier::Command]);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn click_defaults_to_single_left_click() {
        let action: Action = serde_json::from_str(
            r#"{"type":"click","target":{"role":"AXButton","point":[10.0,20.0]}}"#,
        )
        .unwrap();
        match action {
            Action::Click {
                click_count,
                button,
                ..
            } => {
                assert_eq!(click_count, 1);
                assert_eq!(button, MouseButton::Left);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn launch_defaults_to_three_second_wait() {
        let action: Action = serde_json::from_str(
            r#"{"type":"launch","app":{"name":"Calculator","bundleId":"com.apple.calculator"}}"#,
        )
        .unwrap();
        match action {
            Action::Launch { app, wait_ms } => {
                assert_eq!(wait_ms, 3_000);
                assert_eq!(app.bundle_id.as_deref(), Some("com.apple.calculator"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn rejects_excessive_delay() {
        let script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::Wait {
                    ms: MAX_DELAY_MS + 1,
                },
                delay_ms: 0,
            }],
        };
        assert!(script.validate().is_err());
    }

    #[test]
    fn rejects_target_without_app() {
        let script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::Assert {
                    target: Target::default(),
                    exists: false,
                    attribute: None,
                    equals: None,
                },
                delay_ms: 0,
            }],
        };
        assert!(script.validate().is_err());
    }

    #[test]
    fn rejects_menu_and_status_bar_targets() {
        let app = AppRef {
            name: "Calculator".to_owned(),
            pid: None,
            process_start: None,
            bundle_id: Some("com.apple.calculator".to_owned()),
        };
        let target = Target {
            app: Some(app.clone()),
            role: "AXMenuBar".to_owned(),
            ..Target::default()
        };
        assert!(validate_target(&target).is_err());

        let target = Target {
            app: Some(app),
            role: "AXButton".to_owned(),
            path: vec![PathPart {
                role: "AXMenuItem".to_owned(),
                title: None,
            }],
            ..Target::default()
        };
        assert!(validate_target(&target).is_err());
    }

    #[test]
    fn legacy_snake_case_fields_are_still_accepted() {
        let action: Action = serde_json::from_str(
            r#"{
                "type": "click",
                "target": {
                    "role": "AXButton",
                    "app": {"name": "Calculator", "bundle_id": "com.apple.calculator"},
                    "window_title": "Calculator"
                },
                "click_count": 1
            }"#,
        )
        .unwrap();
        match action {
            Action::Click { click_count, .. } => assert_eq!(click_count, 1),
            other => panic!("unexpected action: {other:?}"),
        }
        let script: Script = serde_json::from_str(
            r#"{
                "version": 1,
                "platform": "macos",
                "recorded_at": 0,
                "steps": [{
                    "action": {"type": "rawKey", "key_code": 8},
                    "delay_ms": 120
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(script.steps[0].delay_ms, 120);
    }

    fn located_app() -> AppRef {
        AppRef {
            name: "Safari".to_owned(),
            pid: None,
            process_start: None,
            bundle_id: None,
        }
    }

    #[test]
    fn window_frame_requires_positive_finite_size() {
        let base = Target {
            app: Some(located_app()),
            role: "AXButton".to_owned(),
            ..Target::default()
        };
        let mut target = base.clone();
        target.window_frame = Some(WindowFrame {
            origin: [12.0, -3_400.0],
            size: [1_440.0, 900.0],
        });
        assert!(validate_target(&target).is_ok());

        let mut collapsed = target.clone();
        collapsed.window_frame = Some(WindowFrame {
            origin: [0.0, 0.0],
            size: [0.0, 900.0],
        });
        assert!(validate_target(&collapsed).is_err());

        let mut nan = target;
        nan.window_frame = Some(WindowFrame {
            origin: [0.0, f64::NAN],
            size: [100.0, 100.0],
        });
        assert!(validate_target(&nan).is_err());
    }

    #[test]
    fn window_frame_is_optional_and_camel_case() {
        let json = r#"{"app":{"name":"Safari"},"role":"AXButton","windowFrame":{"origin":[0.0,0.0],"size":[800.0,600.0]}}"#;
        let target: Target = serde_json::from_str(json).expect("windowFrame 应可解析");
        assert_eq!(
            target.window_frame,
            Some(WindowFrame {
                origin: [0.0, 0.0],
                size: [800.0, 600.0]
            })
        );
        assert!(validate_target(&target).is_ok());

        let legacy: Target = serde_json::from_str(r#"{"app":{"name":"Safari"},"role":"AXButton"}"#)
            .expect("旧脚本没有 windowFrame");
        assert_eq!(legacy.window_frame, None);
        assert!(validate_target(&legacy).is_ok());
    }

    #[test]
    fn version_is_validated_by_all_entry_points() {
        for version in [0, 2, u32::MAX] {
            let script = Script {
                version,
                name: None,
                platform: None,
                recorded_at: 0,
                steps: Vec::new(),
            };
            assert!(script.validate().is_err());
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("script.json");
            assert!(script.save(&path).is_err());
            assert!(!path.exists());
        }
    }

    #[test]
    fn absent_target_cannot_be_combined_with_attribute_assertion() {
        let script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::Assert {
                    target: Target {
                        app: Some(AppRef {
                            name: "Calculator".to_owned(),
                            pid: None,
                            process_start: None,
                            bundle_id: None,
                        }),
                        role: "AXButton".to_owned(),
                        ..Target::default()
                    },
                    exists: false,
                    attribute: Some("AXTitle".to_owned()),
                    equals: None,
                },
                delay_ms: 0,
            }],
        };
        assert!(script.validate().is_err());
    }

    #[test]
    fn secret_target_is_required() {
        let script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::TypeSecret {
                    key: "password".to_owned(),
                    target: None,
                },
                delay_ms: 0,
            }],
        };
        assert!(script.validate().is_err());
    }

    #[test]
    fn step_and_total_wait_limits_are_inclusive() {
        let mut script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: (0..MAX_STEPS)
                .map(|_| Step {
                    action: Action::Wait { ms: 0 },
                    delay_ms: 0,
                })
                .collect(),
        };
        script.validate().unwrap();
        script.steps.push(Step {
            action: Action::Wait { ms: 0 },
            delay_ms: 0,
        });
        assert!(script.validate().is_err());

        script.steps = (0..15)
            .map(|_| Step {
                action: Action::Wait { ms: MAX_DELAY_MS },
                delay_ms: MAX_DELAY_MS,
            })
            .collect();
        script.validate().unwrap();
        script.steps.push(Step {
            action: Action::Wait { ms: MAX_DELAY_MS },
            delay_ms: MAX_DELAY_MS,
        });
        assert!(script.validate().is_err());
    }

    #[test]
    fn script_file_size_limit_is_enforced_while_reading() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("script.json");
        let prefix = br#"{"version":1,"recordedAt":0,"steps":[],"name":""}"#;
        let padding = MAX_SCRIPT_BYTES as usize - prefix.len();
        let mut data = prefix.to_vec();
        data.extend(std::iter::repeat_n(b' ', padding));
        fs::write(&path, &data).unwrap();
        assert!(Script::load(&path).is_ok());
        data.push(b' ');
        fs::write(&path, &data).unwrap();
        assert!(Script::load(&path).is_err());
    }

    #[test]
    fn failed_rename_preserves_target_and_removes_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("script.json");
        fs::create_dir(&path).unwrap();
        let sentinel = path.join("sentinel");
        fs::write(&sentinel, b"keep").unwrap();
        let script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: Vec::new(),
        };
        assert!(script.save(&path).is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
        assert!(!fs::read_dir(directory.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
    }

    #[test]
    fn all_legacy_aliases_map_and_serialize_canonically() {
        let script: Script = serde_json::from_str(
            r#"{
                "version":1,"recorded_at":42,"platform":"macos",
                "steps":[{"delay_ms":7,"action":{
                    "type":"click","click_count":2,
                    "target":{"app":{"name":"Calculator","process_start":9,"bundle_id":"com.apple.calculator"},
                    "role":"AXTextField","role_description":"secure text field","dom_identifier":"password","window_title":"Main"}
                }}]
            }"#,
        )
        .unwrap();
        assert_eq!(script.recorded_at, 42);
        assert_eq!(script.steps[0].delay_ms, 7);
        match &script.steps[0].action {
            Action::Click {
                click_count,
                target,
                ..
            } => {
                assert_eq!(*click_count, 2);
                assert_eq!(
                    target.role_description.as_deref(),
                    Some("secure text field")
                );
                assert_eq!(target.dom_identifier.as_deref(), Some("password"));
                assert_eq!(target.window_title.as_deref(), Some("Main"));
                assert_eq!(target.app.as_ref().unwrap().process_start, Some(9));
                assert_eq!(
                    target.app.as_ref().unwrap().bundle_id.as_deref(),
                    Some("com.apple.calculator")
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
        let value = serde_json::to_value(script).unwrap();
        assert!(value.get("recordedAt").is_some());
        assert!(value.get("recorded_at").is_none());
        assert_eq!(
            value["steps"][0]["action"]["target"]["roleDescription"],
            "secure text field"
        );
    }

    #[test]
    fn duplicate_canonical_and_alias_fields_are_rejected() {
        for json in [
            r#"{"version":1,"recordedAt":1,"recorded_at":1,"steps":[]}"#,
            r#"{"version":1,"recorded_at":1,"recordedAt":1,"steps":[]}"#,
            r#"{"version":1,"recordedAt":1,"steps":[{"action":{"type":"click","clickCount":1,"click_count":1,"target":{"app":{"name":"Calculator"},"role":"AXButton"}}}]}"#,
        ] {
            assert!(serde_json::from_str::<Script>(json).is_err());
        }
    }

    #[test]
    fn numeric_json_boundaries_are_strict() {
        for json in [
            r#"{"version":1.0,"recordedAt":0,"steps":[]}"#,
            r#"{"version":1,"recordedAt":1e0,"steps":[]}"#,
            r#"{"version":1,"recordedAt":18446744073709551616,"steps":[]}"#,
            r#"{"version":1,"recordedAt":0,"steps":[{"delayMs":1,"action":{"type":"click","clickCount":-0,"target":{"app":{"name":"Calculator"},"role":"AXButton"}}}]}"#,
        ] {
            assert!(serde_json::from_str::<Script>(json).is_err());
        }
        let script: Script = serde_json::from_str(
            r#"{"version":1,"recordedAt":18446744073709551615,"steps":[{"action":{"type":"click","target":{"app":{"name":"Calculator"},"role":"AXButton","point":[1,2.5]}}}]}"#,
        )
        .unwrap();
        assert_eq!(script.recorded_at, u64::MAX);
    }

    #[test]
    fn target_text_fields_have_byte_limits() {
        let target = Target {
            app: Some(AppRef {
                name: "Calculator".to_owned(),
                pid: None,
                process_start: None,
                bundle_id: None,
            }),
            role: "AXTextField".to_owned(),
            title: Some("x".repeat(MAX_TARGET_FIELD_BYTES)),
            ..Target::default()
        };
        assert!(validate_target(&target).is_ok());
        let mut oversized = target;
        oversized.title = Some("x".repeat(MAX_TARGET_FIELD_BYTES + 1));
        assert!(validate_target(&oversized).is_err());
    }

    #[test]
    fn future_version_is_rejected_before_action_parsing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("future.json");
        fs::write(
            &path,
            br#"{"version":2,"recordedAt":0,"steps":[{"action":{"type":"futureAction"}}]}"#,
        )
        .unwrap();
        let error = Script::load(&path).unwrap_err();
        assert!(error.to_string().contains("脚本版本 2 过高"));
    }

    #[test]
    fn input_anchor_is_required_by_script_validation() {
        let script = Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::TypeText {
                    text: "x".to_owned(),
                },
                delay_ms: 0,
            }],
        };
        assert!(script.validate().is_err());
    }

    #[test]
    fn raw_key_keycode_domain_and_altgr_modifier_are_validated() {
        for (platform, valid_code, invalid_code) in [
            ("macos", 53, 128),
            ("windows", 46, 0),
            ("linux", 24, 7),
        ] {
            let make = |key_code| Script {
                version: SCRIPT_VERSION,
                name: None,
                platform: Some(platform.to_string()),
                recorded_at: 0,
                steps: vec![
                    Step {
                        action: Action::Click {
                            target: Target {
                                app: Some(AppRef {
                                    name: "app".to_owned().to_string(),
                                    pid: None,
                                    process_start: None,
                                    bundle_id: None,
                                }),
                                role: "AXButton".to_owned().to_string(),
                                ..Target::default()
                            },
                            click_count: 1,
                            button: MouseButton::Left,
                            modifiers: Vec::new(),
                        },
                        delay_ms: 0,
                    },
                    Step {
                        action: Action::RawKey {
                            key_code,
                            modifiers: if platform == "linux" {
                                vec![Modifier::AltGr]
                            } else {
                                Vec::new()
                            },
                        },
                        delay_ms: 0,
                    },
                ],
            };
            assert!(
                make(valid_code).validate().is_ok(),
                "{platform} 合法键码被拒绝"
            );
            assert!(
                make(invalid_code).validate().is_err(),
                "{platform} 越界键码未拒绝"
            );
        }
        let anchored_linux_with = |platform: &str, modifiers: Vec<Modifier>| Script {
            version: SCRIPT_VERSION,
            name: None,
            platform: Some(platform.to_string()),
            recorded_at: 0,
            steps: vec![
                Step {
                    action: Action::Click {
                        target: Target {
                            app: Some(AppRef {
                                name: "app".to_owned().to_string(),
                                pid: None,
                                process_start: None,
                                bundle_id: None,
                            }),
                            role: "AXButton".to_owned().to_string(),
                            ..Target::default()
                        },
                        click_count: 1,
                        button: MouseButton::Left,
                        modifiers,
                    },
                    delay_ms: 0,
                },
            ],
        };
        assert!(anchored_linux_with("linux", vec![Modifier::AltGr])
            .validate()
            .is_ok());
        assert!(anchored_linux_with("windows", vec![Modifier::AltGr])
            .validate()
            .is_err());
        assert_eq!(
            serde_json::to_value(Modifier::AltGr).unwrap(),
            serde_json::json!("altGr")
        );
    }

    #[test]
    fn save_is_atomic_and_private_on_unix() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("script.json");
        let script = Script {
            version: SCRIPT_VERSION,
            name: Some("roundtrip".to_owned()),
            platform: None,
            recorded_at: 1,
            steps: vec![
                Step {
                    action: Action::Launch {
                        app: AppRef {
                            name: "Calculator".to_owned(),
                            pid: None,
                            process_start: None,
                            bundle_id: None,
                        },
                        wait_ms: 0,
                    },
                    delay_ms: 0,
                },
                Step {
                    action: Action::TypeText {
                        text: "hello".to_owned(),
                    },
                    delay_ms: 10,
                },
            ],
        };
        script.save(&path).unwrap();
        let loaded = Script::load(&path).unwrap();
        assert_eq!(loaded.name.as_deref(), Some("roundtrip"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
