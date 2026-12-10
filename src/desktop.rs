#![allow(hidden_glob_reexports)]

extern crate self as tauri;
extern crate tauri as tauri_real;

pub use tauri_real::*;

type Result<T, E = String> = std::result::Result<T, E>;

#[cfg(target_os = "macos")]
pub use tauri_real::embed_plist;

#[cfg(not(target_os = "macos"))]
#[macro_export]
macro_rules! embed_info_plist {
    ($($tokens:tt)*) => {};
}

#[cfg(not(target_os = "macos"))]
pub mod embed_plist {
    pub use crate::embed_info_plist;
}

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rust_aut::permissions;
use rust_aut::recorder;
use rust_aut::replayer::{self, ReplayOptions, ReplayReport};
use rust_aut::script::Script;
use rust_aut::session::SessionConfig;
use rust_aut::util;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone)]
struct AppState {
    inner: Arc<AppStateInner>,
}

struct AppStateInner {
    runtime: Mutex<Runtime>,
    authorized: Mutex<HashSet<PathBuf>>,
    closing: Arc<AtomicBool>,
    force_close: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    saving: Arc<AtomicBool>,
}

struct Runtime {
    operation: Option<Operation>,
    stop: Arc<AtomicBool>,
    generation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Recording,
    Replay,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            inner: Arc::new(AppStateInner {
                runtime: Mutex::new(Runtime {
                    operation: None,
                    stop: Arc::new(AtomicBool::new(false)),
                    generation: 0,
                }),
                authorized: Mutex::new(HashSet::new()),
                closing: Arc::new(AtomicBool::new(false)),
                force_close: Arc::new(AtomicBool::new(false)),
                dirty: Arc::new(AtomicBool::new(false)),
                saving: Arc::new(AtomicBool::new(false)),
            }),
        }
    }
}

impl AppStateInner {
    fn begin(&self, operation: Operation) -> Result<(u64, Arc<AtomicBool>), String> {
        let mut runtime = self.runtime.lock().map_err(|_| "运行状态锁损坏")?;
        if runtime.operation.is_some() {
            return Err("已有录制或回放任务正在运行".to_owned());
        }
        if self.closing.load(Ordering::SeqCst) {
            return Err("应用正在关闭".to_owned());
        }
        util::reset_interrupt();
        runtime.generation = runtime.generation.wrapping_add(1);
        runtime.operation = Some(operation);
        runtime.stop.store(false, Ordering::SeqCst);
        Ok((runtime.generation, Arc::clone(&runtime.stop)))
    }

    fn finish(&self, generation: u64) {
        if let Ok(mut runtime) = self.runtime.lock() {
            if runtime.generation == generation {
                runtime.operation = None;
            }
        }
    }

    fn begin_close(&self) -> bool {
        let Ok(runtime) = self.runtime.lock() else {
            return true;
        };
        self.closing.store(true, Ordering::SeqCst);
        runtime.operation.is_some() || self.dirty.load(Ordering::SeqCst)
    }

    fn request_stop(&self) {
        if let Ok(runtime) = self.runtime.lock() {
            runtime.stop.store(true, Ordering::SeqCst);
        }
    }

    fn request_stop_for_generation(&self, generation: u64) -> Result<(), String> {
        let runtime = self.runtime.lock().map_err(|_| "运行状态锁损坏")?;
        if runtime.generation != generation || runtime.operation.is_none() {
            return Err("任务代际不匹配或任务已结束".to_owned());
        }
        runtime.stop.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn operation(&self) -> Option<Operation> {
        self.runtime.lock().ok()?.operation
    }

    fn authorize(&self, path: &Path) -> Result<PathBuf, String> {
        let normalized = normalize_path(path)?;
        self.authorized
            .lock()
            .map_err(|_| "授权路径锁损坏")?
            .insert(normalized.clone());
        Ok(normalized)
    }

    fn ensure_authorized(&self, path: &Path) -> Result<PathBuf, String> {
        let normalized = normalize_path(path)?;
        let default_root = default_script_folder();
        let default_root = std::fs::create_dir_all(&default_root)
            .and_then(|_| default_root.canonicalize())
            .map_err(|error| format!("创建默认脚本目录失败: {error}"))?;
        if normalized.starts_with(&default_root) {
            return Ok(normalized);
        }
        let authorized = self.authorized.lock().map_err(|_| "授权路径锁损坏")?;
        if authorized.contains(&normalized) {
            return Ok(normalized);
        }
        Err("路径未授权，请先通过文件对话框选择".to_owned())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorInfo {
    accessibility: bool,
    keyboard: bool,
    mouse: bool,
    app_count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScriptSummary {
    path: String,
    name: String,
    step_count: usize,
    recorded_at: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScriptList {
    scripts: Vec<ScriptSummary>,
    warnings: Vec<String>,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationStatus {
    operation: Option<String>,
    generation: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordingResult {
    generation: u64,
    script: Option<Script>,
    error: Option<String>,
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayRequest {
    speed: f64,
    dry_run: bool,
    strict: bool,
    allow_coordinate_fallback: bool,
    #[serde(default)]
    secrets: HashMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayEvent {
    generation: u64,
    report: Option<ReplayReport>,
    error: Option<String>,
}

struct StaticServer {
    url: Url,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl StaticServer {
    fn start() -> Result<Self, String> {
        eprintln!("DBG S1 bind");
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("启动本地 UI 服务失败: {error}"))?;
        let address = listener
            .local_addr()
            .map_err(|error| format!("读取本地 UI 地址失败: {error}"))?;
        eprintln!("DBG S2 bound {address}");
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("设置本地 UI 非阻塞模式失败: {error}"))?;
        eprintln!("DBG S3 nonblocking");
        let mut listeners = vec![listener];
        if let Some(v6) = bind_ipv6_loopback(address.port()) {
            listeners.push(v6);
        }
        eprintln!("DBG S4 v6 done");
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let expected_hosts = vec![
            format!("localhost:{}", address.port()),
            format!("127.0.0.1:{}", address.port()),
            format!("[::1]:{}", address.port()),
        ];
        let thread = thread::spawn(move || {
            eprintln!("DBG W0 worker start");
            while !worker_stop.load(Ordering::SeqCst) {
                let mut served = false;
                for listener in &listeners {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            eprintln!("DBG W1 accepted");
                            serve_ui(stream, &expected_hosts);
                            eprintln!("DBG W2 serve_ui returned");
                            served = true;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) => {
                            eprintln!("DBG W3 accept err {error}");
                            return;
                        }
                    }
                }
                if !served {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            eprintln!("DBG W4 worker exit");
        });
        eprintln!("DBG S5 spawned");
        let server = Self {
            // tauri v1 的 IPC scope 用 Url::domain() 匹配，IP 字面量主机返回 None 永远无法加白，
            // 必须用 localhost；v6 可达性由 bind_ipv6_loopback 保证。
            url: Url::parse(&format!("http://localhost:{}/", address.port()))
                .map_err(|error| error.to_string())?,
            stop,
            thread: Some(thread),
        };
        eprintln!("DBG S6 url ok");
        Ok(server)
    }
}

// macOS 的 localhost 优先解析为 ::1，Safari 13 不做双栈回退，只监听 IPv4 会直接白屏。
// IPv4 与 IPv6 回环是不同端点，可共用同一端口；绑定失败时退回仅 IPv4。
#[cfg(not(target_os = "windows"))]
fn bind_ipv6_loopback(port: u16) -> Option<TcpListener> {
    let address =
        std::net::SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), port);
    let listener = TcpListener::bind(address).ok()?;
    listener.set_nonblocking(true).ok()?;
    Some(listener)
}

// Windows 端 UI 由 WebView2(Chromium) 加载，localhost 解析 ::1 被拒后会自动回退
// 127.0.0.1，无需 v6 监听；且 GitHub Windows runner 的 IPv6 栈为"取消勾选"残废状态，
// bind([::1]) 不是报错而是直接 ACCESS_VIOLATION，无法恢复，故一律跳过。
#[cfg(target_os = "windows")]
fn bind_ipv6_loopback(_port: u16) -> Option<TcpListener> {
    None
}

impl Drop for StaticServer {
    fn drop(&mut self) {
        eprintln!("DBG X1 drop");
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        eprintln!("DBG X2 join done");
    }
}

fn serve_ui(mut stream: std::net::TcpStream, expected_hosts: &[String]) {
    eprintln!("DBG U1 enter");
    // Darwin 上 accept 出的套接字继承监听套接字的非阻塞标志，
    // 不恢复阻塞则读超时失效，请求字节尚未到达就被判为错误并断开。
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    eprintln!("DBG U2 flags set");
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    let started = std::time::Instant::now();
    let mut complete = false;
    while request.len() < 4096 && started.elapsed() < Duration::from_millis(1500) {
        match stream.read(&mut buffer) {
            Ok(0) => {
                eprintln!("DBG U3 eof");
                break;
            }
            Ok(count) => {
                eprintln!("DBG U4 read {count}");
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    complete = true;
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                eprintln!("DBG U5 retry {}", error.kind());
            }
            Err(error) => {
                eprintln!("DBG U6 read err {error}");
                return;
            }
        }
    }
    eprintln!("DBG U7 complete={complete}");
    if !complete {
        return;
    }
    eprintln!("DBG U8 parsing");
    let request = String::from_utf8_lossy(&request);
    eprintln!("DBG U9 parsed len={}", request.len());
    let host_ok = request.lines().skip(1).any(|line| {
        let mut parts = line.splitn(2, ':');
        parts
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("host"))
            && parts
                .next()
                .map(str::trim)
                .is_some_and(|value| expected_hosts.iter().any(|host| host == value))
    });
    eprintln!("DBG U10 host_ok={host_ok}");
    if !host_ok {
        eprintln!("DBG U11 write 403");
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        eprintln!("DBG U12 403 done");
        return;
    }
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let (status, content_type, body) = match path {
        "/" | "/index.html" => (
            "200 OK",
            "text/html; charset=utf-8",
            include_str!("../ui/index.html"),
        ),
        "/styles.css" => (
            "200 OK",
            "text/css; charset=utf-8",
            include_str!("../ui/styles.css"),
        ),
        "/app.js" => (
            "200 OK",
            "application/javascript; charset=utf-8",
            include_str!("../ui/app.js"),
        ),
        _ => ("404 Not Found", "text/plain; charset=utf-8", "Not Found"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'none'\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    eprintln!("DBG U13 200 written");
}

fn main() {
    util::install_interrupt_handler().expect("failed to install interrupt handler");
    let server = StaticServer::start().expect("failed to start local UI server");
    let url = server.url.clone();
    let allowed_origin = url.origin().ascii_serialization();
    let app = tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            doctor_status,
            list_scripts,
            pick_script,
            pick_save_path,
            load_script,
            save_script,
            start_recording,
            start_replay,
            stop_operation,
            set_dirty,
            set_saving,
            confirm_close,
            cancel_close,
            current_operation,
            validate_session,
            open_privacy
        ])
        .setup(move |app| {
            app.ipc_scope().configure_remote_access(
                tauri::scope::ipc::RemoteDomainAccessScope::new("localhost")
                    .allow_on_scheme("http")
                    .add_window("main")
                    .enable_tauri_api(),
            );
            let state = app.state::<AppState>();
            let close_state = state.inner().inner.clone();
            let window = WindowBuilder::new(app, "main", WindowUrl::External(url))
                .title("rust-aut")
                .inner_size(1120.0, 760.0)
                .min_inner_size(860.0, 600.0)
                .on_navigation(move |candidate| {
                    candidate.origin().ascii_serialization() == allowed_origin
                })
                .build()?;
            let close_window = window.clone();
            let confirm_window = window.clone();
            let close_pending = Arc::new(AtomicBool::new(false));
            let force_close = Arc::new(AtomicBool::new(false));
            let close_pending_event = close_pending.clone();
            let force_close_event = force_close.clone();
            let closing_event = close_state.closing.clone();
            let dirty_event = close_state.dirty.clone();
            let saving_event = close_state.saving.clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    if force_close_event.load(Ordering::SeqCst) {
                        return;
                    }
                    if saving_event.load(Ordering::SeqCst) {
                        api.prevent_close();
                        let _ = confirm_window.emit("save-in-progress", ());
                        return;
                    }
                    if dirty_event.load(Ordering::SeqCst) {
                        api.prevent_close();
                        let _ = confirm_window.emit("confirm-close", ());
                        return;
                    }
                    if close_state.begin_close() {
                        api.prevent_close();
                        close_state.request_stop();
                        if !close_pending_event.swap(true, Ordering::SeqCst) {
                            let close_window = close_window.clone();
                            let task_state = close_state.clone();
                            let force_close = force_close_event.clone();
                            let closing = closing_event.clone();
                            let close_pending = close_pending_event.clone();
                            tauri::async_runtime::spawn_blocking(move || {
                                let deadline = Instant::now() + Duration::from_secs(30);
                                while task_state.operation().is_some() && Instant::now() < deadline
                                {
                                    thread::sleep(Duration::from_millis(50));
                                }
                                if task_state.dirty.load(Ordering::SeqCst) {
                                    closing.store(false, Ordering::SeqCst);
                                    close_pending.store(false, Ordering::SeqCst);
                                    let _ = close_window.emit("confirm-close", ());
                                    return;
                                }
                                force_close.store(true, Ordering::SeqCst);
                                task_state.force_close.store(true, Ordering::SeqCst);
                                if close_window.close().is_err() {
                                    force_close.store(false, Ordering::SeqCst);
                                    task_state.force_close.store(false, Ordering::SeqCst);
                                    closing.store(false, Ordering::SeqCst);
                                    close_pending.store(false, Ordering::SeqCst);
                                }
                            });
                        }
                    }
                } else if matches!(event, WindowEvent::Destroyed) {
                    close_state.request_stop();
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build rust-aut desktop app");
    app.run(move |app: &tauri::AppHandle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            let state = app.state::<AppState>();
            if state.inner.saving.load(Ordering::SeqCst)
                && !state.inner.force_close.load(Ordering::SeqCst)
            {
                api.prevent_exit();
                if let Some(window) = app.get_window("main") {
                    let _ = window.emit("save-in-progress", ());
                }
                return;
            }
            if state.inner.dirty.load(Ordering::SeqCst)
                && !state.inner.force_close.load(Ordering::SeqCst)
            {
                api.prevent_exit();
                if let Some(window) = app.get_window("main") {
                    let _ = window.emit("confirm-close", ());
                }
                return;
            }
            if state.inner.operation().is_some() && !state.inner.force_close.load(Ordering::SeqCst)
            {
                api.prevent_exit();
                if let Some(window) = app.get_window("main") {
                    let _ = window.close();
                }
            }
        }
    });
}

#[tauri::command]
fn doctor_status() -> Result<DoctorInfo, String> {
    let accessibility = permissions::ax_trusted();
    let keyboard = permissions::keyboard_tap_available();
    let mouse = permissions::mouse_tap_available();
    let app_count = rust_aut::app::running_apps()
        .map(|apps| apps.len())
        .unwrap_or(0);
    Ok(DoctorInfo {
        accessibility,
        keyboard,
        mouse,
        app_count,
    })
}

#[tauri::command]
async fn list_scripts(
    folder: Option<String>,
    state: State<'_, AppState>,
) -> Result<ScriptList, String> {
    let folder = match folder {
        Some(folder) => state.inner.ensure_authorized(Path::new(&folder))?,
        None => default_script_folder(),
    };
    tauri::async_runtime::spawn_blocking(move || -> Result<ScriptList, String> {
        std::fs::create_dir_all(&folder)
            .map_err(|error| format!("创建脚本目录失败 {}: {error}", folder.display()))?;
        let root = std::fs::canonicalize(&folder)
            .map_err(|error| format!("规范化脚本目录失败: {error}"))?;
        let mut scripts = Vec::new();
        let mut warnings = Vec::new();
        let mut truncated = false;
        let mut scanned = 0_usize;
        let entries = std::fs::read_dir(&root)
            .map_err(|error| format!("读取脚本目录失败 {}: {error}", root.display()))?;
        for entry in entries {
            scanned += 1;
            if scanned > 5_000 || scripts.len() >= 1000 || warnings.len() >= 200 {
                truncated = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    if warnings.len() < 200 {
                        warnings.push(format!("读取目录项失败: {error}"));
                    } else {
                        truncated = true;
                    }
                    continue;
                }
            };
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let canonical = match std::fs::canonicalize(&path) {
                Ok(path) => path,
                Err(error) => {
                    if warnings.len() < 200 {
                        warnings.push(format!("{}: {error}", path.display()));
                    } else {
                        truncated = true;
                    }
                    continue;
                }
            };
            if !canonical.starts_with(&root) {
                if warnings.len() < 200 {
                    warnings.push(format!("已跳过越界符号链接: {}", path.display()));
                } else {
                    truncated = true;
                }
                continue;
            }
            match Script::load(&canonical) {
                Ok(script) => {
                    if scripts.len() < 1000 {
                        scripts.push(ScriptSummary {
                            path: canonical.to_string_lossy().into_owned(),
                            name: script
                                .name
                                .filter(|name| !name.trim().is_empty())
                                .unwrap_or_else(|| {
                                    canonical
                                        .file_stem()
                                        .and_then(|value| value.to_str())
                                        .filter(|value| !value.trim().is_empty())
                                        .unwrap_or("未命名脚本")
                                        .to_owned()
                                }),
                            step_count: script.steps.len(),
                            recorded_at: script.recorded_at,
                        });
                    } else {
                        truncated = true;
                    }
                }
                Err(error) => {
                    if warnings.len() < 200 {
                        warnings.push(format!("{}: {error:#}", canonical.display()));
                    } else {
                        truncated = true;
                    }
                }
            }
        }
        scripts.sort_by_key(|script| std::cmp::Reverse(script.recorded_at));
        scripts.truncate(1000);
        warnings.truncate(200);
        Ok(ScriptList {
            scripts,
            warnings,
            truncated,
        })
    })
    .await
    .map_err(|error| format!("脚本目录任务异常: {error}"))?
}

#[tauri::command]
async fn pick_script(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    tauri::api::dialog::FileDialogBuilder::new()
        .add_filter("rust-aut 脚本", &["json"])
        .pick_file(move |path| {
            let _ = sender.send(path);
        });
    let path = tauri::async_runtime::spawn_blocking(move || receiver.recv().ok().flatten())
        .await
        .map_err(|error| error.to_string())?
        .map(|path| path.to_string_lossy().into_owned());
    if let Some(path) = &path {
        state.inner.authorize(Path::new(path))?;
    }
    Ok(path)
}

#[tauri::command]
async fn pick_save_path(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    tauri::api::dialog::FileDialogBuilder::new()
        .add_filter("rust-aut 脚本", &["json"])
        .set_file_name("script.json")
        .save_file(move |path| {
            let _ = sender.send(path);
        });
    let path = tauri::async_runtime::spawn_blocking(move || receiver.recv().ok().flatten())
        .await
        .map_err(|error| error.to_string())?
        .map(|path| path.to_string_lossy().into_owned());
    if let Some(path) = &path {
        state.inner.authorize(Path::new(path))?;
    }
    Ok(path)
}

#[tauri::command]
async fn load_script(path: String, state: State<'_, AppState>) -> Result<Script, String> {
    let path = state.inner.ensure_authorized(Path::new(&path))?;
    let app_state = state.inner().inner.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = app_state
            .ensure_authorized(Path::new(&path))
            .map_err(|error| anyhow::anyhow!(error))?;
        Script::load(&path)
    })
    .await
    .map_err(|error| format!("读取脚本任务异常: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn save_script(
    path: String,
    script: Script,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let path = state.inner.ensure_authorized(Path::new(&path))?;
    let app_state = state.inner().inner.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = app_state
            .ensure_authorized(Path::new(&path))
            .map_err(|error| anyhow::anyhow!(error))?;
        script.save(&path)
    })
    .await
    .map_err(|error| format!("保存任务异常: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
fn start_recording(
    window: Window,
    state: State<'_, AppState>,
    path: String,
    name: Option<String>,
    max_seconds: Option<u64>,
) -> Result<u64, String> {
    let path = state.inner.ensure_authorized(Path::new(&path))?;
    let (generation, stop) = state.inner.begin(Operation::Recording)?;
    let app_state = state.inner().inner.clone();
    let result_path = path.to_string_lossy().into_owned();
    tauri::async_runtime::spawn(async move {
        let result = tauri::async_runtime::spawn_blocking(move || {
            recorder::record_with_stop(name, max_seconds, stop)
        })
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("录制任务异常: {error}")));
        let payload = match result {
            Ok(script) => match app_state.ensure_authorized(Path::new(&path)) {
                Ok(path) => match script.save(&path) {
                    Ok(()) => RecordingResult {
                        generation,
                        script: Some(script),
                        error: None,
                        path: Some(result_path.clone()),
                    },
                    Err(error) => {
                        app_state.dirty.store(true, Ordering::SeqCst);
                        RecordingResult {
                            generation,
                            script: Some(script),
                            error: Some(format!("保存脚本失败: {error:#}")),
                            path: Some(result_path.clone()),
                        }
                    }
                },
                Err(error) => {
                    app_state.dirty.store(true, Ordering::SeqCst);
                    RecordingResult {
                        generation,
                        script: Some(script),
                        error: Some(format!("保存脚本失败: {error}")),
                        path: Some(result_path.clone()),
                    }
                }
            },
            Err(error) => RecordingResult {
                generation,
                script: None,
                error: Some(format!("{error:#}")),
                path: Some(result_path),
            },
        };
        app_state.finish(generation);
        let _ = window.emit("recording-finished", &payload);
    });
    Ok(generation)
}

#[tauri::command]
async fn start_replay(
    window: Window,
    state: State<'_, AppState>,
    path: String,
    request: ReplayRequest,
) -> Result<u64, String> {
    let path = state.inner.ensure_authorized(Path::new(&path))?;
    let (generation, stop) = state.inner.begin(Operation::Replay)?;
    let app_state = state.inner().inner.clone();
    let load_state = app_state.clone();
    tauri::async_runtime::spawn(async move {
        let loaded = tauri::async_runtime::spawn_blocking(move || {
            let path = load_state
                .ensure_authorized(Path::new(&path))
                .map_err(|error| anyhow::anyhow!(error))?;
            Script::load(&path)
        })
        .await;
        let result = match loaded {
            Ok(Ok(script)) => {
                if stop.load(Ordering::SeqCst) || util::interrupted() {
                    Err(anyhow::anyhow!("用户中断"))
                } else {
                    tauri::async_runtime::spawn_blocking(move || {
                        permissions::ensure_ax_trusted()?;
                        replayer::replay_with_secrets(
                            &script,
                            &ReplayOptions {
                                speed: request.speed,
                                dry_run: request.dry_run,
                                strict: request.strict,
                                allow_coordinate_fallback: request.allow_coordinate_fallback,
                            },
                            stop,
                            &request.secrets,
                        )
                    })
                    .await
                    .unwrap_or_else(|error| Err(anyhow::anyhow!("回放任务异常: {error}")))
                }
            }
            Ok(Err(error)) => Err(error),
            Err(error) => Err(anyhow::anyhow!("读取回放脚本任务异常: {error}")),
        };
        let payload = match result {
            Ok(report) => ReplayEvent {
                generation,
                report: Some(report),
                error: None,
            },
            Err(error) => ReplayEvent {
                generation,
                report: None,
                error: Some(format!("{error:#}")),
            },
        };
        app_state.finish(generation);
        let _ = window.emit("replay-finished", &payload);
    });
    Ok(generation)
}

#[tauri::command]
fn stop_operation(state: State<'_, AppState>, expected_generation: u64) -> Result<(), String> {
    state.inner.request_stop_for_generation(expected_generation)
}

#[tauri::command]
fn set_dirty(state: State<'_, AppState>, dirty: bool) {
    state.inner.dirty.store(dirty, Ordering::SeqCst);
}

#[tauri::command]
fn set_saving(state: State<'_, AppState>, saving: bool) {
    state.inner.saving.store(saving, Ordering::SeqCst);
}

#[tauri::command]
fn confirm_close(window: Window, state: State<'_, AppState>) -> Result<(), String> {
    let was_dirty = state.inner.dirty.swap(false, Ordering::SeqCst);
    let was_closing = state.inner.closing.swap(false, Ordering::SeqCst);
    if let Err(error) = window.close() {
        state.inner.dirty.store(was_dirty, Ordering::SeqCst);
        state.inner.closing.store(was_closing, Ordering::SeqCst);
        return Err(error.to_string());
    }
    Ok(())
}

#[tauri::command]
fn cancel_close(state: State<'_, AppState>) {
    if state.inner.operation().is_none() {
        state.inner.closing.store(false, Ordering::SeqCst);
    }
}

#[tauri::command]
fn current_operation(state: State<'_, AppState>) -> OperationStatus {
    let runtime = state.inner.runtime.lock().ok();
    let (operation, generation) = runtime.map_or((None, None), |runtime| {
        let operation = runtime.operation.map(|operation| match operation {
            Operation::Recording => "recording".to_owned(),
            Operation::Replay => "replay".to_owned(),
        });
        (operation, runtime.operation.map(|_| runtime.generation))
    });
    OperationStatus {
        operation,
        generation,
    }
}

#[tauri::command]
fn validate_session(config: SessionConfig) -> Result<String, String> {
    config.validate().map_err(|error| format!("{error:#}"))?;
    Ok(config.summary())
}

#[tauri::command]
async fn open_privacy(kind: String) -> Result<(), String> {
    let kind = match kind.as_str() {
        "accessibility" => "Privacy_Accessibility",
        "input" => "Privacy_ListenEvent",
        _ => return Err("未知权限类型".to_owned()),
    };
    tauri::async_runtime::spawn_blocking(move || rust_aut::app::open_privacy_pane(kind))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

fn default_script_folder() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rust-aut\\scripts")
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rust-aut/scripts")
    }
}

fn normalize_path(path: &Path) -> Result<PathBuf, String> {
    if path.exists() {
        return path
            .canonicalize()
            .map_err(|error| format!("路径规范化失败: {error}"));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = parent
        .canonicalize()
        .map_err(|error| format!("父目录规范化失败: {error}"))?;
    let name = path
        .file_name()
        .ok_or_else(|| "路径缺少文件名".to_owned())?;
    Ok(parent.join(name))
}

// Windows CI runner 上的本机 TCP 回环测试曾触发进程级 STATUS_ACCESS_VIOLATION。
// 暂时仅在非 Windows 平台运行这些网络测试；Windows 平台问题需另行调查。
#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use super::*;

    fn request(host: &str, path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
    }

    fn connect_v4(port: u16) -> std::net::TcpStream {
        eprintln!("DBG C1 connect {port}");
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        eprintln!("DBG C2 connected");
        stream
    }

    fn response_from(mut stream: std::net::TcpStream, host: &str, path: &str) -> String {
        eprintln!("DBG T1 writing request");
        stream.write_all(request(host, path).as_bytes()).unwrap();
        eprintln!("DBG T2 written, reading");
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        eprintln!("DBG T3 read done len={}", response.len());
        response
    }

    fn port(server: &StaticServer) -> u16 {
        server.url.port().expect("静态服务器 URL 缺少端口")
    }

    #[test]
    fn loopback_serves_both_families() {
        let server = StaticServer::start().expect("启动静态服务器失败");
        let host = format!("localhost:{}", port(&server));

        let v4 = response_from(connect_v4(port(&server)), &host, "/");
        assert!(v4.starts_with("HTTP/1.1 200 OK"), "IPv4 响应异常: {v4}");
        assert!(v4.contains("<!doctype html>"));

        // Windows 不监听 v6（见 bind_ipv6_loopback），且 runner 的 IPv6 栈损坏，
        // 客户端 connect(::1) 同样会 AV，故仅在非 Windows 上断言双栈。
        #[cfg(not(target_os = "windows"))]
        match std::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port(&server))) {
            Ok(v6) => {
                let body = response_from(v6, &host, "/app.js");
                assert!(body.starts_with("HTTP/1.1 200 OK"), "IPv6 响应异常: {body}");
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => {
                eprintln!("跳过 IPv6 断言：本机回环 IPv6 不可用");
            }
            Err(error) => panic!("连接 [::1] 回环失败: {error}"),
        }
        #[cfg(target_os = "windows")]
        eprintln!("跳过 IPv6 断言：Windows 仅监听 IPv4");
    }

    #[test]
    fn keeps_connection_for_slow_request_headers() {
        let server = StaticServer::start().expect("启动静态服务器失败");
        let host = format!("localhost:{}", port(&server));
        let mut stream = connect_v4(port(&server));

        // 单次读超时 300ms，慢客户端必须靠 deadline 内的重试存活
        std::thread::sleep(Duration::from_millis(650));
        stream.write_all(request(&host, "/").as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "慢请求被提前断开: {response}"
        );
    }

    #[test]
    fn rejects_foreign_host() {
        let server = StaticServer::start().expect("启动静态服务器失败");
        let response = response_from(connect_v4(port(&server)), "rebuild.example", "/");
        assert!(response.starts_with("HTTP/1.1 403 Forbidden"));
    }
}
