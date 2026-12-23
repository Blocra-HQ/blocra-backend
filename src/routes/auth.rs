//! Sign-in (Google and GitHub, OAuth with PKCE), sessions and the account.
//!
//! | Route | What |
//! |---|---|
//! | GET  /auth/providers | Which sign-in providers are configured |
//! | GET  /auth/{provider}/start | Redirects to Google or GitHub (`?next=`, `?link=1`, attribution) |
//! | GET  /auth/{provider}/callback | Finishes sign-in, sets the session cookie, redirects back |
//! | GET  /auth/me | The account, its linked sign-ins and whether onboarding is pending (`data: null` when signed out) |
//! | POST /auth/logout | Revokes this session |
//! | POST /auth/onboarding | "How did you hear about BlocRA?" |
//! | DELETE /auth/identities/{provider} | Unlinks google, github or wallet |
//! | POST /auth/wallet/challenge, /auth/wallet/verify | Connects a Stellar wallet (signed in only) |
//! | GET, PUT /auth/profile; POST /auth/upload-profile-image | Name and picture |
//! | DELETE /auth/account | Deletes the account and its data |
use actix_multipart::Multipart;
use actix_web::{web, HttpRequest, HttpResponse, ResponseError};
use serde::Deserialize;

use crate::auth::{oauth, session, stellar_wallet};
use crate::db::DbPool;
use crate::errors::AppError;
use crate::handlers::auth as account;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/auth")
            .route("/providers", web::get().to(providers))
            .route("/me", web::get().to(me))
            .route("/logout", web::post().to(logout))
            .route("/onboarding", web::post().to(onboarding))
            .route("/identities/{provider}", web::delete().to(unlink))
            .route("/wallet/challenge", web::post().to(wallet_challenge))
            .route("/wallet/verify", web::post().to(wallet_verify))
            .route("/profile", web::get().to(get_profile))
            .route("/profile", web::put().to(update_profile))
            .route("/upload-profile-image", web::post().to(upload_profile_image))
            .route("/account", web::delete().to(delete_account))
            .route("/{provider}/start", web::get().to(start))
            .route("/{provider}/callback", web::get().to(callback)),
    );
}

fn ok(body: serde_json::Value) -> HttpResponse {
    HttpResponse::Ok().json(body)
}

/// Back to the app's sign-in page with a short error code.
fn to_sign_in(code: &str) -> HttpResponse {
    HttpResponse::Found()
        .insert_header(("Location", format!("{}/auth?error={code}", session::public_url())))
        .finish()
}

/// Which sign-in providers this server has credentials for.
#[utoipa::path(
    get,
    path = "/api/auth/providers",
    tag = "auth",
    responses((status = 200, description = "Configured providers", body = crate::routes::openapi::Providers))
)]
pub(crate) async fn providers() -> HttpResponse {
    ok(serde_json::json!({
        "success": true,
        "google": oauth::Provider::Google.configured(),
        "github": oauth::Provider::GitHub.configured(),
    }))
}

#[derive(Deserialize)]
struct StartQuery {
    next: Option<String>,
    /// "1": add this provider to the signed-in account instead of signing in.
    link: Option<String>,
    #[serde(flatten)]
    attribution: oauth::Attribution,
}

async fn start(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<String>, q: web::Query<StartQuery>) -> HttpResponse {
    let Some(p) = oauth::Provider::parse(&path) else {
        return to_sign_in("unknown_provider");
    };
    if !p.configured() {
        return to_sign_in("provider_unavailable");
    }
    let q = q.into_inner();
    let link_user = if q.link.as_deref() == Some("1") {
        match session::current(&req) {
            Some(s) => Some(s.user_id),
            None => return to_sign_in("sign_in_first"),
        }
    } else {
        None
    };
    match oauth::start(&pool, p, q.next.as_deref(), link_user, q.attribution).await {
        Ok(url) => HttpResponse::Found().insert_header(("Location", url)).insert_header(("Cache-Control", "no-store")).finish(),
        Err(e) => {
            log::error!("oauth start ({}): {e}", p.id());
            to_sign_in("start_failed")
        }
    }
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<String>, q: web::Query<CallbackQuery>) -> HttpResponse {
    let Some(p) = oauth::Provider::parse(&path) else {
        return to_sign_in("unknown_provider");
    };
    if q.error.is_some() {
        return to_sign_in("cancelled");
    }
    let (Some(code), Some(state)) = (q.code.as_deref(), q.state.as_deref()) else {
        return to_sign_in("missing_code");
    };
    let done = match oauth::complete(&pool, p, code, state).await {
        Ok(d) => d,
        Err(AppError::Forbidden(_)) => return to_sign_in("already_linked"),
        Err(e) => {
            log::warn!("oauth callback ({}): {e}", p.id());
            return to_sign_in("sign_in_failed");
        }
    };
    // A fresh session for every sign-in; the old one (if any) is revoked.
    if let Some(old) = session::current(&req) {
        let _ = session::revoke(&pool, &old.session_id).await;
    }
    let (token, csrf) = match session::create(&pool, done.user_id).await {
        Ok(t) => t,
        Err(e) => {
            log::error!("session create: {e}");
            return to_sign_in("sign_in_failed");
        }
    };
    let mut res = HttpResponse::Found();
    session::set_cookies(&mut res, &token, &csrf);
    res.insert_header(("Location", format!("{}{}", session::public_url(), done.next)))
        .insert_header(("Cache-Control", "no-store"))
        .finish()
}

/// Signed out is a normal state, not an error: `data` is null (so browsers
/// don't log a failed request on every visit).
#[utoipa::path(
    get,
    path = "/api/auth/me",
    tag = "auth",
    responses((status = 200, description = "The signed-in account, or `data: null` when signed out", body = crate::routes::openapi::MeEnvelope))
)]
pub(crate) async fn me(pool: web::Data<DbPool>, req: HttpRequest) -> HttpResponse {
    if session::current(&req).is_none() {
        return ok(serde_json::json!({ "success": true, "data": null }));
    }
    match account::me(&pool, &req).await {
        Ok(me) => ok(serde_json::json!({ "success": true, "data": me })),
        Err(e) => e.error_response(),
    }
}

async fn logout(pool: web::Data<DbPool>, req: HttpRequest) -> HttpResponse {
    if let Some(s) = session::current(&req) {
        if let Err(e) = session::revoke(&pool, &s.session_id).await {
            return e.error_response();
        }
    }
    let mut res = HttpResponse::Ok();
    session::clear_cookies(&mut res);
    res.json(serde_json::json!({ "success": true }))
}

async fn onboarding(pool: web::Data<DbPool>, req: HttpRequest, body: web::Json<account::OnboardingPayload>) -> HttpResponse {
    match account::onboarding(&pool, &req, body.into_inner()).await {
        Ok(()) => ok(serde_json::json!({ "success": true })),
        Err(e) => e.error_response(),
    }
}

async fn unlink(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<String>) -> HttpResponse {
    let provider = path.into_inner();
    if !matches!(provider.as_str(), "google" | "github" | "wallet") {
        return AppError::NotFound("Unknown sign-in method".into()).error_response();
    }
    match account::unlink(&pool, &req, &provider).await {
        Ok(()) => ok(serde_json::json!({ "success": true })),
        Err(e) => e.error_response(),
    }
}

async fn wallet_challenge(pool: web::Data<DbPool>, req: HttpRequest, body: web::Json<stellar_wallet::ChallengeRequest>) -> HttpResponse {
    if session::current(&req).is_none() {
        return AppError::Unauthorized("Sign in first, then connect a wallet".into()).error_response();
    }
    match stellar_wallet::create_challenge(&pool, &body.account).await {
        Ok(c) => HttpResponse::Ok().json(c),
        Err(e) => AppError::BadRequest(e.to_string()).error_response(),
    }
}

async fn wallet_verify(pool: web::Data<DbPool>, req: HttpRequest, body: web::Json<stellar_wallet::VerificationRequest>) -> HttpResponse {
    if session::current(&req).is_none() {
        return AppError::Unauthorized("Sign in first, then connect a wallet".into()).error_response();
    }
    let account_id = match stellar_wallet::verify_challenge(&pool, &body).await {
        Ok(a) => a,
        Err(e) => return AppError::Unauthorized(e.to_string()).error_response(),
    };
    match account::link_wallet(&pool, &req, &account_id).await {
        Ok(()) => ok(serde_json::json!({ "success": true, "wallet": account_id })),
        Err(e) => e.error_response(),
    }
}

async fn get_profile(pool: web::Data<DbPool>, req: HttpRequest) -> HttpResponse {
    match account::get_current_user(&pool, &req).await {
        Ok(user) => ok(serde_json::json!({ "success": true, "data": { "user": user } })),
        Err(e) => e.error_response(),
    }
}

async fn update_profile(pool: web::Data<DbPool>, req: HttpRequest, body: web::Json<account::UpdateProfilePayload>) -> HttpResponse {
    match account::update_profile(&pool, &req, body.into_inner()).await {
        Ok(user) => ok(serde_json::json!({ "success": true, "data": { "user": user } })),
        Err(e) => e.error_response(),
    }
}

async fn upload_profile_image(pool: web::Data<DbPool>, req: HttpRequest, payload: Multipart) -> HttpResponse {
    match account::upload_profile_image(&pool, &req, payload).await {
        Ok(r) => HttpResponse::Ok().json(r),
        Err(e) => e.error_response(),
    }
}

async fn delete_account(pool: web::Data<DbPool>, req: HttpRequest) -> HttpResponse {
    match account::delete_account(&pool, &req).await {
        Ok(()) => {
            let mut res = HttpResponse::Ok();
            session::clear_cookies(&mut res);
            res.json(serde_json::json!({ "success": true }))
        }
        Err(e) => e.error_response(),
    }
}
