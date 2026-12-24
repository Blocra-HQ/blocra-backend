//! Project API keys.
//!
//! - **Secret keys** (`blc_sk_…`) are for a team's servers: they can send
//!   events and read and create reports.
//! - **Publishable keys** (`blc_pk_…`) go in browser embeds: read scopes only.
//!
//! A key is `blc_sk_` or `blc_pk_` plus 40 base32 characters (200 random
//! bits). It is shown once; the database keeps `sha256(pepper || key)` and the
//! first 12 characters for the list. Keys can expire and be revoked; a revoked
//! or expired key answers 401 like an unknown one.
//!
//! Requests authenticate with `Authorization: Bearer <key>`. Bearer requests
//! never use the session cookie, so they need no CSRF token, and a secret key
//! sent from a web page (a foreign `Origin`) is refused: it would be visible to
//! anyone who opens the page.
use actix_web::HttpRequest;
use sha2::{Digest, Sha256};

use crate::db::DbPool;
use crate::errors::AppError;

pub const SCOPES: [&str; 4] = ["events:write", "metrics:read", "reports:read", "reports:write"];
pub const READ_SCOPES: [&str; 2] = ["metrics:read", "reports:read"];
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const BODY_LEN: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Secret,
    Publishable,
}

impl KeyKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "secret" => Some(Self::Secret),
            "publishable" => Some(Self::Publishable),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Publishable => "publishable",
        }
    }
    fn prefix(self) -> &'static str {
        match self {
            Self::Secret => "blc_sk_",
            Self::Publishable => "blc_pk_",
        }
    }
}

/// The key that authenticated a request.
#[derive(Debug, Clone)]
pub struct ProjectKey {
    pub key_id: i64,
    pub project_id: i64,
    pub kind: KeyKind,
    pub scopes: Vec<String>,
}

impl ProjectKey {
    pub fn has(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }
}

/// A new random key of this kind.
pub fn generate(kind: KeyKind) -> String {
    // 3 v4 UUIDs = 366 random bits from the OS RNG; 40 base32 chars use 200.
    let mut bytes = Vec::with_capacity(48);
    for _ in 0..3 {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    // Take 5 bits per character from the version-free bytes.
    let random: Vec<u8> = bytes
        .iter()
        .enumerate()
        // byte 6 and 8 of each UUID carry fixed version/variant bits
        .filter(|(i, _)| !matches!(i % 16, 6 | 8))
        .map(|(_, b)| *b)
        .collect();
    let body: String = random.iter().take(BODY_LEN).map(|b| BASE32[(*b & 31) as usize] as char).collect();
    format!("{}{}", kind.prefix(), body)
}

/// Whether `token` looks like a BlocRA key, and which kind.
pub fn kind_of(token: &str) -> Option<KeyKind> {
    let (kind, body) = if let Some(b) = token.strip_prefix("blc_sk_") {
        (KeyKind::Secret, b)
    } else if let Some(b) = token.strip_prefix("blc_pk_") {
        (KeyKind::Publishable, b)
    } else {
        return None;
    };
    (body.len() == BODY_LEN && body.bytes().all(|c| BASE32.contains(&c))).then_some(kind)
}

/// What the database stores for a key.
pub fn hash(token: &str) -> String {
    let pepper = crate::utils::jwt::secret().unwrap_or_default();
    let digest = Sha256::new().chain_update(pepper.as_bytes()).chain_update(b"\x00api-key\x00").chain_update(token.as_bytes()).finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The part of the key shown in lists.
pub fn display_prefix(token: &str) -> String {
    token.chars().take(12).collect()
}

/// Checks requested scopes: known, non-empty, and read-only for publishable keys.
pub fn validate_scopes(kind: KeyKind, scopes: &[String]) -> Result<Vec<String>, AppError> {
    if scopes.is_empty() {
        return Err(AppError::BadRequest("Pick at least one scope".into()));
    }
    let mut out: Vec<String> = Vec::new();
    for s in scopes {
        let s = s.trim();
        if !SCOPES.contains(&s) {
            return Err(AppError::BadRequest(format!("Unknown scope {s:?}; use {}", SCOPES.join(", "))));
        }
        if kind == KeyKind::Publishable && !READ_SCOPES.contains(&s) {
            return Err(AppError::BadRequest(format!(
                "Publishable keys are visible in web pages, so they can only read ({}); use a secret key for {s}",
                READ_SCOPES.join(", ")
            )));
        }
        if !out.iter().any(|o| o == s) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

fn bearer(req: &HttpRequest) -> Option<String> {
    let h = req.headers().get(actix_web::http::header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = h.trim().split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string())
}

/// Whether the request came from a page on another site.
fn foreign_origin(req: &HttpRequest) -> bool {
    match req.headers().get("origin").and_then(|o| o.to_str().ok()) {
        None => false,
        Some(o) => {
            let o = o.trim_end_matches('/');
            !crate::auth::session::allowed_origins().iter().any(|a| a == o)
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Authenticates `Authorization: Bearer <key>` and checks `scope`.
/// 401 for a missing, malformed, unknown, revoked or expired key;
/// 403 for a key without the scope, or a secret key used from a web page.
pub async fn authenticate(req: &HttpRequest, pool: &DbPool, scope: &str) -> Result<ProjectKey, AppError> {
    let key = authenticate_any(req, pool).await?;
    if !key.has(scope) {
        return Err(AppError::Forbidden(format!("This API key lacks the {scope} scope")));
    }
    Ok(key)
}

/// Authenticates any valid key, whatever its scopes.
pub async fn authenticate_any(req: &HttpRequest, pool: &DbPool) -> Result<ProjectKey, AppError> {
    let token = bearer(req).ok_or_else(|| AppError::Unauthorized("Send your API key as Authorization: Bearer <key>".into()))?;
    let kind = kind_of(&token).ok_or_else(|| AppError::Unauthorized("Invalid API key".into()))?;
    /// id, project_id, scopes, expires_at, revoked_at
    type KeyRow = (i64, i64, String, Option<i64>, Option<i64>);
    let row: Option<KeyRow> = sqlx::query_as(
        "SELECT id, project_id, scopes, expires_at, revoked_at FROM api_keys WHERE key_hash = ? AND kind = ?",
    )
    .bind(hash(&token))
    .bind(kind.as_str())
    .fetch_optional(pool)
    .await?;
    let (key_id, project_id, scopes, expires_at, revoked_at) =
        row.ok_or_else(|| AppError::Unauthorized("Invalid API key".into()))?;
    if revoked_at.is_some() {
        return Err(AppError::Unauthorized("This API key was revoked".into()));
    }
    if expires_at.is_some_and(|e| e <= now()) {
        return Err(AppError::Unauthorized("This API key has expired".into()));
    }
    if kind == KeyKind::Secret && foreign_origin(req) {
        return Err(AppError::Forbidden(
            "Secret keys are for servers; this request came from a web page. Use a publishable key in the browser.".into(),
        ));
    }
    let key = ProjectKey { key_id, project_id, kind, scopes: scopes.split_whitespace().map(String::from).collect() };
    // At most one write per key per minute.
    let _ = sqlx::query("UPDATE api_keys SET last_used_at = ? WHERE id = ? AND (last_used_at IS NULL OR last_used_at < ?)")
        .bind(now())
        .bind(key_id)
        .bind(now() - 60)
        .execute(pool)
        .await;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_the_right_shape_and_are_unique() {
        let a = generate(KeyKind::Secret);
        let b = generate(KeyKind::Secret);
        let p = generate(KeyKind::Publishable);
        assert!(a.starts_with("blc_sk_") && a.len() == 7 + BODY_LEN, "{a}");
        assert!(p.starts_with("blc_pk_"));
        assert_ne!(a, b);
        assert_eq!(kind_of(&a), Some(KeyKind::Secret));
        assert_eq!(kind_of(&p), Some(KeyKind::Publishable));
        assert_eq!(kind_of("blc_sk_short"), None);
        assert_eq!(kind_of(&a.to_uppercase()), None);
        assert_eq!(kind_of("Bearer x"), None);
    }

    #[test]
    fn only_the_hash_is_kept() {
        let a = generate(KeyKind::Secret);
        let h = hash(&a);
        assert_eq!(h.len(), 64);
        assert!(!h.contains(&a[7..]));
        assert_eq!(h, hash(&a));
        assert_ne!(h, hash(&generate(KeyKind::Secret)));
        assert_eq!(display_prefix(&a).len(), 12);
    }

    #[test]
    fn scope_rules() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(validate_scopes(KeyKind::Secret, &s(&[])).is_err());
        assert!(validate_scopes(KeyKind::Secret, &s(&["events:write", "metrics:read"])).is_ok());
        assert!(validate_scopes(KeyKind::Secret, &s(&["admin"])).is_err());
        assert!(validate_scopes(KeyKind::Publishable, &s(&["metrics:read", "reports:read"])).is_ok());
        assert!(validate_scopes(KeyKind::Publishable, &s(&["events:write"])).is_err());
        assert!(validate_scopes(KeyKind::Publishable, &s(&["reports:write"])).is_err());
        assert_eq!(validate_scopes(KeyKind::Secret, &s(&["metrics:read", "metrics:read"])).unwrap().len(), 1);
    }
}
