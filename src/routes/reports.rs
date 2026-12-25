//! Traction reports (see services::reports).
use actix_web::{web, HttpRequest, HttpResponse, ResponseError};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;

use crate::errors::AppError;
use crate::services::analytics::Analytics;
use crate::services::email::{self, Mailer, Message};
use crate::utils::jwt::extract_user_id;
use crate::db::DbPool;
use crate::services::attestation::{Attestor, METHOD_VERSION};
use crate::services::reports::{self, ReportPeriod};
use crate::services::time_range;
use crate::services::stellar::StellarService;

/// Chains traction reports support today. The CLI and API take a chain so
/// more can be added without changing either.
const REPORT_CHAINS: &[&str] = &["stellar"];

pub fn configure(cfg: &mut web::ServiceConfig) {
    let attestor = web::Data::new(Attestor::from_env());
    if !attestor.is_configured() {
        log::warn!("BLOCRA_SIGNING_SECRET not set; signed reports (?signed=true) answer 503");
    }
    cfg.service(
        web::scope("/reports")
            .app_data(web::Data::new(StellarService::from_env()))
            .app_data(attestor.clone())
            .route("/subjects", web::get().to(subjects))
            .route("/traction", web::get().to(traction))
            .service(web::resource("/email").app_data(web::Data::new(Mailer::from_env())).route(web::post().to(email_pdf))),
    )
    .service(web::scope("/attestation").app_data(attestor).route("/key", web::get().to(signing_key)));
}

/// GET /api/attestation/key: the public key reports are signed with.
/// The public key reports are signed with.
#[utoipa::path(
    get,
    path = "/api/attestation/key",
    tag = "reports",
    responses(
        (status = 200, description = "BlocRA's report signing key", body = crate::routes::openapi::SigningKey),
        (status = 503, description = "This server does not sign reports", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn signing_key(attestor: web::Data<Attestor>) -> HttpResponse {
    match attestor.signer() {
        Some(signer) => HttpResponse::Ok().json(json!({
            "success": true, "algorithm": "ed25519", "signer": signer,
            "method_version": METHOD_VERSION, "chains": REPORT_CHAINS,
        })),
        None => HttpResponse::ServiceUnavailable().json(json!({
            "success": false, "message": "This server does not sign reports (BLOCRA_SIGNING_SECRET is not set)"
        })),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct SubjectsQuery {
    /// `contract` (default) or `asset`.
    kind: Option<String>,
    /// The last N days (1 to the report maximum). Give either `days`, `range` or `from`/`to`.
    days: Option<i64>,
    /// `today`, `7d`, `2w`, `1m`, `1y`, `all`, ...
    range: Option<String>,
    /// Start date, `YYYY-MM-DD` (UTC).
    from: Option<String>,
    /// End date, `YYYY-MM-DD` (UTC); defaults to today.
    to: Option<String>,
    /// How many to return (default 20).
    limit: Option<i64>,
}

/// The report period from `days` (the last N days, as before), `range`
/// (`today`, `7d`, `2w`, `1m`, `1y`, `all`, ...) or `from`/`to` dates.
/// Reports cover whole UTC days; a range is widened to the days it touches.
async fn report_period(
    store: &Analytics,
    days: Option<i64>,
    range: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<ReportPeriod, AppError> {
    let custom = range.is_some() || from.is_some() || to.is_some();
    if let Some(d) = days {
        if custom {
            return Err(AppError::BadRequest("Give either days, range or from/to".into()));
        }
        if !(1..=reports::MAX_REPORT_DAYS).contains(&d) {
            return Err(AppError::BadRequest(format!("days must be 1 to {}", reports::MAX_REPORT_DAYS)));
        }
        return Ok(ReportPeriod::LastDays(d));
    }
    let frame = time_range::parse(range, from, to, crate::services::analytics::now(), store.data_start().await?)?;
    let label = frame.label.as_str();
    // "7d" and "today" keep meaning the last N collected days.
    if label == "today" {
        return Ok(ReportPeriod::LastDays(1));
    }
    if let Some(n) = label.strip_suffix('d').and_then(|n| n.parse::<i64>().ok()) {
        if n > reports::MAX_REPORT_DAYS {
            return Err(AppError::BadRequest(format!("Reports cover at most {} days", reports::MAX_REPORT_DAYS)));
        }
        return Ok(ReportPeriod::LastDays(n));
    }
    let span = frame.report_days();
    Ok(ReportPeriod::Span { from: span.from, to: span.to, label: frame.label })
}

fn failure(e: AppError) -> HttpResponse {
    match e {
        AppError::NotFound(m) => HttpResponse::NotFound().json(json!({ "success": false, "message": m })),
        AppError::BadRequest(m) => HttpResponse::BadRequest().json(json!({ "success": false, "message": m })),
        e => e.error_response(),
    }
}

/// GET /api/reports/subjects?kind=contract|asset&days=7&limit=20
#[utoipa::path(
    get,
    path = "/api/reports/subjects",
    tag = "reports",
    params(SubjectsQuery),
    responses(
        (status = 200, description = "The most active contracts or assets in the period", body = crate::routes::openapi::Subjects),
        (status = 400, description = "Invalid period", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn subjects(store: web::Data<Analytics>, q: web::Query<SubjectsQuery>) -> HttpResponse {
    let kind = match q.kind.as_deref().unwrap_or("contract") {
        "asset" => "asset",
        _ => "contract",
    };
    let period = match report_period(&store, q.days, q.range.as_deref(), q.from.as_deref(), q.to.as_deref()).await {
        Ok(p) => p,
        Err(e) => return failure(e),
    };
    match reports::top_subjects(&store, kind, &period, q.limit.unwrap_or(20)).await {
        Ok(list) => HttpResponse::Ok().json(json!({ "success": true, "kind": kind, "subjects": list })),
        Err(e) => failure(e),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct TractionQuery {
    /// A contract id (`C...`), `XLM`, or an asset as `CODE:ISSUER`.
    subject: String,
    /// The last N days (1 to the report maximum). Give either `days`, `range` or `from`/`to`.
    days: Option<i64>,
    /// `today`, `7d`, `2w`, `1m`, `1y`, `all`, ...
    range: Option<String>,
    /// Start date, `YYYY-MM-DD` (UTC).
    from: Option<String>,
    /// End date, `YYYY-MM-DD` (UTC); defaults to today.
    to: Option<String>,
    /// Only `stellar` today.
    chain: Option<String>,
    /// `true`: return the report signed by this server (`signed`) instead of `report`.
    signed: Option<bool>,
    /// Comma-separated relayer accounts the project runs.
    relayers: Option<String>,
}

/// GET /api/reports/traction?subject=C...|XLM|CODE:ISSUER&days=7[&chain=stellar][&signed=true]
/// (or range=today|7d|2w|1m|1y|all, or from=YYYY-MM-DD[&to=YYYY-MM-DD] instead of days)
///
/// With signed=true the response is `{success, signed: {report_json, attestation}}`,
/// where attestation is BlocRA's Ed25519 signature over report_json.
#[utoipa::path(
    get,
    path = "/api/reports/traction",
    tag = "reports",
    params(TractionQuery),
    responses(
        (status = 200, description = "The traction report, or the signed envelope with `signed=true`", body = crate::routes::openapi::Traction),
        (status = 400, description = "Invalid subject, chain or period", body = crate::routes::openapi::Failure),
        (status = 404, description = "Nothing stored for this subject", body = crate::routes::openapi::Failure),
        (status = 503, description = "`signed=true` but this server has no signing key", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn traction(
    store: web::Data<Analytics>,
    stellar: web::Data<StellarService>,
    attestor: web::Data<Attestor>,
    q: web::Query<TractionQuery>,
) -> HttpResponse {
    let chain = q.chain.as_deref().unwrap_or("stellar").to_ascii_lowercase();
    if !REPORT_CHAINS.contains(&chain.as_str()) {
        return HttpResponse::BadRequest().json(json!({
            "success": false,
            "message": format!("Traction reports are not available for '{chain}' yet. Supported: {}.", REPORT_CHAINS.join(", "))
        }));
    }
    let relayers: Vec<String> = q
        .relayers
        .as_deref()
        .map(|r| r.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    let period = match report_period(&store, q.days, q.range.as_deref(), q.from.as_deref(), q.to.as_deref()).await {
        Ok(p) => p,
        Err(e) => return failure(e),
    };
    let report = match reports::traction_report(&store, &stellar, &q.subject, &period, &relayers).await {
        Ok(r) => r,
        Err(e) => return failure(e),
    };
    if q.signed.unwrap_or(false) {
        return match attestor.sign(&report) {
            Some(envelope) => HttpResponse::Ok().json(json!({ "success": true, "signed": envelope })),
            None => HttpResponse::ServiceUnavailable().json(json!({
                "success": false,
                "message": "This server does not sign reports (BLOCRA_SIGNING_SECRET is not set)"
            })),
        };
    }
    HttpResponse::Ok().json(json!({ "success": true, "report": report }))
}


/// At most this many recipients per email.
const MAX_EMAIL_TO: usize = 3;

#[derive(Deserialize, utoipa::ToSchema)]
pub(crate) struct EmailPdfBody {
    /// One address, or several separated by commas (at most 3).
    to: String,
    /// The report PDF, base64 (a `data:application/pdf;base64,` prefix is allowed).
    pdf_base64: String,
    /// File name for the attachment, e.g. `blocra-stellar-cdl74rf5blyr-2026-12-25-7d.pdf`.
    filename: Option<String>,
    /// The report title shown in the subject line, e.g. `Contract CDL74R…IGWA`.
    title: Option<String>,
}

/// Emails a report PDF you built on the Reports page. You must be signed in;
/// replies go to your address. The subject and text are fixed, so this can't
/// be used to send arbitrary mail.
#[utoipa::path(
    post,
    path = "/api/reports/email",
    tag = "reports",
    request_body = EmailPdfBody,
    security(("session" = []), ("csrf" = [])),
    responses(
        (status = 200, description = "`{success, sent_to, message_id}`", body = Object),
        (status = 400, description = "Invalid recipients or attachment", body = crate::routes::openapi::Failure),
        (status = 401, description = "Sign in to email a report", body = crate::routes::openapi::Failure),
        (status = 503, description = "Email is not set up on this server", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn email_pdf(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    mailer: web::Data<Mailer>,
    body: web::Json<EmailPdfBody>,
) -> HttpResponse {
    let bad = |m: &str| HttpResponse::BadRequest().json(json!({ "success": false, "message": m }));
    let user = match extract_user_id(&req) {
        Ok(u) => u,
        Err(_) => return HttpResponse::Unauthorized().json(json!({ "success": false, "message": "Sign in to email a report." })),
    };
    if !mailer.is_configured() {
        return HttpResponse::ServiceUnavailable().json(json!({ "success": false, "message": Mailer::not_configured_message() }));
    }
    let to: Vec<String> = body.to.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    if to.is_empty() || to.len() > MAX_EMAIL_TO || !to.iter().all(|t| email::valid_address(t)) {
        return bad("Enter up to 3 valid email addresses, separated by commas.");
    }
    let b64 = body.pdf_base64.trim();
    let b64 = b64.strip_prefix("data:application/pdf;base64,").unwrap_or(b64);
    let pdf = match base64::engine::general_purpose::STANDARD.decode(b64) {
        Ok(bytes) if bytes.starts_with(b"%PDF") && bytes.len() <= email::MAX_ATTACHMENT_BYTES => bytes,
        Ok(bytes) if bytes.len() > email::MAX_ATTACHMENT_BYTES => return bad("The PDF is larger than 10 MB."),
        _ => return bad("pdf_base64 is not a base64 PDF."),
    };
    let own: Option<String> = match sqlx::query_scalar("SELECT email FROM users WHERE id = ?").bind(user).fetch_optional(pool.get_ref()).await {
        Ok(e) => e.flatten(),
        Err(e) => return AppError::from(e).error_response(),
    };
    let Some(own) = own.filter(|e| email::valid_address(e)) else {
        return bad("Your account has no email address to send from; sign in with Google or GitHub.");
    };
    // Only letters, digits and a few separators: the title goes in a header.
    let title: String = body
        .title
        .as_deref()
        .unwrap_or("Traction report")
        .chars()
        .filter(|c| c.is_alphanumeric() || " .-_…·()".contains(*c))
        .take(80)
        .collect();
    let title = if title.trim().is_empty() { "Traction report".to_string() } else { title.trim().to_string() };
    let filename = body
        .filename
        .as_deref()
        .map(|f| f.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).take(120).collect::<String>())
        .filter(|f| f.ends_with(".pdf") && f.len() > 4)
        .unwrap_or_else(|| "blocra-report.pdf".into());
    let subject = format!("BlocRA report: {title}");
    let text = format!(
        "{own} sent you a BlocRA report: {title}.\n\nThe PDF is attached. The signed .md and .json versions can be checked by anyone at https://blocra-app.vercel.app/verify or with `blocra verify`.\n\nReply to this email to reach {own}.\n"
    );
    let html = format!(
        "<p>{} sent you a BlocRA report: <strong>{}</strong>.</p><p>The PDF is attached. Signed versions of a report can be checked by anyone on <a href=\"https://blocra-app.vercel.app/verify\">Verify a report</a> or with <code>blocra verify</code>.</p><p style=\"color:#666;font-size:12px\">Reply to this email to reach {}.</p>",
        email::escape_html(&own),
        email::escape_html(&title),
        email::escape_html(&own),
    );
    let msg = Message { to: to.clone(), reply_to: own, subject, text, html, attachment: Some((filename, pdf)) };
    match mailer.send(&msg).await {
        Ok(id) => HttpResponse::Ok().json(json!({ "success": true, "sent_to": to, "message_id": id })),
        Err(e) => e.error_response(),
    }
}


#[cfg(test)]
mod email_tests {
    use super::*;
    use crate::auth::session;
    use actix_web::{http::StatusCode, test, App};
    use serde_json::Value;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::io::{Read, Write};

    const PDF: &[u8] = b"%PDF-1.4\n% test\n";

    /// A one-shot HTTP server that answers like Resend and returns the body it got.
    fn mock_resend() -> (String, std::thread::JoinHandle<String>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/emails", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 { break; }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let Some(i) = text.find("\r\n\r\n") {
                    let len = text[..i].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    if buf.len() >= i + 4 + len { break; }
                }
            }
            let body = r#"{"id":"msg_test"}"#;
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            let text = String::from_utf8_lossy(&buf).to_string();
            text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default()
        });
        (url, h)
    }

    async fn pool_with_user() -> (DbPool, String, String) {
        std::env::set_var("JWT_SECRET", "test-secret-0123456789abcdef0123456789"); // gitleaks:allow (test-only value)
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let id: i64 = sqlx::query_scalar("INSERT INTO users (email, username, role) VALUES ('sender@example.com', 'u', 'user') RETURNING id")
            .fetch_one(&pool).await.unwrap();
        let (token, csrf) = session::create(&pool, id).await.unwrap();
        (pool, token, csrf)
    }

    macro_rules! app {
        ($pool:expr, $mailer:expr) => {
            test::init_service(
                App::new()
                    .app_data(web::Data::new($pool.clone()))
                    .app_data(web::Data::new($mailer))
                    .wrap(session::SessionMiddleware)
                    .route("/api/reports/email", web::post().to(email_pdf)),
            )
            .await
        };
    }

    fn post(token: Option<&str>, csrf: &str, body: Value) -> test::TestRequest {
        let mut r = test::TestRequest::post().uri("/api/reports/email").insert_header(("X-CSRF-Token", csrf.to_string())).set_json(body);
        if let Some(t) = token {
            r = r.insert_header(("Cookie", format!("{}={t}", session::session_cookie_name())));
        }
        r
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[actix_web::test]
    async fn email_needs_sign_in_and_a_mailer() {
        let (pool, token, csrf) = pool_with_user().await;
        let app = app!(pool, Mailer::unconfigured());
        let r = test::call_service(&app, post(None, &csrf, json!({ "to": "a@example.com", "pdf_base64": b64(PDF) })).to_request()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = test::call_service(&app, post(Some(&token), &csrf, json!({ "to": "a@example.com", "pdf_base64": b64(PDF) })).to_request()).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = test::read_body_json(r).await;
        assert!(v["message"].as_str().unwrap().contains("RESEND_API_KEY"));
    }

    #[actix_web::test]
    async fn email_rejects_bad_input_before_sending() {
        let (pool, token, csrf) = pool_with_user().await;
        // Port 9 is never contacted: every request below fails validation first.
        let app = app!(pool, Mailer::for_test("http://127.0.0.1:9/emails"));
        for body in [
            json!({ "to": "not-an-address", "pdf_base64": b64(PDF) }),
            json!({ "to": "a@x.com,b@x.com,c@x.com,d@x.com", "pdf_base64": b64(PDF) }),
            json!({ "to": "a@example.com", "pdf_base64": b64(b"<html>not a pdf</html>") }),
            json!({ "to": "a@example.com", "pdf_base64": "%%%" }),
            json!({ "to": "Eve <a@example.com>", "pdf_base64": b64(PDF) }),
        ] {
            let r = test::call_service(&app, post(Some(&token), &csrf, body.clone()).to_request()).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[actix_web::test]
    async fn email_sends_the_pdf_with_a_fixed_text_and_reply_to_the_sender() {
        let (pool, token, csrf) = pool_with_user().await;
        let (url, got) = mock_resend();
        let app = app!(pool, Mailer::for_test(&url));
        let r = test::call_service(
            &app,
            post(Some(&token), &csrf, json!({
                "to": "investor@example.com, cfo@example.com",
                "pdf_base64": format!("data:application/pdf;base64,{}", b64(PDF)),
                "filename": "blocra-report.pdf\r\nBcc: x@evil.test",
                "title": "Contract CDL74R…IGWA\r\nBcc: x@evil.test",
            })).to_request(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = test::read_body_json(r).await;
        assert_eq!(v["sent_to"], json!(["investor@example.com", "cfo@example.com"]));
        let sent: Value = serde_json::from_str(&got.join().unwrap()).unwrap();
        assert_eq!(sent["to"], json!(["investor@example.com", "cfo@example.com"]));
        assert_eq!(sent["reply_to"], "sender@example.com");
        let subject = sent["subject"].as_str().unwrap();
        assert!(subject.starts_with("BlocRA report: Contract CDL74R…IGWA"), "{subject}");
        assert!(!subject.contains('\n') && !subject.contains('\r') && !subject.contains('@'), "{subject}");
        let att = &sent["attachments"][0];
        assert_eq!(att["filename"], "blocra-report.pdf");
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(att["content"].as_str().unwrap()).unwrap(), PDF);
    }
}
