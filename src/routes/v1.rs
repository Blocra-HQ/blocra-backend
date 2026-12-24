//! The public API, for a team's own servers and embeds.
//!
//! Authenticated with a project API key (`Authorization: Bearer blc_…`) and
//! nothing else: no session cookie is read under /api/v1, so there is no
//! CSRF token. Server-side calls send no `Origin` and pass straight through.
//! Browsers may call the GET routes from any site, but only with a
//! publishable key; a secret key sent from a web page is refused.
use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;
use serde_json::{json, Value};
use utoipa::{IntoParams, ToSchema};

use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::api_keys::{authenticate, authenticate_any};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/v1")
            .app_data(web::JsonConfig::default().limit(MAX_BODY))
            .route("/events", web::post().to(post_events))
            .route("/metrics", web::get().to(metrics))
            .route("/project", web::get().to(project))
            .configure(super::proof_reports::configure_v1),
    );
}

pub const MAX_EVENTS: usize = 500;
const MAX_BODY: usize = 1024 * 1024;
const MAX_PROPERTIES: usize = 8 * 1024;
const MAX_RANGE_DAYS: i64 = 366;
/// Events may be back-dated up to five years and run a day ahead (clock skew).
const OLDEST: i64 = 5 * 365 * 86_400;
const AHEAD: i64 = 86_400;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// An event as stored.
#[derive(Debug, PartialEq)]
pub struct Event {
    pub name: String,
    pub idempotency_key: String,
    pub occurred_at: i64,
    pub account: Option<String>,
    pub tx_hash: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    pub properties: String,
}

fn time(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp()).or_else(|| s.parse().ok()),
        _ => None,
    }
}

fn opt_str<'a>(e: &'a Value, f: &str) -> Result<Option<&'a str>, String> {
    match e.get(f) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("{f} must be a string")),
    }
}

fn is_asset(s: &str) -> bool {
    if s == "XLM" {
        return true;
    }
    let (code, issuer) = match s.split_once(':') {
        Some((c, i)) => (c, Some(i)),
        None => (s, None),
    };
    (1..=12).contains(&code.len())
        && code.chars().all(|c| c.is_ascii_alphanumeric())
        && issuer.is_none_or(crate::auth::stellar_wallet::is_valid_account)
}

fn is_decimal(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    let (int, frac) = s.split_once('.').unwrap_or((s, "0"));
    !int.is_empty() && !frac.is_empty() && s.len() <= 40 && int.bytes().all(|b| b.is_ascii_digit()) && frac.bytes().all(|b| b.is_ascii_digit())
}

/// Checks one event. Errors are the message returned for that index.
pub fn validate_event(e: &Value, now: i64) -> Result<Event, String> {
    if !e.is_object() {
        return Err("event must be an object".into());
    }
    let name = opt_str(e, "name")?.ok_or("name is required")?;
    if name.len() > 100 || !name.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-/ ".contains(c)) {
        return Err("name must be up to 100 letters, digits, spaces or _ . : - /".into());
    }
    let key = opt_str(e, "idempotency_key")?.ok_or("idempotency_key is required")?;
    if key.len() > 200 || key.chars().any(|c| c.is_control()) {
        return Err("idempotency_key must be up to 200 printable characters".into());
    }
    let occurred_at = match e.get("occurred_at") {
        None | Some(Value::Null) => now,
        Some(v) => time(v).ok_or("occurred_at must be unix seconds or an RFC 3339 time")?,
    };
    if occurred_at < now - OLDEST || occurred_at > now + AHEAD {
        return Err("occurred_at must be within the last five years and not in the future".into());
    }
    let account = opt_str(e, "account")?;
    if let Some(a) = account {
        let valid = crate::auth::stellar_wallet::is_valid_account(a) || stellar_strkey::Contract::from_string(a).is_ok();
        if !valid {
            return Err("account must be a Stellar account (G…) or contract (C…)".into());
        }
    }
    let tx_hash = opt_str(e, "tx_hash")?.map(str::to_ascii_lowercase);
    if let Some(h) = &tx_hash {
        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("tx_hash must be 64 hex characters".into());
        }
    }
    let amount = match e.get("amount") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if is_decimal(s) => Some(s.clone()),
        Some(Value::Number(n)) if is_decimal(&n.to_string()) => Some(n.to_string()),
        Some(_) => return Err("amount must be a decimal number, like \"12.50\"".into()),
    };
    let asset = opt_str(e, "asset")?;
    if let Some(a) = asset {
        if !is_asset(a) {
            return Err("asset must be XLM, a code or CODE:ISSUER".into());
        }
    }
    let properties = match e.get("properties") {
        None | Some(Value::Null) => "{}".to_string(),
        Some(p @ Value::Object(_)) => p.to_string(),
        Some(_) => return Err("properties must be an object".into()),
    };
    if properties.len() > MAX_PROPERTIES {
        return Err(format!("properties is larger than {MAX_PROPERTIES} bytes"));
    }
    Ok(Event {
        name: name.trim().to_string(),
        idempotency_key: key.to_string(),
        occurred_at,
        account: account.map(String::from),
        tx_hash,
        amount,
        asset: asset.map(String::from),
        properties,
    })
}

/// The project's `events` source, created on first use, so deleting it
/// deletes the events.
async fn events_source(tx: &mut sqlx::SqliteConnection, project_id: i64) -> Result<i64, AppError> {
    let found: Option<(i64,)> = sqlx::query_as("SELECT id FROM project_sources WHERE project_id = ? AND kind = 'events' ORDER BY id LIMIT 1")
        .bind(project_id)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some((id,)) = found {
        return Ok(id);
    }
    let t = now();
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO project_sources (project_id, kind, name, config, status, created_at, updated_at) VALUES (?, 'events', 'App events', '{}', 'ok', ?, ?) RETURNING id",
    )
    .bind(project_id)
    .bind(t)
    .bind(t)
    .fetch_one(&mut *tx)
    .await?;
    Ok(id)
}

#[derive(Deserialize, ToSchema)]
pub struct EventBatch {
    /// Up to 500 events. Each: `{name, idempotency_key, occurred_at?, account?, tx_hash?, amount?, asset?, properties?}`.
    #[schema(value_type = Vec<Object>)]
    events: Vec<Value>,
}

/// Send events (scope `events:write`).
///
/// Each event needs a `name` and an `idempotency_key`; an event whose key the
/// project has already seen is counted in `duplicates` and not stored again.
/// Invalid events are listed in `rejected` by index; the rest are stored.
#[utoipa::path(post, path = "/api/v1/events", tag = "public api", security(("api_key" = [])),
    request_body = EventBatch,
    responses((status = 200, description = "Stored", body = crate::routes::openapi::EventsResult),
              (status = 400, description = "Not a batch, or more than 500 events", body = crate::routes::openapi::Failure),
              (status = 401, description = "Missing, unknown, revoked or expired key", body = crate::routes::openapi::Failure),
              (status = 403, description = "Key lacks events:write", body = crate::routes::openapi::Failure)))]
pub(crate) async fn post_events(req: HttpRequest, pool: web::Data<DbPool>, body: web::Json<EventBatch>) -> Result<HttpResponse, AppError> {
    let key = authenticate(&req, pool.get_ref(), "events:write").await?;
    let events = &body.events;
    if events.is_empty() {
        return Err(AppError::BadRequest("events is empty".into()));
    }
    if events.len() > MAX_EVENTS {
        return Err(AppError::BadRequest(format!("Send at most {MAX_EVENTS} events per request")));
    }
    let t = now();
    let mut rejected = Vec::new();
    let mut valid = Vec::new();
    for (i, e) in events.iter().enumerate() {
        match validate_event(e, t) {
            Ok(ev) => valid.push(ev),
            Err(message) => rejected.push(json!({ "index": i, "message": message })),
        }
    }
    let (mut accepted, mut duplicates) = (0u64, 0u64);
    if !valid.is_empty() {
        let mut tx = pool.begin().await?;
        let source = events_source(&mut tx, key.project_id).await?;
        for ev in &valid {
            let r = sqlx::query(
                "INSERT INTO app_events (project_id, source_id, name, idempotency_key, occurred_at, received_at, account, tx_hash, amount, asset, properties) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (project_id, idempotency_key) DO NOTHING",
            )
            .bind(key.project_id)
            .bind(source)
            .bind(&ev.name)
            .bind(&ev.idempotency_key)
            .bind(ev.occurred_at)
            .bind(t)
            .bind(&ev.account)
            .bind(&ev.tx_hash)
            .bind(&ev.amount)
            .bind(&ev.asset)
            .bind(&ev.properties)
            .execute(&mut *tx)
            .await?;
            if r.rows_affected() == 1 {
                accepted += 1;
            } else {
                duplicates += 1;
            }
        }
        tx.commit().await?;
    }
    Ok(HttpResponse::Ok().json(json!({ "success": true, "accepted": accepted, "duplicates": duplicates, "rejected": rejected })))
}

#[derive(Deserialize, IntoParams)]
pub struct MetricsQuery {
    /// Start: unix seconds, RFC 3339 or YYYY-MM-DD. Default: 30 days before `to`.
    from: Option<String>,
    /// End (exclusive): unix seconds, RFC 3339 or YYYY-MM-DD. Default: now (inclusive).
    to: Option<String>,
    /// Only this event name.
    name: Option<String>,
}

fn parse_when(s: &str) -> Option<i64> {
    time(&Value::String(s.to_string())).or_else(|| {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp())
    })
}

/// Event metrics (scope `metrics:read`): counts by name and by day (UTC), and amount sums by asset.
#[utoipa::path(get, path = "/api/v1/metrics", tag = "public api", security(("api_key" = [])),
    params(MetricsQuery),
    responses((status = 200, description = "Metrics over [from, to)", body = crate::routes::openapi::Metrics),
              (status = 400, description = "Bad range", body = crate::routes::openapi::Failure),
              (status = 401, description = "Missing, unknown, revoked or expired key", body = crate::routes::openapi::Failure),
              (status = 403, description = "Key lacks metrics:read", body = crate::routes::openapi::Failure)))]
pub(crate) async fn metrics(req: HttpRequest, pool: web::Data<DbPool>, q: web::Query<MetricsQuery>) -> Result<HttpResponse, AppError> {
    let key = authenticate(&req, pool.get_ref(), "metrics:read").await?;
    let bad = |f: &str| AppError::BadRequest(format!("{f} must be unix seconds, RFC 3339 or YYYY-MM-DD"));
    let to = match &q.to {
        Some(s) => parse_when(s).ok_or_else(|| bad("to"))?,
        // `to` is exclusive: include events stamped this second.
        None => now() + 1,
    };
    let from = match &q.from {
        Some(s) => parse_when(s).ok_or_else(|| bad("from"))?,
        None => to - 30 * 86_400,
    };
    if from >= to {
        return Err(AppError::BadRequest("from must be before to".into()));
    }
    if to - from > MAX_RANGE_DAYS * 86_400 {
        return Err(AppError::BadRequest(format!("The range can be at most {MAX_RANGE_DAYS} days")));
    }
    let name = q.name.as_deref().filter(|n| !n.is_empty());
    let filter = "project_id = ? AND occurred_at >= ? AND occurred_at < ? AND (? IS NULL OR name = ?)";
    let p = key.project_id;

    let by_name: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT name, COUNT(*) FROM app_events WHERE {filter} GROUP BY name ORDER BY COUNT(*) DESC, name"
    )))
    .bind(p).bind(from).bind(to).bind(name).bind(name)
    .fetch_all(pool.get_ref())
    .await?;
    let by_day: Vec<(String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT date(occurred_at, 'unixepoch'), name, COUNT(*) FROM app_events WHERE {filter} GROUP BY 1, 2 ORDER BY 1, 2"
    )))
    .bind(p).bind(from).bind(to).bind(name).bind(name)
    .fetch_all(pool.get_ref())
    .await?;
    let amounts: Vec<(String, f64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT asset, SUM(CAST(amount AS REAL)), COUNT(*) FROM app_events WHERE {filter} AND amount IS NOT NULL AND asset IS NOT NULL GROUP BY asset ORDER BY asset"
    )))
    .bind(p).bind(from).bind(to).bind(name).bind(name)
    .fetch_all(pool.get_ref())
    .await?;
    let recipes: Vec<(i64, String, Option<String>, String)> =
        sqlx::query_as("SELECT id, name, category, kind FROM metric_recipes WHERE project_id = ? ORDER BY id")
            .bind(p)
            .fetch_all(pool.get_ref())
            .await?;

    Ok(HttpResponse::Ok().json(json!({
        "success": true,
        "project_id": p,
        "from": from,
        "to": to,
        "name": name,
        "total": by_name.iter().map(|(_, c)| c).sum::<i64>(),
        "by_name": by_name.iter().map(|(n, c)| json!({ "name": n, "count": c })).collect::<Vec<_>>(),
        "by_day": by_day.iter().map(|(d, n, c)| json!({ "day": d, "name": n, "count": c })).collect::<Vec<_>>(),
        "amounts": amounts.iter().map(|(a, s, c)| json!({ "asset": a, "sum": s, "count": c })).collect::<Vec<_>>(),
        // Recipes are listed; their values are computed by the recipe routes.
        "recipes": recipes.iter().map(|(id, n, cat, k)| json!({ "id": id, "name": n, "category": cat, "kind": k })).collect::<Vec<_>>(),
    })))
}

/// The key's project (any valid key): name, links and its public sources.
#[utoipa::path(get, path = "/api/v1/project", tag = "public api", security(("api_key" = [])),
    responses((status = 200, description = "The project", body = crate::routes::openapi::PublicProject),
              (status = 401, description = "Missing, unknown, revoked or expired key", body = crate::routes::openapi::Failure)))]
pub(crate) async fn project(req: HttpRequest, pool: web::Data<DbPool>) -> Result<HttpResponse, AppError> {
    let key = authenticate_any(&req, pool.get_ref()).await?;
    let (id, name, description, logo_url, github_repo): (i64, String, Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("SELECT id, name, description, logo_url, github_repo FROM projects WHERE id = ?")
            .bind(key.project_id)
            .fetch_one(pool.get_ref())
            .await?;
    let sources: Vec<(i64, String, String, String, Option<i64>)> =
        sqlx::query_as("SELECT id, kind, name, config, verified_at FROM project_sources WHERE project_id = ? ORDER BY id")
            .bind(id)
            .fetch_all(pool.get_ref())
            .await?;
    // Only on-chain and GitHub settings are public; URLs and hosts of
    // private systems stay private.
    let sources: Vec<Value> = sources
        .into_iter()
        .map(|(sid, kind, name, config, verified_at)| {
            let public = matches!(kind.as_str(), "stellar_contract" | "stellar_asset" | "github");
            let config = if public { serde_json::from_str(&config).unwrap_or(Value::Null) } else { Value::Null };
            json!({ "id": sid, "kind": kind, "name": name, "config": config, "verified": verified_at.is_some(), "verified_at": verified_at })
        })
        .collect();
    Ok(HttpResponse::Ok().json(json!({
        "success": true,
        "project": { "id": id, "name": name, "description": description, "logo_url": logo_url, "github_repo": github_repo },
        "sources": sources,
        "key": { "id": key.key_id, "kind": key.kind.as_str(), "scopes": key.scopes },
    })))
}

/// CORS for the public API: any site may make GET requests to /api/v1
/// (with a publishable key; secret keys from web pages are refused by
/// `api_keys::authenticate`). Used by the app's CORS middleware.
pub fn cors_allows(head: &actix_web::dev::RequestHead) -> bool {
    if !head.uri.path().starts_with("/api/v1/") {
        return false;
    }
    let preflight_get = head.method == actix_web::http::Method::OPTIONS
        && head.headers.get("access-control-request-method").and_then(|m| m.to_str().ok()) == Some("GET");
    head.method == actix_web::http::Method::GET || preflight_get
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_validation() {
        let t = 1_800_000_000;
        let ok = validate_event(&json!({"name": "signup", "idempotency_key": "u1"}), t).unwrap();
        assert_eq!(ok.occurred_at, t);
        assert_eq!(ok.properties, "{}");
        let full = validate_event(
            &json!({"name": "deposit", "idempotency_key": "d1", "occurred_at": "2027-01-01T00:00:00Z",
                    "tx_hash": "AB".repeat(32), "amount": 12.5, "asset": "XLM", "properties": {"plan": "pro"}}),
            t,
        )
        .unwrap();
        assert_eq!(full.tx_hash.as_deref(), Some(&*"ab".repeat(32)));
        assert_eq!(full.amount.as_deref(), Some("12.5"));
        for bad in [
            json!("x"),
            json!({"idempotency_key": "k"}),
            json!({"name": "x"}),
            json!({"name": "a;drop", "idempotency_key": "k"}),
            json!({"name": "x", "idempotency_key": "k", "occurred_at": t + 2 * 86_400}),
            json!({"name": "x", "idempotency_key": "k", "occurred_at": "yesterday"}),
            json!({"name": "x", "idempotency_key": "k", "account": "GABC"}),
            json!({"name": "x", "idempotency_key": "k", "tx_hash": "zz"}),
            json!({"name": "x", "idempotency_key": "k", "amount": "1e5"}),
            json!({"name": "x", "idempotency_key": "k", "amount": "12."}),
            json!({"name": "x", "idempotency_key": "k", "asset": "US$"}),
            json!({"name": "x", "idempotency_key": "k", "asset": "USDC:GNOPE"}),
            json!({"name": "x", "idempotency_key": "k", "properties": [1]}),
            json!({"name": "x", "idempotency_key": "k", "properties": {"a": "b".repeat(9000)}}),
        ] {
            assert!(validate_event(&bad, t).is_err(), "{bad}");
        }
    }

    #[test]
    fn dates() {
        assert_eq!(parse_when("1700000000"), Some(1_700_000_000));
        assert_eq!(parse_when("2026-01-01"), Some(1_767_225_600));
        assert_eq!(parse_when("2026-01-01T00:00:00Z"), Some(1_767_225_600));
        assert_eq!(parse_when("soon"), None);
    }
}
