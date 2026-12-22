//! Sign-in with Google and GitHub: the OAuth 2.0 authorization-code flow
//! with PKCE (RFC 7636) and a one-time `state`, as RFC 9700 recommends.
//!
//! 1. `GET /api/auth/{provider}/start` stores a random `state` and PKCE
//!    verifier (10 minutes, single use) and redirects to the provider.
//! 2. The provider redirects to `/api/auth/{provider}/callback`. We consume
//!    the state, exchange the code server-side (client secret + verifier),
//!    read the profile, find or create the account, start a session and
//!    redirect back into the app.
//!
//! Account matching (prevents account pre-hijacking):
//! - an identity already linked to (provider, subject) signs that account in;
//! - "link" mode adds the identity to the signed-in account;
//! - otherwise a *verified* email may join an account whose email is also
//!   verified by a provider. An account holding the address unverified (a
//!   legacy password sign-up) loses the address instead of gaining access.
//!
//! Provider endpoints can be overridden (GOOGLE_AUTH_URL, ...) so tests run
//! against a mock OAuth server.
use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::auth::session;
use crate::db::DbPool;
use crate::errors::AppError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Google,
    GitHub,
}

impl Provider {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "google" => Some(Self::Google),
            "github" => Some(Self::GitHub),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::GitHub => "github",
        }
    }

    fn env(self, suffix: &str) -> Option<String> {
        let key = format!("{}_{}", self.id().to_uppercase(), suffix);
        std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    }

    fn client_id(self) -> Option<String> {
        self.env("CLIENT_ID")
    }

    fn client_secret(self) -> Option<String> {
        self.env("CLIENT_SECRET")
    }

    pub fn configured(self) -> bool {
        self.client_id().is_some() && self.client_secret().is_some()
    }

    fn auth_url(self) -> String {
        self.env("AUTH_URL").unwrap_or_else(|| match self {
            Self::Google => "https://accounts.google.com/o/oauth2/v2/auth".into(),
            Self::GitHub => "https://github.com/login/oauth/authorize".into(),
        })
    }

    fn token_url(self) -> String {
        self.env("TOKEN_URL").unwrap_or_else(|| match self {
            Self::Google => "https://oauth2.googleapis.com/token".into(),
            Self::GitHub => "https://github.com/login/oauth/access_token".into(),
        })
    }

    /// Google: the OIDC userinfo endpoint. GitHub: the REST API base.
    fn api_url(self) -> String {
        match self {
            Self::Google => self.env("USERINFO_URL").unwrap_or_else(|| "https://openidconnect.googleapis.com/v1/userinfo".into()),
            Self::GitHub => self.env("API_URL").unwrap_or_else(|| "https://api.github.com".into()),
        }
    }

    fn scope(self) -> &'static str {
        match self {
            Self::Google => "openid email profile",
            Self::GitHub => "read:user user:email",
        }
    }

    pub fn redirect_uri(self) -> String {
        format!("{}/api/auth/{}/callback", session::public_url(), self.id())
    }
}

/// Only same-site paths; anything else goes to the app's Overview.
pub fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n) if n.starts_with('/') && !n.starts_with("//") && !n.starts_with("/\\") && !n.starts_with("/api/") && n.len() <= 512 => n.to_string(),
        _ => "/app".to_string(),
    }
}

/// Where the visit came from, captured before sign-in.
#[derive(Debug, Default, Deserialize, serde::Serialize, Clone)]
pub struct Attribution {
    #[serde(rename = "ref")]
    pub referrer: Option<String>,
    pub utm_source: Option<String>,
    pub utm_medium: Option<String>,
    pub utm_campaign: Option<String>,
    pub landing: Option<String>,
}

impl Attribution {
    fn clean(mut self) -> Self {
        let cut = |v: Option<String>| v.map(|s| s.chars().take(200).collect::<String>()).filter(|s| !s.trim().is_empty());
        self.referrer = cut(self.referrer);
        self.utm_source = cut(self.utm_source);
        self.utm_medium = cut(self.utm_medium);
        self.utm_campaign = cut(self.utm_campaign);
        self.landing = cut(self.landing);
        self
    }
}

fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Step 1: the URL to send the browser to.
pub async fn start(pool: &DbPool, p: Provider, next: Option<&str>, link_user_id: Option<i64>, attribution: Attribution) -> Result<String, AppError> {
    let client_id = p.client_id().ok_or_else(|| AppError::BadRequest(format!("{} sign-in is not configured", p.id())))?;
    if !p.configured() {
        return Err(AppError::BadRequest(format!("{} sign-in is not configured", p.id())));
    }
    let state = session::random_token();
    let verifier = session::random_token();
    let _ = sqlx::query("DELETE FROM oauth_states WHERE expires_at < ?").bind(now()).execute(pool).await;
    sqlx::query("INSERT INTO oauth_states (state, provider, code_verifier, next_path, link_user_id, attribution, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(&state)
        .bind(p.id())
        .bind(&verifier)
        .bind(safe_next(next))
        .bind(link_user_id)
        .bind(serde_json::to_string(&attribution.clean()).ok())
        .bind(now() + 600)
        .execute(pool)
        .await?;
    let mut url = reqwest::Url::parse(&p.auth_url()).map_err(|e| AppError::Internal(format!("bad {} auth URL: {e}", p.id())))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &p.redirect_uri())
            .append_pair("response_type", "code")
            .append_pair("scope", p.scope())
            .append_pair("state", &state)
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256");
        if p == Provider::Google {
            q.append_pair("prompt", "select_account");
        }
        if p == Provider::GitHub {
            q.append_pair("allow_signup", "true");
        }
    }
    Ok(url.to_string())
}

/// A person as the provider describes them.
#[derive(Debug, Clone)]
pub struct Profile {
    pub subject: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub name: Option<String>,
    pub picture: Option<String>,
}

pub struct Completed {
    pub user_id: i64,
    pub next: String,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("BlocRA")
        .build()
        .unwrap_or_default()
}

async fn exchange(p: Provider, code: &str, verifier: &str) -> Result<String, AppError> {
    #[derive(Deserialize)]
    struct Token {
        access_token: Option<String>,
        error: Option<String>,
    }
    let res = http()
        .post(p.token_url())
        .header("Accept", "application/json")
        .form(&[
            ("client_id", p.client_id().unwrap_or_default()),
            ("client_secret", p.client_secret().unwrap_or_default()),
            ("code", code.to_string()),
            ("redirect_uri", p.redirect_uri()),
            ("grant_type", "authorization_code".to_string()),
            ("code_verifier", verifier.to_string()),
        ])
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("{} token exchange failed: {}", p.id(), e.without_url())))?;
    let status = res.status();
    let body: Token = res.json().await.map_err(|e| AppError::Internal(format!("{} token response unreadable: {}", p.id(), e.without_url())))?;
    match body.access_token {
        Some(t) if status.is_success() => Ok(t),
        _ => Err(AppError::Unauthorized(format!("{} refused the sign-in ({})", p.id(), body.error.unwrap_or_else(|| status.to_string())))),
    }
}

async fn profile(p: Provider, access_token: &str) -> Result<Profile, AppError> {
    let client = http();
    let get = |url: String| client.get(url).bearer_auth(access_token).header("Accept", "application/json").send();
    match p {
        Provider::Google => {
            #[derive(Deserialize)]
            struct G {
                sub: String,
                email: Option<String>,
                email_verified: Option<bool>,
                name: Option<String>,
                picture: Option<String>,
            }
            let g: G = get(p.api_url())
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| AppError::Internal(format!("google userinfo failed: {}", e.without_url())))?
                .json()
                .await
                .map_err(|e| AppError::Internal(format!("google userinfo unreadable: {}", e.without_url())))?;
            Ok(Profile { subject: g.sub, email: g.email.map(|e| e.to_lowercase()), email_verified: g.email_verified.unwrap_or(false), name: g.name, picture: g.picture })
        }
        Provider::GitHub => {
            #[derive(Deserialize)]
            struct U {
                id: i64,
                login: String,
                name: Option<String>,
                avatar_url: Option<String>,
            }
            #[derive(Deserialize)]
            struct E {
                email: String,
                primary: bool,
                verified: bool,
            }
            let base = p.api_url();
            let u: U = get(format!("{base}/user"))
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| AppError::Internal(format!("github user failed: {}", e.without_url())))?
                .json()
                .await
                .map_err(|e| AppError::Internal(format!("github user unreadable: {}", e.without_url())))?;
            let emails: Vec<E> = match get(format!("{base}/user/emails")).await.and_then(|r| r.error_for_status()) {
                Ok(r) => r.json().await.unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            // The primary verified address, else any verified one.
            let pick = emails.iter().find(|e| e.primary && e.verified).or_else(|| emails.iter().find(|e| e.verified));
            Ok(Profile {
                subject: u.id.to_string(),
                email: pick.map(|e| e.email.to_lowercase()),
                email_verified: pick.is_some(),
                name: u.name.or(Some(u.login)),
                picture: u.avatar_url,
            })
        }
    }
}

fn admin_emails() -> Vec<String> {
    std::env::var("ADMIN_EMAILS")
        .unwrap_or_default()
        .split(',')
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty())
        .collect()
}

/// Step 2: finish the sign-in. Returns the account and where to go next.
pub async fn complete(pool: &DbPool, p: Provider, code: &str, state: &str) -> Result<Completed, AppError> {
    // Single use: the row is deleted as it is read.
    type StateRow = (String, String, String, Option<i64>, Option<String>, i64);
    let row: Option<StateRow> = sqlx::query_as(
        "DELETE FROM oauth_states WHERE state = ? RETURNING provider, code_verifier, next_path, link_user_id, attribution, expires_at",
    )
    .bind(state)
    .fetch_optional(pool)
    .await?;
    let (provider, verifier, next, link_user_id, attribution, expires_at) =
        row.ok_or_else(|| AppError::Unauthorized("This sign-in link has expired. Please try again.".into()))?;
    if provider != p.id() || expires_at < now() {
        return Err(AppError::Unauthorized("This sign-in link has expired. Please try again.".into()));
    }
    let token = exchange(p, code, &verifier).await?;
    let prof = profile(p, &token).await?;
    let attribution: Attribution = attribution.and_then(|a| serde_json::from_str(&a).ok()).unwrap_or_default();
    let user_id = resolve(pool, p, &prof, link_user_id, &attribution).await?;
    Ok(Completed { user_id, next })
}

/// Finds or creates the account for a provider profile (see module docs).
pub async fn resolve(pool: &DbPool, p: Provider, prof: &Profile, link_user_id: Option<i64>, attr: &Attribution) -> Result<i64, AppError> {
    let t = now();
    let existing: Option<(i64,)> = sqlx::query_as("SELECT user_id FROM user_identities WHERE provider = ? AND subject = ?")
        .bind(p.id())
        .bind(&prof.subject)
        .fetch_optional(pool)
        .await?;
    let verified_email = if prof.email_verified { prof.email.clone() } else { None };

    let user_id = match (existing, link_user_id) {
        (Some((owner,)), Some(linker)) if owner != linker => {
            return Err(AppError::Forbidden(format!("That {} account is already linked to another BlocRA account.", p.id())));
        }
        (Some((owner,)), _) => owner,
        (None, Some(linker)) => {
            insert_identity(pool, linker, p, prof).await?;
            linker
        }
        (None, None) => {
            let mut target: Option<i64> = None;
            if let Some(email) = &verified_email {
                let holder: Option<(i64, i64)> = sqlx::query_as("SELECT id, email_verified FROM users WHERE email = ?").bind(email).fetch_optional(pool).await?;
                match holder {
                    // Both sides proven by a provider: the same person.
                    Some((id, 1)) => target = Some(id),
                    // Held unverified: the address is released, not trusted.
                    Some((id, _)) => {
                        sqlx::query("UPDATE users SET email = NULL WHERE id = ?").bind(id).execute(pool).await?;
                        log::warn!("released unverified email from user {id} on verified {} sign-in", p.id());
                    }
                    None => {}
                }
            }
            let id = match target {
                Some(id) => id,
                None => {
                    let res = sqlx::query(
                        "INSERT INTO users (email, email_verified, username, profile_picture, role, referrer, utm_source, utm_medium, utm_campaign, landing_path, created_at, updated_at)
                         VALUES (?, ?, ?, ?, 'user', ?, ?, ?, ?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
                    )
                    .bind(&verified_email)
                    .bind(verified_email.is_some() as i64)
                    .bind(prof.name.as_deref().map(|n| n.chars().take(80).collect::<String>()))
                    .bind(&prof.picture)
                    .bind(&attr.referrer)
                    .bind(&attr.utm_source)
                    .bind(&attr.utm_medium)
                    .bind(&attr.utm_campaign)
                    .bind(&attr.landing)
                    .execute(pool)
                    .await?;
                    res.last_insert_rowid()
                }
            };
            insert_identity(pool, id, p, prof).await?;
            id
        }
    };

    // Keep the provider's verified email on accounts that had none.
    if let Some(email) = &verified_email {
        let _ = sqlx::query("UPDATE users SET email = ?, email_verified = 1 WHERE id = ? AND email IS NULL AND NOT EXISTS (SELECT 1 FROM users WHERE email = ?)")
            .bind(email)
            .bind(user_id)
            .bind(email)
            .execute(pool)
            .await;
        if admin_emails().contains(email) {
            sqlx::query("UPDATE users SET role = 'admin' WHERE id = ?").bind(user_id).execute(pool).await?;
        }
    }
    let _ = t;
    Ok(user_id)
}

async fn insert_identity(pool: &DbPool, user_id: i64, p: Provider, prof: &Profile) -> Result<(), AppError> {
    sqlx::query("INSERT INTO user_identities (user_id, provider, subject, email, email_verified, display_name, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(user_id)
        .bind(p.id())
        .bind(&prof.subject)
        .bind(&prof.email)
        .bind(prof.email_verified as i64)
        .bind(&prof.name)
        .bind(now())
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn pool() -> DbPool {
        std::env::set_var("JWT_SECRET", "test-secret-0123456789abcdef0123456789"); // gitleaks:allow (test-only value)
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        pool
    }

    fn prof(sub: &str, email: Option<&str>, verified: bool) -> Profile {
        Profile { subject: sub.into(), email: email.map(Into::into), email_verified: verified, name: Some("Ada".into()), picture: None }
    }

    #[test]
    fn pkce_matches_rfc7636_example() {
        assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn next_must_be_a_local_path() {
        assert_eq!(safe_next(Some("/app/reports?x=1")), "/app/reports?x=1");
        for bad in ["https://evil.example", "//evil.example", "/\\evil", "/api/auth/logout", "app"] {
            assert_eq!(safe_next(Some(bad)), "/app", "{bad}");
        }
        assert_eq!(safe_next(None), "/app");
    }

    #[actix_web::test]
    async fn same_identity_signs_into_the_same_account() {
        let pool = pool().await;
        let a = resolve(&pool, Provider::GitHub, &prof("1", Some("a@x.io"), true), None, &Attribution::default()).await.unwrap();
        let b = resolve(&pool, Provider::GitHub, &prof("1", Some("a@x.io"), true), None, &Attribution::default()).await.unwrap();
        assert_eq!(a, b);
    }

    #[actix_web::test]
    async fn verified_emails_join_verified_accounts() {
        let pool = pool().await;
        let a = resolve(&pool, Provider::Google, &prof("g1", Some("a@x.io"), true), None, &Attribution::default()).await.unwrap();
        let b = resolve(&pool, Provider::GitHub, &prof("h1", Some("a@x.io"), true), None, &Attribution::default()).await.unwrap();
        assert_eq!(a, b);
    }

    #[actix_web::test]
    async fn unverified_emails_never_join() {
        let pool = pool().await;
        let a = resolve(&pool, Provider::Google, &prof("g1", Some("a@x.io"), true), None, &Attribution::default()).await.unwrap();
        let b = resolve(&pool, Provider::GitHub, &prof("h1", Some("a@x.io"), false), None, &Attribution::default()).await.unwrap();
        assert_ne!(a, b);
    }

    #[actix_web::test]
    async fn pre_registered_unverified_address_is_released_not_taken_over() {
        let pool = pool().await;
        // An attacker registered the victim's address with a password, unverified.
        sqlx::query("INSERT INTO users (email, password_hash, role) VALUES ('v@x.io', 'x', 'user')").execute(&pool).await.unwrap();
        let (attacker,): (i64,) = sqlx::query_as("SELECT id FROM users WHERE email = 'v@x.io'").fetch_one(&pool).await.unwrap();
        let victim = resolve(&pool, Provider::Google, &prof("g9", Some("v@x.io"), true), None, &Attribution::default()).await.unwrap();
        assert_ne!(victim, attacker);
        let (email,): (Option<String>,) = sqlx::query_as("SELECT email FROM users WHERE id = ?").bind(attacker).fetch_one(&pool).await.unwrap();
        assert_eq!(email, None);
        let (email,): (Option<String>,) = sqlx::query_as("SELECT email FROM users WHERE id = ?").bind(victim).fetch_one(&pool).await.unwrap();
        assert_eq!(email.as_deref(), Some("v@x.io"));
    }

    #[actix_web::test]
    async fn linking_adds_to_the_signed_in_account_and_refuses_others() {
        let pool = pool().await;
        let a = resolve(&pool, Provider::Google, &prof("g1", Some("a@x.io"), true), None, &Attribution::default()).await.unwrap();
        let linked = resolve(&pool, Provider::GitHub, &prof("h1", None, false), Some(a), &Attribution::default()).await.unwrap();
        assert_eq!(linked, a);
        let other = resolve(&pool, Provider::Google, &prof("g2", Some("b@x.io"), true), None, &Attribution::default()).await.unwrap();
        assert!(resolve(&pool, Provider::GitHub, &prof("h1", None, false), Some(other), &Attribution::default()).await.is_err());
    }

    #[actix_web::test]
    async fn admin_role_comes_from_the_allowlist() {
        let pool = pool().await;
        std::env::set_var("ADMIN_EMAILS", "boss@x.io");
        let id = resolve(&pool, Provider::Google, &prof("g1", Some("boss@x.io"), true), None, &Attribution::default()).await.unwrap();
        let (role,): (String,) = sqlx::query_as("SELECT role FROM users WHERE id = ?").bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(role, "admin");
        std::env::remove_var("ADMIN_EMAILS");
    }
}
