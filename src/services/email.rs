//! Transactional email through Resend's HTTP API (https://resend.com).
//!
//! Configure with RESEND_API_KEY and EMAIL_FROM (a sender on a domain
//! verified with Resend, e.g. `BlocRA <reports@blocra.app>`). Without both,
//! sending answers 503 with a message saying what to set. Replies go to the
//! signed-in user who sent the report, never to BlocRA.

use base64::Engine;
use serde_json::{json, Value};

use crate::errors::AppError;

pub const MAX_RECIPIENTS: usize = 10;
/// Resend accepts up to 40 MB per email; reports stay well below that.
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

#[derive(Clone)]
pub struct Mailer {
    key: Option<String>,
    from: Option<String>,
    endpoint: String,
    client: reqwest::Client,
}

pub struct Message {
    pub to: Vec<String>,
    pub reply_to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    /// `(filename, bytes)`.
    pub attachment: Option<(String, Vec<u8>)>,
}

/// A plain address check: one `@`, a dot in the domain, no spaces or
/// angle brackets (so no display names or header tricks).
pub fn valid_address(a: &str) -> bool {
    let a = a.trim();
    let Some((user, domain)) = a.split_once('@') else { return false };
    !user.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && a.len() <= 254
        && !a.chars().any(|c| c.is_whitespace() || matches!(c, '<' | '>' | ',' | ';' | '"'))
        && a.matches('@').count() == 1
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

impl Mailer {
    pub fn from_env() -> Self {
        let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Self {
            key: get("RESEND_API_KEY"),
            from: get("EMAIL_FROM"),
            endpoint: get("RESEND_API_URL").unwrap_or_else(|| "https://api.resend.com/emails".into()),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap_or_default(),
        }
    }

    #[cfg(test)]
    pub fn unconfigured() -> Self {
        Self { key: None, from: None, endpoint: String::new(), client: reqwest::Client::new() }
    }

    /// A configured mailer that posts to `endpoint` (a local mock in tests).
    #[cfg(test)]
    pub fn for_test(endpoint: &str) -> Self {
        Self { key: Some("test-key".into()), from: Some("BlocRA <reports@example.com>".into()), endpoint: endpoint.into(), client: reqwest::Client::new() }
    }

    pub fn is_configured(&self) -> bool {
        self.key.is_some() && self.from.is_some()
    }

    pub fn not_configured_message() -> &'static str {
        "Email is not set up on this server: set RESEND_API_KEY and EMAIL_FROM (a sender on a domain verified with Resend). \
         You can still download the PDF or share a link."
    }

    /// The JSON body Resend expects.
    pub fn payload(&self, m: &Message) -> Result<Value, AppError> {
        if m.to.is_empty() || m.to.len() > MAX_RECIPIENTS {
            return Err(AppError::BadRequest(format!("Send to 1 to {MAX_RECIPIENTS} addresses")));
        }
        if let Some(bad) = m.to.iter().chain(std::iter::once(&m.reply_to)).find(|a| !valid_address(a)) {
            return Err(AppError::BadRequest(format!("\"{bad}\" is not an email address")));
        }
        let mut body = json!({
            "from": self.from.clone().unwrap_or_default(),
            "to": m.to,
            "reply_to": m.reply_to,
            "subject": m.subject,
            "text": m.text,
            "html": m.html,
        });
        if let Some((name, bytes)) = &m.attachment {
            if bytes.len() > MAX_ATTACHMENT_BYTES {
                return Err(AppError::BadRequest("The PDF is larger than 10 MB".into()));
            }
            body["attachments"] = json!([{
                "filename": name,
                "content": base64::engine::general_purpose::STANDARD.encode(bytes),
            }]);
        }
        Ok(body)
    }

    /// Sends; returns Resend's message id.
    pub async fn send(&self, m: &Message) -> Result<String, AppError> {
        let key = self.key.as_ref().filter(|_| self.is_configured()).ok_or_else(|| AppError::Internal("email not configured".into()))?;
        let body = self.payload(m)?;
        let resp = self
            .client
            .post(&self.endpoint)
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Internal(format!("Resend request failed: {e}")))?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            log::warn!("Resend refused an email: HTTP {status}: {}", v["message"].as_str().unwrap_or(""));
            return Err(AppError::BadRequest(format!(
                "The email provider refused the message ({}).",
                v["message"].as_str().unwrap_or("no reason given")
            )));
        }
        Ok(v["id"].as_str().unwrap_or_default().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg() -> Message {
        Message {
            to: vec!["tester@example.com".into()],
            reply_to: "tester@example.com".into(),
            subject: "Report".into(),
            text: "t".into(),
            html: "<p>t</p>".into(),
            attachment: Some(("r.pdf".into(), b"%PDF-1.7".to_vec())),
        }
    }

    #[test]
    fn unconfigured_says_so() {
        let m = Mailer::unconfigured();
        assert!(!m.is_configured());
        assert!(Mailer::not_configured_message().contains("RESEND_API_KEY"));
    }

    #[test]
    fn payload_shape_and_checks() {
        let m = Mailer { from: Some("BlocRA <r@example.com>".into()), ..Mailer::unconfigured() };
        let p = m.payload(&msg()).unwrap();
        assert_eq!(p["reply_to"], "tester@example.com");
        assert_eq!(p["attachments"][0]["filename"], "r.pdf");
        assert_eq!(p["attachments"][0]["content"], "JVBERi0xLjc=");
        let mut bad = msg();
        bad.to = vec!["Evil <x@y.com>".into()];
        assert!(m.payload(&bad).is_err());
        bad.to = (0..11).map(|i| format!("u{i}@example.com")).collect();
        assert!(m.payload(&bad).is_err());
        bad.to = vec![];
        assert!(m.payload(&bad).is_err());
    }

    #[test]
    fn addresses() {
        for ok in ["a@b.co", "first.last+tag@example.org"] {
            assert!(valid_address(ok), "{ok}");
        }
        for bad in ["", "a", "a@b", "@b.com", "a@@b.com", "a b@c.com", "a@b.com,c@d.com", "a@.com", "<a@b.com>"] {
            assert!(!valid_address(bad), "{bad}");
        }
        assert_eq!(escape_html("<b>&'\""), "&lt;b&gt;&amp;&#39;&quot;");
    }
}
