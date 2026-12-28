//! Server notifications (fork): replaces the desktop notification, which needs D-Bus and a
//! desktop session and pulled in `zbus` (RUSTSEC-2026-0724) plus unmaintained crates.
//!
//! Settings come from a KEY=value file that must be `chmod 600` (it holds a bot token):
//!   TELEGRAM_BOT_TOKEN=123456:ABC...   TELEGRAM_CHAT_ID=123456789
//!   WEBHOOK_URL=https://hooks.slack.com/...    (JSON {"text": ..., "content": ...})
//! Sending is best effort and never ends the hunt; failures are reported without the token
//! or the webhook URL.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use oci_arm_catcher_core::clean;

use crate::exit::UsageError;
use crate::files::{self, Kind};
use crate::settings::parse_env;

#[derive(Debug, Default, Clone)]
pub struct Notifier {
    telegram: Option<(String, String)>,
    webhook: Option<String>,
}

impl Notifier {
    /// No notifications.
    pub fn none() -> Self {
        Self::default()
    }

    /// Read and validate the notify file.
    pub fn load(path: &Path) -> Result<Self> {
        files::check(path, "notify file", Kind::Secret)?;
        let text = std::fs::read_to_string(path)?;
        Self::from_env(&parse_env(&text))
    }

    fn from_env(vars: &crate::settings::EnvFile) -> Result<Self> {
        let get = |k: &str| {
            vars.get(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let mut n = Notifier::none();
        match (get("TELEGRAM_BOT_TOKEN"), get("TELEGRAM_CHAT_ID")) {
            (Some(token), Some(chat)) => {
                if !is_bot_token(&token) {
                    return Err(UsageError::new(
                        "TELEGRAM_BOT_TOKEN does not look like 123456:ABC-xyz",
                    )
                    .into());
                }
                if !is_chat_id(&chat) {
                    return Err(UsageError::new(
                        "TELEGRAM_CHAT_ID must be a number or @channelname",
                    )
                    .into());
                }
                n.telegram = Some((token, chat));
            }
            (None, None) => {}
            _ => {
                return Err(UsageError::new(
                    "set both TELEGRAM_BOT_TOKEN and TELEGRAM_CHAT_ID, or neither",
                )
                .into());
            }
        }
        if let Some(url) = get("WEBHOOK_URL") {
            if !is_https_url(&url) {
                return Err(UsageError::new(
                    "WEBHOOK_URL must be an https:// URL without spaces or credentials",
                )
                .into());
            }
            n.webhook = Some(url);
        }
        Ok(n)
    }

    /// Send `message` to every configured channel. Never fails the caller.
    pub fn send(&self, message: &str) {
        if self.telegram.is_none() && self.webhook.is_none() {
            return;
        }
        let host = hostname();
        let text = clean(&format!("[oci-arm-catcher@{host}] {message}"), 1000);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .https_only(true)
            .user_agent(concat!("oci-arm-catcher/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        if let Some((token, chat)) = &self.telegram {
            let url = format!("https://api.telegram.org/bot{token}/sendMessage");
            let body = serde_json::json!({ "chat_id": chat, "text": text, "disable_web_page_preview": true });
            report("telegram", agent.post(&url).send_json(&body));
        }
        if let Some(url) = &self.webhook {
            let body = serde_json::json!({ "text": text, "content": text });
            report("webhook", agent.post(url).send_json(&body));
        }
    }
}

/// Only the status or a generic word: ureq errors can contain the URL, which carries the token.
fn report(channel: &str, result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) {
    match result {
        Ok(_) => {}
        Err(ureq::Error::StatusCode(code)) => {
            eprintln!("{channel} notification failed: HTTP {code}")
        }
        Err(_) => eprintln!("{channel} notification failed: network error"),
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|h| clean(h.trim(), 64))
        .unwrap_or_else(|_| "host".into())
}

fn is_bot_token(t: &str) -> bool {
    match t.split_once(':') {
        Some((id, secret)) => {
            !id.is_empty()
                && id.chars().all(|c| c.is_ascii_digit())
                && secret.len() >= 20
                && secret
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }
        None => false,
    }
}

fn is_chat_id(c: &str) -> bool {
    let digits = c.strip_prefix('-').unwrap_or(c);
    (!digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()))
        || c.strip_prefix('@').is_some_and(|n| {
            n.len() >= 5 && n.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
}

fn is_https_url(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty()
        && !authority.contains('@')
        && u.len() <= 2048
        && !u
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> crate::settings::EnvFile {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn validates_settings() {
        let tok = "123456:AAH-abcdefghijklmnopqrstuvwxyz_0";
        assert!(
            Notifier::from_env(&env(&[
                ("TELEGRAM_BOT_TOKEN", tok),
                ("TELEGRAM_CHAT_ID", "-100123")
            ]))
            .is_ok()
        );
        assert!(Notifier::from_env(&env(&[("TELEGRAM_BOT_TOKEN", tok)])).is_err());
        assert!(
            Notifier::from_env(&env(&[
                ("TELEGRAM_BOT_TOKEN", "x\"\nurl=evil"),
                ("TELEGRAM_CHAT_ID", "1")
            ]))
            .is_err()
        );
        assert!(
            Notifier::from_env(&env(&[
                ("TELEGRAM_BOT_TOKEN", tok),
                ("TELEGRAM_CHAT_ID", "1; rm -rf /")
            ]))
            .is_err()
        );
        assert!(
            Notifier::from_env(&env(&[(
                "WEBHOOK_URL",
                "https://hooks.slack.com/services/T/B/x"
            )]))
            .is_ok()
        );
        for bad in [
            "http://hooks.example.com/x",
            "https://user:pw@evil.com/",
            "https://a.com/x y",
            "file:///etc/passwd",
            "https://",
        ] {
            assert!(
                Notifier::from_env(&env(&[("WEBHOOK_URL", bad)])).is_err(),
                "{bad}"
            );
        }
        assert!(Notifier::from_env(&env(&[])).is_ok());
    }
}
