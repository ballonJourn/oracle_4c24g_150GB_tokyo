//! Server notifications (fork): replaces the desktop notification, which needs D-Bus and a
//! desktop session and pulled in `zbus` (RUSTSEC-2026-0724) plus unmaintained crates.
//!
//! Settings come from a KEY=value file that must be `chmod 600` (it holds a bot token):
//!   TELEGRAM_BOT_TOKEN=123456:ABC...   TELEGRAM_CHAT_ID=123456789
//!   WEBHOOK_URL=https://hooks.slack.com/...    (JSON {"text": ..., "content": ...})
//!   MAIL_FROM=you@163.com  MAIL_TO=a@x.com,b@y.com  SMTP_PASS=<authorization code>
//!   [SMTP_USER=...] [SMTP_URL=smtps://smtp.163.com:465]  (implicit TLS; 163/126/qq/gmail/
//!   outlook defaults)  - sent with the system `curl`, credentials in a temp 0600 file, never
//!   on a command line (other users can read /proc/*/cmdline).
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
    mail: Option<Mail>,
}

#[derive(Clone)]
struct Mail {
    url: String,
    user: String,
    pass: String,
    from: String,
    to: Vec<String>,
}

impl std::fmt::Debug for Mail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mail")
            .field("url", &self.url)
            .field("from", &self.from)
            .field("to", &self.to)
            .finish_non_exhaustive()
    }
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
        match (get("MAIL_FROM"), get("MAIL_TO"), get("SMTP_PASS")) {
            (None, None, None) => {}
            (Some(from), Some(to), Some(pass)) => {
                let usage = |m: &str| -> anyhow::Error { UsageError::new(m.to_owned()).into() };
                if !is_email(&from) {
                    return Err(usage("MAIL_FROM is not an e-mail address"));
                }
                let to: Vec<String> = to
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
                    .collect();
                if to.is_empty() || to.len() > 10 || !to.iter().all(|t| is_email(t)) {
                    return Err(usage(
                        "MAIL_TO must be 1-10 comma-separated e-mail addresses",
                    ));
                }
                let user = get("SMTP_USER").unwrap_or_else(|| from.clone());
                if !is_email(&user) && !is_plain_token(&user) {
                    return Err(usage("SMTP_USER has unexpected characters"));
                }
                if !is_password(&pass) {
                    return Err(usage(
                        "SMTP_PASS must be 4-128 printable characters without spaces, quotes or backslashes",
                    ));
                }
                let url = match get("SMTP_URL") {
                    Some(url) => url,
                    None => default_smtp(&from).ok_or_else(|| {
                        usage("set SMTP_URL (smtps://host:port) for this mail provider")
                    })?,
                };
                if !is_smtp_url(&url) {
                    return Err(usage(
                        "SMTP_URL must be smtps://host:port (implicit TLS); plain smtp:// only to 127.0.0.1",
                    ));
                }
                n.mail = Some(Mail {
                    url,
                    user,
                    pass,
                    from,
                    to,
                });
            }
            _ => {
                return Err(UsageError::new(
                    "for e-mail set MAIL_FROM, MAIL_TO and SMTP_PASS together (or none of them)",
                )
                .into());
            }
        }
        Ok(n)
    }

    /// True if at least one channel is configured.
    pub fn is_configured(&self) -> bool {
        self.telegram.is_some() || self.webhook.is_some() || self.mail.is_some()
    }

    /// Send `message` to every configured channel. Never fails the caller; returns the
    /// channels that failed (for `notify-test`).
    pub fn send(&self, message: &str) -> Vec<String> {
        let mut failed = Vec::new();
        if !self.is_configured() {
            return failed;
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
            if !report("telegram", agent.post(&url).send_json(&body)) {
                failed.push("telegram".to_owned());
            }
        }
        if let Some(url) = &self.webhook {
            let body = serde_json::json!({ "text": text, "content": text });
            if !report("webhook", agent.post(url).send_json(&body)) {
                failed.push("webhook".to_owned());
            }
        }
        if let Some(mail) = &self.mail
            && let Err(e) = send_mail(mail, &host, message, &text)
        {
            eprintln!("e-mail notification failed: {}", clean(&e.to_string(), 300));
            failed.push("e-mail".to_owned());
        }
        failed
    }
}

/// RFC 5322 message, base64 body, UTF-8 subject; nothing from the network reaches a header
/// except through `clean` + base64.
fn mail_message(mail: &Mail, host: &str, subject: &str, body: &str) -> String {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    let subject = format!("=?UTF-8?B?{}?=", B64.encode(clean(subject, 120)));
    let body = B64.encode(body);
    let wrapped: Vec<&str> = body
        .as_bytes()
        .chunks(76)
        .map(|c| std::str::from_utf8(c).unwrap_or_default())
        .collect();
    let id = oci_arm_catcher_core::catcher::random_token();
    format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nDate: {date}\r\n\
         Message-ID: <{id}@{host}>\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{body}\r\n",
        from = mail.from,
        to = mail.to.join(", "),
        date = httpdate::fmt_http_date(std::time::SystemTime::now()),
        host = host.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-',
            ""
        ),
        body = wrapped.join("\r\n"),
    )
}

fn send_mail(mail: &Mail, host: &str, message: &str, text: &str) -> Result<()> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let subject = format!("[oci-arm-catcher] {}", clean(message, 80));
    let msg = mail_message(mail, host, &subject, text);

    // Credentials go into a private temp file read by curl's --config, never into argv.
    // All values were validated: no quotes, backslashes or whitespace can break the syntax.
    let mut cfg = tempfile::Builder::new().prefix(".oci-a1-mail").tempfile()?;
    writeln!(cfg, "user = \"{}:{}\"", mail.user, mail.pass)?;
    cfg.flush()?;

    let plain = mail.url.starts_with("smtp://");
    let mut cmd = Command::new("curl");
    cmd.args(["--silent", "--show-error", "--max-time", "30"])
        .args(["--proto", if plain { "=smtp" } else { "=smtps" }])
        .arg("--config")
        .arg(cfg.path())
        .args(["--url", &mail.url, "--mail-from", &mail.from]);
    if !plain {
        cmd.arg("--ssl-reqd");
    }
    for to in &mail.to {
        cmd.args(["--mail-rcpt", to]);
    }
    let mut child = cmd
        .args(["--upload-file", "-"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/local/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(msg.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "curl {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn default_smtp(from: &str) -> Option<String> {
    let domain = from.rsplit_once('@')?.1.to_ascii_lowercase();
    let host = match domain.as_str() {
        "163.com" => "smtp.163.com",
        "126.com" => "smtp.126.com",
        "yeah.net" => "smtp.yeah.net",
        "qq.com" | "foxmail.com" => "smtp.qq.com",
        "gmail.com" => "smtp.gmail.com",
        "outlook.com" | "hotmail.com" => "smtp-mail.outlook.com",
        _ => return None,
    };
    Some(format!("smtps://{host}:465"))
}

fn is_email(e: &str) -> bool {
    let Some((local, domain)) = e.rsplit_once('@') else {
        return false;
    };
    e.len() <= 254
        && !local.is_empty()
        && local.len() <= 64
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c))
        && domain.contains('.')
        && domain.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

fn is_plain_token(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 128
        && u.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c))
}

fn is_password(p: &str) -> bool {
    (4..=128).contains(&p.len())
        && p.chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
}

fn is_smtp_url(u: &str) -> bool {
    let (rest, plain) = match (u.strip_prefix("smtps://"), u.strip_prefix("smtp://")) {
        (Some(r), _) => (r, false),
        (_, Some(r)) => (r, true),
        _ => return false,
    };
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-');
    let port_ok = !port.is_empty() && port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit());
    host_ok && port_ok && (!plain || host == "127.0.0.1" || host == "localhost")
}

/// Only the status or a generic word: ureq errors can contain the URL, which carries the token.
fn report(channel: &str, result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> bool {
    match result {
        Ok(_) => true,
        Err(ureq::Error::StatusCode(code)) => {
            eprintln!("{channel} notification failed: HTTP {code}");
            false
        }
        Err(_) => {
            eprintln!("{channel} notification failed: network error");
            false
        }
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

    #[test]
    fn validates_mail_settings() {
        let ok = [
            ("MAIL_FROM", "a.b@163.com"),
            ("MAIL_TO", "x@163.com, y@qq.com"),
            ("SMTP_PASS", "ABCDEFGH12345678"),
        ];
        let n = Notifier::from_env(&env(&ok)).unwrap();
        let m = n.mail.as_ref().unwrap();
        assert_eq!(m.url, "smtps://smtp.163.com:465");
        assert_eq!(m.user, "a.b@163.com");
        assert_eq!(m.to, ["x@163.com", "y@qq.com"]);
        assert!(
            !format!("{n:?}").contains("ABCDEFGH"),
            "password must not appear in Debug"
        );

        for (k, v) in [
            ("MAIL_FROM", "a@b"),
            ("MAIL_FROM", "a\r\nBcc: evil@x.com@163.com"),
            ("MAIL_TO", "x@163.com\r\nBcc: evil@x.com"),
            ("MAIL_TO", "-oProxyCommand=x@163.com,--upload-file@x.com"),
            ("SMTP_PASS", "has space"),
            ("SMTP_PASS", "quo\"te\"\nurl=x"),
            ("SMTP_PASS", "back\\slash"),
            ("SMTP_URL", "smtp://smtp.163.com:25"),
            ("SMTP_URL", "smtps://smtp.163.com:465/x"),
            ("SMTP_URL", "file:///etc/passwd"),
        ] {
            let mut e: Vec<(&str, &str)> = ok.to_vec();
            e.retain(|(key, _)| *key != k);
            e.push((k, v));
            assert!(Notifier::from_env(&env(&e)).is_err(), "{k}={v:?}");
        }
        assert!(
            Notifier::from_env(&env(&[("MAIL_FROM", "a@163.com")])).is_err(),
            "partial config"
        );
        assert!(
            Notifier::from_env(&env(&[
                ("MAIL_FROM", "a@corp.example"),
                ("MAIL_TO", "b@x.com"),
                ("SMTP_PASS", "abcd1234")
            ]))
            .is_err(),
            "unknown provider needs SMTP_URL"
        );
    }

    #[test]
    fn mail_headers_cannot_be_injected() {
        let n = Notifier::from_env(&env(&[
            ("MAIL_FROM", "a@163.com"),
            ("MAIL_TO", "b@163.com"),
            ("SMTP_PASS", "abcd1234"),
        ]))
        .unwrap();
        let msg = mail_message(
            n.mail.as_ref().unwrap(),
            "vm1",
            "hi\r\nBcc: evil@x.com",
            "body\r\n.\r\nRCPT TO:<evil>",
        );
        let headers = msg.split("\r\n\r\n").next().unwrap();
        assert!(!headers.to_lowercase().contains("bcc"), "{headers}");
        assert!(!msg.contains("RCPT"), "body is base64");
        assert!(headers.contains("Subject: =?UTF-8?B?"));
    }
}
