//! Per-IP fixed-window rate limiting, with tighter buckets for costly routes.
//!
//! | Bucket | Routes | Default per 15 min |
//! |---|---|---|
//! | auth | /api/auth/{provider}/start, /callback, /auth/wallet/* | 30 (RATE_LIMIT_AUTH) |
//! | ai | /api/ai/* | 60 (RATE_LIMIT_AI) |
//! | query | /api/sql/*, /api/query/* | 300 (RATE_LIMIT_QUERY) |
//! | general | everything else | 1000 (RATE_LIMIT_MAX_REQUESTS) |
//!
//! The window is RATE_LIMIT_WINDOW_SECS (default 900). Over the limit,
//! requests get 429 with Retry-After; every response carries
//! RateLimit-Limit / -Remaining / -Reset. /api/health is never limited.
//!
//! Behind one reverse proxy (Render, nginx) set TRUST_PROXY=1: the client IP
//! is then the *rightmost* X-Forwarded-For entry, the one the proxy itself
//! appended. Entries to its left come from the client and can be forged, so
//! they are never used. Without TRUST_PROXY the socket address is used.

use actix_web::{
    body::EitherBody,
    dev::{forward_ready, Service, ServiceRequest, ServiceResponse, Transform},
    http::header::{HeaderName, HeaderValue},
    Error, HttpResponse,
};
use std::collections::HashMap;
use std::future::{ready, Future, Ready};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Fixed-window counter per client key. Pure apart from the clock passed in,
/// so it can be tested directly.
pub struct FixedWindow {
    pub max: u32,
    pub window_secs: u64,
    counts: HashMap<String, (u64, u32)>, // key -> (window start, count)
    last_sweep: u64,
}

/// Outcome of one request: allowed with this many left, or refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Allowed { remaining: u32, reset_in: u64 },
    Limited { retry_after: u64 },
}

impl FixedWindow {
    pub fn new(max: u32, window_secs: u64) -> Self {
        Self { max: max.max(1), window_secs: window_secs.max(1), counts: HashMap::new(), last_sweep: 0 }
    }

    pub fn check(&mut self, key: &str, now: u64) -> Decision {
        // Drop finished windows now and then so idle IPs don't pile up.
        if now.saturating_sub(self.last_sweep) >= self.window_secs {
            let window = self.window_secs;
            self.counts.retain(|_, (start, _)| now < *start + window);
            self.last_sweep = now;
        }
        let entry = self.counts.entry(key.to_string()).or_insert((now, 0));
        if now >= entry.0 + self.window_secs {
            *entry = (now, 0);
        }
        let reset_in = entry.0 + self.window_secs - now;
        if entry.1 >= self.max {
            return Decision::Limited { retry_after: reset_in };
        }
        entry.1 += 1;
        Decision::Allowed { remaining: self.max - entry.1, reset_in }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bucket {
    Auth,
    Ai,
    Query,
    General,
}

pub fn bucket_for(path: &str) -> Bucket {
    let auth_flow = path.starts_with("/api/auth/")
        && (path.ends_with("/start") || path.ends_with("/callback") || path.starts_with("/api/auth/wallet/"));
    // Sending email is the costliest thing a visitor can trigger: keep it in
    // the strict bucket with sign-in.
    let sends_email = path.ends_with("/email") && (path.starts_with("/api/reports/") || path.starts_with("/api/proof-reports/"));
    if auth_flow || sends_email {
        Bucket::Auth
    } else if path.starts_with("/api/ai/") || path == "/api/ai" {
        Bucket::Ai
    } else if path.starts_with("/api/sql/") || path.starts_with("/api/query/") {
        Bucket::Query
    } else {
        Bucket::General
    }
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn limiter(bucket: Bucket) -> &'static Mutex<FixedWindow> {
    static AUTH: OnceLock<Mutex<FixedWindow>> = OnceLock::new();
    static AI: OnceLock<Mutex<FixedWindow>> = OnceLock::new();
    static QUERY: OnceLock<Mutex<FixedWindow>> = OnceLock::new();
    static GENERAL: OnceLock<Mutex<FixedWindow>> = OnceLock::new();
    let (cell, key, default) = match bucket {
        Bucket::Auth => (&AUTH, "RATE_LIMIT_AUTH", 30),
        Bucket::Ai => (&AI, "RATE_LIMIT_AI", 60),
        Bucket::Query => (&QUERY, "RATE_LIMIT_QUERY", 300),
        Bucket::General => (&GENERAL, "RATE_LIMIT_MAX_REQUESTS", 1000),
    };
    cell.get_or_init(|| Mutex::new(FixedWindow::new(env_u64(key, default) as u32, env_u64("RATE_LIMIT_WINDOW_SECS", 900))))
}

/// The client address: the rightmost X-Forwarded-For hop when a trusted
/// proxy sits in front, else the socket peer.
pub fn client_ip(forwarded_for: Option<&str>, peer: Option<&str>, trust_proxy: bool) -> String {
    if trust_proxy {
        if let Some(last) = forwarded_for.and_then(|h| h.rsplit(',').map(str::trim).find(|s| !s.is_empty())) {
            return last.to_string();
        }
    }
    peer.map(|p| p.rsplit_once(':').map(|(ip, _)| ip).unwrap_or(p).to_string()).unwrap_or_else(|| "unknown".into())
}

fn client_key(req: &ServiceRequest) -> String {
    let trust_proxy = std::env::var("TRUST_PROXY").map(|v| v == "1" || v == "true").unwrap_or(false);
    let xff = req.headers().get("x-forwarded-for").and_then(|h| h.to_str().ok());
    let peer = req.peer_addr().map(|a| a.ip().to_string());
    client_ip(xff, peer.as_deref(), trust_proxy)
}

pub struct RateLimitMiddleware;

impl<S, B> Transform<S, ServiceRequest> for RateLimitMiddleware
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = RateLimitMiddlewareService<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(RateLimitMiddlewareService { service }))
    }
}

pub struct RateLimitMiddlewareService<S> {
    service: S,
}

fn set_header<B>(res: &mut ServiceResponse<B>, name: &'static str, value: u64) {
    if let Ok(v) = HeaderValue::from_str(&value.to_string()) {
        res.headers_mut().insert(HeaderName::from_static(name), v);
    }
}

impl<S, B> Service<ServiceRequest> for RateLimitMiddlewareService<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>>>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        if req.path() == "/api/health" {
            let fut = self.service.call(req);
            return Box::pin(async move { Ok(fut.await?.map_into_left_body()) });
        }

        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let key = client_key(&req);
        let (decision, max) = {
            let mut l = limiter(bucket_for(req.path())).lock().unwrap_or_else(|p| p.into_inner());
            (l.check(&key, now), l.max)
        };

        match decision {
            Decision::Limited { retry_after } => {
                let response = HttpResponse::TooManyRequests()
                    .insert_header(("Retry-After", retry_after.to_string()))
                    .json(serde_json::json!({
                        "success": false,
                        "message": "Too many requests, please try again later"
                    }));
                let mut res = req.into_response(response).map_into_right_body();
                set_header(&mut res, "ratelimit-limit", max as u64);
                set_header(&mut res, "ratelimit-remaining", 0);
                set_header(&mut res, "ratelimit-reset", retry_after);
                Box::pin(async move { Ok(res) })
            }
            Decision::Allowed { remaining, reset_in } => {
                let fut = self.service.call(req);
                Box::pin(async move {
                    let mut res = fut.await?.map_into_left_body();
                    set_header(&mut res, "ratelimit-limit", max as u64);
                    set_header(&mut res, "ratelimit-remaining", remaining as u64);
                    set_header(&mut res, "ratelimit-reset", reset_in);
                    Ok(res)
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_per_key_and_resets_after_the_window() {
        let mut w = FixedWindow::new(2, 60);
        assert_eq!(w.check("a", 1000), Decision::Allowed { remaining: 1, reset_in: 60 });
        assert_eq!(w.check("a", 1010), Decision::Allowed { remaining: 0, reset_in: 50 });
        assert_eq!(w.check("a", 1020), Decision::Limited { retry_after: 40 });
        // Another client has its own budget.
        assert_eq!(w.check("b", 1020), Decision::Allowed { remaining: 1, reset_in: 60 });
        // A new window starts once the old one ends.
        assert_eq!(w.check("a", 1060), Decision::Allowed { remaining: 1, reset_in: 60 });
    }

    #[test]
    fn forged_forwarded_for_entries_are_ignored() {
        // The client sent "1.1.1.1"; the proxy appended the real address.
        assert_eq!(client_ip(Some("1.1.1.1, 203.0.113.9"), Some("10.0.0.2"), true), "203.0.113.9");
        assert_eq!(client_ip(Some("1.1.1.1"), Some("10.0.0.2"), false), "10.0.0.2");
        assert_eq!(client_ip(None, Some("10.0.0.2"), true), "10.0.0.2");
    }

    #[test]
    fn costly_routes_get_their_own_buckets() {
        assert_eq!(bucket_for("/api/auth/google/start"), Bucket::Auth);
        assert_eq!(bucket_for("/api/auth/github/callback"), Bucket::Auth);
        assert_eq!(bucket_for("/api/auth/wallet/verify"), Bucket::Auth);
        assert_eq!(bucket_for("/api/auth/me"), Bucket::General);
        assert_eq!(bucket_for("/api/ai/analyze"), Bucket::Ai);
        assert_eq!(bucket_for("/api/sql/run"), Bucket::Query);
        assert_eq!(bucket_for("/api/dashboards/stats"), Bucket::General);
    }

    #[test]
    fn sweeps_idle_clients() {
        let mut w = FixedWindow::new(5, 10);
        for i in 0..100 {
            w.check(&format!("ip{i}"), 0);
        }
        w.check("late", 100);
        assert_eq!(w.counts.len(), 1);
    }
}
