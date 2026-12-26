use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tempfile::TempDir;
use tungstenite::{client, Message, WebSocket};
use url::Url;

use super::config::{Cookie, SameSite, SessionConfig};

type CdpSocket = WebSocket<TcpStream>;
const MAX_HTTP_BYTES: usize = 1024 * 1024;
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

/// 判断 CDP 错误码是否可重试。
/// 可重试错误：服务端资源暂时不可用、内部错误等瞬时故障（-32000/-32603）。
/// 不可重试错误：-32600 无效请求、-32601 方法不存在、-32602 参数无效、
/// -32001 目标不存在等永久性错误。
fn is_retryable_cdp_error(code: i64) -> bool {
    matches!(
        code,
        -32000 // Server error（资源暂时不可用等）
            | -32603 // Internal JSON-RPC error
    )
}

/// 从 CDP 失败错误中提取错误码。`command_until` 的报错文案固定为
/// "CDP {method} 失败，错误码 {code}（可重试/不可重试）"，按此格式提取。
/// 提取失败（错误链无匹配文案）时返回 None，调用方按保守策略处理。
fn cdp_error_code(error: &anyhow::Error) -> Option<i64> {
    error
        .chain()
        .filter_map(|error| {
            let message = error.to_string();
            let start = message.find("错误码 ")?;
            let rest = &message[start + "错误码 ".len()..];
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            rest[..end].parse::<i64>().ok()
        })
        .next()
}

#[derive(Clone)]
struct AppliedCookie {
    name: String,
    domain: String,
    path: String,
    value: String,
    host_only: bool,
    partition_key: Option<Value>,
}

#[derive(Clone)]
struct PendingStorage {
    storage: String,
    key: String,
    value: String,
}

pub struct ChromiumProvider {
    app_name: String,
    child: Option<Child>,
    browser_pid: Option<u32>,
    profile: Option<TempDir>,
    socket: Option<CdpSocket>,
    ws_url: Option<String>,
    http_endpoint: Option<String>,
    target_id: Option<String>,
    reconnect_required: bool,
    preparing: bool,
    prepare_deadline: Option<Instant>,
    browser_identity_uncertain: bool,
    cleanup_deadline: Option<Instant>,
    next_id: u64,
    origin: Option<String>,
    applied_cookies: Vec<AppliedCookie>,
    applied_local_storage: BTreeMap<String, String>,
    applied_session_storage: BTreeMap<String, String>,
    pending_cookie: Option<AppliedCookie>,
    pending_storage: Option<PendingStorage>,
    profile_path: Option<PathBuf>,
}

impl ChromiumProvider {
    pub fn new(app_name: String) -> Self {
        Self {
            app_name,
            child: None,
            browser_pid: None,
            profile: None,
            socket: None,
            ws_url: None,
            http_endpoint: None,
            target_id: None,
            reconnect_required: false,
            preparing: false,
            prepare_deadline: None,
            browser_identity_uncertain: false,
            cleanup_deadline: None,
            next_id: 1,
            origin: None,
            applied_cookies: Vec::new(),
            applied_local_storage: BTreeMap::new(),
            applied_session_storage: BTreeMap::new(),
            pending_cookie: None,
            pending_storage: None,
            profile_path: None,
        }
    }

    pub fn prepare(
        &mut self,
        config: &SessionConfig,
        url: Option<&str>,
        expected_origin: Option<&str>,
    ) -> Result<()> {
        self.preparing = true;
        self.prepare_deadline = Some(Instant::now() + Duration::from_secs(60));
        let endpoint = match std::env::var("RUST_IE_CDP_ENDPOINT") {
            Ok(endpoint) => endpoint,
            Err(_) => self.launch()?,
        };
        let ws_url = if endpoint.starts_with("ws://") {
            self.http_endpoint = None;
            endpoint
        } else {
            let base = endpoint.trim_end_matches('/');
            self.http_endpoint = Some(base.to_owned());
            let targets = http_get_json(
                &format!("{base}/json/list"),
                self.prepare_deadline.context("浏览器会话准备缺少时限")?,
            )?;
            let (ws_url, target_id) = select_page_target_with_id(&targets, None)?;
            let target_id = target_id.context("CDP page target 缺少稳定 id")?;
            self.target_id = Some(target_id);
            ws_url
        };
        self.connect(
            &ws_url,
            self.prepare_deadline.context("浏览器会话准备缺少时限")?,
        )?;
        self.origin = expected_origin.map(str::to_owned);
        self.command("Page.enable", json!({}))?;
        self.command("Runtime.enable", json!({}))?;
        self.command("Network.enable", json!({}))?;
        self.command("DOMStorage.enable", json!({}))?;

        if let Some(url) = url {
            let result = self.command("Page.navigate", json!({ "url": url }))?;
            if let Some(error) = result.get("errorText").and_then(Value::as_str) {
                bail!("浏览器导航失败: {error}");
            }
        }
        if let Some(expected_origin) = expected_origin {
            self.wait_for_origin(expected_origin)?;
        } else if !config.local_storage.is_empty() || !config.session_storage.is_empty() {
            bail!("设置 localStorage/sessionStorage 需要同时提供 --url 以确定同源页面");
        }

        for cookie in &config.cookies {
            self.set_cookie(cookie, url)?;
        }
        self.apply_storage("localStorage", &config.local_storage)?;
        self.apply_storage("sessionStorage", &config.session_storage)?;
        Ok(())
    }

    pub fn finish_prepare(&mut self) {
        self.preparing = false;
    }

    pub fn cleanup(&mut self, _config: &SessionConfig) -> Result<()> {
        let owned = self.child.is_some() || self.profile.is_some();
        let mut first_error = None;
        let deadline = Instant::now() + Duration::from_secs(30);
        self.cleanup_deadline = Some(deadline);
        let has_applied = !self.applied_cookies.is_empty()
            || !self.applied_local_storage.is_empty()
            || !self.applied_session_storage.is_empty()
            || self.pending_cookie.is_some()
            || self.pending_storage.is_some();
        if has_applied
            && (self.reconnect_required
                || self.socket.is_none()
                || self.pending_cookie.is_some()
                || self.pending_storage.is_some())
        {
            self.socket.take();
            match self.ws_url.clone() {
                Some(ws_url) => {
                    let discovered = if let Some(base) = &self.http_endpoint {
                        http_get_json(&format!("{base}/json/list"), deadline).and_then(|targets| {
                            select_page_target_with_id(&targets, self.target_id.as_deref())
                                .map(|(url, _)| url)
                        })
                    } else {
                        Ok(ws_url)
                    };
                    match discovered {
                        Ok(ws_url) => {
                            if self
                                .ws_url
                                .as_deref()
                                .is_some_and(|expected| expected != ws_url)
                            {
                                first_error.get_or_insert_with(|| {
                                    anyhow!("CDP target 的 WebSocket 地址发生变化，拒绝清理")
                                });
                                self.reconnect_required = true;
                            } else if let Err(error) = self.connect(&ws_url, deadline) {
                                first_error.get_or_insert(error);
                                self.reconnect_required = true;
                            }
                        }
                        Err(error) => {
                            first_error.get_or_insert(error);
                            self.reconnect_required = true;
                        }
                    }
                }
                None => {
                    first_error.get_or_insert_with(|| anyhow!("缺少 CDP 端点，无法重试剩余清理项"));
                    self.reconnect_required = true;
                }
            }
        }
        if self.socket.is_some() {
            // 清理操作失败时进行有限次退避重试，避免单次网络抖动导致清理项永久残留。
            // 仅对可重试的 CDP 错误（-32000/-32603）重试；永久性错误立即记录并
            // 停止，避免对方法不存在/目标不存在等重试浪费退避预算。
            for attempt in 0..3 {
                match self.reconcile_pending(deadline) {
                    Ok(()) => break,
                    Err(error) => {
                        let retryable = cdp_error_code(&error).is_some_and(is_retryable_cdp_error);
                        let backoff = Duration::from_millis(200 * (attempt + 1));
                        if retryable && attempt < 2 && Instant::now() + backoff < deadline {
                            std::thread::sleep(backoff);
                            continue;
                        }
                        first_error.get_or_insert(error);
                        break;
                    }
                }
            }
        }
        if let Some(socket) = self.socket.as_mut() {
            let mut remaining_cookies = Vec::new();
            for cookie in &self.applied_cookies {
                if Instant::now() >= deadline {
                    remaining_cookies.push(cookie.clone());
                    first_error.get_or_insert_with(|| anyhow!("浏览器会话清理超过 30 秒总时限"));
                    continue;
                }
                match Self::delete_cookie_if_unchanged(socket, &mut self.next_id, cookie, deadline)
                {
                    Ok(()) => {}
                    Err(error) => {
                        remaining_cookies.push(cookie.clone());
                        first_error.get_or_insert(error);
                    }
                }
            }
            self.applied_cookies = remaining_cookies;

            for (storage, values) in [
                ("localStorage", &mut self.applied_local_storage),
                ("sessionStorage", &mut self.applied_session_storage),
            ] {
                let keys = values.keys().cloned().collect::<Vec<_>>();
                for key in keys {
                    if Instant::now() >= deadline {
                        first_error
                            .get_or_insert_with(|| anyhow!("浏览器会话清理超过 30 秒总时限"));
                        continue;
                    }
                    let value = values.get(&key).cloned().context("缺少存储写入值")?;
                    match Self::delete_storage_if_unchanged_until(
                        socket,
                        &mut self.next_id,
                        storage,
                        &key,
                        &value,
                        self.origin.as_deref(),
                        deadline,
                    ) {
                        Ok(()) => {
                            values.remove(&key);
                        }
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                }
            }
        }
        let had_socket = self.socket.is_some();
        if first_error.is_none() && !owned && !had_socket && !self.applied_cookies.is_empty() {
            first_error.get_or_insert_with(|| anyhow!("CDP 连接已断开，无法重试剩余清理项"));
        }
        if first_error.is_none()
            && !owned
            && !had_socket
            && (!self.applied_local_storage.is_empty()
                || !self.applied_session_storage.is_empty()
                || self.pending_cookie.is_some()
                || self.pending_storage.is_some())
        {
            first_error.get_or_insert_with(|| anyhow!("CDP 连接已断开，无法重试剩余清理项"));
        }
        if first_error.is_none() {
            let _ = self.socket.take();
        }
        if let Err(error) = self.kill_browser(Some(deadline)) {
            first_error.get_or_insert(error);
        }
        let owned_destroyed =
            owned && self.child.is_none() && self.profile.is_none() && self.profile_path.is_none();
        if owned_destroyed || (first_error.is_none() && self.socket.is_none()) {
            self.applied_cookies.clear();
            self.applied_local_storage.clear();
            self.applied_session_storage.clear();
            self.pending_cookie = None;
            self.pending_storage = None;
        }
        if let Some(error) = first_error {
            self.reconnect_required = true;
            return Err(error);
        }
        Ok(())
    }

    fn launch(&mut self) -> Result<String> {
        let binary = browser_binary(&self.app_name)?;
        let profile = TempDir::new().context("创建临时浏览器配置目录失败")?;
        let mut command = Command::new(&binary);
        command
            .args([
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=0",
                &format!("--user-data-dir={}", profile.path().display()),
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--metrics-recording-only",
                "about:blank",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        command.process_group(0);
        super::sanitize_browser_command(&mut command);
        let child = command
            .spawn()
            .with_context(|| format!("启动浏览器失败: {}", binary.display()))?;
        self.child = Some(child);
        self.browser_pid = self.child.as_ref().map(Child::id);
        self.profile = Some(profile);
        self.profile_path = self
            .profile
            .as_ref()
            .map(|profile| profile.path().to_path_buf());

        let active_port = self
            .profile
            .as_ref()
            .context("缺少临时 Profile")?
            .path()
            .join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(15);
        for _ in 0..100 {
            if crate::util::interrupted() {
                bail!("用户中断");
            }
            if self
                .prepare_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                bail!("浏览器会话准备超过 60 秒总时限");
            }
            if Instant::now() >= deadline {
                bail!("等待浏览器 CDP 端点超过 15 秒总时限");
            }
            if let Ok(contents) = std::fs::read_to_string(&active_port) {
                if let Some(port) = contents
                    .lines()
                    .next()
                    .and_then(|line| line.parse::<u16>().ok())
                {
                    let endpoint = format!("http://127.0.0.1:{port}");
                    let endpoint_deadline =
                        self.prepare_deadline.context("浏览器会话准备缺少时限")?;
                    if http_get_json(&format!("{endpoint}/json/list"), endpoint_deadline).is_ok() {
                        return Ok(endpoint);
                    }
                }
            }
            if let Some(child) = self.child.as_mut() {
                if let Some(status) = child.try_wait().context("检查浏览器进程失败")? {
                    #[cfg(unix)]
                    let child_pid = child.id();
                    self.child.take();
                    #[cfg(unix)]
                    if process_group_exists(child_pid) {
                        self.browser_identity_uncertain = true;
                    } else {
                        self.browser_pid = None;
                    }
                    #[cfg(windows)]
                    {
                        self.browser_identity_uncertain = true;
                    }
                    bail!("浏览器提前退出，状态 {status}");
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("等待浏览器 CDP 端点超时")
    }

    fn connect(&mut self, ws_url: &str, deadline: Instant) -> Result<()> {
        let previous_target_id = self.target_id.clone();
        validate_loopback_ws_url(ws_url)?;
        let parsed = Url::parse(ws_url).context("CDP WebSocket URL 无效")?;
        let host = parsed.host_str().context("CDP WebSocket 缺少主机名")?;
        let port = parsed.port_or_known_default().unwrap_or(80);
        let address = match host {
            "localhost" | "127.0.0.1" => SocketAddr::from(([127, 0, 0, 1], port)),
            "::1" => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
            _ => bail!("CDP WebSocket 仅允许回环地址"),
        };
        let connect_timeout =
            Duration::from_secs(3).min(deadline.saturating_duration_since(Instant::now()));
        if connect_timeout.is_zero() {
            bail!("CDP WebSocket 连接超过总时限");
        }
        let stream = TcpStream::connect_timeout(&address, connect_timeout)
            .context("连接浏览器 CDP WebSocket 失败")?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let interrupt_stream = stream.try_clone().context("复制 CDP 连接句柄失败")?;
        let handshake_url = ws_url.to_owned();
        let (sender, receiver) = mpsc::sync_channel(1);
        let handshake_thread = std::thread::spawn(move || {
            let _ = sender.send(client(&handshake_url, stream));
        });
        let handshake_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
        let handshake = loop {
            let remaining = handshake_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // shutdown 促使握手线程内的连接/读写尽快失败返回，join 保证
                // 线程与连接句柄的生命周期收敛到主流程，不滞留到进程退出。
                let _ = interrupt_stream.shutdown(std::net::Shutdown::Both);
                let _ = handshake_thread.join();
                bail!("CDP WebSocket 握手超过总时限");
            }
            if self.cleanup_deadline.is_none() && crate::util::interrupted() {
                let _ = interrupt_stream.shutdown(std::net::Shutdown::Both);
                let _ = handshake_thread.join();
                bail!("用户中断");
            }
            match receiver.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(result) => break result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("CDP WebSocket 握手线程异常退出")
                }
            }
            if Instant::now() >= handshake_deadline {
                let _ = interrupt_stream.shutdown(std::net::Shutdown::Both);
                let _ = handshake_thread.join();
                bail!("CDP WebSocket 握手超过 5 秒总时限");
            }
        };
        let (mut socket, _response) = handshake.context("CDP WebSocket 握手失败")?;
        handshake_thread
            .join()
            .map_err(|_| anyhow!("CDP WebSocket 握手线程异常退出"))?;
        socket.set_config(|config| {
            config.max_message_size = Some(8 * 1024 * 1024);
            config.max_frame_size = Some(8 * 1024 * 1024);
        });
        let _ = socket
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(10)));
        let _ = socket
            .get_mut()
            .set_write_timeout(Some(Duration::from_secs(10)));
        self.socket = Some(socket);
        self.ws_url = Some(ws_url.to_owned());
        self.reconnect_required = false;
        let target_info = Self::command_until(
            self.socket.as_mut().context("CDP WebSocket 未连接")?,
            &mut self.next_id,
            "Target.getTargetInfo",
            json!({}),
            deadline,
        )?;
        let target_id = target_info
            .pointer("/targetInfo/targetId")
            .and_then(Value::as_str)
            .context("CDP Target.getTargetInfo 缺少 targetId")?
            .to_owned();
        if previous_target_id
            .as_ref()
            .is_some_and(|previous| previous != &target_id)
        {
            bail!("CDP target 身份发生变化，拒绝清理");
        }
        self.target_id = Some(target_id);
        Ok(())
    }

    fn wait_for_origin(&mut self, expected: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        for _ in 0..100 {
            if crate::util::interrupted() {
                bail!("用户中断");
            }
            if Instant::now() >= deadline {
                bail!("等待浏览器页面 origin 超过 15 秒总时限");
            }
            let result = self.command(
                "Runtime.evaluate",
                json!({ "expression": "location.origin", "returnByValue": true }),
            )?;
            let actual = result
                .pointer("/result/value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if actual == expected {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("浏览器页面 origin 与预期不一致，拒绝写入会话数据")
    }

    fn set_cookie(&mut self, cookie: &Cookie, url: Option<&str>) -> Result<()> {
        let expected_domain = match &cookie.domain {
            Some(domain) => domain.clone(),
            None => {
                let url = url.context("设置无 domain 的 Cookie 需要同时提供 --url")?;
                Url::parse(url)
                    .context("Cookie 页面 URL 无效")?
                    .host_str()
                    .context("Cookie 页面 URL 缺少主机名")?
                    .to_owned()
            }
        };
        let normalized_expected = normalize_domain(&expected_domain)?;
        let existing = self.command("Network.getAllCookies", json!({}))?;
        let cookies = existing
            .get("cookies")
            .and_then(Value::as_array)
            .context("CDP Network.getAllCookies 返回格式无效")?;
        for item in cookies {
            let same_name = item.get("name").and_then(Value::as_str) == Some(&cookie.name);
            let same_path = item.get("path").and_then(Value::as_str) == Some(&cookie.path);
            let same_domain = item
                .get("domain")
                .and_then(Value::as_str)
                .and_then(|domain| normalize_domain(domain).ok())
                .as_deref()
                == Some(normalized_expected.as_str());
            if same_name && same_path && same_domain {
                bail!("Cookie {} 已存在，运行时会话拒绝覆盖", cookie.name);
            }
        }

        let mut params = json!({
            "name": cookie.name,
            "value": cookie.value,
            "path": cookie.path,
            "secure": cookie.secure,
            "httpOnly": cookie.http_only,
        });
        if let Some(domain) = &cookie.domain {
            params["domain"] = json!(domain);
        } else {
            params["url"] = json!(url.context("无 domain 的 Cookie 需要页面 URL")?);
        }
        if let Some(expires) = cookie.expires {
            params["expires"] = json!(expires);
        }
        if let Some(same_site) = cookie.same_site {
            params["sameSite"] = json!(match same_site {
                SameSite::Strict => "Strict",
                SameSite::Lax => "Lax",
                SameSite::None => "None",
            });
        }
        self.pending_cookie = Some(AppliedCookie {
            name: cookie.name.clone(),
            domain: expected_domain,
            path: cookie.path.clone(),
            value: cookie.value.clone(),
            host_only: cookie.domain.is_none(),
            partition_key: None,
        });
        let result = self.command("Network.setCookie", params)?;
        if result.get("success").and_then(Value::as_bool) == Some(false) {
            self.pending_cookie = None;
            bail!("浏览器拒绝设置 Cookie {}", cookie.name);
        }
        if result.get("success").and_then(Value::as_bool) != Some(true) {
            bail!("浏览器设置 Cookie 返回格式无效");
        }
        let stored = self.command("Network.getAllCookies", json!({}))?;
        let stored_cookies = stored
            .get("cookies")
            .and_then(Value::as_array)
            .context("CDP Network.getAllCookies 返回格式无效")?;
        let matches = stored_cookies
            .iter()
            .filter(|item| {
                item.get("name").and_then(Value::as_str) == Some(&cookie.name)
                    && item.get("path").and_then(Value::as_str) == Some(&cookie.path)
                    && item
                        .get("domain")
                        .and_then(Value::as_str)
                        .and_then(|domain| normalize_domain(domain).ok())
                        .as_deref()
                        == Some(normalized_expected.as_str())
                    && item.get("value").and_then(Value::as_str) == Some(&cookie.value)
                    && item
                        .get("hostOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        == cookie.domain.is_none()
            })
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            let item = matches[0];
            self.applied_cookies.push(AppliedCookie {
                name: cookie.name.clone(),
                domain: item
                    .get("domain")
                    .and_then(Value::as_str)
                    .context("已写入 Cookie 缺少 domain")?
                    .to_owned(),
                path: cookie.path.clone(),
                value: cookie.value.clone(),
                host_only: item
                    .get("hostOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(cookie.domain.is_none()),
                partition_key: item.get("partitionKey").cloned(),
            });
            self.pending_cookie = None;
        } else if matches.is_empty() {
            bail!("无法回读确认 Cookie {} 的写入身份", cookie.name);
        } else {
            bail!("Cookie {} 的写入身份不唯一，拒绝继续", cookie.name);
        }
        Ok(())
    }

    fn apply_storage(&mut self, storage: &str, values: &BTreeMap<String, String>) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let origin = self.origin.as_deref().context("存储写入缺少预期 origin")?;
        for (key, value) in values {
            let deadline = self.prepare_deadline.context("存储写入缺少准备时限")?;
            let storage_id = storage_id(storage, origin)?;
            let current = Self::read_storage_until(
                self.socket.as_mut().context("CDP WebSocket 未连接")?,
                &mut self.next_id,
                &storage_id,
                deadline,
            )?;
            if current.contains_key(key) {
                bail!("存储键 {key} 已存在，运行时会话拒绝覆盖");
            }
            self.pending_storage = Some(PendingStorage {
                storage: storage.to_owned(),
                key: key.clone(),
                value: value.clone(),
            });
            Self::command_until(
                self.socket.as_mut().context("CDP WebSocket 未连接")?,
                &mut self.next_id,
                "DOMStorage.setDOMStorageItem",
                json!({ "storageId": storage_id, "key": key, "value": value }),
                deadline,
            )?;
            let stored = Self::read_storage_until(
                self.socket.as_mut().context("CDP WebSocket 未连接")?,
                &mut self.next_id,
                &storage_id,
                deadline,
            )?;
            if stored.get(key) != Some(value) {
                bail!("无法回读确认存储键 {key} 的写入");
            }
            self.pending_storage = None;
            match storage {
                "localStorage" => {
                    self.applied_local_storage
                        .insert(key.clone(), value.clone());
                }
                "sessionStorage" => {
                    self.applied_session_storage
                        .insert(key.clone(), value.clone());
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    fn command(&mut self, method: &str, params: Value) -> Result<Value> {
        let deadline = Instant::now() + CDP_COMMAND_TIMEOUT;
        let deadline = if self.preparing {
            if crate::util::interrupted() {
                bail!("用户中断");
            }
            deadline.min(self.prepare_deadline.context("浏览器会话准备缺少时限")?)
        } else {
            deadline
        };
        let socket = self.socket.as_mut().context("CDP WebSocket 未连接")?;
        Self::command_until(socket, &mut self.next_id, method, params, deadline)
    }

    fn command_until(
        socket: &mut CdpSocket,
        next_id: &mut u64,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value> {
        let id = *next_id;
        *next_id += 1;
        let message = json!({ "id": id, "method": method, "params": params });
        if Instant::now() >= deadline {
            bail!("CDP {method} 超过总时限");
        }
        set_socket_write_timeout(
            socket,
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2)),
        );
        socket
            .send(Message::Text(message.to_string().into()))
            .context("发送 CDP 命令失败")?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("CDP {method} 超过总时限");
            }
            set_socket_read_timeout(socket, remaining.min(Duration::from_secs(2)));
            let response = match socket.read() {
                Ok(Message::Text(text)) => text,
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                Ok(Message::Close(_)) => bail!("CDP WebSocket 已关闭"),
                Ok(_) => continue,
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error).context("读取 CDP 响应失败"),
            };
            let value = match serde_json::from_slice::<Value>(response.as_bytes()) {
                Ok(value) => value,
                Err(error) => {
                    // CDP 消息可能含 Cookie/页面数据，仅截断预览前 200 字符避免整包刷屏。
                    let preview: String = response
                        .chars()
                        .take(200)
                        .collect::<String>()
                        .replace('\n', " ");
                    log::warn!(
                        "忽略无法解析的 CDP 文本消息: {error}; message 前 200 字符预览: {preview}"
                    );
                    continue;
                }
            };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-1);
                if is_retryable_cdp_error(code) {
                    bail!("CDP {method} 失败，错误码 {code}（可重试）");
                } else {
                    bail!("CDP {method} 失败，错误码 {code}（不可重试）");
                }
            }
            return Ok(value.get("result").cloned().unwrap_or_else(|| json!({})));
        }
    }

    fn delete_cookie_if_unchanged(
        socket: &mut CdpSocket,
        next_id: &mut u64,
        cookie: &AppliedCookie,
        deadline: Instant,
    ) -> Result<()> {
        let stored = Self::command_until(
            socket,
            next_id,
            "Network.getAllCookies",
            json!({}),
            deadline,
        )?;
        let cookies = stored
            .get("cookies")
            .and_then(Value::as_array)
            .context("CDP Network.getAllCookies 返回格式无效")?;
        let expected_domain = normalize_domain(&cookie.domain)?;
        let matches = cookies
            .iter()
            .filter(|item| {
                item.get("name").and_then(Value::as_str) == Some(&cookie.name)
                    && item.get("path").and_then(Value::as_str) == Some(&cookie.path)
                    && item
                        .get("domain")
                        .and_then(Value::as_str)
                        .and_then(|domain| normalize_domain(domain).ok())
                        .as_deref()
                        == Some(expected_domain.as_str())
                    && item
                        .get("hostOnly")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        == cookie.host_only
                    && item.get("partitionKey") == cookie.partition_key.as_ref()
            })
            .collect::<Vec<_>>();
        if matches.is_empty() {
            return Ok(());
        }
        if matches.len() > 1 {
            bail!("Cookie {} 的清理身份不唯一，拒绝删除", cookie.name);
        }
        let current = matches[0];
        if current.get("value").and_then(Value::as_str) != Some(&cookie.value) {
            bail!("Cookie {} 已被其他流程替换，拒绝删除", cookie.name);
        }
        let mut params = json!({
            "name": cookie.name,
            "domain": cookie.domain,
            "path": cookie.path,
        });
        if let Some(partition_key) = &cookie.partition_key {
            params["partitionKey"] = partition_key.clone();
        }
        Self::command_until(socket, next_id, "Network.deleteCookies", params, deadline)?;
        let remaining = Self::command_until(
            socket,
            next_id,
            "Network.getAllCookies",
            json!({}),
            deadline,
        )?;
        let cookies = remaining
            .get("cookies")
            .and_then(Value::as_array)
            .context("CDP Network.getAllCookies 返回格式无效")?;
        if cookies.iter().any(|item| {
            item.get("name").and_then(Value::as_str) == Some(&cookie.name)
                && item.get("path").and_then(Value::as_str) == Some(&cookie.path)
                && item
                    .get("domain")
                    .and_then(Value::as_str)
                    .and_then(|domain| normalize_domain(domain).ok())
                    .as_deref()
                    == Some(expected_domain.as_str())
                && item
                    .get("hostOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    == cookie.host_only
                && item.get("partitionKey") == cookie.partition_key.as_ref()
        }) {
            bail!("Cookie {} 删除后仍存在", cookie.name);
        }
        Ok(())
    }

    fn reconcile_pending(&mut self, deadline: Instant) -> Result<()> {
        let Some(socket) = self.socket.as_mut() else {
            return Ok(());
        };
        if let Some(cookie) = self.pending_cookie.clone() {
            let stored = Self::command_until(
                socket,
                &mut self.next_id,
                "Network.getAllCookies",
                json!({}),
                deadline,
            )?;
            let cookies = stored
                .get("cookies")
                .and_then(Value::as_array)
                .context("CDP Network.getAllCookies 返回格式无效")?;
            let expected_domain = normalize_domain(&cookie.domain)?;
            let matches = cookies
                .iter()
                .filter(|item| {
                    item.get("name").and_then(Value::as_str) == Some(&cookie.name)
                        && item.get("path").and_then(Value::as_str) == Some(&cookie.path)
                        && item
                            .get("domain")
                            .and_then(Value::as_str)
                            .and_then(|domain| normalize_domain(domain).ok())
                            .as_deref()
                            == Some(expected_domain.as_str())
                        && item.get("value").and_then(Value::as_str) == Some(&cookie.value)
                        && item
                            .get("hostOnly")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            == cookie.host_only
                        && item.get("partitionKey") == cookie.partition_key.as_ref()
                })
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [] => {
                    bail!("Cookie {} 的写入结果尚未确认，保留待确认状态", cookie.name);
                }
                [item] => {
                    self.applied_cookies.push(AppliedCookie {
                        name: cookie.name,
                        domain: item
                            .get("domain")
                            .and_then(Value::as_str)
                            .context("待确认 Cookie 缺少 domain")?
                            .to_owned(),
                        path: cookie.path,
                        value: cookie.value,
                        host_only: item
                            .get("hostOnly")
                            .and_then(Value::as_bool)
                            .unwrap_or(cookie.host_only),
                        partition_key: item.get("partitionKey").cloned(),
                    });
                    self.pending_cookie = None;
                }
                _ => {
                    bail!(
                        "Cookie {} 的写入身份不唯一，无法确认清理所有权",
                        cookie.name
                    );
                }
            }
        }
        if let Some(pending) = self.pending_storage.clone() {
            let storage_id = storage_id(
                &pending.storage,
                self.origin.as_deref().context("待确认存储缺少 origin")?,
            )?;
            let current =
                Self::read_storage_until(socket, &mut self.next_id, &storage_id, deadline)?;
            match current.get(&pending.key) {
                None => {
                    bail!("存储键 {} 的写入结果尚未确认，保留待确认状态", pending.key);
                }
                Some(value) if value == &pending.value => {
                    match pending.storage.as_str() {
                        "localStorage" => {
                            self.applied_local_storage
                                .insert(pending.key, pending.value);
                        }
                        "sessionStorage" => {
                            self.applied_session_storage
                                .insert(pending.key, pending.value);
                        }
                        _ => unreachable!(),
                    }
                    self.pending_storage = None;
                }
                Some(_) => {
                    bail!("存储键 {} 的写入身份已变化，拒绝清理", pending.key);
                }
            }
        }
        Ok(())
    }

    fn read_storage_until(
        socket: &mut CdpSocket,
        next_id: &mut u64,
        storage_id: &Value,
        deadline: Instant,
    ) -> Result<BTreeMap<String, String>> {
        let result = Self::command_until(
            socket,
            next_id,
            "DOMStorage.getDOMStorageItems",
            json!({ "storageId": storage_id }),
            deadline,
        )?;
        let entries = result
            .get("entries")
            .and_then(Value::as_array)
            .context("CDP DOMStorage 返回格式无效")?;
        let mut values = BTreeMap::new();
        for entry in entries {
            let pair = entry
                .as_array()
                .filter(|pair| pair.len() == 2)
                .context("CDP DOMStorage 条目格式无效")?;
            values.insert(
                pair[0].as_str().context("CDP 存储键不是字符串")?.to_owned(),
                pair[1].as_str().context("CDP 存储值不是字符串")?.to_owned(),
            );
        }
        Ok(values)
    }

    fn delete_storage_if_unchanged_until(
        socket: &mut CdpSocket,
        next_id: &mut u64,
        storage: &str,
        key: &str,
        value: &str,
        origin: Option<&str>,
        deadline: Instant,
    ) -> Result<()> {
        let storage_id = storage_id(storage, origin.context("存储清理缺少预期 origin")?)?;
        let current = Self::read_storage_until(socket, next_id, &storage_id, deadline)?;
        match current.get(key) {
            None => return Ok(()),
            Some(current) if current != value => {
                bail!("存储键 {key} 已被其他流程替换，拒绝删除");
            }
            Some(_) => {}
        }
        Self::command_until(
            socket,
            next_id,
            "DOMStorage.removeDOMStorageItem",
            json!({ "storageId": storage_id, "key": key }),
            deadline,
        )?;
        let remaining = Self::read_storage_until(socket, next_id, &storage_id, deadline)?;
        if remaining.contains_key(key) {
            bail!("存储键 {key} 删除后仍存在");
        }
        Ok(())
    }

    fn kill_browser(&mut self, deadline: Option<Instant>) -> Result<()> {
        if self.browser_identity_uncertain {
            if let Some(profile) = self.profile.take() {
                self.profile_path = Some(profile.keep());
            }
            if let Some(path) = self.profile_path.clone() {
                if path.starts_with(std::env::temp_dir()) && std::fs::remove_dir_all(&path).is_ok()
                {
                    self.profile_path = None;
                }
            }
            bail!("浏览器根进程已回收且进程树身份无法确认，保留临时 Profile 并跳过信号");
        }
        let mut first_error = None;
        let mut child_reaped = self.child.is_none();
        let pid = self.browser_pid;
        let tree_terminated = if let Some(child) = self.child.as_mut() {
            let child_pid = child.id();
            #[cfg(windows)]
            let signalled = kill_process_tree(child_pid);
            #[cfg(not(windows))]
            let _signalled = kill_process_tree(child_pid);
            let wait_result = match deadline {
                Some(deadline) => {
                    let mut status = None;
                    while Instant::now() < deadline {
                        match child.try_wait() {
                            Ok(Some(current)) => {
                                status = Some(current);
                                break;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                first_error.get_or_insert(error.into());
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if let Some(status) = status {
                        Ok(status)
                    } else {
                        let _ = kill_process_tree(child_pid);
                        Err(anyhow!("浏览器进程回收超时"))
                    }
                }
                None => child.wait().context("回收浏览器进程失败"),
            };
            match wait_result {
                Ok(_) => {
                    self.child.take();
                    child_reaped = true;
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
            #[cfg(windows)]
            let tree_terminated = signalled;
            #[cfg(not(windows))]
            let tree_terminated = wait_for_process_tree_exit(child_pid, deadline);
            tree_terminated
        } else if let Some(pid) = pid {
            #[cfg(windows)]
            {
                kill_process_tree(pid)
            }
            #[cfg(not(windows))]
            {
                let _ = kill_process_tree(pid);
                wait_for_process_tree_exit(pid, deadline)
            }
        } else {
            true
        };
        if child_reaped && !tree_terminated {
            self.browser_identity_uncertain = true;
            self.browser_pid = None;
        }
        if child_reaped && tree_terminated {
            if let Some(profile) = self.profile.take() {
                let path = profile.path().to_path_buf();
                if let Err(error) = profile.close() {
                    self.profile_path = Some(path.clone());
                    first_error.get_or_insert_with(|| {
                        anyhow!("删除临时浏览器 Profile 失败 ({}): {error}", path.display())
                    });
                } else {
                    self.profile_path = None;
                }
            } else if let Some(path) = self.profile_path.take() {
                if let Err(error) = std::fs::remove_dir_all(&path) {
                    self.profile_path = Some(path.clone());
                    first_error.get_or_insert_with(|| {
                        anyhow!(
                            "重试删除临时浏览器 Profile 失败 ({}): {error}",
                            path.display()
                        )
                    });
                }
            }
            self.browser_pid = None;
        } else if let Some(profile) = self.profile.take() {
            self.profile_path = Some(profile.keep());
            first_error.get_or_insert_with(|| {
                if let Some(path) = &self.profile_path {
                    anyhow!(
                        "浏览器进程树未确认退出，保留临时 Profile: {}",
                        path.display()
                    )
                } else {
                    anyhow!("浏览器进程树未确认退出，保留临时 Profile")
                }
            });
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for ChromiumProvider {
    fn drop(&mut self) {
        let _ = self.kill_browser(Some(Instant::now() + Duration::from_secs(5)));
    }
}

fn set_socket_read_timeout(socket: &mut CdpSocket, duration: Duration) {
    let _ = socket.get_mut().set_read_timeout(Some(duration));
}

fn set_socket_write_timeout(socket: &mut CdpSocket, duration: Duration) {
    let _ = socket.get_mut().set_write_timeout(Some(duration));
}

fn storage_id(storage: &str, origin: &str) -> Result<Value> {
    let is_local_storage = match storage {
        "localStorage" => true,
        "sessionStorage" => false,
        _ => bail!("不支持的存储类型"),
    };
    let parsed = Url::parse(origin).context("存储 origin 无效")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.origin().ascii_serialization() != origin
    {
        bail!("存储 origin 不是规范的 HTTP(S) 来源");
    }
    Ok(json!({
        "securityOrigin": parsed.origin().ascii_serialization(),
        "isLocalStorage": is_local_storage,
    }))
}

fn normalize_domain(domain: &str) -> Result<String> {
    let normalized = domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized.is_empty()
        || !normalized.is_ascii()
        || !normalized.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '.' || character == '-'
        })
        || normalized.split('.').any(|label| label.is_empty())
    {
        bail!("Cookie domain 无法规范化");
    }
    Ok(normalized)
}

#[cfg(unix)]
fn process_group_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if unsafe { libc::kill(-(pid as i32), 0) } == 0 {
        return true;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM)
    )
}

#[cfg(unix)]
fn wait_for_process_tree_exit(pid: u32, deadline: Option<Instant>) -> bool {
    let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
    while Instant::now() < deadline {
        if !process_group_exists(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !process_group_exists(pid)
}

fn kill_process_tree(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) == 0 }
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill");
        super::sanitize_browser_command(&mut command);
        let Ok(mut child) = command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().ok().flatten() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }
}

fn browser_binary(app_name: &str) -> Result<PathBuf> {
    if let Ok(path) = std::env::var("RUST_IE_BROWSER_BIN") {
        return Ok(PathBuf::from(path));
    }
    let name = app_name.to_ascii_lowercase();
    #[cfg(target_os = "macos")]
    let candidates: &[&str] = if name.contains("edge") {
        &["/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"]
    } else if name.contains("brave") {
        &["/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"]
    } else if name.contains("chromium") {
        &["/Applications/Chromium.app/Contents/MacOS/Chromium"]
    } else {
        &["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"]
    };
    #[cfg(target_os = "windows")]
    let candidates: &[&str] = if name.contains("edge") {
        &[r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"]
    } else if name.contains("brave") {
        &[r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"]
    } else if name.contains("chromium") {
        &[r"C:\Program Files\Chromium\Application\chrome.exe"]
    } else {
        &[r"C:\Program Files\Google\Chrome\Application\chrome.exe"]
    };
    #[cfg(target_os = "linux")]
    let candidates: &[&str] = if name.contains("edge") {
        &["/usr/bin/microsoft-edge", "/usr/bin/microsoft-edge-stable"]
    } else if name.contains("brave") {
        &["/usr/bin/brave-browser", "/usr/bin/brave-browser-stable"]
    } else if name.contains("chromium") {
        &["/usr/bin/chromium", "/usr/bin/chromium-browser"]
    } else {
        &["/usr/bin/google-chrome", "/usr/bin/google-chrome-stable"]
    };
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
        .with_context(|| format!("未找到浏览器可执行文件: {app_name}；请设置 RUST_IE_BROWSER_BIN"))
}

fn select_page_target_with_id(
    targets: &Value,
    expected_id: Option<&str>,
) -> Result<(String, Option<String>)> {
    let pages = targets
        .as_array()
        .context("CDP /json/list 返回的不是数组")?;
    let target = pages
        .iter()
        .find(|target| {
            target.get("type").and_then(Value::as_str) == Some("page")
                && target
                    .get("webSocketDebuggerUrl")
                    .and_then(Value::as_str)
                    .is_some()
                && expected_id.is_none_or(|expected| {
                    target.get("id").and_then(Value::as_str) == Some(expected)
                })
        })
        .context("CDP 未返回匹配身份的 page target")?;
    let ws_url = target
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .context("CDP page target 缺少 WebSocket 地址")?
        .to_owned();
    let target_id = target.get("id").and_then(Value::as_str).map(str::to_owned);
    Ok((ws_url, target_id))
}

fn validate_loopback_ws_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("ws://")
        .context("CDP WebSocket 必须使用 ws://")?;
    let authority = rest.split('/').next().unwrap_or_default();
    validate_loopback_authority(authority)?;
    Ok(())
}

fn validate_loopback_authority(authority: &str) -> Result<()> {
    if authority.contains('@') {
        bail!("CDP 端点不允许包含用户信息");
    }
    let host = if authority.starts_with('[') {
        authority
            .strip_prefix('[')
            .and_then(|value| value.split_once(']').map(|(host, _)| host))
            .unwrap_or_default()
    } else {
        authority
            .rsplit_once(':')
            .map(|(host, _)| host)
            .unwrap_or(authority)
    };
    if !matches!(host, "localhost" | "127.0.0.1" | "::1") {
        bail!("CDP 端点仅允许本机回环地址，防止会话信息发送到远程主机");
    }
    Ok(())
}

fn parse_http_url(url: &str) -> Result<(SocketAddr, String, String)> {
    let rest = url
        .strip_prefix("http://")
        .context("CDP HTTP 端点必须使用 http://")?;
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = if authority_end < rest.len() {
        &rest[authority_end..]
    } else {
        "/"
    };
    validate_loopback_authority(authority)?;
    let (host, port) = if authority.starts_with('[') {
        let close = authority.find(']').context("CDP 端点 IPv6 格式无效")?;
        let host = &authority[1..close];
        let port = authority[close + 1..]
            .strip_prefix(':')
            .unwrap_or("80")
            .parse::<u16>()
            .context("CDP 端点端口无效")?;
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, port.parse::<u16>().context("CDP 端点端口无效")?)
    } else {
        (authority, 80)
    };
    let address = match host {
        "localhost" | "127.0.0.1" => SocketAddr::from(([127, 0, 0, 1], port)),
        "::1" => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        _ => bail!("CDP 端点仅允许本机回环地址"),
    };
    Ok((address, authority.to_owned(), path.to_owned()))
}

fn http_get_json(url: &str, deadline: Instant) -> Result<Value> {
    let (address, authority, path) = parse_http_url(url)?;
    let connect_timeout =
        Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now()));
    let mut stream =
        TcpStream::connect_timeout(&address, connect_timeout).context("连接 CDP HTTP 端点失败")?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let request = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .context("发送 CDP HTTP 请求失败")?;
    let mut response = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("CDP HTTP 请求超过总时限");
        }
        let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_secs(1))));
        let count = match stream.read(&mut buffer) {
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error).context("读取 CDP HTTP 响应失败"),
        };
        if count == 0 {
            break;
        }
        if response.len().saturating_add(count) > MAX_HTTP_BYTES {
            bail!("CDP HTTP 响应超过 {MAX_HTTP_BYTES} 字节");
        }
        response.extend_from_slice(&buffer[..count]);
    }
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("CDP HTTP 响应格式无效")?;
    let (headers, body) = response.split_at(split);
    let body = &body[4..];
    let headers = String::from_utf8_lossy(headers);
    if !headers.lines().next().unwrap_or_default().contains(" 200 ") {
        bail!("CDP HTTP 端点返回非 200 状态");
    }
    let body = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body)?
    } else {
        body.to_vec()
    };
    let text = String::from_utf8(body).context("CDP HTTP 响应不是 UTF-8")?;
    serde_json::from_str(&text).context("CDP HTTP 响应不是合法 JSON")
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>> {
    let mut remaining = body;
    let mut decoded = Vec::new();
    loop {
        let line_end = remaining
            .windows(2)
            .position(|window| window == b"\r\n")
            .context("CDP chunked 响应无效")?;
        let size_text =
            std::str::from_utf8(&remaining[..line_end]).context("CDP chunk 大小不是 UTF-8")?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or(""), 16)
            .context("CDP chunk 大小无效")?;
        remaining = &remaining[line_end + 2..];
        if size == 0 {
            break;
        }
        let Some(end) = size.checked_add(2) else {
            bail!("CDP chunk 大小溢出");
        };
        if size > MAX_HTTP_BYTES
            || remaining.len() < end
            || decoded.len().saturating_add(size) > MAX_HTTP_BYTES
        {
            bail!("CDP chunked 响应被截断或超过大小限制");
        }
        decoded.extend_from_slice(&remaining[..size]);
        remaining = &remaining[end..];
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_remote_cdp_endpoint() {
        assert!(validate_loopback_ws_url("ws://example.com/devtools/page/1").is_err());
        assert!(validate_loopback_ws_url("ws://127.0.0.1:9222/devtools/page/1").is_ok());
    }

    #[test]
    fn normalizes_cookie_domains() {
        assert_eq!(normalize_domain(".Example.COM.").unwrap(), "example.com");
        assert!(normalize_domain("bad domain").is_err());
    }

    #[test]
    fn storage_id_binds_origin_and_storage_type() {
        let local = storage_id("localStorage", "https://example.com").unwrap();
        assert_eq!(local["securityOrigin"], "https://example.com");
        assert_eq!(local["isLocalStorage"], true);
        let session = storage_id("sessionStorage", "https://example.com").unwrap();
        assert_eq!(session["isLocalStorage"], false);
        assert!(storage_id("localStorage", "https://example.com/path").is_err());
        assert!(storage_id("localStorage", "file:///tmp/page").is_err());
    }

    #[test]
    fn parses_loopback_http_url() {
        let (address, authority, path) = parse_http_url("http://127.0.0.1:9222/json/list").unwrap();
        assert_eq!(address, SocketAddr::from(([127, 0, 0, 1], 9222)));
        assert_eq!(authority, "127.0.0.1:9222");
        assert_eq!(path, "/json/list");
    }

    #[test]
    fn decodes_chunked_utf8_without_splitting_characters() {
        let chunked = b"3\r\n\xe4\xbd\xa0\r\n3\r\n\xe5\xa5\xbd\r\n0\r\n\r\n";
        assert_eq!(
            String::from_utf8(decode_chunked(chunked).unwrap()).unwrap(),
            "你好"
        );
    }

    #[test]
    fn rejects_overflowing_chunk_size() {
        assert!(decode_chunked(b"ffffffffffffffff\r\n").is_err());
    }

    #[test]
    fn pending_cookie_without_connection_is_retained() {
        let mut provider = ChromiumProvider::new("Google Chrome".to_owned());
        provider.pending_cookie = Some(AppliedCookie {
            name: "session".to_owned(),
            domain: "example.com".to_owned(),
            path: "/".to_owned(),
            value: "secret".to_owned(),
            host_only: false,
            partition_key: None,
        });
        assert!(provider.cleanup(&SessionConfig::default()).is_err());
        assert!(provider.pending_cookie.is_some());
    }

    #[test]
    fn cleanup_without_connection_does_not_discard_applied_state() {
        let mut provider = ChromiumProvider::new("Google Chrome".to_owned());
        provider.applied_cookies.push(AppliedCookie {
            name: "session".to_owned(),
            domain: "example.com".to_owned(),
            path: "/".to_owned(),
            value: "secret".to_owned(),
            host_only: false,
            partition_key: None,
        });
        let result = provider.cleanup(&SessionConfig::default());
        assert!(result.is_err());
        assert_eq!(provider.applied_cookies.len(), 1);
        assert!(provider.socket.is_none());
    }
}
