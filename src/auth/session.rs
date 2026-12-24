//! Server-side sessions in HttpOnly cookies, with CSRF protection.
//!
//! - The session token is 244 random bits in an `HttpOnly; SameSite=Lax`
//!   cookie (`__Host-` prefixed and `Secure` over HTTPS). The database stores
//!   only `sha256(pepper || token)`, so a leaked database can't sign anyone in.
//! - Every session has its own CSRF token. The frontend reads it from the
//!   readable `blocra_csrf` cookie and sends it as `X-CSRF-Token` on every
//!   POST, PUT, PATCH and DELETE. Requests with a session but no matching
//!   token are refused (403), as are unsafe requests from foreign origins.
//! - Logout revokes the session row, so a copied cookie stops working.
//!
//! The middleware resolves the cookie once per request and puts a
//! [`SessionUser`] in the request extensions, which
//! `utils::jwt::extract_user_id` reads.
use std::future::{ready, Ready};
use std::rc::Rc;

use actix_web::body::EitherBody;
use actix_web::cookie_0_18::{time::Duration as CookieDuration, Cookie, SameSite};
use actix_web::dev::{forward_ready, Service, ServiceRequest, ServiceResponse, Transform};
use actix_web::http::Method;
use actix_web::{web, Error, HttpMessage, HttpRequest, HttpResponse, HttpResponseBuilder};
use futures_util::future::LocalBoxFuture;
use sha2::{Digest, Sha256};

use crate::db::DbPool;
use crate::errors::AppError;

/// Sessions last 30 days from sign-in.
pub const SESSION_DAYS: i64 = 30;
pub const CSRF_COOKIE: &str = "blocra_csrf";
pub const CSRF_HEADER: &str = "x-csrf-token";

/// The signed-in person for this request.
#[derive(Debug, Clone)]
pub struct SessionUser {
    pub user_id: i64,
    pub session_id: String,
    pub csrf: String,
}

/// The site's public origin, e.g. `https://blocra.app` (no trailing slash).
pub fn public_url() -> String {
    std::env::var("PUBLIC_URL")
        .ok()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "http://localhost:8080".to_string())
}

/// Cookies are `Secure` whenever the site is served over HTTPS.
pub fn secure_cookies() -> bool {
    match std::env::var("COOKIE_SECURE").ok().as_deref() {
        Some("true") | Some("1") => true,
        Some("false") | Some("0") => false,
        _ => public_url().starts_with("https://"),
    }
}

/// `__Host-` cookies must be Secure, host-only and on `/`, which browsers
/// enforce; over plain HTTP (local development) a plain name is used.
pub fn session_cookie_name() -> &'static str {
    if secure_cookies() {
        "__Host-blocra_session"
    } else {
        "blocra_session"
    }
}

/// 64 hex characters from two random v4 UUIDs (244 random bits).
pub fn random_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn pepper() -> String {
    crate::utils::jwt::secret().unwrap_or_default()
}

/// What the database stores instead of the token.
pub fn hash_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(pepper().as_bytes());
    h.update(b":");
    h.update(token.as_bytes());
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Constant-time string comparison for secrets.
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Starts a session; returns the cookie token and the CSRF token.
pub async fn create(pool: &DbPool, user_id: i64) -> Result<(String, String), AppError> {
    let token = random_token();
    let csrf = random_token();
    let t = now();
    sqlx::query("INSERT INTO sessions (id, user_id, csrf, created_at, expires_at, last_seen_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(hash_token(&token))
        .bind(user_id)
        .bind(&csrf)
        .bind(t)
        .bind(t + SESSION_DAYS * 86_400)
        .bind(t)
        .execute(pool)
        .await?;
    // Housekeeping: forget long-expired and revoked sessions.
    let _ = sqlx::query("DELETE FROM sessions WHERE expires_at < ? OR (revoked_at IS NOT NULL AND revoked_at < ?)")
        .bind(t - 86_400)
        .bind(t - 86_400)
        .execute(pool)
        .await;
    Ok((token, csrf))
}

pub async fn revoke(pool: &DbPool, session_id: &str) -> Result<(), AppError> {
    sqlx::query("UPDATE sessions SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
        .bind(now())
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub fn set_cookies(res: &mut HttpResponseBuilder, token: &str, csrf: &str) {
    let secure = secure_cookies();
    let max_age = CookieDuration::days(SESSION_DAYS);
    res.cookie_0_18(
        Cookie::build((session_cookie_name(), token.to_string()))
            .path("/")
            .http_only(true)
            .secure(secure)
            .same_site(SameSite::Lax)
            .max_age(max_age)
            .build(),
    );
    // Readable by the page (same origin) so it can send X-CSRF-Token.
    res.cookie_0_18(
        Cookie::build((CSRF_COOKIE, csrf.to_string()))
            .path("/")
            .http_only(false)
            .secure(secure)
            .same_site(SameSite::Strict)
            .max_age(max_age)
            .build(),
    );
}

pub fn clear_cookies(res: &mut HttpResponseBuilder) {
    for (name, http_only) in [(session_cookie_name(), true), (CSRF_COOKIE, false)] {
        let mut c = Cookie::build((name, "")).path("/").http_only(http_only).secure(secure_cookies()).build();
        c.make_removal();
        res.cookie_0_18(c);
    }
}

pub fn current(req: &HttpRequest) -> Option<SessionUser> {
    req.extensions().get::<SessionUser>().cloned()
}

async fn lookup(pool: &DbPool, token: &str) -> Option<SessionUser> {
    let id = hash_token(token);
    let row: Option<(i64, String, i64)> = sqlx::query_as(
        "SELECT s.user_id, s.csrf, s.last_seen_at FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.id = ? AND s.revoked_at IS NULL AND s.expires_at > ?",
    )
    .bind(&id)
    .bind(now())
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (user_id, csrf, last_seen) = row?;
    if now() - last_seen > 300 {
        let _ = sqlx::query("UPDATE sessions SET last_seen_at = ? WHERE id = ?").bind(now()).bind(&id).execute(pool).await;
    }
    Some(SessionUser { user_id, session_id: id, csrf })
}

/// Origins allowed to make state-changing requests: the site itself and
/// any listed in CORS_ORIGIN.
pub fn allowed_origins() -> Vec<String> {
    let mut v = vec![public_url()];
    if let Ok(list) = std::env::var("CORS_ORIGIN") {
        v.extend(list.split(',').map(|o| o.trim().trim_end_matches('/').to_string()).filter(|o| !o.is_empty() && o != "*"));
    }
    v
}

fn is_unsafe(m: &Method) -> bool {
    !matches!(*m, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn forbid(msg: &str) -> HttpResponse {
    HttpResponse::Forbidden().json(serde_json::json!({ "success": false, "message": msg }))
}

pub struct SessionMiddleware;

impl<S, B> Transform<S, ServiceRequest> for SessionMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Transform = SessionService<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(SessionService { service: Rc::new(service) }))
    }
}

pub struct SessionService<S> {
    service: Rc<S>,
}

impl<S, B> Service<ServiceRequest> for SessionService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let service = self.service.clone();
        Box::pin(async move {
            let unsafe_method = is_unsafe(req.method());

            // A state-changing request from another site is refused outright,
            // whether or not it carries a session.
            if unsafe_method {
                if let Some(origin) = req.headers().get("origin").and_then(|o| o.to_str().ok()) {
                    let origin = origin.trim_end_matches('/');
                    if !allowed_origins().iter().any(|a| a == origin) {
                        let res = req.into_response(forbid("Cross-site request refused"));
                        return Ok(res.map_into_right_body());
                    }
                }
            }

            // The public API (/api/v1) authenticates with API keys only: no
            // session cookie is read there, so no CSRF token is needed.
            let public_api = req.path().starts_with("/api/v1/");
            let token = req.cookie_0_18(session_cookie_name()).map(|c| c.value().to_string()).filter(|_| !public_api);
            if let (Some(token), Some(pool)) = (token, req.app_data::<web::Data<DbPool>>().cloned()) {
                if let Some(user) = lookup(&pool, &token).await {
                    if unsafe_method {
                        let sent = req.headers().get(CSRF_HEADER).and_then(|h| h.to_str().ok()).unwrap_or("");
                        if !same(sent, &user.csrf) {
                            let res = req.into_response(forbid("Missing or invalid CSRF token. Reload the page and try again."));
                            return Ok(res.map_into_right_body());
                        }
                    }
                    req.extensions_mut().insert(user);
                }
            }
            service.call(req).await.map(|r| r.map_into_left_body())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_long_random_and_hashed() {
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert_ne!(hash_token(&a), a);
        assert_eq!(hash_token(&a), hash_token(&a));
    }

    #[test]
    fn constant_time_compare() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
        assert!(!same("", "x"));
    }
}
