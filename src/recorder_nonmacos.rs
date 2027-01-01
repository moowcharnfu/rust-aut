use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use super::*;

type WorkerHandle = (
    SyncSender<RawEvent>,
    JoinHandle<Result<Script>>,
    Arc<AtomicUsize>,
);

fn spawn_worker(output_name: Option<String>, stop: Arc<AtomicBool>) -> Result<WorkerHandle> {
    let dropped = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = sync_channel::<RawEvent>(EVENT_QUEUE_CAPACITY);
    let worker_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Script> {
                let focus_tracker = match FocusTracker::start(Arc::clone(&worker_stop)) {
                    Ok(tracker) => Arc::new(tracker),
                    Err(error) => {
                        worker_stop.store(true, Ordering::SeqCst);
                        return Err(error);
                    }
                };
                let mut builder = ScriptBuilder {
                    focus_tracker: Some(Arc::clone(&focus_tracker)),
                    own_pid: std::process::id() as i32,
                    ..ScriptBuilder::default()
                };
                let builder_result = (|| -> Result<Script> {
                    while let Ok(event) = receiver.recv() {
                        if let Err(error) = builder.accept(event) {
                            // 用户中断/停止导致的 accept 失败（如等待焦点时收到
                            // 停止信号）：不应丢弃已录步骤。落盘部分脚本返回，
                            // 把中断原因写入返回值，供上层区分"正常停止保存"
                            // 与"真实错误丢弃"。
                            let interrupted = crate::util::interrupted()
                                || worker_stop.load(Ordering::SeqCst)
                                || error.to_string().contains("用户中断");
                            if interrupted {
                                return builder.finish(output_name).map_err(|finish_error| {
                                    anyhow::anyhow!(
                                        "用户中断，已保存中断前录制的脚本：{finish_error:#}"
                                    )
                                });
                            }
                            return Err(error);
                        }
                    }
                    builder.finish(output_name)
                })();
                focus_tracker.stop();
                if focus_tracker.failed.load(Ordering::SeqCst) {
                    return builder_result.map_err(|error| {
                        error.context("焦点追踪线程异常退出，拒绝保存可能不完整的脚本")
                    });
                }
                builder_result
            }));
        match result {
            Ok(result) => result,
            Err(_) => {
                worker_stop.store(true, Ordering::SeqCst);
                Err(anyhow!("录制工作线程 panic"))
            }
        }
    });
    Ok((sender, worker, dropped))
}

fn send_event(
    sender: &SyncSender<RawEvent>,
    dropped: &AtomicUsize,
    stop: &Arc<AtomicBool>,
    event: RawEvent,
) {
    match sender.try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Disconnected(_)) => stop.store(true, Ordering::SeqCst),
    }
}

pub fn record_with_stop(
    output_name: Option<String>,
    max_seconds: Option<u64>,
    stop: Arc<AtomicBool>,
) -> Result<Script> {
    crate::input::ensure_supported()?;
    crate::util::reset_interrupt();
    let (sender, worker, dropped) = spawn_worker(output_name, Arc::clone(&stop))?;
    let started = Instant::now();
    let result = record_events(&sender, &dropped, &stop, max_seconds, started);
    stop.store(true, Ordering::SeqCst);
    drop(sender);
    let script_result = worker.join().map_err(|_| anyhow!("录制工作线程异常退出"))?;
    let script = script_result?;
    // hook 线程因用户中断返回 Err 是预期路径：此时脚本已由 worker 落盘保存，
    // 不再用 result? 丢弃。仅对非中断的录制错误传播。
    if let Err(error) = result {
        if !(crate::util::interrupted()
            || error.to_string().contains("用户中断")
            || stop.load(Ordering::SeqCst))
        {
            return Err(error);
        }
    }
    let dropped_count = dropped.load(Ordering::Relaxed);
    if dropped_count > 0 {
        bail!("录制期间丢弃了 {dropped_count} 个事件，未生成可能不完整的脚本，请重试。")
    }
    Ok(script)
}

#[cfg(target_os = "windows")]
fn record_events(
    sender: &SyncSender<RawEvent>,
    dropped: &Arc<AtomicUsize>,
    stop: &Arc<AtomicBool>,
    max_seconds: Option<u64>,
    started: Instant,
) -> Result<()> {
    use std::cell::RefCell;
    use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MapVirtualKeyW, ToUnicode, MAPVK_VK_TO_VSC_EX,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG,
        MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
        WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
    };

    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMessageW, PostThreadMessageW, HHOOK, WM_NULL,
    };

    struct HookGuard(HHOOK);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = UnhookWindowsHookEx(self.0);
            }
        }
    }

    thread_local! {
        static SENDER: RefCell<Option<SyncSender<RawEvent>>> = const { RefCell::new(None) };
        static DROPPED: RefCell<Option<Arc<AtomicUsize>>> = const { RefCell::new(None) };
        static STOP: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    }
    struct TlsGuard;
    impl Drop for TlsGuard {
        fn drop(&mut self) {
            SENDER.with(|slot| *slot.borrow_mut() = None);
            DROPPED.with(|slot| *slot.borrow_mut() = None);
            STOP.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _tls_guard = TlsGuard;
    SENDER.with(|slot| *slot.borrow_mut() = Some(sender.clone()));
    DROPPED.with(|slot| *slot.borrow_mut() = Some(Arc::clone(dropped)));
    STOP.with(|slot| *slot.borrow_mut() = Some(Arc::clone(stop)));

    unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && (wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize) {
            let event = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let key_code = map_windows_key(event.vkCode);
            if key_code == ESCAPE_STOP_KEY_CODE {
                STOP.with(|slot| {
                    if let Some(stop) = slot.borrow().as_ref() {
                        stop.store(true, Ordering::SeqCst);
                    }
                });
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            // 部分合成按键（如 keybd_event 显式传 bScan=0 或部分驱动事件）扫描码为 0，
            // 原样写入 RawKey 会触发 Script::validate 的扫描码范围校验（Windows 要求 1..=255）
            // 并中止整场录制；扫描码为 0 时按虚拟键码补映射取低字节扫描码。
            let mut scan_code = event.scanCode as u16;
            if scan_code == 0 && event.vkCode != 0 {
                let mapped = unsafe { MapVirtualKeyW(event.vkCode, MAPVK_VK_TO_VSC_EX) };
                scan_code = (mapped & 0xff) as u16;
            }
            let state = to_unicode_key_state(event.vkCode);
            let mut buffer = [0_u16; 8];
            let length =
                unsafe { ToUnicode(event.vkCode, event.scanCode, Some(&state), &mut buffer, 0) };
            // 过滤控制字符：快捷键（Ctrl+C 等）产生的控制码（如 0x03）不应被
            // 当成文本聚合，否则回放会输入不可打印字符且丢失修饰键语义。
            let chars = if length > 0 {
                Zeroizing::new(
                    String::from_utf16_lossy(&buffer[..length as usize])
                        .chars()
                        .filter(|character| !character.is_control())
                        .collect::<String>(),
                )
            } else {
                Zeroizing::new(String::new())
            };
            let raw = RawEvent {
                at: Instant::now(),
                kind: RawKind::Key {
                    key_code,
                    raw_code: Some(scan_code),
                    flags: modifier_flags(),
                    chars,
                },
            };
            SENDER.with(|slot| {
                if let Some(sender) = slot.borrow().as_ref() {
                    DROPPED.with(|dropped| {
                        if let Some(dropped) = dropped.borrow().as_ref() {
                            STOP.with(|stop| {
                                if let Some(stop) = stop.borrow().as_ref() {
                                    send_event(sender, dropped, stop, raw);
                                }
                            });
                        }
                    });
                }
            });
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let message = wparam.0 as u32;
            // WH_MOUSE_LL 的 wparam 仅为消息 ID（高 16 位恒为 0），滚动增量在
            // MSLLHOOKSTRUCT.mouseData 高 16 位，需按有符号 i16 解读。
            if matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
                let horizontal = message == WM_MOUSEHWHEEL;
                let event = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                let delta = i32::from((event.mouseData >> 16) as u16 as i16);
                if delta != 0 {
                    let wheel = wheel_from_delta(delta, horizontal);
                    let raw = RawEvent {
                        at: Instant::now(),
                        kind: RawKind::Scroll {
                            direction: wheel.0,
                            amount: wheel.1,
                        },
                    };
                    SENDER.with(|slot| {
                        if let Some(sender) = slot.borrow().as_ref() {
                            DROPPED.with(|dropped| {
                                if let Some(dropped) = dropped.borrow().as_ref() {
                                    STOP.with(|stop| {
                                        if let Some(stop) = stop.borrow().as_ref() {
                                            send_event(sender, dropped, stop, raw);
                                        }
                                    });
                                }
                            });
                        }
                    });
                }
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            let button = match message {
                WM_LBUTTONDOWN => Some(MouseButton::Left),
                WM_RBUTTONDOWN => Some(MouseButton::Right),
                WM_MBUTTONDOWN => Some(MouseButton::Middle),
                _ => None,
            };
            if let Some(button) = button {
                let event = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                let point: POINT = event.pt;
                let raw = RawEvent {
                    at: Instant::now(),
                    kind: RawKind::Mouse {
                        x: point.x as f64,
                        y: point.y as f64,
                        button,
                        flags: modifier_flags(),
                    },
                };
                SENDER.with(|slot| {
                    if let Some(sender) = slot.borrow().as_ref() {
                        DROPPED.with(|dropped| {
                            if let Some(dropped) = dropped.borrow().as_ref() {
                                STOP.with(|stop| {
                                    if let Some(stop) = stop.borrow().as_ref() {
                                        send_event(sender, dropped, stop, raw);
                                    }
                                });
                            }
                        });
                    }
                });
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn to_unicode_key_state(current_vk: u32) -> [u8; 256] {
        let mut state = [0_u8; 256];
        // Windows lpKeyState 约定：高位置 0x80 表示按下，低位 0x01 仅为切换态
        // （CapsLock/NumLock/ScrollLock）。GetAsyncKeyState 返回值 i16 的负数位
        // （0x8000）才是当前物理按住状态，低位 1 只是自上次查询后的边沿位。
        let pressed = [
            0x10_u32, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5,
        ];
        for vk in pressed {
            if unsafe { GetAsyncKeyState(vk as i32) } < 0 {
                state[vk as usize] = 0x80;
            }
        }
        for toggle in [0x14_u32, 0x90, 0x91] {
            if unsafe { GetAsyncKeyState(toggle as i32) } & 1 != 0 {
                state[toggle as usize] |= 0x01;
            }
        }
        // 当前按下的目标键本身置 0x80；若它恰为切换键再保留 0x01 切换位。
        if current_vk < 256 {
            let toggle_bit = state[current_vk as usize] & 0x01;
            state[current_vk as usize] = toggle_bit | 0x80;
        }
        state
    }

    fn modifier_flags() -> u64 {
        let mut flags = 0;
        unsafe {
            if GetAsyncKeyState(0x10) < 0 {
                flags |= SHIFT;
            }
            if GetAsyncKeyState(0x11) < 0 {
                flags |= CONTROL;
            }
            if GetAsyncKeyState(0x12) < 0 {
                flags |= OPTION;
            }
            if GetAsyncKeyState(0x5B) < 0 || GetAsyncKeyState(0x5C) < 0 {
                flags |= COMMAND;
            }
        }
        flags
    }

    /// Windows 滚轮 delta（MSLLHOOKSTRUCT.mouseData 高 16 位有符号值）归一化为 (方向, 格数)，每格 120。
    /// WM_MOUSEWHEEL 正值 = 滚轮远离用户 = 向上；WM_MOUSEHWHEEL 正值 = 向右。
    fn wheel_from_delta(delta: i32, horizontal: bool) -> (&'static str, u32) {
        let amount = ((delta.abs() / 120).max(1) as u32).clamp(1, 100);
        if horizontal {
            if delta > 0 {
                ("right", amount)
            } else {
                ("left", amount)
            }
        } else if delta > 0 {
            ("up", amount)
        } else {
            ("down", amount)
        }
    }

    fn map_windows_key(key: u32) -> u16 {
        match key {
            0x10 => 56,
            0x11 => 59,
            0x12 => 58,
            0x5B | 0x5C => 55,
            // 左右修饰键（VK_LSHIFT..=VK_RMENU）复用与通用虚拟键相同的合成键码：
            // 二者由 is_modifier(54..=63) 统一识别为修饰键，避免单按左右
            // Ctrl/Shift/Alt 落成 RawKey 扫描码（其修饰状态仍由 modifier_flags 提供）。
            0xA0 | 0xA1 => 56,
            0xA2 | 0xA3 => 59,
            0xA4 | 0xA5 => 58,
            0x08 => 51,
            0x09 => 48,
            0x0D => 36,
            0x1B => 53,
            0x20 => 49,
            0x21 => 116,
            0x22 => 121,
            0x23 => 119,
            0x24 => 115,
            0x25 => 123,
            0x26 => 126,
            0x27 => 124,
            0x28 => 125,
            0x2E => 117,
            0x2D => 114,
            0x14 => 113,
            0x90 => 112,
            // VK_SCROLL(0x91) 不映射：enigo Windows 只支持 Key::Scroll 而非
            // Key::ScrollLock，映射成语义键会保存出无法回放的脚本；留作 RawKey 扫描码回放。
            0x70 => 122,
            0x71 => 120,
            0x72 => 99,
            0x73 => 118,
            0x74 => 96,
            0x75 => 97,
            0x76 => 98,
            0x77 => 100,
            0x78 => 101,
            0x79 => 109,
            0x7A => 103,
            0x7B => 111,
            _ => u16::MAX,
        }
    }

    let result = (|| -> Result<()> {
        let _keyboard = HookGuard(
            unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0) }
                .context("创建键盘全局钩子失败")?,
        );
        let _mouse = HookGuard(
            unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) }
                .context("创建鼠标全局钩子失败")?,
        );
        let thread_id = unsafe { GetCurrentThreadId() };
        let watcher_stop = Arc::new(AtomicBool::new(false));
        let watcher_exit = Arc::clone(&watcher_stop);
        let operation_stop = Arc::clone(stop);
        let watcher_started = started;
        let watcher = thread::spawn(move || {
            while !watcher_exit.load(Ordering::SeqCst)
                && !operation_stop.load(Ordering::SeqCst)
                && !interrupted()
                && !max_seconds.is_some_and(|seconds| {
                    watcher_started.elapsed() >= Duration::from_secs(seconds)
                })
            {
                thread::sleep(Duration::from_millis(20));
                unsafe {
                    let _ = PostThreadMessageW(thread_id, WM_NULL, WPARAM(0), LPARAM(0));
                }
            }
            unsafe {
                let _ = PostThreadMessageW(thread_id, WM_NULL, WPARAM(0), LPARAM(0));
            }
        });
        let mut loop_error = None;
        loop {
            if stop.load(Ordering::SeqCst)
                || interrupted()
                || max_seconds
                    .is_some_and(|seconds| started.elapsed() >= Duration::from_secs(seconds))
            {
                break;
            }
            let mut message = MSG::default();
            let status = unsafe { GetMessageW(&mut message, None, 0, 0) };
            if status.0 == 0 {
                break;
            }
            if status.0 == -1 {
                loop_error = Some(anyhow!("Windows 消息循环失败"));
                break;
            }
            if stop.load(Ordering::SeqCst)
                || interrupted()
                || max_seconds
                    .is_some_and(|seconds| started.elapsed() >= Duration::from_secs(seconds))
            {
                break;
            }
        }
        watcher_stop.store(true, Ordering::SeqCst);
        let _ = watcher.join();
        if let Some(error) = loop_error {
            return Err(error);
        }
        Ok(())
    })();
    SENDER.with(|slot| *slot.borrow_mut() = None);
    DROPPED.with(|slot| *slot.borrow_mut() = None);
    STOP.with(|slot| *slot.borrow_mut() = None);
    result
}

#[cfg(target_os = "linux")]
const X11_ESCAPE_KEYCODE: u32 = 9;

/// 按当前 XKB 布局把 X11 keycode 映射为字符。
/// XInput2 只投递原始 keycode，无法直接得到按键字符；此处以 `Xutf8LookupString`
/// 按当前键盘修饰状态向 X server 查询，返回与目标应用输入一致的 UTF-8 字符
/// （含非 ASCII），使 Linux 录制产出与 macOS（CGEventKeyboardGetUnicodeString）/
/// Windows（ToUnicode）语义对齐，避免非 ASCII 字符与 Ctrl+字符退化为 RawKey
/// 后回放依赖目标机布局而失真。未走 `XLookupString` 是因为其按单字节返回，对
/// 中文/日文等多字节字符会截断，故以 XIC 走 UTF-8 查询。`modifiers` 为 X11
/// 修饰位掩码（ShiftMask=0x01、ControlMask=0x04）。返回空串表示无对应字符
/// 或查询失败，此时上层按无字符（快捷键/原始键）处理。
/// Display 与 XIC 属进程内 X server 资源且非线程安全，以 thread_local 缓存并成对
/// 释放；任一步失败即重置，下次按键重建，避免持有坏句柄。libX11 与项目 x11rb
/// 为两套独立连接，互不冲突：此处仅查字符，不参与事件投递。
#[cfg(target_os = "linux")]
fn lookup_key_char(keycode: u32, modifiers: u32) -> String {
    use std::cell::RefCell;
    use x11_dl::xlib::{XKeyEvent, Xlib};

    struct XicHandle {
        xlib: Xlib,
        display: *mut x11_dl::xlib::Display,
        client_window: x11_dl::xlib::Window,
        ic: x11_dl::xlib::XIC,
    }

    impl Drop for XicHandle {
        fn drop(&mut self) {
            // 按创建顺序逆序释放：XIC → 隐藏 client window → Display；XIM 随 Display 关闭一并释放。
            unsafe {
                (self.xlib.XDestroyIC)(self.ic);
                (self.xlib.XDestroyWindow)(self.display, self.client_window);
                (self.xlib.XCloseDisplay)(self.display);
            }
        }
    }

    thread_local! {
        static XIC_HANDLE: RefCell<Option<XicHandle>> = const { RefCell::new(None) };
    }

    let mut result = String::new();
    XIC_HANDLE.with(|handle| {
        let mut slot = handle.borrow_mut();
        if slot.is_none() {
            let xlib = match Xlib::open() {
                Ok(xlib) => xlib,
                Err(_) => return,
            };
            let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
            if display.is_null() {
                return;
            }
            let im = unsafe {
                (xlib.XOpenIM)(
                    display,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if im.is_null() {
                unsafe { (xlib.XCloseDisplay)(display) };
                return;
            }
            // XCreateIC 是 C 变参函数：必须以 XNInputStyle/XNClientWindow 名值对传入
            // 并以 NULL 结尾，否则按未定义的寄存器/栈内容读取，返回值不可预期。
            // Xutf8LookupString 要求 IC 已绑定 client window，故先建一个 1x1 隐藏
            // InputOnly 窗口专作绑定目标，不参与事件接收与显示。
            let client_window = unsafe {
                let root = (xlib.XDefaultRootWindow)(display);
                (xlib.XCreateSimpleWindow)(
                    display,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    0,
                    0,
                )
            };
            if client_window == 0 {
                unsafe { (xlib.XCloseDisplay)(display) };
                return;
            }
            let input_style: std::ffi::c_long = x11_dl::xlib::XIMPreeditNothing as std::ffi::c_long
                | x11_dl::xlib::XIMStatusNothing as std::ffi::c_long;
            let ic = unsafe {
                (xlib.XCreateIC)(
                    im,
                    x11_dl::xlib::XNInputStyle.as_ptr() as *const std::ffi::c_char,
                    input_style,
                    x11_dl::xlib::XNClientWindow.as_ptr() as *const std::ffi::c_char,
                    client_window,
                    std::ptr::null::<std::ffi::c_void>(),
                )
            };
            if ic.is_null() {
                unsafe { (xlib.XDestroyWindow)(display, client_window) };
                unsafe { (xlib.XCloseDisplay)(display) };
                return;
            }
            slot.replace(XicHandle {
                xlib,
                display,
                client_window,
                ic,
            });
        }

        let handle = slot.as_ref().expect("XIC 已在上方初始化");
        let display = handle.display;
        let ic = handle.ic;
        let mut event = XKeyEvent {
            type_: 0,
            serial: 0,
            send_event: 0,
            display,
            window: 0,
            root: 0,
            subwindow: 0,
            time: 0,
            x: 0,
            y: 0,
            x_root: 0,
            y_root: 0,
            state: modifiers,
            keycode,
            same_screen: 1,
        };
        let mut buffer = [0_i8; 64];
        let mut keysym: std::ffi::c_ulong = 0;
        let mut status: std::ffi::c_int = 0;
        let count = unsafe {
            (handle.xlib.Xutf8LookupString)(
                ic,
                &mut event,
                buffer.as_mut_ptr(),
                buffer.len() as i32,
                &mut keysym,
                &mut status,
            )
        };
        if count <= 0 {
            return;
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr() as *const u8, count as usize) };
        result = String::from_utf8_lossy(bytes)
            .chars()
            .filter(|character| !character.is_control())
            .collect();
    });
    result
}

#[cfg(target_os = "linux")]
fn record_events(
    sender: &SyncSender<RawEvent>,
    dropped: &Arc<AtomicUsize>,
    stop: &Arc<AtomicBool>,
    max_seconds: Option<u64>,
    started: Instant,
) -> Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xinput::{ConnectionExt as _, EventMask, XIEventMask};
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::protocol::Event;

    let (connection, screen_index) = x11rb::connect(None).context("连接 X11 失败")?;
    let screen = &connection.setup().roots[screen_index];
    let root = screen.root;
    connection
        .xinput_xi_query_version(2, 2)?
        .reply()
        .context("XInput2 初始化失败")?;
    let mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_BUTTON_PRESS;
    // deviceid 必须用 XIAllMasterDevices(1)：0=XIAllDevices 会对每个设备（master +
    // XTEST slave 等）各投递一份 raw 事件，XTEST 注入的单次点击被录制为两条
    // raw press，经双击聚合合并成 click_count=2（2026-12-20 CI 诊断确认）。
    // 订阅 master 后 XTEST 注入的事件在 master 上恰好一条。
    connection.xinput_xi_select_events(
        root,
        &[EventMask {
            deviceid: 1,
            mask: vec![mask],
        }],
    )?;
    connection.flush()?;

    while !stop.load(Ordering::SeqCst)
        && !interrupted()
        && max_seconds.is_none_or(|seconds| started.elapsed() < Duration::from_secs(seconds))
    {
        let Some(event) = connection.poll_for_event()? else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        let pointer = connection.query_pointer(root)?.reply()?;
        let flags = linux_modifier_flags(pointer.mask);
        match event {
            Event::XinputRawKeyPress(event) => {
                if event.detail == X11_ESCAPE_KEYCODE {
                    stop.store(true, Ordering::SeqCst);
                    continue;
                }
                if is_linux_modifier(event.detail as u16) {
                    continue;
                }
                // Xutf8LookupString 需要 X11 修饰位掩码（ShiftMask=0x01、ControlMask=0x04），
                // 由 recorder 的 SHIFT/CONTROL 位标志映射而来。
                let mut modifiers = 0_u32;
                if flags & SHIFT != 0 {
                    modifiers |= x11_dl::xlib::ShiftMask;
                }
                if flags & CONTROL != 0 {
                    modifiers |= x11_dl::xlib::ControlMask;
                }
                let chars = lookup_key_char(event.detail, modifiers);
                send_event(
                    sender,
                    dropped,
                    stop,
                    RawEvent {
                        at: Instant::now(),
                        kind: RawKind::Key {
                            key_code: event.detail as u16,
                            raw_code: Some(event.detail as u16),
                            flags,
                            chars: Zeroizing::new(chars),
                        },
                    },
                );
            }
            Event::XinputRawButtonPress(event) => {
                // X11 滚轮按钮：4=上、5=下、6=左、7=右（X11 core button 编号），每次按下归一化为 1 格。
                let wheel = match event.detail {
                    4 => Some(("up", 1_u32)),
                    5 => Some(("down", 1_u32)),
                    6 => Some(("left", 1_u32)),
                    7 => Some(("right", 1_u32)),
                    _ => None,
                };
                if let Some((direction, amount)) = wheel {
                    send_event(
                        sender,
                        dropped,
                        stop,
                        RawEvent {
                            at: Instant::now(),
                            kind: RawKind::Scroll { direction, amount },
                        },
                    );
                    continue;
                }
                let button = match event.detail {
                    1 => MouseButton::Left,
                    2 => MouseButton::Middle,
                    3 => MouseButton::Right,
                    _ => continue,
                };
                let (x, y) = match (raw_axis(&event, 0), raw_axis(&event, 1)) {
                    (Some(x), Some(y)) => (x, y),
                    _ => (pointer.root_x as f64, pointer.root_y as f64),
                };
                send_event(
                    sender,
                    dropped,
                    stop,
                    RawEvent {
                        at: Instant::now(),
                        kind: RawKind::Mouse {
                            x,
                            y,
                            button,
                            flags,
                        },
                    },
                );
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn raw_axis(event: &x11rb::protocol::xinput::RawButtonPressEvent, wanted: usize) -> Option<f64> {
    let mut axis = 0;
    for byte in &event.valuator_mask {
        for bit in 0..32 {
            if byte & (1 << bit) == 0 {
                continue;
            }
            if axis == wanted {
                let value = event.axisvalues_raw.get(axis)?;
                return Some(value.integral as f64 + value.frac as f64 / 4_294_967_296.0);
            }
            axis += 1;
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_modifier_flags(state: x11rb::protocol::xproto::KeyButMask) -> u64 {
    let mut flags = 0;
    if state.contains(x11rb::protocol::xproto::KeyButMask::SHIFT) {
        flags |= SHIFT;
    }
    if state.contains(x11rb::protocol::xproto::KeyButMask::CONTROL) {
        flags |= CONTROL;
    }
    // MOD1（Alt）映射 OPTION 位，MOD5（ISO_Level3_Shift，即 AltGr）独立映射 ALTGR 位：
    // AltGr 回放必须按下 X11 Right Alt（keycode 108，MOD5）而非普通 Alt_L（MOD1），
    // 否则非美式布局的第三层字符（如德文 @、波兰文 ą）会退化成普通字母。
    if state.contains(x11rb::protocol::xproto::KeyButMask::MOD1) {
        flags |= OPTION;
    }
    if state.contains(x11rb::protocol::xproto::KeyButMask::MOD5) {
        flags |= ALTGR_FLAG;
    }
    if state.contains(x11rb::protocol::xproto::KeyButMask::MOD4) {
        flags |= COMMAND;
    }
    flags
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn record_events(
    _sender: &SyncSender<RawEvent>,
    _dropped: &AtomicUsize,
    _stop: &AtomicBool,
    _max_seconds: Option<u64>,
    _started: Instant,
) -> Result<()> {
    bail!("当前平台不支持全局录制")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::KeyButMask;

    #[test]
    fn altgr_modifier_maps_to_dedicated_flag_not_option() {
        let altgr = linux_modifier_flags(KeyButMask::MOD5);
        let modifiers = modifiers_from_flags(altgr);
        assert_eq!(modifiers, vec![Modifier::AltGr]);

        let alt = linux_modifier_flags(KeyButMask::MOD1);
        assert_eq!(modifiers_from_flags(alt), vec![Modifier::Option]);

        let both = linux_modifier_flags(KeyButMask::MOD1 | KeyButMask::MOD5);
        assert_eq!(
            modifiers_from_flags(both),
            vec![Modifier::Option, Modifier::AltGr]
        );
    }
}
