//! The server secret and the signed-in user for a request.
//!
//! JWT_SECRET (name kept so existing deployments keep working) is now the
//! server's secret: it salts session-token hashes. BlocRA no longer issues
//! JWTs; sessions live in HttpOnly cookies (see `auth::session`).
use actix_web::HttpRequest;
use std::env;
use crate::errors::AppError;

/// Shortest JWT_SECRET accepted: it must be long and random.
pub const MIN_SECRET_LEN: usize = 32;

/// JWT_SECRET, or an error when it is unset or too short. There is no
/// fallback: a default secret in public source would let anyone mint tokens.
pub fn secret() -> Result<String, String> {
    match env::var("JWT_SECRET") {
        // Placeholder text copied from an example file is public, so it
        // can't be a signing key, however long it is.
        Ok(s) if looks_like_placeholder(&s) => Err("JWT_SECRET is placeholder text; generate one with: openssl rand -base64 32".into()),
        Ok(s) if s.len() >= MIN_SECRET_LEN => Ok(s),
        Ok(_) => Err(format!("JWT_SECRET must be at least {MIN_SECRET_LEN} characters")),
        Err(_) => Err("JWT_SECRET is not set (generate one with: openssl rand -base64 32)".into()),
    }
}

fn looks_like_placeholder(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    ["change", "your-", "your_", "example", "placeholder", "replace", "secret-key", "insecure"]
        .iter()
        .any(|w| lower.contains(w))
}

/// The signed-in user's id, from the session the session middleware
/// resolved for this request (see `auth::session`).
pub fn extract_user_id(req: &HttpRequest) -> Result<i64, AppError> {
    crate::auth::session::current(req)
        .map(|s| s.user_id)
        .ok_or_else(|| AppError::Unauthorized("Please sign in".to_string()))
}

#[cfg(test)]
mod secret_tests {
    use super::looks_like_placeholder;

    #[test]
    fn rejects_placeholder_secrets() {
        assert!(looks_like_placeholder("CHANGE_THIS_TO_A_RANDOM_SECRET_AT_LEAST_32_CHARS_LONG"));
        assert!(looks_like_placeholder("your-super-secret-jwt-key-change-in-production"));
        assert!(!looks_like_placeholder("q8Jx2mV0rT9sLwP4nZb7cK1yHf6dGa3e"));
    }
}
