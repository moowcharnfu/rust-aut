use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use url::Url;

use super::config::{Cookie, SameSite, SessionConfig};

pub struct AppleScriptProvider {
    app_name: String,
    origin: Option<String>,
    page_url: Option<String>,
    prepared: bool,
    applied_cookies: Vec<Cookie>,
    applied_local_storage: BTreeMap<String, String>,
    nonce_key: Option<String>,
    nonce_value: Option<String>,
    pending_nonce: Option<(String, String)>,
    pending_cookies: Vec<Cookie>,
    pending_local_storage: BTreeMap<String, String>,
    uncertain_writes: bool,
    preparing: bool,
    prepare_deadline: Option<Instant>,
    cleanup_deadline: Option<Instant>,
}

impl AppleScriptProvider {
    pub fn new(app_name: String) -> Self {
        Self {
            app_name,
            origin: None,
            page_url: None,
            prepared: false,
            applied_cookies: Vec::new(),
            applied_local_storage: BTreeMap::new(),
            nonce_key: None,
            nonce_value: None,
            pending_nonce: None,
            pending_cookies: Vec::new(),
            pending_local_storage: BTreeMap::new(),
            uncertain_writes: false,
            preparing: false,
            prepare_deadline: None,
            cleanup_deadline: None,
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
        if config.cookies.iter().any(|cookie| cookie.http_only) {
            bail!("AppleScript Provider 不支持 HttpOnly Cookie，请使用 Chromium CDP Provider");
        }
        if !config.cookies.is_empty() {
            bail!(
                "JXA 无法枚举既有 HttpOnly Cookie，拒绝写入 Cookie；请使用 Chromium CDP Provider"
            );
        }
        let has_config = !config.cookies.is_empty()
            || !config.local_storage.is_empty()
            || !config.session_storage.is_empty();
        if !config.session_storage.is_empty() {
            bail!(
                "JXA Provider 无法保证 sessionStorage 的标签页身份，请使用 Chromium CDP Provider"
            );
        }
        let mut cookie_names = BTreeSet::new();
        for cookie in &config.cookies {
            if !cookie_names.insert(cookie.name.as_str()) {
                bail!("JXA Provider 不支持同名 Cookie 的多 path/domain 身份，请使用 Chromium CDP Provider");
            }
        }
        if has_config && url.is_none() {
            bail!("JXA Cookie/存储配置必须同时提供 --url 以绑定页面身份");
        }
        if expected_origin.is_none()
            && (!config.local_storage.is_empty() || !config.session_storage.is_empty())
        {
            bail!("设置 localStorage/sessionStorage 需要同时提供 --url 以确定同源页面");
        }
        if let Some(url) = url {
            let parsed = Url::parse(url).map_err(|_| anyhow!("--url 不是合法 URL"))?;
            if config.cookies.iter().any(|cookie| cookie.secure) && parsed.scheme() != "https" {
                bail!("Secure Cookie 只能写入 HTTPS 页面");
            }
            let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
            for cookie in &config.cookies {
                if !path_visible(&cookie.path, parsed.path()) {
                    bail!(
                        "JXA Provider 只支持当前页面路径可见的 Cookie path: {}",
                        cookie.path
                    );
                }
                if let Some(domain) = &cookie.domain {
                    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
                    if host != domain && !host.ends_with(&format!(".{domain}")) {
                        bail!("Cookie {} 的 domain 与当前页面不同源", cookie.name);
                    }
                }
            }
        }
        // 预检：启动浏览器前向目标应用发送一次无害 Apple Event（查询其名称）。
        // 纯本地 JXA（return 1+1）不发 Apple Events，无法触发 TCC 权限判定——
        // 自动化权限缺失时只有真正向目标 app 发事件才会失败，因此预检必须对
        // 目标 app 发事件。带 3s 进程级超时，避免权限弹窗无人应答时挂死。
        // AppleScript 字符串字面量需用双引号包裹应用名；serde_json::to_string
        // 产出合法 JSON 字符串（含转义），与脚本中其他处拼接 app_name 的口径一致。
        let quoted = serde_json::to_string(&self.app_name)
            .unwrap_or_else(|_| "\"Safari\"".to_string());
        let precheck_script = format!("tell application {quoted} to get name");
        let mut precheck = Command::new("osascript")
            .args(["-e", &precheck_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let precheck_outcome = if let Ok(mut child) = precheck {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut status = Err(anyhow::anyhow!("osscript 预检超时"));
            loop {
                if let Ok(Some(exit)) = child.try_wait() {
                    status = Ok(exit.success());
                    break;
                }
                if Instant::now() >= deadline {
                    terminate_osascript(&mut child);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            status
        } else {
            Err(anyhow::anyhow!("无法执行 osascript 预检"))
        };
        match precheck_outcome {
            Ok(true) => {}
            Ok(false) => bail!(
                "AppleScript 预检失败（目标应用未授予自动化权限）；请在系统设置中为 rust-aut \
                 授予自动化权限，Safari 还需在“开发”菜单允许来自 Apple Events 的 JavaScript"
            ),
            Err(error) => bail!("无法执行 osascript 预检: {error}；请确认 macOS 自动化权限已授予"),
        }
        let mut open = Command::new("open");
        open.arg("-a")
            .arg(&self.app_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        super::sanitize_browser_command(&mut open);
        let mut child = open.spawn().context("启动浏览器失败")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if crate::util::interrupted() {
                terminate_osascript(&mut child);
                bail!("用户中断");
            }
            if let Some(status) = child.try_wait().context("等待浏览器启动失败")? {
                break status;
            }
            if Instant::now() >= deadline {
                terminate_osascript(&mut child);
                bail!("启动浏览器超时");
            }
            thread::sleep(Duration::from_millis(50));
        };
        if !status.success() {
            bail!("启动浏览器失败，退出码 {status}");
        }
        self.prepared = true;
        self.origin = expected_origin.map(str::to_owned);
        self.page_url = url.map(str::to_owned);
        self.run_osascript(&setup_script(&self.app_name, url, expected_origin))?;
        if let Some(origin) = expected_origin {
            let expression = format!(
                "if (location.origin !== {}) throw new Error('origin mismatch');",
                serde_json::to_string(origin)?
            );
            self.run_page_js(&expression)?;
        }
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let nonce_key = format!("__rust_aut_tab_{nonce}");
        let nonce_expression = format!(
            "sessionStorage.setItem({}, {}); return sessionStorage.getItem({}) === {};",
            serde_json::to_string(&nonce_key)?,
            serde_json::to_string(&nonce)?,
            serde_json::to_string(&nonce_key)?,
            serde_json::to_string(&nonce)?
        );
        self.uncertain_writes = true;
        self.pending_nonce = Some((nonce_key.clone(), nonce.clone()));
        let verified = self.run_page_js(&nonce_expression)?;
        if verified.trim() != "true" {
            bail!("无法确认 JXA 标签页 nonce 写入");
        }
        self.uncertain_writes = false;
        self.pending_nonce = None;
        self.nonce_key = Some(nonce_key);
        self.nonce_value = Some(nonce);
        for cookie in &config.cookies {
            self.uncertain_writes = true;
            self.pending_cookies.push(cookie.clone());
            self.run_osascript(&cookie_script(
                &self.app_name,
                std::slice::from_ref(cookie),
                expected_origin,
                self.page_url.as_deref(),
                false,
                self.nonce_key.as_deref(),
                self.nonce_value.as_deref(),
            )?)?;
            self.pending_cookies.pop();
            self.uncertain_writes = false;
            self.applied_cookies.push(cookie.clone());
        }
        self.apply_storage("localStorage", &config.local_storage)?;
        Ok(())
    }

    pub fn finish_prepare(&mut self) {
        self.preparing = false;
        self.prepare_deadline = None;
    }

    pub fn cleanup(&mut self, _config: &SessionConfig) -> Result<()> {
        if !self.prepared {
            return Ok(());
        }
        let mut first_error = None;
        let deadline = Instant::now() + Duration::from_secs(30);
        self.cleanup_deadline = Some(deadline);
        if let Err(error) = self.reconcile_pending() {
            first_error.get_or_insert(error);
        }
        let mut remaining_cookies = Vec::new();
        for cookie in &self.applied_cookies {
            if Instant::now() >= deadline {
                remaining_cookies.push(cookie.clone());
                first_error.get_or_insert_with(|| anyhow!("浏览器会话清理超过 30 秒总时限"));
                continue;
            }
            let script = cookie_script(
                &self.app_name,
                std::slice::from_ref(cookie),
                self.origin.as_deref(),
                self.page_url.as_deref(),
                true,
                self.nonce_key.as_deref(),
                self.nonce_value.as_deref(),
            );
            match script.and_then(|script| self.run_osascript(&script)) {
                Ok(output) if output.trim() == "true" => {}
                Ok(_) => {
                    remaining_cookies.push(cookie.clone());
                    first_error.get_or_insert_with(|| anyhow!("JXA Cookie 清理结果未确认"));
                }
                Err(error) => {
                    remaining_cookies.push(cookie.clone());
                    first_error.get_or_insert(error);
                }
            }
        }
        self.applied_cookies = remaining_cookies;
        // 仅清理 localStorage：JXA Provider 的 sessionStorage 配置在 prepare
        // 阶段即被拒绝（标签页身份无法保证），不存在需要清理的 sessionStorage 写入。
        let keys = self
            .applied_local_storage
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if Instant::now() >= deadline {
                first_error.get_or_insert_with(|| anyhow!("浏览器会话清理超过 30 秒总时限"));
                continue;
            }
            let value = self
                .applied_local_storage
                .get(&key)
                .cloned()
                .context("缺少存储写入值")?;
            if let Err(error) = self.remove_storage_key("localStorage", &key, &value) {
                first_error.get_or_insert(error);
            } else {
                self.applied_local_storage.remove(&key);
            }
        }
        if self.applied_cookies.is_empty()
            && self.applied_local_storage.is_empty()
            && self.pending_cookies.is_empty()
            && self.pending_local_storage.is_empty()
        {
            if let Err(error) = self.cleanup_nonce() {
                first_error.get_or_insert(error);
            }
        }
        self.prepared = !self.applied_cookies.is_empty()
            || !self.applied_local_storage.is_empty()
            || self.nonce_key.is_some()
            || self.pending_nonce.is_some()
            || !self.pending_cookies.is_empty()
            || !self.pending_local_storage.is_empty()
            || self.uncertain_writes;
        if self.uncertain_writes {
            first_error.get_or_insert_with(|| anyhow!("JXA 写入结果不确定，可能仍有会话数据残留"));
        }
        first_error.map_or(Ok(()), Err)
    }

    fn reconcile_pending(&mut self) -> Result<()> {
        let mut resolved_pending = false;
        if let Some((key, value)) = self.pending_nonce.clone() {
            let expression = format!(
                "(() => {{ const current = sessionStorage.getItem({}); return current === null ? 0 : (current === {} ? 1 : 2); }})()",
                serde_json::to_string(&key)?,
                serde_json::to_string(&value)?
            );
            let output = self.run_osascript(&execute_js_script_for_url(
                &self.app_name,
                &format!("{}{expression}", self.page_origin_guard()?),
                self.page_url.as_deref(),
            ))?;
            match output.trim() {
                "0" => {
                    self.pending_nonce = None;
                    resolved_pending = true;
                }
                "1" => {
                    self.nonce_key = Some(key);
                    self.nonce_value = Some(value);
                    self.pending_nonce = None;
                    resolved_pending = true;
                }
                _ => bail!("JXA 待确认 nonce 身份已变化，拒绝清理"),
            }
        }
        let has_pending =
            !self.pending_cookies.is_empty() || !self.pending_local_storage.is_empty();
        if has_pending {
            if self.nonce_key.is_none() {
                bail!("JXA 存在待确认写入但标签页身份未确认，拒绝清理");
            }
            self.applied_cookies.append(&mut self.pending_cookies);
            self.applied_local_storage
                .append(&mut self.pending_local_storage);
            self.uncertain_writes = false;
        } else if resolved_pending {
            self.uncertain_writes = false;
        }
        Ok(())
    }

    fn cleanup_nonce(&mut self) -> Result<()> {
        let Some(key) = self.nonce_key.clone() else {
            return Ok(());
        };
        let value = self.nonce_value.clone().unwrap_or_default();
        let expression = format!(
            "(() => {{ const key = {}; const expected = {}; const current = sessionStorage.getItem(key); if (current === null) return true; if (current !== expected) throw new Error('tab nonce changed'); sessionStorage.removeItem(key); return sessionStorage.getItem(key) === null; }})()",
            serde_json::to_string(&key)?,
            serde_json::to_string(&value)?
        );
        let verified = self.run_osascript(&execute_js_script_for_url(
            &self.app_name,
            &format!("{}{expression}", self.page_origin_guard()?),
            self.page_url.as_deref(),
        ))?;
        if verified.trim() != "true" {
            bail!("无法确认 JXA 标签页 nonce 清理");
        }
        self.nonce_key = None;
        self.nonce_value = None;
        Ok(())
    }

    fn apply_storage(&mut self, storage: &str, values: &BTreeMap<String, String>) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let origin = self.origin.as_deref().context("存储写入缺少预期 origin")?;
        let origin_literal = serde_json::to_string(origin)?;
        for (key, value) in values {
            let data = serde_json::to_string(&BTreeMap::from([(key.clone(), value.clone())]))?;
            let data_literal = serde_json::to_string(&data)?;
            let expression = format!(
                "(() => {{ if (location.origin !== {origin_literal}) throw new Error('origin mismatch'); const data = JSON.parse({data_literal}); const key = Object.keys(data)[0]; if ({storage}.getItem(key) !== null) throw new Error('storage key exists'); {storage}.setItem(key, data[key]); return {storage}.getItem(key) === data[key]; }})()"
            );
            let check_expression = format!(
                "(() => {{ if (location.origin !== {origin_literal}) throw new Error('origin mismatch'); return {storage}.getItem({}) === null; }})()",
                serde_json::to_string(key)?
            );
            let absent = self.run_page_js(&check_expression)?;
            if absent.trim() != "true" {
                bail!("JXA 存储键 {key} 已存在，拒绝覆盖");
            }
            self.uncertain_writes = true;
            match storage {
                "localStorage" => {
                    self.pending_local_storage
                        .insert(key.clone(), value.clone());
                }
                _ => unreachable!(),
            }
            let verified = self.run_page_js(&expression)?;
            if verified.trim() != "true" {
                bail!("无法回读确认 JXA 存储键 {key} 的写入");
            }
            self.uncertain_writes = false;
            match storage {
                "localStorage" => {
                    self.pending_local_storage.remove(key);
                    self.applied_local_storage
                        .insert(key.clone(), value.clone());
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    fn remove_storage_key(&mut self, storage: &str, key: &str, value: &str) -> Result<()> {
        let key_literal = serde_json::to_string(key)?;
        let value_literal = serde_json::to_string(value)?;
        let origin_check = match &self.origin {
            Some(origin) => format!(
                "if (location.origin !== {}) throw new Error('origin mismatch'); ",
                serde_json::to_string(origin)?
            ),
            None => String::new(),
        };
        let expression = format!(
            "(() => {{ {origin_check}const current = {storage}.getItem({key_literal}); if (current !== null && current !== {value_literal}) throw new Error('storage value changed'); {storage}.removeItem({key_literal}); if ({storage}.getItem({key_literal}) !== null) throw new Error('storage remains'); return true; }})()"
        );
        let output = self.run_page_js(&expression)?;
        if output.trim() != "true" {
            bail!("JXA 存储清理结果未确认");
        }
        Ok(())
    }

    fn page_origin_guard(&self) -> Result<String> {
        match &self.origin {
            Some(origin) => Ok(format!(
                "if (location.origin !== {}) throw new Error('origin mismatch'); ",
                serde_json::to_string(origin)?
            )),
            None => Ok(String::new()),
        }
    }

    fn run_page_js(&mut self, javascript: &str) -> Result<String> {
        let origin_guard = self.page_origin_guard()?;
        let guard = match (&self.nonce_key, &self.nonce_value) {
            (Some(key), Some(value)) => format!(
                "if (sessionStorage.getItem({}) !== {}) throw new Error('tab identity changed'); ",
                serde_json::to_string(key)?,
                serde_json::to_string(value)?
            ),
            _ => String::new(),
        };
        self.run_osascript(&execute_js_script_for_url(
            &self.app_name,
            &format!("{origin_guard}{guard}{javascript}"),
            self.page_url.as_deref(),
        ))
    }

    fn run_osascript(&self, script: &str) -> Result<String> {
        let mut command = Command::new("osascript");
        command
            .args(["-l", "JavaScript", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        super::sanitize_browser_command(&mut command);
        let mut child = command.spawn().context("启动 osascript 失败")?;
        let deadline = self.effective_deadline(Duration::from_secs(10))?;
        let write_result = (|| -> Result<()> {
            let mut stdin = child.stdin.take().context("无法打开 osascript 标准输入")?;
            let flags = unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_GETFL) };
            if flags < 0
                || unsafe {
                    libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK)
                } < 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("设置 osascript 非阻塞输入失败");
            }
            let mut written = 0;
            while written < script.len() {
                if self.cleanup_deadline.is_none() && crate::util::interrupted() {
                    bail!("用户中断");
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!("向 osascript 写入脚本超时");
                }
                match stdin.write(&script.as_bytes()[written..]) {
                    Ok(0) => bail!("向 osascript 写入脚本失败"),
                    Ok(count) => written += count,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        let mut descriptor = libc::pollfd {
                            fd: stdin.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        let timeout = remaining.as_millis().min(100) as libc::c_int;
                        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
                        if ready < 0
                            && std::io::Error::last_os_error().kind()
                                != std::io::ErrorKind::Interrupted
                        {
                            return Err(std::io::Error::last_os_error())
                                .context("等待 osascript 输入失败");
                        }
                    }
                    Err(error) => return Err(error).context("向 osascript 发送脚本失败"),
                }
            }
            stdin.flush().context("刷新 osascript 输入失败")?;
            Ok(())
        })();
        if let Err(error) = write_result {
            terminate_osascript(&mut child);
            return Err(error);
        }
        drop(child.stdin.take());
        let mut stdout = child.stdout.take().context("无法打开 osascript 标准输出")?;
        let stdout_flags = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_GETFL) };
        if stdout_flags < 0
            || unsafe {
                libc::fcntl(
                    stdout.as_raw_fd(),
                    libc::F_SETFL,
                    stdout_flags | libc::O_NONBLOCK,
                )
            } < 0
        {
            let error = std::io::Error::last_os_error();
            terminate_osascript(&mut child);
            return Err(error).context("设置 osascript 非阻塞输出失败");
        }
        let mut output = Vec::new();
        let mut eof = false;
        while Instant::now() < deadline {
            if self.cleanup_deadline.is_none() && crate::util::interrupted() {
                terminate_osascript(&mut child);
                bail!("用户中断");
            }
            let mut buffer = [0_u8; 4096];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(count) => {
                        if output.len().saturating_add(count) > 64 * 1024 {
                            terminate_osascript(&mut child);
                            bail!("osascript 输出超过 64 KiB 上限");
                        }
                        output.extend_from_slice(&buffer[..count]);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => {
                        terminate_osascript(&mut child);
                        return Err(error).context("读取 osascript 输出失败");
                    }
                }
            }
            if let Some(status) = child.try_wait().context("等待 osascript 结束失败")? {
                if !status.success() {
                    terminate_osascript(&mut child);
                    bail!("AppleScript 执行失败，退出码 {status}；Safari 需在“开发”菜单允许来自 Apple Events 的 JavaScript")
                }
                if eof {
                    let _ = child.wait();
                    return String::from_utf8(output).context("osascript 输出不是合法 UTF-8");
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        terminate_osascript(&mut child);
        bail!(
            "AppleScript 执行超时。页面存在未处理的模态弹窗（alert/confirm/prompt）会阻塞 \
             JavaScript 执行直至超时，请先关闭页面上的弹窗后再重试"
        )
    }
    fn effective_deadline(&self, maximum: Duration) -> Result<Instant> {
        let mut deadline = Instant::now() + maximum;
        if self.preparing {
            deadline = deadline.min(self.prepare_deadline.context("JXA 准备缺少总时限")?);
        }
        if let Some(cleanup_deadline) = self.cleanup_deadline {
            deadline = deadline.min(cleanup_deadline);
        }
        Ok(deadline)
    }
}

fn terminate_osascript(child: &mut Child) {
    let pid = child.id() as i32;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn path_visible(cookie_path: &str, request_path: &str) -> bool {
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/')
                || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')))
}

fn is_safari(app_name: &str) -> bool {
    app_name.to_ascii_lowercase().contains("safari")
}

fn setup_script(app_name: &str, url: Option<&str>, expected_origin: Option<&str>) -> String {
    let app = serde_json::to_string(app_name).unwrap_or_else(|_| "\"Safari\"".to_owned());
    let navigation = match (url, expected_origin) {
        (Some(url), Some(origin)) => format!(
            "target.url = {}; let matched = false; for (let index = 0; index < 50; index += 1) {{ delay(0.1); try {{ if (new URL(target.url).origin === {}) {{ matched = true; break; }} }} catch (error) {{}} }} if (!matched) throw new Error('origin mismatch');",
            serde_json::to_string(url).unwrap(),
            serde_json::to_string(origin).unwrap()
        ),
        (Some(url), None) => format!("target.url = {}; delay(0.8);", serde_json::to_string(url).unwrap()),
        _ => "delay(0.2);".to_owned(),
    };
    if is_safari(app_name) {
        format!(
            "const app = Application({app}); if (app.documents.length === 0) {{ app.Document().make(); }} const target = app.documents[0]; {navigation}"
        )
    } else {
        format!(
            "const app = Application({app}); if (app.windows.length === 0) {{ app.Window().make(); }} const target = app.windows[0].activeTab; {navigation}"
        )
    }
}

fn execute_js_script_for_url(
    app_name: &str,
    javascript: &str,
    expected_url: Option<&str>,
) -> String {
    let app = serde_json::to_string(app_name).unwrap_or_else(|_| "\"Safari\"".to_owned());
    let javascript = serde_json::to_string(javascript).unwrap();
    let url_check = expected_url
        .map(|url| {
            format!(
                "if (new URL(target.url).origin !== new URL({}).origin) throw new Error('page origin changed'); ",
                serde_json::to_string(url).unwrap()
            )
        })
        .unwrap_or_default();
    if is_safari(app_name) {
        format!(
            "const app = Application({app}); if (app.documents.length === 0) throw new Error('target document missing'); const target = app.documents[0]; {url_check}app.doJavaScript({javascript}, target);"
        )
    } else {
        format!(
            "const app = Application({app}); if (app.windows.length === 0) throw new Error('target window missing'); const target = app.windows[0].activeTab; {url_check}target.execute({{javascript: {javascript}}});"
        )
    }
}

fn cookie_script(
    app_name: &str,
    cookies: &[Cookie],
    expected_origin: Option<&str>,
    expected_url: Option<&str>,
    cleanup: bool,
    nonce_key: Option<&str>,
    nonce_value: Option<&str>,
) -> Result<String> {
    let values = cookies
        .iter()
        .map(|cookie| {
            json!({
                "name": cookie.name,
                "value": cookie.value,
                "domain": cookie.domain,
                "path": cookie.path,
                "expires": cookie.expires,
                "secure": cookie.secure,
                "sameSite": cookie.same_site.map(|value| match value {
                    SameSite::Strict => "Strict",
                    SameSite::Lax => "Lax",
                    SameSite::None => "None",
                }),
            })
        })
        .collect::<Vec<_>>();
    let data = serde_json::to_string(&values)?;
    let data_literal = serde_json::to_string(&data)?;
    let origin_check = match expected_origin {
        Some(origin) => format!(
            "if (location.origin !== {}) throw new Error('origin mismatch'); ",
            serde_json::to_string(origin)?
        ),
        None => String::new(),
    };
    let nonce_check = match (nonce_key, nonce_value) {
        (Some(key), Some(value)) => format!(
            "if (sessionStorage.getItem({}) !== {}) throw new Error('tab identity changed'); ",
            serde_json::to_string(key)?,
            serde_json::to_string(value)?
        ),
        _ => String::new(),
    };
    let expression = if cleanup {
        format!(
            "(() => {{ {origin_check}{nonce_check}const cookies = JSON.parse({data_literal}); const current = document.cookie.split(';').map(item => item.trim()); for (const cookie of cookies) {{ const matches = current.filter(item => item.startsWith(cookie.name + '=')); if (matches.length === 0) {{ const path = location.pathname; const visible = path === cookie.path || (path.startsWith(cookie.path) && (cookie.path.endsWith('/') || path.charAt(cookie.path.length) === '/')); if (!visible) throw new Error('cookie path not visible'); continue; }} if (matches.length > 1) throw new Error('cookie identity ambiguous'); if (matches[0] !== cookie.name + '=' + cookie.value) throw new Error('cookie changed'); let value = cookie.name + '=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=' + cookie.path; if (cookie.domain) value += '; domain=' + cookie.domain; document.cookie = value; }} const after = document.cookie.split(';').map(item => item.trim()); for (const cookie of cookies) {{ if (after.includes(cookie.name + '=' + cookie.value)) throw new Error('cookie delete failed'); }} return true; }})()"
        )
    } else {
        format!(
            "(() => {{ {origin_check}{nonce_check}const cookies = JSON.parse({data_literal}); const existing = document.cookie.split(';').map(item => item.trim().split('=')[0]); for (const cookie of cookies) {{ const path = location.pathname; const visible = path === cookie.path || (path.startsWith(cookie.path) && (cookie.path.endsWith('/') || path.charAt(cookie.path.length) === '/')); if (!visible) throw new Error('cookie path not visible'); if (existing.includes(cookie.name)) throw new Error('cookie exists'); let value = cookie.name + '=' + cookie.value + '; path=' + cookie.path; if (cookie.domain) value += '; domain=' + cookie.domain; if (cookie.expires !== null && cookie.expires !== undefined) value += '; expires=' + new Date(cookie.expires * 1000).toUTCString(); if (cookie.secure) value += '; Secure'; if (cookie.sameSite) value += '; SameSite=' + cookie.sameSite; document.cookie = value; }} const after = document.cookie.split(';').map(item => item.trim()); for (const cookie of cookies) {{ if (!after.includes(cookie.name + '=' + cookie.value)) throw new Error('cookie write failed'); }} return true; }})()"
        )
    };
    Ok(execute_js_script_for_url(
        app_name,
        &expression,
        expected_url,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_strings_are_json_escaped() {
        let script = execute_js_script_for_url("Safari", "alert(\"x\");", None);
        assert!(script.contains("doJavaScript"));
        assert!(script.contains("\\\"x\\\""));
    }

    #[test]
    fn safari_uses_do_javascript() {
        let setup = setup_script(
            "Safari",
            Some("https://example.com"),
            Some("https://example.com"),
        );
        assert!(setup.contains("new URL(target.url).origin"));
        assert!(!setup.contains("doJavaScript"));
        assert!(execute_js_script_for_url("Safari", "true", None).contains("doJavaScript"));
    }

    #[test]
    fn cookie_path_visibility_matches_rfc_boundaries() {
        assert!(path_visible("/", "/anything"));
        assert!(path_visible("/foo", "/foo"));
        assert!(path_visible("/foo", "/foo/bar"));
        assert!(!path_visible("/foo", "/foobar"));
    }

    #[test]
    fn jxa_requires_url_for_cookie_configuration() {
        let config = SessionConfig {
            cookies: vec![Cookie {
                name: "session".to_owned(),
                value: "safe".to_owned(),
                domain: Some("example.com".to_owned()),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            }],
            ..SessionConfig::default()
        };
        let mut provider = AppleScriptProvider::new("Safari".to_owned());
        assert!(provider.prepare(&config, None, None).is_err());
    }

    #[test]
    fn jxa_rejects_all_cookie_writes() {
        let config = SessionConfig {
            cookies: vec![Cookie {
                name: "session".to_owned(),
                value: "safe".to_owned(),
                domain: Some("example.com".to_owned()),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            }],
            ..SessionConfig::default()
        };
        let mut provider = AppleScriptProvider::new("Safari".to_owned());
        let error = provider
            .prepare(
                &config,
                Some("https://example.com/"),
                Some("https://example.com"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("拒绝写入 Cookie"));
    }

    #[test]
    fn jxa_rejects_secure_cookie_on_http() {
        let config = SessionConfig {
            cookies: vec![Cookie {
                name: "session".to_owned(),
                value: "safe".to_owned(),
                domain: Some("example.com".to_owned()),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: true,
                same_site: None,
            }],
            ..SessionConfig::default()
        };
        let mut provider = AppleScriptProvider::new("Safari".to_owned());
        assert!(provider
            .prepare(
                &config,
                Some("http://example.com/"),
                Some("http://example.com")
            )
            .is_err());
    }

    #[test]
    fn cleanup_treats_absent_cookie_as_converged_and_rejects_ambiguity() {
        let cookie = Cookie {
            name: "session".to_owned(),
            value: "safe".to_owned(),
            domain: Some("example.com".to_owned()),
            path: "/".to_owned(),
            expires: None,
            http_only: false,
            secure: false,
            same_site: None,
        };
        let script = cookie_script(
            "Safari",
            std::slice::from_ref(&cookie),
            Some("https://example.com"),
            Some("https://example.com/"),
            true,
            Some("__rust_aut_tab_test"),
            Some("nonce"),
        )
        .unwrap();
        assert!(script.contains("matches.length === 0"));
        assert!(script.contains("cookie identity ambiguous"));
        assert!(script.contains("tab identity changed"));
        assert!(script.contains("__rust_aut_tab_test"));
    }
}
