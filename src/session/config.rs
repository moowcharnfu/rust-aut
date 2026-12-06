use std::collections::BTreeMap;
use std::fmt;

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

const MAX_ENV_BYTES: usize = 1024 * 1024;
const MAX_COOKIES: usize = 100;
const MAX_STORAGE_ENTRIES: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SessionEngine {
    #[value(name = "chromium", alias = "cdp")]
    Chromium,
    #[value(name = "applescript", alias = "apple-script")]
    AppleScript,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default = "default_cookie_path")]
    pub path: String,
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub same_site: Option<SameSite>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionConfig {
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    #[serde(default)]
    pub local_storage: BTreeMap<String, String>,
    #[serde(default)]
    pub session_storage: BTreeMap<String, String>,
}

impl fmt::Debug for Cookie {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Cookie")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("httpOnly", &self.http_only)
            .field("secure", &self.secure)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SessionConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionConfig")
            .field("cookies", &self.cookies.len())
            .field("localStorage", &self.local_storage.len())
            .field("sessionStorage", &self.session_storage.len())
            .finish()
    }
}

impl SessionConfig {
    pub fn from_env() -> Result<Self> {
        let cookies = read_env_json("RUST_IE_COOKIES_JSON")?
            .map(|value| {
                serde_json::from_value::<Vec<Cookie>>(value)
                    .map_err(|_| anyhow::anyhow!("RUST_IE_COOKIES_JSON 必须是 Cookie 数组"))
            })
            .transpose()?
            .unwrap_or_default();
        let local_storage = read_storage_env("RUST_IE_LOCAL_STORAGE_JSON")?;
        let session_storage = read_storage_env("RUST_IE_SESSION_STORAGE_JSON")?;
        let config = Self {
            cookies,
            local_storage,
            session_storage,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.cookies.len() > MAX_COOKIES {
            bail!("Cookie 数量超过上限 {MAX_COOKIES}");
        }
        for (index, cookie) in self.cookies.iter().enumerate() {
            if !valid_cookie_name(&cookie.name) {
                bail!("Cookie name 包含非法字符");
            }
            if !valid_cookie_value(&cookie.value) {
                bail!("Cookie {} 的值包含非法字符", cookie.name);
            }
            if self.cookies[..index].iter().any(|previous| {
                previous.name == cookie.name
                    && domain_key(&previous.domain) == domain_key(&cookie.domain)
                    && previous.path == cookie.path
            }) {
                bail!("Cookie {} 的 name/domain/path 重复", cookie.name);
            }
            if cookie.name.is_empty() || cookie.name.len() > 256 {
                bail!("Cookie name 无效");
            }
            if cookie.value.len() > 16 * 1024 {
                bail!("Cookie {} 的值过长", cookie.name);
            }
            if cookie.name.contains([';', '\r', '\n', '='])
                || cookie.value.contains([';', '\r', '\n'])
            {
                bail!("Cookie {} 包含非法字符", cookie.name);
            }
            if !cookie.path.starts_with('/')
                || cookie.path.len() > 1024
                || cookie.path.contains([';', '\r', '\n'])
                || cookie.path.chars().any(|character| character.is_control())
            {
                bail!("Cookie {} 的 path 无效", cookie.name);
            }
            if let Some(domain) = &cookie.domain {
                if domain.is_empty()
                    || domain.len() > 253
                    || !domain.is_ascii()
                    || domain.contains(['/', ':', ';', '@', '='])
                    || domain
                        .chars()
                        .any(|character| character.is_whitespace() || character.is_control())
                {
                    bail!("Cookie {} 的 domain 无效", cookie.name);
                }
            }
            if cookie
                .expires
                .is_some_and(|value| !value.is_finite() || value.abs() > 8_640_000_000_000.0)
            {
                bail!("Cookie {} 的 expires 无效", cookie.name);
            }
            if cookie.same_site == Some(SameSite::None) && !cookie.secure {
                bail!(
                    "SameSite=None 的 Cookie {} 必须设置 secure=true",
                    cookie.name
                );
            }
        }
        validate_storage("localStorage", &self.local_storage)?;
        validate_storage("sessionStorage", &self.session_storage)?;
        Ok(())
    }

    pub fn summary(&self) -> String {
        format!(
            "cookies={}, localStorage={}, sessionStorage={}",
            self.cookies.len(),
            self.local_storage.len(),
            self.session_storage.len()
        )
    }
}

fn read_env_json(name: &str) -> Result<Option<serde_json::Value>> {
    let Some(raw) = std::env::var_os(name) else {
        return Ok(None);
    };
    let raw = raw.to_str().context("会话环境变量必须是合法 UTF-8")?;
    if raw.len() > MAX_ENV_BYTES {
        bail!("{name} 超过 {MAX_ENV_BYTES} 字节");
    }
    serde_json::from_str(raw)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("{name} 不是合法 JSON"))
}

fn read_storage_env(name: &str) -> Result<BTreeMap<String, String>> {
    read_env_json(name)?
        .map(|value| {
            serde_json::from_value::<BTreeMap<String, String>>(value)
                .map_err(|_| anyhow::anyhow!("{name} 必须是字符串对象"))
        })
        .transpose()
        .map(|value| value.unwrap_or_default())
}

fn validate_storage(name: &str, values: &BTreeMap<String, String>) -> Result<()> {
    if values.len() > MAX_STORAGE_ENTRIES {
        bail!("{name} 条目超过上限 {MAX_STORAGE_ENTRIES}");
    }
    for (key, value) in values {
        if key.is_empty() || key.len() > 512 || value.len() > 64 * 1024 {
            bail!("{name} 存在过长键值");
        }
    }
    Ok(())
}

fn domain_key(domain: &Option<String>) -> Option<String> {
    domain.as_ref().map(|value| {
        value
            .trim()
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase()
    })
}

fn valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn valid_cookie_value(value: &str) -> bool {
    value.bytes().all(|byte| {
        byte == 0x21
            || (0x23..=0x2B).contains(&byte)
            || (0x2D..=0x3A).contains(&byte)
            || (0x3C..=0x5B).contains(&byte)
            || (0x5D..=0x7E).contains(&byte)
    })
}

fn default_cookie_path() -> String {
    "/".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_cookie_values() {
        let cookie = Cookie {
            name: "session".to_owned(),
            value: "top-secret".to_owned(),
            domain: Some("example.com".to_owned()),
            path: "/".to_owned(),
            expires: None,
            http_only: true,
            secure: true,
            same_site: Some(SameSite::Lax),
        };
        assert!(!format!("{cookie:?}").contains("top-secret"));
    }

    #[test]
    fn rejects_cookie_separator_injection() {
        let mut config = SessionConfig::default();
        config.cookies.push(Cookie {
            name: "session".to_owned(),
            value: "a; Domain=evil.example".to_owned(),
            domain: None,
            path: "/".to_owned(),
            expires: None,
            http_only: false,
            secure: false,
            same_site: None,
        });
        assert!(config.validate().is_err());
        config.cookies[0].value = "safe".to_owned();
        config.cookies[0].path = "/; Max-Age=999".to_owned();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_cookie_identity() {
        let mut config = SessionConfig::default();
        for _ in 0..2 {
            config.cookies.push(Cookie {
                name: "session".to_owned(),
                value: "safe".to_owned(),
                domain: Some("example.com".to_owned()),
                path: "/".to_owned(),
                expires: None,
                http_only: false,
                secure: false,
                same_site: None,
            });
        }
        assert!(config.validate().is_err());
        config.cookies[1].domain = Some(".EXAMPLE.com".to_owned());
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_unrepresentable_cookie_expiry() {
        let mut config = SessionConfig::default();
        config.cookies.push(Cookie {
            name: "session".to_owned(),
            value: "safe".to_owned(),
            domain: Some("example.com".to_owned()),
            path: "/".to_owned(),
            expires: Some(1e308),
            http_only: false,
            secure: false,
            same_site: None,
        });
        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_runtime_cookie_and_storage_shape() {
        let config: SessionConfig = serde_json::from_str(
            r#"{
                "cookies": [{
                    "name": "session",
                    "value": "secret",
                    "domain": "example.com",
                    "path": "/",
                    "httpOnly": true,
                    "secure": true,
                    "sameSite": "lax"
                }],
                "localStorage": { "theme": "dark" },
                "sessionStorage": { "step": "1" }
            }"#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.cookies[0].same_site, Some(SameSite::Lax));
        assert_eq!(
            config.local_storage.get("theme").map(String::as_str),
            Some("dark")
        );
    }
}
