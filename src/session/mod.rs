#[cfg(target_os = "macos")]
mod applescript;
mod chromium;
mod config;

use std::process::Command;

use anyhow::{anyhow, bail, Result};
use url::Url;

pub use config::{SessionConfig, SessionEngine};

enum Provider {
    Chromium(Box<chromium::ChromiumProvider>),
    #[cfg(target_os = "macos")]
    AppleScript(Box<applescript::AppleScriptProvider>),
}

pub struct BrowserSession {
    provider: Provider,
    config: SessionConfig,
    url: Option<String>,
    origin: Option<String>,
    active: bool,
}

pub fn sanitize_command(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if has_env_prefix(name.as_encoded_bytes(), b"RUST_IE_") {
            command.env_remove(name);
        }
    }
}

pub fn sanitize_secret_command(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if has_env_prefix(name.as_encoded_bytes(), b"RUST_AUT_SECRET_") {
            command.env_remove(name);
        }
    }
}

fn has_env_prefix(name: &[u8], prefix: &[u8]) -> bool {
    name.get(..prefix.len())
        .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
}

pub fn sanitize_browser_command(command: &mut Command) {
    sanitize_command(command);
    sanitize_secret_command(command);
}

/// 与 `sanitize_browser_command` 同口径剥离 `RUST_IE_*`，但保留
/// `RUST_AUT_SECRET_*`：用于 `session run` 显式 `--allow-secrets` 时，
/// 子命令（如 `rust-aut-cli replay`）需要运行时密码的场景。这是安全默认
/// 之外的显式通道，仅在用户主动要求时才透传密钥环境变量。
pub fn sanitize_browser_command_preserving_secrets(command: &mut Command) {
    sanitize_command(command);
}

impl BrowserSession {
    pub fn new(
        engine: SessionEngine,
        app: Option<String>,
        url: Option<String>,
        config: SessionConfig,
    ) -> Result<Self> {
        let app = app
            .or_else(|| std::env::var("RUST_IE_BROWSER_APP").ok())
            .unwrap_or_else(|| match engine {
                SessionEngine::Chromium => "Google Chrome".to_owned(),
                SessionEngine::AppleScript => "Safari".to_owned(),
            });
        if app.is_empty() || app.len() > 128 || app.chars().any(|character| character.is_control())
        {
            bail!("浏览器应用名称无效");
        }
        let url = url.or_else(|| std::env::var("RUST_IE_BROWSER_URL").ok());
        let origin = match &url {
            Some(value) if value == "about:blank" => None,
            Some(value) => {
                let parsed = Url::parse(value).map_err(|_| anyhow!("--url 不是合法 URL"))?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    bail!("--url 仅支持 http://、https:// 或 about:blank");
                }
                Some(parsed.origin().ascii_serialization())
            }
            None => None,
        };
        let provider = match engine {
            SessionEngine::Chromium => {
                Provider::Chromium(Box::new(chromium::ChromiumProvider::new(app)))
            }
            #[cfg(target_os = "macos")]
            SessionEngine::AppleScript => {
                Provider::AppleScript(Box::new(applescript::AppleScriptProvider::new(app)))
            }
            #[cfg(not(target_os = "macos"))]
            SessionEngine::AppleScript => {
                bail!("AppleScript/JXA Provider 仅支持 macOS")
            }
        };
        Ok(Self {
            provider,
            config,
            url,
            origin,
            active: false,
        })
    }

    pub fn summary(&self) -> String {
        let url = self
            .url
            .as_deref()
            .map(redacted_url)
            .unwrap_or_else(|| "当前页面".to_owned());
        format!("{}；运行时配置 {}", url, self.config.summary())
    }

    pub fn prepare(&mut self) -> Result<()> {
        self.active = true;
        let result = match &mut self.provider {
            Provider::Chromium(provider) => {
                provider.prepare(&self.config, self.url.as_deref(), self.origin.as_deref())
            }
            #[cfg(target_os = "macos")]
            Provider::AppleScript(provider) => {
                provider.prepare(&self.config, self.url.as_deref(), self.origin.as_deref())
            }
        };
        if let Err(error) = result {
            match &mut self.provider {
                Provider::Chromium(provider) => provider.finish_prepare(),
                #[cfg(target_os = "macos")]
                Provider::AppleScript(provider) => provider.finish_prepare(),
            }
            let cleanup = self.cleanup();
            return Err(error.context(format!(
                "浏览器会话准备失败；清理结果: {}",
                cleanup_display(&cleanup)
            )));
        }
        match &mut self.provider {
            Provider::Chromium(provider) => provider.finish_prepare(),
            #[cfg(target_os = "macos")]
            Provider::AppleScript(provider) => provider.finish_prepare(),
        }
        Ok(())
    }

    pub fn cleanup(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        let result = match &mut self.provider {
            Provider::Chromium(provider) => provider.cleanup(&self.config),
            #[cfg(target_os = "macos")]
            Provider::AppleScript(provider) => provider.cleanup(&self.config),
        };
        self.active = result.is_err();
        result
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if self.active {
            let _ = self.cleanup();
        }
    }
}

fn cleanup_display(result: &Result<()>) -> String {
    match result {
        Ok(()) => "成功".to_owned(),
        Err(error) => format!("失败 ({error:#})"),
    }
}

fn redacted_url(value: &str) -> String {
    if value == "about:blank" {
        return value.to_owned();
    }
    Url::parse(value)
        .map(|url| {
            format!(
                "{}://{}",
                url.scheme(),
                url.host_str().unwrap_or("redacted")
            )
        })
        .unwrap_or_else(|_| "<redacted-url>".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_command_removes_runtime_secret_environment() {
        let name = "RUST_AUT_SECRET_REVIEW_TEST";
        std::env::set_var(name, "review-secret");
        let mut command = Command::new("review-test-child");
        sanitize_browser_command(&mut command);
        assert!(command
            .get_envs()
            .any(|(key, value)| key == name && value.is_none()));
        std::env::remove_var(name);
    }

    #[test]
    fn helper_command_removes_runtime_secret_environment() {
        let name = "RUST_AUT_SECRET_HELPER_TEST";
        std::env::set_var(name, "review-secret");
        let mut command = Command::new("review-test-helper");
        sanitize_secret_command(&mut command);
        assert!(command
            .get_envs()
            .any(|(key, value)| key == name && value.is_none()));
        std::env::remove_var(name);
    }

    #[test]
    fn helper_command_removes_mixed_case_secret_environment() {
        let name = "rust_aut_secret_mixed_case_test";
        std::env::set_var(name, "review-secret");
        let mut command = Command::new("review-test-helper");
        sanitize_secret_command(&mut command);
        assert!(command
            .get_envs()
            .any(|(key, value)| key == name && value.is_none()));
        std::env::remove_var(name);
    }

    #[test]
    fn summary_url_redacts_credentials_and_query() {
        assert_eq!(
            redacted_url("https://user:pass@example.com/private?token=secret#frag"),
            "https://example.com"
        );
    }
}
