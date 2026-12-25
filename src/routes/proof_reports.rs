//! Proof Reports (see services::proof_report): create, read, share, email.
//!
//! Everything except a shared link needs a session, and a report is only
//! ever visible to its owner: someone else's id answers 404, as if it
//! didn't exist. Share links carry a random token; only its hash is stored.
use actix_web::{web, HttpRequest, HttpResponse, ResponseError};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use utoipa::{Modify, OpenApi, ToSchema};

use crate::auth::session;
use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::analytics::{now, Analytics};
use crate::services::attestation::Attestor;
use crate::services::email::{self, Mailer, Message};
use crate::services::proof_report::{self, Context, ProofReport, METHOD_VERSION};
use crate::services::stellar::StellarService;
use crate::services::time_range::CalendarPeriod;
use crate::utils::jwt::extract_user_id;

pub const DEFAULT_SHARE_DAYS: i64 = 30;
pub const MAX_SHARE_DAYS: i64 = 365;

pub fn configure(cfg: &mut web::ServiceConfig) {
    let mailer = Mailer::from_env();
    if !mailer.is_configured() {
        log::warn!("RESEND_API_KEY / EMAIL_FROM not set; emailing Proof Reports answers 503");
    }
    cfg.service(
        web::scope("/proof-reports")
            .app_data(web::Data::new(StellarService::from_env()))
            .app_data(web::Data::new(Attestor::from_env()))
            .app_data(web::Data::new(mailer))
            .app_data(web::JsonConfig::default().limit(16 * 1024 * 1024))
            .route("", web::get().to(list))
            .route("", web::post().to(create))
            .route("/shared/{token}", web::get().to(shared))
            .route("/{id}", web::get().to(get))
            .route("/{id}/share", web::post().to(share))
            .route("/{id}/share", web::delete().to(revoke))
            .route("/{id}/publication", web::post().to(publication))
            .route("/{id}/email", web::post().to(send_email)),
    );
}

fn failure(e: AppError) -> HttpResponse {
    let msg = |m: String| json!({ "success": false, "message": m });
    match e {
        AppError::NotFound(m) => HttpResponse::NotFound().json(msg(m)),
        AppError::BadRequest(m) => HttpResponse::BadRequest().json(msg(m)),
        e => e.error_response(),
    }
}

/// A stored report as clients get it: the report's own fields at the top
/// level, plus `id`, `attestation`, `publication` and the signed envelope
/// (`signed: {report_json, attestation}`, the exact bytes `blocra verify` checks).
fn view(row: &StoredRow) -> Value {
    let mut report: Value = serde_json::from_str(&row.3).unwrap_or_else(|_| json!({}));
    let att = row.4.as_deref().and_then(|a| serde_json::from_str::<Value>(a).ok());
    let signed = match &att {
        Some(a) => json!({ "report_json": row.3, "attestation": a }),
        None => Value::Null,
    };
    if let Some(o) = report.as_object_mut() {
        o.insert("success".into(), json!(true));
        o.insert("id".into(), json!(row.0.to_string()));
        o.insert("project_id".into(), json!(row.1));
        o.insert("created_at".into(), json!(row.6));
        o.insert("attestation".into(), att.unwrap_or(Value::Null));
        o.insert("publication".into(), row.5.as_deref().and_then(|p| serde_json::from_str(p).ok()).unwrap_or(Value::Null));
        o.insert("signed".into(), signed);
    }
    report
}

/// (id, project_id, period, report_json, attestation, publication, created_at)
type StoredRow = (i64, i64, String, String, Option<String>, Option<String>, i64);

const ROW: &str = "id, project_id, period, report_json, attestation, publication, created_at";

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
}

/// The owner's report, or 404.
async fn owned(pool: &DbPool, user: i64, id: i64) -> Result<StoredRow, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT {ROW} FROM proof_reports WHERE id = ? AND owner_id = ?")))
        .bind(id)
        .bind(user)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound("Report not found".into()))
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CreateBody {
    project_id: i64,
    /// `2026-Q3`, `2026-07`, `2026` or `2026-07-01..2026-08-15` (UTC).
    period: String,
    /// Extra Stellar accounts (G...) to reconcile payments for, besides
    /// those in the project's sources. At most 5 in all.
    #[serde(default)]
    accounts: Vec<String>,
}

/// Builds, signs and stores a Proof Report for one of your projects.
#[utoipa::path(
    post,
    path = "/api/proof-reports",
    tag = "proof-reports",
    request_body = CreateBody,
    security(("session" = []), ("csrf" = [])),
    responses(
        (status = 200, description = "The new report", body = StoredReport),
        (status = 400, description = "Invalid period or accounts", body = crate::routes::openapi::Failure),
        (status = 401, description = "Not signed in", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project of yours", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn create(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    store: web::Data<Analytics>,
    stellar: web::Data<StellarService>,
    attestor: web::Data<Attestor>,
    body: web::Json<CreateBody>,
) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    let period = match CalendarPeriod::parse(&body.period) {
        Ok(p) => p,
        Err(e) => return failure(e),
    };
    let ctx = Context { db: pool.get_ref(), store: &store, stellar: &stellar, signer: attestor.signer(), online: !cfg!(test) };
    let report = match proof_report::build(&ctx, user, body.project_id, &period, &body.accounts).await {
        Ok(r) => r,
        Err(e) => return failure(e),
    };
    match store_report(&pool, &attestor, user, &report).await {
        Ok(id) => match owned(&pool, user, id).await {
            Ok(row) => {
                let mut v = view(&row);
                v["shares"] = json!([]);
                HttpResponse::Ok().json(v)
            }
            Err(e) => failure(e),
        },
        Err(e) => failure(e),
    }
}

pub(crate) async fn store_report(pool: &DbPool, attestor: &Attestor, user: i64, report: &ProofReport) -> Result<i64, AppError> {
    let value = serde_json::to_value(report).map_err(|e| AppError::Internal(e.to_string()))?;
    // Store exactly the signed bytes; unsigned reports use the same form.
    let (report_json, attestation) = match attestor.sign_as(&value, METHOD_VERSION) {
        Some(env) => (env["report_json"].as_str().unwrap_or_default().to_string(), Some(env["attestation"].to_string())),
        None => (value.to_string(), None),
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO proof_reports (owner_id, project_id, period, report_json, attestation, created_at) VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(user)
    .bind(report.project.id)
    .bind(&report.period.label)
    .bind(&report_json)
    .bind(attestation)
    .bind(now())
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// A stored report: every field of [`ProofReport`] at the top level, plus these.
#[derive(ToSchema, serde::Serialize)]
#[allow(dead_code)]
pub(crate) struct StoredReport {
    success: bool,
    /// The report id, as a string.
    id: String,
    project_id: i64,
    /// Unix seconds.
    created_at: i64,
    #[serde(flatten)]
    report_fields: ProofReport,
    /// BlocRA's signature over `signed.report_json`; null if unsigned.
    #[schema(value_type = Option<Object>)]
    attestation: Option<Value>,
    /// Where the owner published the report's hash on-chain, if they did.
    #[schema(value_type = Option<Object>)]
    publication: Option<Value>,
    /// `{report_json, attestation}`: the exact signed bytes, for `blocra verify`; null if unsigned.
    #[schema(value_type = Option<Object>)]
    signed: Option<Value>,
    /// Share links (never their tokens). Only for the owner.
    #[schema(value_type = Vec<Object>)]
    shares: Vec<Value>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ListQuery {
    /// Only this project's reports.
    project_id: Option<i64>,
}

/// Your Proof Reports, newest first (without their contents).
#[utoipa::path(
    get,
    path = "/api/proof-reports",
    tag = "proof-reports",
    params(ListQuery),
    security(("session" = [])),
    responses(
        (status = 200, description = "`{success, reports: [{id, project_id, period, created_at, signed}]}`", body = Object),
        (status = 401, description = "Not signed in", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn list(req: HttpRequest, pool: web::Data<DbPool>, q: web::Query<ListQuery>) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    type ListRow = (i64, i64, String, i64, bool);
    let rows: Result<Vec<ListRow>, sqlx::Error> = sqlx::query_as(
        "SELECT id, project_id, period, created_at, attestation IS NOT NULL FROM proof_reports
         WHERE owner_id = ? AND (? IS NULL OR project_id = ?) ORDER BY created_at DESC, id DESC LIMIT 200",
    )
    .bind(user)
    .bind(q.project_id)
    .bind(q.project_id)
    .fetch_all(pool.get_ref())
    .await;
    match rows {
        Ok(rows) => HttpResponse::Ok().json(json!({
            "success": true,
            "reports": rows.into_iter().map(|(id, p, period, at, signed)| json!({
                "id": id, "project_id": p, "period": period, "created_at": at, "signed": signed
            })).collect::<Vec<_>>()
        })),
        Err(e) => failure(e.into()),
    }
}

async fn shares_of(pool: &DbPool, id: i64) -> Result<Vec<Value>, AppError> {
    let rows: Vec<(i64, i64, Option<i64>, i64)> =
        sqlx::query_as("SELECT id, expires_at, revoked_at, created_at FROM proof_report_shares WHERE report_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(pool)
            .await?;
    let t = now();
    Ok(rows
        .into_iter()
        .map(|(sid, exp, rev, at)| {
            json!({ "id": sid, "expires_at": iso(exp), "revoked_at": rev.map(iso), "created_at": iso(at),
                    "active": rev.is_none() && exp > t })
        })
        .collect())
}

/// One of your Proof Reports, with its signed envelope and share links.
#[utoipa::path(
    get,
    path = "/api/proof-reports/{id}",
    tag = "proof-reports",
    params(("id" = i64, Path, description = "Report id")),
    security(("session" = [])),
    responses(
        (status = 200, description = "The report", body = StoredReport),
        (status = 401, description = "Not signed in", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such report of yours", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn get(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    let row = match owned(&pool, user, *path).await {
        Ok(r) => r,
        Err(e) => return failure(e),
    };
    match shares_of(&pool, row.0).await {
        Ok(shares) => {
            let mut v = view(&row);
            v["shares"] = json!(shares);
            HttpResponse::Ok().json(v)
        }
        Err(e) => failure(e),
    }
}

#[derive(Deserialize, ToSchema, Default)]
pub(crate) struct ShareBody {
    /// 1 to 365 days; default 30.
    expires_in_days: Option<i64>,
}

/// Creates a share link anyone can open until it expires or is revoked.
#[utoipa::path(
    post,
    path = "/api/proof-reports/{id}/share",
    tag = "proof-reports",
    params(("id" = i64, Path, description = "Report id")),
    request_body = ShareBody,
    security(("session" = []), ("csrf" = [])),
    responses(
        (status = 200, description = "`{success, url, token, share_id, expires_at}` (expires_at RFC 3339); the link is shown only once", body = Object),
        (status = 400, description = "Invalid expiry", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such report of yours", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn share(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<i64>,
    body: Option<web::Json<ShareBody>>,
) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    let days = body.and_then(|b| b.expires_in_days).unwrap_or(DEFAULT_SHARE_DAYS);
    if !(1..=MAX_SHARE_DAYS).contains(&days) {
        return failure(AppError::BadRequest(format!("expires_in_days must be 1 to {MAX_SHARE_DAYS}")));
    }
    match create_share(&pool, user, *path, days).await {
        Ok((sid, url, token, exp)) => {
            HttpResponse::Ok().json(json!({ "success": true, "url": url, "token": token, "share_id": sid, "expires_at": iso(exp) }))
        }
        Err(e) => failure(e),
    }
}

/// (share id, url, token, expires_at). The page for a link is `/r/{token}`.
pub(crate) async fn create_share(pool: &DbPool, user: i64, id: i64, days: i64) -> Result<(i64, String, String, i64), AppError> {
    owned(pool, user, id).await?;
    let token = session::random_token();
    let t = now();
    let exp = t + days * 86_400;
    let sid: i64 = sqlx::query_scalar(
        "INSERT INTO proof_report_shares (report_id, token_hash, expires_at, created_at) VALUES (?, ?, ?, ?) RETURNING id",
    )
    .bind(id)
    .bind(session::hash_token(&token))
    .bind(exp)
    .bind(t)
    .fetch_one(pool)
    .await?;
    Ok((sid, format!("{}/r/{token}", session::public_url()), token, exp))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct RevokeQuery {
    /// Revoke only this link; without it, every active link of the report.
    share_id: Option<i64>,
}

/// Revokes share links: one (`share_id`) or all of the report's.
#[utoipa::path(
    delete,
    path = "/api/proof-reports/{id}/share",
    tag = "proof-reports",
    params(("id" = i64, Path, description = "Report id"), RevokeQuery),
    security(("session" = []), ("csrf" = [])),
    responses(
        (status = 200, description = "`{success, revoked}`: how many links were revoked", body = Object),
        (status = 404, description = "No such report of yours", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn revoke(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>, q: web::Query<RevokeQuery>) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    if let Err(e) = owned(&pool, user, *path).await {
        return failure(e);
    }
    let r = sqlx::query(
        "UPDATE proof_report_shares SET revoked_at = ? WHERE report_id = ? AND revoked_at IS NULL AND (? IS NULL OR id = ?)",
    )
    .bind(now())
    .bind(*path)
    .bind(q.share_id)
    .bind(q.share_id)
    .execute(pool.get_ref())
    .await;
    match r {
        Ok(r) => HttpResponse::Ok().json(json!({ "success": true, "revoked": r.rows_affected() })),
        Err(e) => failure(e.into()),
    }
}

/// A report opened through a share link. No sign-in needed.
#[utoipa::path(
    get,
    path = "/api/proof-reports/shared/{token}",
    tag = "proof-reports",
    params(("token" = String, Path, description = "The token from the share link")),
    responses(
        (status = 200, description = "The report, as for its owner but without share links; `shared_until` says when the link expires", body = StoredReport),
        (status = 404, description = "Unknown, expired or revoked link", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn shared(pool: web::Data<DbPool>, path: web::Path<String>) -> HttpResponse {
    let token = path.into_inner();
    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return failure(AppError::NotFound("This link is not valid".into()));
    }
    type SharedRow = (i64, i64, String, String, Option<String>, Option<String>, i64, i64, Option<i64>);
    let row: Result<Option<SharedRow>, sqlx::Error> = sqlx::query_as(
        "SELECT r.id, r.project_id, r.period, r.report_json, r.attestation, r.publication, r.created_at, s.expires_at, s.revoked_at
         FROM proof_report_shares s JOIN proof_reports r ON r.id = s.report_id WHERE s.token_hash = ?",
    )
    .bind(session::hash_token(&token))
    .fetch_optional(pool.get_ref())
    .await;
    match row {
        Ok(Some((.., Some(_)))) => failure(AppError::NotFound("This link was revoked by the report's owner".into())),
        Ok(Some((.., exp, None))) if exp <= now() => failure(AppError::NotFound("This link has expired".into())),
        Ok(Some((id, pid, period, rj, att, publication, created, exp, None))) => {
            let mut v = view(&(id, pid, period, rj, att, publication, created));
            v["shared_until"] = json!(iso(exp));
            HttpResponse::Ok().insert_header(("Cache-Control", "no-store")).insert_header(("X-Robots-Tag", "noindex")).json(v)
        }
        Ok(None) => failure(AppError::NotFound("This link is not valid".into())),
        Err(e) => failure(e.into()),
    }
}

/// One address or a list.
#[derive(Deserialize, ToSchema)]
#[serde(untagged)]
pub(crate) enum Recipients {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize, ToSchema, Default)]
pub(crate) struct EmailBody {
    /// Recipients: one address or up to 10. Default: your own address.
    to: Option<Recipients>,
    /// A note added above the link (plain text).
    message: Option<String>,
    /// The PDF made in the browser, base64.
    pdf_base64: Option<String>,
    /// Attachment name; default `<project>-<period>.pdf`.
    filename: Option<String>,
    /// Days the included share link lasts (default 30).
    expires_in_days: Option<i64>,
}

/// Emails a report: a new share link and, if given, the PDF. Replies go to you.
#[utoipa::path(
    post,
    path = "/api/proof-reports/{id}/email",
    tag = "proof-reports",
    params(("id" = i64, Path, description = "Report id")),
    request_body = EmailBody,
    security(("session" = []), ("csrf" = [])),
    responses(
        (status = 200, description = "`{success, sent_to, url, message_id}`", body = Object),
        (status = 400, description = "Invalid recipients or attachment", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such report of yours", body = crate::routes::openapi::Failure),
        (status = 503, description = "Email is not set up on this server", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn send_email(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    mailer: web::Data<Mailer>,
    path: web::Path<i64>,
    body: web::Json<EmailBody>,
) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    let row = match owned(&pool, user, *path).await {
        Ok(r) => r,
        Err(e) => return failure(e),
    };
    if !mailer.is_configured() {
        return HttpResponse::ServiceUnavailable().json(json!({ "success": false, "message": Mailer::not_configured_message() }));
    }
    let own: Option<String> = match sqlx::query_scalar("SELECT email FROM users WHERE id = ?").bind(user).fetch_optional(pool.get_ref()).await {
        Ok(e) => e.flatten(),
        Err(e) => return failure(e.into()),
    };
    let Some(own) = own.filter(|e| email::valid_address(e)) else {
        return failure(AppError::BadRequest("Your account has no email address to send from; sign in with Google or GitHub.".into()));
    };
    let to: Vec<String> = match &body.to {
        Some(Recipients::One(t)) if !t.trim().is_empty() => t.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
        Some(Recipients::Many(list)) if !list.is_empty() => list.iter().map(|t| t.trim().to_string()).collect(),
        _ => vec![own.clone()],
    };
    let attachment = match body.pdf_base64.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(b64) => {
            let b64 = b64.strip_prefix("data:application/pdf;base64,").unwrap_or(b64);
            match base64::engine::general_purpose::STANDARD.decode(b64) {
                Ok(bytes) if bytes.starts_with(b"%PDF") => Some(bytes),
                _ => return failure(AppError::BadRequest("pdf_base64 is not a base64 PDF".into())),
            }
        }
    };
    let report: Value = serde_json::from_str(&row.3).unwrap_or(Value::Null);
    let project = report["project"]["name"].as_str().unwrap_or("Project").to_string();
    let days = body.expires_in_days.unwrap_or(DEFAULT_SHARE_DAYS).clamp(1, MAX_SHARE_DAYS);
    let (_, url, _, _) = match create_share(&pool, user, row.0, days).await {
        Ok(s) => s,
        Err(e) => return failure(e),
    };
    let subject = format!("{project} · Proof Report {}", row.2);
    let note = body.message.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(|m| m.chars().take(2000).collect::<String>());
    let headline_lines: Vec<String> = report["cover"]["headlines"]
        .as_array()
        .map(|h| {
            h.iter()
                .filter_map(|x| Some(format!("{}: {}{}", x["label"].as_str()?, x["value"].as_f64().map(|v| format!("{v}")).unwrap_or_else(|| "–".into()), x["unit"].as_str().filter(|u| *u == "%").unwrap_or(""))))
                .collect()
        })
        .unwrap_or_default();
    let text = format!(
        "{}{subject}\n\n{}\n\nOpen the report: {url}\n\nThe report is signed by BlocRA; anyone can check it with `blocra verify`. Reply to this email to reach {own}.\n",
        note.as_ref().map(|n| format!("{n}\n\n")).unwrap_or_default(),
        headline_lines.join("\n"),
    );
    let html = format!(
        "{}<p><strong>{}</strong></p><ul>{}</ul><p><a href=\"{}\">Open the report</a></p><p style=\"color:#666;font-size:12px\">Signed by BlocRA; anyone can check it with <code>blocra verify</code>. Reply to reach {}.</p>",
        note.as_ref().map(|n| format!("<p>{}</p>", email::escape_html(n).replace('\n', "<br>"))).unwrap_or_default(),
        email::escape_html(&subject),
        headline_lines.iter().map(|l| format!("<li>{}</li>", email::escape_html(l))).collect::<String>(),
        email::escape_html(&url),
        email::escape_html(&own),
    );
    let filename = body
        .filename
        .as_deref()
        .map(|f| f.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect::<String>())
        .filter(|f| f.ends_with(".pdf") && f.len() > 4)
        .unwrap_or_else(|| format!("{}-{}.pdf", project.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>(), row.2.replace("..", "_")));
    let msg = Message { to: to.clone(), reply_to: own, subject, text, html, attachment: attachment.map(|a| (filename, a)) };
    match mailer.send(&msg).await {
        Ok(id) => HttpResponse::Ok().json(json!({ "success": true, "sent_to": to, "url": url, "message_id": id })),
        Err(e) => failure(e),
    }
}

/// `/api/v1/reports` for API keys (the SDK): the same reports, scoped to the
/// key's project. Mounted inside the `/v1` scope by `routes::v1`.
pub fn configure_v1(cfg: &mut web::ServiceConfig) {
    let stellar = web::Data::new(StellarService::from_env());
    let attestor = web::Data::new(Attestor::from_env());
    cfg.service(
        web::resource("/reports")
            .app_data(stellar.clone())
            .app_data(attestor.clone())
            .route(web::get().to(v1_list))
            .route(web::post().to(v1_create)),
    )
    .service(web::resource("/reports/{id}").route(web::get().to(v1_get)));
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct V1CreateBody {
    /// `2026-Q3`, `2026-07`, `2026` or `2026-07-01..2026-08-15` (UTC).
    period: String,
    /// Extra Stellar accounts (G...) to reconcile payments for (at most 5).
    #[serde(default)]
    accounts: Vec<String>,
}

/// Builds, signs and stores a Proof Report for the key's project.
#[utoipa::path(
    post,
    path = "/api/v1/reports",
    tag = "public api",
    request_body = V1CreateBody,
    security(("api_key" = [])),
    responses(
        (status = 200, description = "The new report", body = StoredReport),
        (status = 400, description = "Invalid period or accounts", body = crate::routes::openapi::Failure),
        (status = 401, description = "Missing, unknown, revoked or expired key", body = crate::routes::openapi::Failure),
        (status = 403, description = "Key lacks reports:write", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn v1_create(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    store: web::Data<Analytics>,
    stellar: web::Data<StellarService>,
    attestor: web::Data<Attestor>,
    body: web::Json<V1CreateBody>,
) -> HttpResponse {
    let key = match crate::services::api_keys::authenticate(&req, pool.get_ref(), "reports:write").await {
        Ok(k) => k,
        Err(e) => return e.error_response(),
    };
    let period = match CalendarPeriod::parse(&body.period) {
        Ok(p) => p,
        Err(e) => return failure(e),
    };
    let owner: Option<i64> = match sqlx::query_scalar("SELECT owner_id FROM projects WHERE id = ?").bind(key.project_id).fetch_optional(pool.get_ref()).await {
        Ok(o) => o,
        Err(e) => return failure(e.into()),
    };
    let Some(owner) = owner else { return failure(AppError::NotFound("Project not found".into())) };
    let ctx = Context { db: pool.get_ref(), store: &store, stellar: &stellar, signer: attestor.signer(), online: !cfg!(test) };
    let report = match proof_report::build(&ctx, owner, key.project_id, &period, &body.accounts).await {
        Ok(r) => r,
        Err(e) => return failure(e),
    };
    match store_report(&pool, &attestor, owner, &report).await {
        Ok(id) => match v1_owned(&pool, key.project_id, id).await {
            Ok(row) => HttpResponse::Ok().json(view(&row)),
            Err(e) => failure(e),
        },
        Err(e) => failure(e),
    }
}

async fn v1_owned(pool: &DbPool, project: i64, id: i64) -> Result<StoredRow, AppError> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT {ROW} FROM proof_reports WHERE id = ? AND project_id = ?")))
        .bind(id)
        .bind(project)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound("Report not found".into()))
}

/// The key's project's Proof Reports, newest first (without contents).
#[utoipa::path(
    get,
    path = "/api/v1/reports",
    tag = "public api",
    security(("api_key" = [])),
    responses(
        (status = 200, description = "`{success, reports: [{id, project_id, period, created_at, signed}]}`", body = Object),
        (status = 401, description = "Missing, unknown, revoked or expired key", body = crate::routes::openapi::Failure),
        (status = 403, description = "Key lacks reports:read", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn v1_list(req: HttpRequest, pool: web::Data<DbPool>) -> HttpResponse {
    let key = match crate::services::api_keys::authenticate(&req, pool.get_ref(), "reports:read").await {
        Ok(k) => k,
        Err(e) => return e.error_response(),
    };
    let rows: Result<Vec<(i64, String, i64, bool)>, sqlx::Error> = sqlx::query_as(
        "SELECT id, period, created_at, attestation IS NOT NULL FROM proof_reports WHERE project_id = ? ORDER BY created_at DESC, id DESC LIMIT 200",
    )
    .bind(key.project_id)
    .fetch_all(pool.get_ref())
    .await;
    match rows {
        Ok(rows) => HttpResponse::Ok().json(json!({
            "success": true,
            "reports": rows.into_iter().map(|(id, period, at, signed)| json!({
                "id": id.to_string(), "project_id": key.project_id, "period": period, "created_at": at, "signed": signed
            })).collect::<Vec<_>>()
        })),
        Err(e) => failure(e.into()),
    }
}

/// One of the key's project's Proof Reports.
#[utoipa::path(
    get,
    path = "/api/v1/reports/{id}",
    tag = "public api",
    params(("id" = i64, Path, description = "Report id")),
    security(("api_key" = [])),
    responses(
        (status = 200, description = "The report", body = StoredReport),
        (status = 401, description = "Missing, unknown, revoked or expired key", body = crate::routes::openapi::Failure),
        (status = 403, description = "Key lacks reports:read", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such report in this project", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn v1_get(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<String>) -> HttpResponse {
    let key = match crate::services::api_keys::authenticate(&req, pool.get_ref(), "reports:read").await {
        Ok(k) => k,
        Err(e) => return e.error_response(),
    };
    let Ok(id) = path.parse::<i64>() else { return failure(AppError::NotFound("Report not found".into())) };
    match v1_owned(&pool, key.project_id, id).await {
        Ok(row) => HttpResponse::Ok().json(view(&row)),
        Err(e) => failure(e),
    }
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct PublicationBody {
    /// The transaction that published the report's hash (64 hex characters).
    tx_hash: String,
    /// The report's id in the on-chain registry.
    registry_id: Option<i64>,
    /// The account that published it (G...).
    author: String,
    /// `testnet` (default) or `mainnet`.
    network: Option<String>,
}

/// Records where you published the report's hash on-chain, so the report
/// page can link to it. BlocRA stores what you send and does not check the
/// transaction; anyone can, from the link.
#[utoipa::path(
    post,
    path = "/api/proof-reports/{id}/publication",
    tag = "proof-reports",
    params(("id" = i64, Path, description = "Report id")),
    request_body = PublicationBody,
    security(("session" = []), ("csrf" = [])),
    responses(
        (status = 200, description = "`{success, publication}`", body = Object),
        (status = 400, description = "Invalid hash, author or network", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such report of yours", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn publication(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>, body: web::Json<PublicationBody>) -> HttpResponse {
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(e) => return e.error_response(),
    };
    if let Err(e) = owned(&pool, user, *path).await {
        return failure(e);
    }
    let tx = body.tx_hash.trim().to_ascii_lowercase();
    if tx.len() != 64 || !tx.chars().all(|c| c.is_ascii_hexdigit()) {
        return failure(AppError::BadRequest("tx_hash must be a transaction hash (64 hex characters)".into()));
    }
    let author = body.author.trim().to_ascii_uppercase();
    if !(crate::services::reports::is_strkey(&author) && author.starts_with('G')) {
        return failure(AppError::BadRequest("author must be a Stellar account (G...)".into()));
    }
    let network = body.network.as_deref().unwrap_or("testnet");
    if !matches!(network, "testnet" | "mainnet") {
        return failure(AppError::BadRequest("network must be testnet or mainnet".into()));
    }
    if body.registry_id.is_some_and(|r| r < 0) {
        return failure(AppError::BadRequest("registry_id can't be negative".into()));
    }
    let p = json!({ "tx_hash": tx, "registry_id": body.registry_id, "author": author, "network": network, "recorded_at": iso(now()) });
    match sqlx::query("UPDATE proof_reports SET publication = ? WHERE id = ? AND owner_id = ?")
        .bind(p.to_string())
        .bind(*path)
        .bind(user)
        .execute(pool.get_ref())
        .await
    {
        Ok(_) => HttpResponse::Ok().json(json!({ "success": true, "publication": p })),
        Err(e) => failure(e.into()),
    }
}

/// The Proof Report endpoints in the OpenAPI document.
#[derive(OpenApi)]
#[openapi(
    paths(create, list, get, share, revoke, shared, send_email, publication, v1_create, v1_list, v1_get),
    components(schemas(ProofReport, StoredReport, CreateBody, ShareBody, EmailBody, PublicationBody, V1CreateBody)),
    tags((name = "proof-reports", description = "Signed period reports for your projects: create, share, email"))
)]
pub(crate) struct ProofReportsDoc;

/// Merges [`ProofReportsDoc`] into the main document.
pub(crate) struct Docs;

impl Modify for Docs {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi.merge(ProofReportsDoc::openapi());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, test, App};
    use sqlx::sqlite::SqlitePoolOptions;

    struct Env {
        pool: DbPool,
        store: Analytics,
        _dir: TempDir,
    }

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn env() -> Env {
        std::env::set_var("JWT_SECRET", "test-secret-0123456789abcdef0123456789"); // gitleaks:allow (test-only value)
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let dir = std::env::temp_dir().join(format!(
            "blocra-proof-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Analytics::open(&format!("sqlite:{}/a.db?mode=rwc", dir.display())).await.unwrap();
        Env { pool, store, _dir: TempDir(dir) }
    }

    async fn user(pool: &DbPool, email: &str) -> (i64, String, String) {
        let id: i64 = sqlx::query_scalar("INSERT INTO users (email, username, role) VALUES (?, 'u', 'user') RETURNING id")
            .bind(email)
            .fetch_one(pool)
            .await
            .unwrap();
        let (token, csrf) = session::create(pool, id).await.unwrap();
        (id, token, csrf)
    }

    async fn project(pool: &DbPool, owner: i64) -> i64 {
        let t = now();
        let pid: i64 = sqlx::query_scalar(
            "INSERT INTO projects (owner_id, name, description, created_at, updated_at) VALUES (?, 'Demo Shop', 'testnet demo', ?, ?) RETURNING id",
        )
        .bind(owner)
        .bind(t)
        .bind(t)
        .fetch_one(pool)
        .await
        .unwrap();
        // A verified (testnet) source, and app events: a funnel and payments.
        sqlx::query(
            "INSERT INTO project_sources (project_id, kind, name, config, verified_at, verified_by, verify_method, created_at, updated_at)
             VALUES (?, 'events', 'Backend events', '{}', ?, 'GTEST', 'signature', ?, ?)",
        )
        .bind(pid)
        .bind(t)
        .bind(t)
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
        let ev = |name: &str, key: &str, account: Option<&str>, amount: Option<&str>, props: &str| {
            (name.to_string(), key.to_string(), account.map(str::to_string), amount.map(str::to_string), props.to_string())
        };
        let at = (CalendarPeriod::parse("2026-Q3").unwrap().bounds().0) + 86_400 * 10;
        for (name, key, account, amount, props) in [
            ev("signup", "s1", None, None, r#"{"user_id":"1"}"#),
            ev("signup", "s2", None, None, r#"{"user_id":"2"}"#),
            ev("wallet_connected", "w1", Some("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"), None, r#"{"user_id":"1"}"#),
            ev("payment", "p1", Some("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"), Some("10"), "{}"),
        ] {
            sqlx::query(
                "INSERT INTO app_events (project_id, name, idempotency_key, occurred_at, received_at, account, amount, asset, properties)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'XLM', ?)",
            )
            .bind(pid)
            .bind(name)
            .bind(key)
            .bind(at)
            .bind(at)
            .bind(account)
            .bind(amount)
            .bind(props)
            .execute(pool)
            .await
            .unwrap();
        }
        pid
    }

    macro_rules! app {
        ($e:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new($e.pool.clone()))
                    .app_data(web::Data::new($e.store.clone()))
                    .wrap(session::SessionMiddleware)
                    .service(web::scope("/api").configure(configure)),
            )
            .await
        };
    }

    fn cookie(token: &str) -> (&'static str, String) {
        ("Cookie", format!("{}={token}", session::session_cookie_name()))
    }

    async fn key(pool: &DbPool, project: i64, scopes: &str) -> String {
        use crate::services::api_keys::{generate, hash, KeyKind};
        let token = generate(KeyKind::Secret);
        sqlx::query("INSERT INTO api_keys (project_id, name, kind, prefix, key_hash, scopes, created_at) VALUES (?, 'k', 'secret', 'blc_sk', ?, ?, ?)")
            .bind(project)
            .bind(hash(&token))
            .bind(scopes)
            .bind(now())
            .execute(pool)
            .await
            .unwrap();
        token
    }

    #[actix_web::test]
    async fn v1_reports_are_scoped_to_the_key() {
        let e = env().await;
        let (owner, _, _) = user(&e.pool, "tester@example.com").await;
        let (other, _, _) = user(&e.pool, "other@example.com").await;
        let pid = project(&e.pool, owner).await;
        let other_pid = project(&e.pool, other).await;
        let rw = key(&e.pool, pid, "reports:read reports:write").await;
        let read_only = key(&e.pool, pid, "reports:read").await;
        let other_key = key(&e.pool, other_pid, "reports:read reports:write").await;
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(e.pool.clone()))
                .app_data(web::Data::new(e.store.clone()))
                .wrap(session::SessionMiddleware)
                .service(web::scope("/api").service(web::scope("/v1").configure(configure_v1))),
        )
        .await;
        let post = |k: &str| {
            test::TestRequest::post()
                .uri("/api/v1/reports")
                .insert_header(("authorization", format!("Bearer {k}")))
                .set_json(json!({ "period": "2026-Q3" }))
                .to_request()
        };
        let get = |k: &str, uri: &str| test::TestRequest::get().uri(uri).insert_header(("authorization", format!("Bearer {k}"))).to_request();
        assert_eq!(test::call_service(&app, test::TestRequest::get().uri("/api/v1/reports").to_request()).await.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(test::call_service(&app, post(&read_only)).await.status(), StatusCode::FORBIDDEN);
        let created: Value = test::call_and_read_body_json(&app, post(&rw)).await;
        assert_eq!(created["project"]["id"], pid, "{created}");
        let id = created["id"].as_str().unwrap().to_string();
        let v: Value = test::call_and_read_body_json(&app, get(&read_only, &format!("/api/v1/reports/{id}"))).await;
        assert_eq!(v["id"], id);
        let list: Value = test::call_and_read_body_json(&app, get(&read_only, "/api/v1/reports")).await;
        assert_eq!(list["reports"].as_array().unwrap().len(), 1);
        // Another project's key sees nothing of it.
        assert_eq!(test::call_service(&app, get(&other_key, &format!("/api/v1/reports/{id}"))).await.status(), StatusCode::NOT_FOUND);
        let list: Value = test::call_and_read_body_json(&app, get(&other_key, "/api/v1/reports")).await;
        assert_eq!(list["reports"].as_array().unwrap().len(), 0);
    }

    #[actix_web::test]
    async fn create_get_share_revoke_and_isolation() {
        // A throwaway key from fixed bytes (test only).
        std::env::set_var("BLOCRA_SIGNING_SECRET", format!("{}", stellar_strkey::ed25519::PrivateKey([9; 32]).as_unredacted()));
        let e = env().await;
        let (owner, token, csrf) = user(&e.pool, "tester@example.com").await;
        let (_, other_token, other_csrf) = user(&e.pool, "other@example.com").await;
        let pid = project(&e.pool, owner).await;
        let app = app!(e);

        // Not signed in.
        let r = test::call_service(&app, test::TestRequest::get().uri("/api/proof-reports/1").to_request()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // Someone else's project: 404.
        let r = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/proof-reports")
                .insert_header(cookie(&other_token))
                .insert_header(("X-CSRF-Token", other_csrf.clone()))
                .set_json(json!({ "project_id": pid, "period": "2026-Q3" }))
                .to_request(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);

        // Bad period.
        let r = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/proof-reports")
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .set_json(json!({ "project_id": pid, "period": "2026-Q9" }))
                .to_request(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let created: Value = test::call_and_read_body_json(
            &app,
            test::TestRequest::post()
                .uri("/api/proof-reports")
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .set_json(json!({ "project_id": pid, "period": "2026-q3" }))
                .to_request(),
        )
        .await;
        assert_eq!(created["success"], true, "{created}");
        let id: i64 = created["id"].as_str().unwrap().parse().unwrap();
        let rep = &created;
        assert_eq!(rep["id"], json!(created["id"].as_str().unwrap()));
        assert_eq!(rep["type"], "proof_report");
        assert_eq!(rep["period"]["label"], "2026-Q3");
        assert_eq!(rep["period"]["compared"], json!(["2026-Q1", "2026-Q2", "2026-Q3"]));
        assert_eq!(rep["cover"]["headlines"].as_array().unwrap().len(), 3);
        assert_eq!(rep["cover"]["owner_verified"], true);
        assert_eq!(rep["cover"]["owner_verified_by"], "GTEST");
        assert_eq!(rep["cover"]["verification"]["status"], "signed");
        // The funnel: 2 sign-ups, 1 connected a wallet, none transacted (offline).
        let funnel = rep["sections"].as_array().unwrap().iter().find(|s| s["id"] == "funnel").unwrap();
        let stages: Vec<i64> = funnel["chart"]["steps"].as_array().unwrap().iter().map(|r| r["value"].as_f64().unwrap() as i64).collect();
        assert_eq!(stages, [2, 1, 0]);
        // One payment recorded, nothing settled (Horizon isn't called in tests): missing.
        let missing = rep["reconciliation"]["buckets"].as_array().unwrap().iter().find(|b| b["key"] == "missing").unwrap();
        assert_eq!(missing["count"], 1);
        assert_eq!(rep["reconciliation"]["waterfall"]["kind"], "waterfall");
        assert_eq!(rep["demo"], rep["network"] == "testnet");
        assert!(rep["methodology"]["counted"].as_array().unwrap().len() > 3);
        assert!(rep["coverage"]["caption"].is_string());
        assert!(rep["attestation"]["signature"].is_string());
        assert_eq!(rep["publication"], Value::Null);
        // Every chart in the report passes the grammar when read back.
        let mut charts = 0;
        for s in rep["sections"].as_array().unwrap() {
            assert!(s["narrative"].is_string());
            for c in s.get("chart").into_iter().chain(s["charts"].as_array().into_iter().flatten()) {
                crate::services::chart_grammar::validate_json(c).unwrap();
                charts += 1;
            }
        }
        assert!(charts >= 4, "comparison, trends, funnel, reconciliation");
        // The signed bytes are the report without the server-side fields.
        let signed: Value = serde_json::from_str(created["signed"]["report_json"].as_str().unwrap()).unwrap();
        assert!(signed.get("id").is_none() && signed.get("attestation").is_none());
        assert_eq!(signed["cover"], rep["cover"]);
        // Signed envelope: export it for blocra-cli.
        assert_eq!(created["signed"]["attestation"]["method_version"], "proof/1");
        if let Ok(path) = std::env::var("PROOF_REPORT_EXPORT") {
            std::fs::write(path, created["signed"].to_string()).unwrap();
        }

        // Another user can't read it.
        let r = test::call_service(&app, test::TestRequest::get().uri(&format!("/api/proof-reports/{id}")).insert_header(cookie(&other_token)).to_request()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = test::call_service(
            &app,
            test::TestRequest::post()
                .uri(&format!("/api/proof-reports/{id}/share"))
                .insert_header(cookie(&other_token))
                .insert_header(("X-CSRF-Token", other_csrf.clone()))
                .set_json(json!({}))
                .to_request(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);

        // Share, open, revoke.
        let s: Value = test::call_and_read_body_json(
            &app,
            test::TestRequest::post()
                .uri(&format!("/api/proof-reports/{id}/share"))
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .set_json(json!({ "expires_in_days": 7 }))
                .to_request(),
        )
        .await;
        let url = s["url"].as_str().unwrap();
        assert!(url.contains("/r/"), "{url}");
        assert!(s["expires_at"].as_str().unwrap().ends_with('Z'));
        let share_token = url.rsplit('/').next().unwrap();
        assert_eq!(s["token"], share_token);
        let stored: String = sqlx::query_scalar("SELECT token_hash FROM proof_report_shares").fetch_one(&e.pool).await.unwrap();
        assert_ne!(stored, share_token, "only the hash is stored");
        let open = |t: String| test::TestRequest::get().uri(&format!("/api/proof-reports/shared/{t}")).to_request();
        let v: Value = test::call_and_read_body_json(&app, open(share_token.to_string())).await;
        assert_eq!(v["project"]["name"], "Demo Shop");
        assert!(v.get("shares").is_none(), "share links are for the owner only");
        assert_eq!(v["signed"]["attestation"]["algorithm"], "ed25519");
        let r = test::call_service(&app, open("0".repeat(64))).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);

        // Expired.
        sqlx::query("UPDATE proof_report_shares SET expires_at = ?").bind(now() - 1).execute(&e.pool).await.unwrap();
        let r = test::call_service(&app, open(share_token.to_string())).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        sqlx::query("UPDATE proof_report_shares SET expires_at = ?").bind(now() + 3600).execute(&e.pool).await.unwrap();
        assert_eq!(test::call_service(&app, open(share_token.to_string())).await.status(), StatusCode::OK);

        // Revoked.
        let v: Value = test::call_and_read_body_json(
            &app,
            test::TestRequest::delete()
                .uri(&format!("/api/proof-reports/{id}/share"))
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .to_request(),
        )
        .await;
        assert_eq!(v["revoked"], 1);
        assert_eq!(test::call_service(&app, open(share_token.to_string())).await.status(), StatusCode::NOT_FOUND);

        // Publication: recorded, shown on the report.
        let publish = |body: Value| {
            test::TestRequest::post()
                .uri(&format!("/api/proof-reports/{id}/publication"))
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .set_json(body)
                .to_request()
        };
        let author = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(test::call_service(&app, publish(json!({ "tx_hash": "xyz", "author": author }))).await.status(), StatusCode::BAD_REQUEST);
        let r = test::call_service(&app, publish(json!({ "tx_hash": "AB".repeat(32), "registry_id": 4, "author": author }))).await;
        assert_eq!(r.status(), StatusCode::OK);

        // Expiry bounds.
        let r = test::call_service(
            &app,
            test::TestRequest::post()
                .uri(&format!("/api/proof-reports/{id}/share"))
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .set_json(json!({ "expires_in_days": 400 }))
                .to_request(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        // The owner's list and GET.
        let v: Value = test::call_and_read_body_json(&app, test::TestRequest::get().uri("/api/proof-reports").insert_header(cookie(&token)).to_request()).await;
        assert_eq!(v["reports"].as_array().unwrap().len(), 1);
        let v: Value = test::call_and_read_body_json(&app, test::TestRequest::get().uri("/api/proof-reports").insert_header(cookie(&other_token)).to_request()).await;
        assert_eq!(v["reports"].as_array().unwrap().len(), 0);
        let v: Value = test::call_and_read_body_json(&app, test::TestRequest::get().uri(&format!("/api/proof-reports/{id}")).insert_header(cookie(&token)).to_request()).await;
        assert_eq!(v["shares"][0]["active"], false);
        assert_eq!(v["publication"]["registry_id"], 4);
        assert_eq!(v["publication"]["tx_hash"], "ab".repeat(32));

        // Email without a provider: 503 with a clear message (nothing is sent).
        std::env::remove_var("RESEND_API_KEY");
        let r = test::call_service(
            &app,
            test::TestRequest::post()
                .uri(&format!("/api/proof-reports/{id}/email"))
                .insert_header(cookie(&token))
                .insert_header(("X-CSRF-Token", csrf.clone()))
                .set_json(json!({ "to": "tester@example.com" }))
                .to_request(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = test::read_body_json(r).await;
        assert!(v["message"].as_str().unwrap().contains("RESEND_API_KEY"));
    }
}
