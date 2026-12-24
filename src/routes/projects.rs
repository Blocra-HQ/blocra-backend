//! Projects, their data sources and API keys.
//!
//! Every route needs a session, and a project is only visible to its owner:
//! someone else's project answers 404, exactly like one that doesn't exist.
//! Source secrets (REST tokens, database passwords) are sealed with
//! `services::credentials` and never returned; responses say `has_secret`.
use actix_web::{web, HttpRequest, HttpResponse};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use utoipa::ToSchema;

use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::{api_keys, credentials, ownership};
use crate::utils::jwt::extract_user_id;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/projects")
            .route("", web::get().to(list_projects))
            .route("", web::post().to(create_project))
            .route("/{id}", web::get().to(get_project))
            .route("/{id}", web::patch().to(update_project))
            .route("/{id}", web::delete().to(delete_project))
            .route("/{id}/sources", web::get().to(list_sources))
            .route("/{id}/sources", web::post().to(create_source))
            .route("/{id}/sources/{sid}", web::get().to(get_source))
            .route("/{id}/sources/{sid}", web::delete().to(delete_source))
            .route("/{id}/sources/{sid}/verify/challenge", web::post().to(verify_challenge))
            .route("/{id}/sources/{sid}/verify", web::post().to(verify_source))
            .route("/{id}/keys", web::get().to(list_keys))
            .route("/{id}/keys", web::post().to(create_key))
            .route("/{id}/keys/{kid}", web::delete().to(revoke_key)),
    );
}

/// id, name, description, logo_url, github_repo, created_at, updated_at
type ProjectRow = (i64, String, Option<String>, Option<String>, Option<String>, i64, i64);
/// id, name, kind, prefix, scopes, created_at, expires_at, revoked_at, last_used_at
type KeyRow = (i64, String, String, String, String, i64, Option<i64>, Option<i64>, Option<i64>);

const MAX_PROJECTS: i64 = 50;
const MAX_SOURCES: i64 = 50;
const MAX_ACTIVE_KEYS: i64 = 25;
pub const SOURCE_KINDS: [&str; 7] = ["stellar_contract", "stellar_asset", "rest", "postgres", "events", "file", "github"];

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn ok(body: Value) -> HttpResponse {
    let mut b = json!({ "success": true });
    if let (Some(o), Value::Object(extra)) = (b.as_object_mut(), body) {
        o.extend(extra);
    }
    HttpResponse::Ok().json(b)
}

fn unavailable(msg: &str) -> HttpResponse {
    HttpResponse::ServiceUnavailable().json(json!({ "success": false, "message": msg }))
}

/* ---------- Ownership ---------- */

/// The project if `user_id` owns it; 404 otherwise.
pub async fn owned_project(pool: &DbPool, user_id: i64, id: i64) -> Result<Value, AppError> {
    let row: Option<ProjectRow> = sqlx::query_as(
        "SELECT id, name, description, logo_url, github_repo, created_at, updated_at FROM projects WHERE id = ? AND owner_id = ?",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let (id, name, description, logo_url, github_repo, created_at, updated_at) =
        row.ok_or_else(|| AppError::NotFound("No such project".into()))?;
    Ok(json!({
        "id": id, "name": name, "description": description, "logo_url": logo_url,
        "github_repo": github_repo, "created_at": created_at, "updated_at": updated_at,
    }))
}

/// The source if it belongs to a project `user_id` owns; 404 otherwise.
/// Returns the public JSON plus the sealed secret (never sent out).
pub async fn owned_source(pool: &DbPool, user_id: i64, project_id: i64, sid: i64) -> Result<(Value, Option<String>), AppError> {
    owned_project(pool, user_id, project_id).await?;
    let row = sqlx::query_as::<_, SourceRow>(sqlx::AssertSqlSafe(format!("{SOURCE_SELECT} WHERE id = ? AND project_id = ?")))
        .bind(sid)
        .bind(project_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound("No such source".into()))?;
    let secret = row.secret_enc.clone();
    Ok((row.to_json(), secret))
}

const SOURCE_SELECT: &str = "SELECT id, project_id, kind, name, config, secret_enc, status, last_error, last_checked_at, \
     verified_at, verified_by, verify_method, created_at, updated_at FROM project_sources";

#[derive(sqlx::FromRow)]
struct SourceRow {
    id: i64,
    project_id: i64,
    kind: String,
    name: String,
    config: String,
    secret_enc: Option<String>,
    status: String,
    last_error: Option<String>,
    last_checked_at: Option<i64>,
    verified_at: Option<i64>,
    verified_by: Option<String>,
    verify_method: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl SourceRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id, "project_id": self.project_id, "kind": self.kind, "name": self.name,
            "config": serde_json::from_str::<Value>(&self.config).unwrap_or_else(|_| json!({})),
            "has_secret": self.secret_enc.is_some(),
            "status": self.status, "last_error": self.last_error, "last_checked_at": self.last_checked_at,
            "verified_at": self.verified_at, "verified_by": self.verified_by, "verify_method": self.verify_method,
            "created_at": self.created_at, "updated_at": self.updated_at,
        })
    }
}

/* ---------- Validation ---------- */

fn text(v: &Value, field: &str, max: usize) -> Result<Option<String>, AppError> {
    match v.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.chars().count() > max {
                return Err(AppError::BadRequest(format!("{field} is longer than {max} characters")));
            }
            if s.chars().any(|c| c.is_control()) {
                return Err(AppError::BadRequest(format!("{field} has control characters")));
            }
            Ok((!s.is_empty()).then(|| s.to_string()))
        }
        Some(_) => Err(AppError::BadRequest(format!("{field} must be text"))),
    }
}

fn required(v: &Value, field: &str, max: usize) -> Result<String, AppError> {
    text(v, field, max)?.ok_or_else(|| AppError::BadRequest(format!("{field} is required")))
}

fn http_url(field: &str, s: &str) -> Result<String, AppError> {
    let u = reqwest::Url::parse(s).map_err(|_| AppError::BadRequest(format!("{field} is not a valid URL")))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err(AppError::BadRequest(format!("{field} must be an http(s) URL")));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(AppError::BadRequest(format!("Put credentials in the secret, not in {field}")));
    }
    Ok(u.to_string())
}

fn project_fields(body: &Value, partial: bool) -> Result<Map<String, Value>, AppError> {
    let mut out = Map::new();
    let has = |f: &str| body.get(f).is_some();
    if !partial || has("name") {
        out.insert("name".into(), json!(required(body, "name", 80)?));
    }
    if has("description") {
        out.insert("description".into(), json!(text(body, "description", 1000)?));
    }
    if has("logo_url") {
        let v = text(body, "logo_url", 500)?;
        let v = match v {
            Some(u) => {
                let u = http_url("logo_url", &u)?;
                if !u.starts_with("https://") {
                    return Err(AppError::BadRequest("logo_url must use https".into()));
                }
                Some(u)
            }
            None => None,
        };
        out.insert("logo_url".into(), json!(v));
    }
    if has("github_repo") {
        let v = match text(body, "github_repo", 200)? {
            Some(r) => Some(ownership::parse_repo(&r).ok_or_else(|| AppError::BadRequest("github_repo must look like owner/name".into()))?),
            None => None,
        };
        out.insert("github_repo".into(), json!(v));
    }
    Ok(out)
}

/// Checks a source's settings and secret for its kind. Returns the config
/// to store (known fields only) and the secret to seal, if any.
pub fn validate_source(kind: &str, config: &Value, secret: Option<&Value>) -> Result<(Value, Option<Value>), AppError> {
    if !config.is_object() && !config.is_null() {
        return Err(AppError::BadRequest("config must be an object".into()));
    }
    let secret = secret.filter(|s| !s.is_null());
    let no_secret = |kind: &str| -> Result<(), AppError> {
        if secret.is_some() {
            return Err(AppError::BadRequest(format!("{kind} sources take no secret")));
        }
        Ok(())
    };
    let out = match kind {
        "stellar_contract" => {
            no_secret(kind)?;
            let id = required(config, "contract_id", 56)?;
            stellar_strkey::Contract::from_string(&id).map_err(|_| AppError::BadRequest("contract_id must be a contract address (C…)".into()))?;
            (json!({ "contract_id": id }), None)
        }
        "stellar_asset" => {
            no_secret(kind)?;
            let code = required(config, "code", 12)?;
            let native = code.eq_ignore_ascii_case("XLM") || code.eq_ignore_ascii_case("native");
            if !code.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(AppError::BadRequest("code must be 1-12 letters or digits".into()));
            }
            let issuer = text(config, "issuer", 56)?;
            match (&issuer, native) {
                (Some(_), true) => return Err(AppError::BadRequest("XLM has no issuer".into())),
                (None, false) => return Err(AppError::BadRequest("issuer is required for assets other than XLM".into())),
                (Some(i), false) if !crate::auth::stellar_wallet::is_valid_account(i) => {
                    return Err(AppError::BadRequest("issuer must be an account (G…)".into()))
                }
                _ => {}
            }
            (json!({ "code": if native { "XLM".to_string() } else { code }, "issuer": issuer }), None)
        }
        "rest" => {
            let url = http_url("url", &required(config, "url", 2000)?)?;
            let openapi_url = text(config, "openapi_url", 2000)?.map(|u| http_url("openapi_url", &u)).transpose()?;
            let auth = text(config, "auth", 20)?.unwrap_or_else(|| "none".into());
            let header_name = text(config, "header_name", 100)?;
            match auth.as_str() {
                "none" => no_secret("rest sources with auth none")?,
                "bearer" | "api_key_header" => {
                    let token = secret.and_then(|s| s.get("token")).and_then(Value::as_str).filter(|t| !t.is_empty());
                    if token.is_none() {
                        return Err(AppError::BadRequest("secret.token is required for this auth".into()));
                    }
                }
                _ => return Err(AppError::BadRequest("auth must be none, api_key_header or bearer".into())),
            }
            if auth == "api_key_header" {
                let h = header_name.as_deref().ok_or_else(|| AppError::BadRequest("header_name is required for api_key_header".into()))?;
                actix_web::http::header::HeaderName::from_bytes(h.as_bytes())
                    .map_err(|_| AppError::BadRequest("header_name is not a valid header name".into()))?;
            }
            let secret = secret.map(|s| json!({ "token": s["token"] }));
            (
                json!({ "url": url, "openapi_url": openapi_url, "auth": auth, "header_name": if auth == "api_key_header" { header_name } else { None } }),
                secret,
            )
        }
        "postgres" => {
            let host = required(config, "host", 255)?;
            if host.contains('/') || host.contains(' ') {
                return Err(AppError::BadRequest("host must be a host name or IP address".into()));
            }
            let port = match config.get("port") {
                None | Some(Value::Null) => 5432,
                Some(p) => p.as_u64().filter(|p| (1..=65535).contains(p)).ok_or_else(|| AppError::BadRequest("port must be 1-65535".into()))?,
            };
            let database = required(config, "database", 63)?;
            let user = required(config, "user", 63)?;
            let sslmode = text(config, "sslmode", 20)?.unwrap_or_else(|| "require".into());
            if !["disable", "prefer", "require", "verify-ca", "verify-full"].contains(&sslmode.as_str()) {
                return Err(AppError::BadRequest("sslmode must be disable, prefer, require, verify-ca or verify-full".into()));
            }
            let password = secret.and_then(|s| s.get("password")).and_then(Value::as_str).filter(|p| !p.is_empty());
            let password = password.ok_or_else(|| AppError::BadRequest("secret.password is required".into()))?;
            (json!({ "host": host, "port": port, "database": database, "user": user, "sslmode": sslmode }), Some(json!({ "password": password })))
        }
        "events" => {
            no_secret(kind)?;
            (json!({}), None)
        }
        "file" => {
            no_secret(kind)?;
            let filename = required(config, "filename", 255)?;
            if filename.contains('/') || filename.contains('\\') || filename.starts_with('.') {
                return Err(AppError::BadRequest("filename must be a plain file name".into()));
            }
            (json!({ "filename": filename }), None)
        }
        "github" => {
            no_secret(kind)?;
            let repo = ownership::parse_repo(&required(config, "repo", 200)?)
                .ok_or_else(|| AppError::BadRequest("repo must look like owner/name".into()))?;
            (json!({ "repo": repo }), None)
        }
        _ => return Err(AppError::BadRequest(format!("kind must be one of {}", SOURCE_KINDS.join(", ")))),
    };
    Ok(out)
}

/* ---------- Projects ---------- */

/// Schema only: the handlers read the body as JSON to tell absent from null.
#[allow(dead_code)]
#[derive(Deserialize, ToSchema)]
pub struct NewProject {
    name: String,
    description: Option<String>,
    /// https URL.
    logo_url: Option<String>,
    /// `owner/name`.
    github_repo: Option<String>,
}

/// List your projects.
#[utoipa::path(get, path = "/api/projects", tag = "projects", security(("session" = [])),
    responses((status = 200, description = "Your projects", body = crate::routes::openapi::ProjectList),
              (status = 401, description = "Not signed in", body = crate::routes::openapi::Failure)))]
pub(crate) async fn list_projects(req: HttpRequest, pool: web::Data<DbPool>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let ids: Vec<(i64,)> = sqlx::query_as("SELECT id FROM projects WHERE owner_id = ? ORDER BY created_at DESC, id DESC")
        .bind(user)
        .fetch_all(pool.get_ref())
        .await?;
    let mut projects = Vec::with_capacity(ids.len());
    for (id,) in ids {
        let mut p = owned_project(pool.get_ref(), user, id).await?;
        let (sources,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM project_sources WHERE project_id = ?").bind(id).fetch_one(pool.get_ref()).await?;
        p["source_count"] = json!(sources);
        projects.push(p);
    }
    Ok(ok(json!({ "projects": projects })))
}

/// Create a project.
#[utoipa::path(post, path = "/api/projects", tag = "projects", security(("session" = []), ("csrf" = [])),
    request_body = NewProject,
    responses((status = 200, description = "Created", body = crate::routes::openapi::ProjectEnvelope),
              (status = 400, description = "Invalid fields", body = crate::routes::openapi::Failure)))]
pub(crate) async fn create_project(req: HttpRequest, pool: web::Data<DbPool>, body: web::Json<Value>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let f = project_fields(&body, false)?;
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM projects WHERE owner_id = ?").bind(user).fetch_one(pool.get_ref()).await?;
    if count >= MAX_PROJECTS {
        return Err(AppError::BadRequest(format!("You can have up to {MAX_PROJECTS} projects")));
    }
    let t = now();
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO projects (owner_id, name, description, logo_url, github_repo, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(user)
    .bind(f["name"].as_str())
    .bind(f.get("description").and_then(Value::as_str))
    .bind(f.get("logo_url").and_then(Value::as_str))
    .bind(f.get("github_repo").and_then(Value::as_str))
    .bind(t)
    .bind(t)
    .fetch_one(pool.get_ref())
    .await?;
    Ok(ok(json!({ "project": owned_project(pool.get_ref(), user, id).await? })))
}

/// One of your projects.
#[utoipa::path(get, path = "/api/projects/{id}", tag = "projects", security(("session" = [])),
    params(("id" = i64, Path)),
    responses((status = 200, description = "The project", body = crate::routes::openapi::ProjectEnvelope),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure)))]
pub(crate) async fn get_project(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    Ok(ok(json!({ "project": owned_project(pool.get_ref(), user, path.into_inner()).await? })))
}

/// Change a project's name, description, logo or repo. Send only the fields to change; null clears.
#[utoipa::path(patch, path = "/api/projects/{id}", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path)), request_body = NewProject,
    responses((status = 200, description = "Updated", body = crate::routes::openapi::ProjectEnvelope),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure)))]
pub(crate) async fn update_project(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<i64>,
    body: web::Json<Value>,
) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let id = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let f = project_fields(&body, true)?;
    for (col, v) in &f {
        // Column names come from project_fields' fixed list.
        sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE projects SET {col} = ?, updated_at = ? WHERE id = ? AND owner_id = ?")))
            .bind(v.as_str())
            .bind(now())
            .bind(id)
            .bind(user)
            .execute(pool.get_ref())
            .await?;
    }
    Ok(ok(json!({ "project": owned_project(pool.get_ref(), user, id).await? })))
}

/// Deletes a source's data, then the source.
async fn purge_source(tx: &mut sqlx::SqliteConnection, sid: i64) -> Result<(), AppError> {
    for q in [
        "DELETE FROM source_challenges WHERE source_id = ?",
        "DELETE FROM source_rows WHERE source_id = ?",
        "DELETE FROM app_events WHERE source_id = ?",
        "DELETE FROM metric_recipes WHERE source_id = ?",
        "DELETE FROM project_sources WHERE id = ?",
    ] {
        sqlx::query(q).bind(sid).execute(&mut *tx).await?;
    }
    Ok(())
}

/// Delete a project and everything in it: sources, their rows and events, keys and recipes.
#[utoipa::path(delete, path = "/api/projects/{id}", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path)),
    responses((status = 200, description = "Deleted", body = crate::routes::openapi::Done),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure)))]
pub(crate) async fn delete_project(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let id = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let mut tx = pool.begin().await?;
    let sources: Vec<(i64,)> = sqlx::query_as("SELECT id FROM project_sources WHERE project_id = ?").bind(id).fetch_all(&mut *tx).await?;
    for (sid,) in sources {
        purge_source(&mut tx, sid).await?;
    }
    for q in [
        "DELETE FROM app_events WHERE project_id = ?",
        "DELETE FROM metric_recipes WHERE project_id = ?",
        "DELETE FROM api_keys WHERE project_id = ?",
        "DELETE FROM projects WHERE id = ?",
    ] {
        sqlx::query(q).bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(ok(json!({ "deleted": true })))
}

/* ---------- Sources ---------- */

#[derive(Deserialize, ToSchema)]
pub struct NewSource {
    /// stellar_contract | stellar_asset | rest | postgres | events | file | github
    kind: String,
    name: String,
    /// Per kind: stellar_contract {contract_id}; stellar_asset {code, issuer?};
    /// rest {url, openapi_url?, auth: none|api_key_header|bearer, header_name?};
    /// postgres {host, port, database, user, sslmode}; events {}; file {filename}; github {repo}.
    #[schema(value_type = Object)]
    config: Value,
    /// rest {token}; postgres {password}. Encrypted at rest, never returned.
    #[schema(value_type = Option<Object>)]
    secret: Option<Value>,
}

/// A project's sources. Secrets are never included; `has_secret` says whether one is stored.
#[utoipa::path(get, path = "/api/projects/{id}/sources", tag = "projects", security(("session" = [])),
    params(("id" = i64, Path)),
    responses((status = 200, description = "Sources", body = crate::routes::openapi::SourceList),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure)))]
pub(crate) async fn list_sources(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let id = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let rows = sqlx::query_as::<_, SourceRow>(sqlx::AssertSqlSafe(format!("{SOURCE_SELECT} WHERE project_id = ? ORDER BY id")))
        .bind(id)
        .fetch_all(pool.get_ref())
        .await?;
    Ok(ok(json!({ "sources": rows.iter().map(SourceRow::to_json).collect::<Vec<_>>() })))
}

/// One source.
#[utoipa::path(get, path = "/api/projects/{id}/sources/{sid}", tag = "projects", security(("session" = [])),
    params(("id" = i64, Path), ("sid" = i64, Path)),
    responses((status = 200, description = "The source", body = crate::routes::openapi::SourceEnvelope),
              (status = 404, description = "Not yours or no such source", body = crate::routes::openapi::Failure)))]
pub(crate) async fn get_source(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<(i64, i64)>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let (id, sid) = path.into_inner();
    Ok(ok(json!({ "source": owned_source(pool.get_ref(), user, id, sid).await?.0 })))
}

/// Add a source. Settings are checked for shape here; connecting and testing is a separate step.
#[utoipa::path(post, path = "/api/projects/{id}/sources", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path)), request_body = NewSource,
    responses((status = 200, description = "Added", body = crate::routes::openapi::SourceEnvelope),
              (status = 400, description = "Invalid settings", body = crate::routes::openapi::Failure),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure),
              (status = 503, description = "Secret-bearing sources are off: the server has no credentials key", body = crate::routes::openapi::Failure)))]
pub(crate) async fn create_source(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<i64>,
    body: web::Json<NewSource>,
) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let id = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let name = required(&json!({ "name": body.name }), "name", 80)?;
    let (config, secret) = validate_source(&body.kind, &body.config, body.secret.as_ref())?;
    if secret.is_some() && !credentials::configured() {
        return Ok(unavailable(
            "This server can't store secrets yet (BLOCRA_CREDENTIALS_KEY is not set), so sources with a password or token are off.",
        ));
    }
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM project_sources WHERE project_id = ?").bind(id).fetch_one(pool.get_ref()).await?;
    if count >= MAX_SOURCES {
        return Err(AppError::BadRequest(format!("A project can have up to {MAX_SOURCES} sources")));
    }
    let t = now();
    let mut tx = pool.begin().await?;
    let (sid,): (i64,) = sqlx::query_as(
        "INSERT INTO project_sources (project_id, kind, name, config, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(id)
    .bind(&body.kind)
    .bind(&name)
    .bind(config.to_string())
    .bind(t)
    .bind(t)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(secret) = secret {
        // Sealed with the source id as associated data: a sealed value
        // copied to another source won't open.
        let sealed = credentials::seal(secret.to_string().as_bytes(), &credentials::source_aad(sid))
            .map_err(|e| AppError::Internal(format!("seal: {e}")))?;
        sqlx::query("UPDATE project_sources SET secret_enc = ? WHERE id = ?").bind(sealed).bind(sid).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(ok(json!({ "source": owned_source(pool.get_ref(), user, id, sid).await?.0 })))
}

/// Delete a source and all its data (uploaded rows, events, recipes).
#[utoipa::path(delete, path = "/api/projects/{id}/sources/{sid}", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path), ("sid" = i64, Path)),
    responses((status = 200, description = "Deleted", body = crate::routes::openapi::Done),
              (status = 404, description = "Not yours or no such source", body = crate::routes::openapi::Failure)))]
pub(crate) async fn delete_source(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<(i64, i64)>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let (id, sid) = path.into_inner();
    owned_source(pool.get_ref(), user, id, sid).await?;
    let mut tx = pool.begin().await?;
    purge_source(&mut tx, sid).await?;
    tx.commit().await?;
    Ok(ok(json!({ "deleted": true })))
}

/* ---------- Owner verification ---------- */

#[derive(Deserialize, ToSchema)]
pub struct VerifyBody {
    /// From the challenge (contracts and assets).
    challenge_id: Option<String>,
    /// Base64 Ed25519 signature over the challenge message, raw or SEP-53.
    signature: Option<String>,
}

/// Start owner verification for a contract or asset source: returns the account that must sign and the message.
///
/// The account is the contract's stored admin (an `Admin` key in its storage) or the asset's issuer.
#[utoipa::path(post, path = "/api/projects/{id}/sources/{sid}/verify/challenge", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path), ("sid" = i64, Path)),
    responses((status = 200, description = "Sign `message` with `account`", body = crate::routes::openapi::VerifyChallenge),
              (status = 400, description = "This source can't be verified by signature, with the reason", body = crate::routes::openapi::Failure),
              (status = 404, description = "Not yours or no such source", body = crate::routes::openapi::Failure)))]
pub(crate) async fn verify_challenge(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<(i64, i64)>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let (id, sid) = path.into_inner();
    let (source, _) = owned_source(pool.get_ref(), user, id, sid).await?;
    let config = &source["config"];
    let (subject, account) = match source["kind"].as_str() {
        Some("stellar_contract") => {
            let contract = config["contract_id"].as_str().unwrap_or_default().to_string();
            let admin = ownership::contract_admin(&crate::services::soroban_rpc::SorobanRpc::new(), &contract).await?;
            (contract, admin)
        }
        Some("stellar_asset") => {
            let code = config["code"].as_str().unwrap_or_default();
            let issuer = ownership::asset_issuer(code, config["issuer"].as_str())?;
            (format!("{code}:{issuer}"), issuer)
        }
        Some("github") => {
            return Err(AppError::BadRequest("GitHub sources need no signature: call verify directly".into()));
        }
        _ => return Err(AppError::BadRequest("Only contract, asset and GitHub sources can be verified".into())),
    };
    let (challenge_id, message, expires_at) = ownership::create_challenge(pool.get_ref(), id, sid, &subject, &account).await?;
    Ok(ok(json!({ "account": account, "message": message, "challenge_id": challenge_id, "expires_at": expires_at })))
}

/// Finish owner verification.
///
/// Contracts and assets: send `{challenge_id, signature}`. GitHub: send `{}`;
/// your linked GitHub account must own the repo or be a public member of the
/// organisation that owns it (GitHub's public API; private memberships and
/// collaborators can't be seen without a token, so they don't count).
#[utoipa::path(post, path = "/api/projects/{id}/sources/{sid}/verify", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path), ("sid" = i64, Path)), request_body = VerifyBody,
    responses((status = 200, description = "Verified; the source with verified_at", body = crate::routes::openapi::SourceEnvelope),
              (status = 400, description = "Bad, expired or used challenge, or wrong signature", body = crate::routes::openapi::Failure),
              (status = 403, description = "GitHub account has no access to the repo", body = crate::routes::openapi::Failure),
              (status = 404, description = "Not yours or no such source", body = crate::routes::openapi::Failure)))]
pub(crate) async fn verify_source(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<(i64, i64)>,
    body: Option<web::Json<VerifyBody>>,
) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let (id, sid) = path.into_inner();
    let (source, _) = owned_source(pool.get_ref(), user, id, sid).await?;
    let (by, method) = match source["kind"].as_str() {
        Some("stellar_contract") | Some("stellar_asset") => {
            let b = body.ok_or_else(|| AppError::BadRequest("Send challenge_id and signature".into()))?;
            let (Some(cid), Some(sig)) = (b.challenge_id.as_deref(), b.signature.as_deref()) else {
                return Err(AppError::BadRequest("Send challenge_id and signature".into()));
            };
            let account = ownership::verify_challenge(pool.get_ref(), sid, cid, sig).await?;
            let method = if source["kind"] == "stellar_contract" { "signature: contract admin" } else { "signature: asset issuer" };
            (account, method.to_string())
        }
        Some("github") => {
            let gh: Option<(String,)> = sqlx::query_as("SELECT subject FROM user_identities WHERE user_id = ? AND provider = 'github' LIMIT 1")
                .bind(user)
                .fetch_optional(pool.get_ref())
                .await?;
            let (subject,) = gh.ok_or_else(|| AppError::BadRequest("Sign in with GitHub once to link your GitHub account, then verify".into()))?;
            let repo = source["config"]["repo"].as_str().unwrap_or_default();
            let method = ownership::github_access(repo, &subject).await?;
            (format!("github:{subject}"), method)
        }
        _ => return Err(AppError::BadRequest("Only contract, asset and GitHub sources can be verified".into())),
    };
    sqlx::query("UPDATE project_sources SET verified_at = ?, verified_by = ?, verify_method = ?, updated_at = ? WHERE id = ?")
        .bind(now())
        .bind(&by)
        .bind(&method)
        .bind(now())
        .bind(sid)
        .execute(pool.get_ref())
        .await?;
    Ok(ok(json!({ "source": owned_source(pool.get_ref(), user, id, sid).await?.0 })))
}

/* ---------- API keys ---------- */

#[derive(Deserialize, ToSchema)]
pub struct NewKey {
    name: String,
    /// secret | publishable
    kind: String,
    /// events:write metrics:read reports:read reports:write (publishable: read scopes only)
    scopes: Vec<String>,
    /// 1-3650; omit for no expiry.
    expires_in_days: Option<i64>,
}

fn key_json(row: &KeyRow) -> Value {
    let (id, name, kind, prefix, scopes, created_at, expires_at, revoked_at, last_used_at) = row;
    let status = if revoked_at.is_some() {
        "revoked"
    } else if expires_at.is_some_and(|e| e <= now()) {
        "expired"
    } else {
        "active"
    };
    json!({
        "id": id, "name": name, "kind": kind, "prefix": prefix,
        "scopes": scopes.split_whitespace().collect::<Vec<_>>(),
        "created_at": created_at, "expires_at": expires_at, "revoked_at": revoked_at, "last_used_at": last_used_at,
        "status": status,
    })
}

const KEY_SELECT: &str = "SELECT id, name, kind, prefix, scopes, created_at, expires_at, revoked_at, last_used_at FROM api_keys";

/// A project's API keys (never the keys themselves).
#[utoipa::path(get, path = "/api/projects/{id}/keys", tag = "projects", security(("session" = [])),
    params(("id" = i64, Path)),
    responses((status = 200, description = "Keys", body = crate::routes::openapi::KeyList),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure)))]
pub(crate) async fn list_keys(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<i64>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let id = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let rows: Vec<_> = sqlx::query_as(sqlx::AssertSqlSafe(format!("{KEY_SELECT} WHERE project_id = ? ORDER BY id DESC")))
        .bind(id)
        .fetch_all(pool.get_ref())
        .await?;
    Ok(ok(json!({ "keys": rows.iter().map(key_json).collect::<Vec<_>>() })))
}

/// Create an API key. The key is in `token`, shown this once.
#[utoipa::path(post, path = "/api/projects/{id}/keys", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path)), request_body = NewKey,
    responses((status = 200, description = "Created; copy `token` now", body = crate::routes::openapi::NewKeyEnvelope),
              (status = 400, description = "Invalid name, kind, scopes or expiry", body = crate::routes::openapi::Failure),
              (status = 404, description = "Not yours or no such project", body = crate::routes::openapi::Failure)))]
pub(crate) async fn create_key(
    req: HttpRequest,
    pool: web::Data<DbPool>,
    path: web::Path<i64>,
    body: web::Json<NewKey>,
) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let id = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let name = required(&json!({ "name": body.name }), "name", 80)?;
    let kind = api_keys::KeyKind::parse(&body.kind).ok_or_else(|| AppError::BadRequest("kind must be secret or publishable".into()))?;
    let scopes = api_keys::validate_scopes(kind, &body.scopes)?;
    let expires_at = match body.expires_in_days {
        None => None,
        Some(d) if (1..=3650).contains(&d) => Some(now() + d * 86_400),
        Some(_) => return Err(AppError::BadRequest("expires_in_days must be 1-3650".into())),
    };
    let (active,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM api_keys WHERE project_id = ? AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(id)
    .bind(now())
    .fetch_one(pool.get_ref())
    .await?;
    if active >= MAX_ACTIVE_KEYS {
        return Err(AppError::BadRequest(format!("A project can have up to {MAX_ACTIVE_KEYS} active keys; revoke one first")));
    }
    let token = api_keys::generate(kind);
    let (kid,): (i64,) = sqlx::query_as(
        "INSERT INTO api_keys (project_id, name, kind, prefix, key_hash, scopes, created_by, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(id)
    .bind(&name)
    .bind(kind.as_str())
    .bind(api_keys::display_prefix(&token))
    .bind(api_keys::hash(&token))
    .bind(scopes.join(" "))
    .bind(user)
    .bind(now())
    .bind(expires_at)
    .fetch_one(pool.get_ref())
    .await?;
    let row = sqlx::query_as(sqlx::AssertSqlSafe(format!("{KEY_SELECT} WHERE id = ?"))).bind(kid).fetch_one(pool.get_ref()).await?;
    Ok(ok(json!({ "key": key_json(&row), "token": token })))
}

/// Revoke an API key. Requests with it answer 401 from now on.
#[utoipa::path(delete, path = "/api/projects/{id}/keys/{kid}", tag = "projects", security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path), ("kid" = i64, Path)),
    responses((status = 200, description = "Revoked", body = crate::routes::openapi::KeyEnvelope),
              (status = 404, description = "Not yours or no such key", body = crate::routes::openapi::Failure)))]
pub(crate) async fn revoke_key(req: HttpRequest, pool: web::Data<DbPool>, path: web::Path<(i64, i64)>) -> Result<HttpResponse, AppError> {
    let user = extract_user_id(&req)?;
    let (id, kid) = path.into_inner();
    owned_project(pool.get_ref(), user, id).await?;
    let done = sqlx::query("UPDATE api_keys SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ? AND project_id = ?")
        .bind(now())
        .bind(kid)
        .bind(id)
        .execute(pool.get_ref())
        .await?;
    if done.rows_affected() == 0 {
        return Err(AppError::NotFound("No such key".into()));
    }
    let row = sqlx::query_as(sqlx::AssertSqlSafe(format!("{KEY_SELECT} WHERE id = ?"))).bind(kid).fetch_one(pool.get_ref()).await?;
    Ok(ok(json!({ "key": key_json(&row) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g() -> String {
        let k = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        stellar_strkey::ed25519::PublicKey(k.verifying_key().to_bytes()).to_string().to_string()
    }

    #[test]
    fn validates_each_kind() {
        let c = stellar_strkey::Contract([7; 32]).to_string().to_string();
        assert!(validate_source("stellar_contract", &json!({"contract_id": c}), None).is_ok());
        assert!(validate_source("stellar_contract", &json!({"contract_id": g()}), None).is_err());
        assert!(validate_source("stellar_asset", &json!({"code": "XLM"}), None).is_ok());
        assert!(validate_source("stellar_asset", &json!({"code": "USDC"}), None).is_err());
        assert!(validate_source("stellar_asset", &json!({"code": "USDC", "issuer": g()}), None).is_ok());
        assert!(validate_source("stellar_asset", &json!({"code": "US DC", "issuer": g()}), None).is_err());
        assert!(validate_source("rest", &json!({"url": "https://api.example.com/x"}), None).is_ok());
        assert!(validate_source("rest", &json!({"url": "ftp://x"}), None).is_err());
        assert!(validate_source("rest", &json!({"url": "https://u:p@x.com"}), None).is_err());
        assert!(validate_source("rest", &json!({"url": "https://x.com", "auth": "bearer"}), None).is_err());
        let (cfg, sec) = validate_source("rest", &json!({"url": "https://x.com", "auth": "api_key_header", "header_name": "X-Api-Key", "extra": 1}), Some(&json!({"token": "t", "junk": 2}))).unwrap();
        assert!(cfg.get("extra").is_none());
        assert_eq!(sec.unwrap(), json!({"token": "t"}));
        assert!(validate_source("rest", &json!({"url": "https://x.com"}), Some(&json!({"token": "t"}))).is_err(), "auth none takes no secret");
        let pg = json!({"host": "db.example.com", "database": "app", "user": "ro"});
        assert!(validate_source("postgres", &pg, None).is_err(), "password required");
        let (cfg, _) = validate_source("postgres", &pg, Some(&json!({"password": "pw"}))).unwrap();
        assert_eq!(cfg["port"], 5432);
        assert_eq!(cfg["sslmode"], "require");
        assert!(!cfg.to_string().contains("pw"));
        assert!(validate_source("postgres", &json!({"host": "h", "database": "d", "user": "u", "port": 70000}), Some(&json!({"password": "p"}))).is_err());
        assert!(validate_source("events", &json!({}), None).is_ok());
        assert!(validate_source("file", &json!({"filename": "../etc/passwd"}), None).is_err());
        assert!(validate_source("file", &json!({"filename": "users.csv"}), None).is_ok());
        assert_eq!(validate_source("github", &json!({"repo": "https://github.com/a/b"}), None).unwrap().0["repo"], "a/b");
        assert!(validate_source("github", &json!({"repo": "a"}), None).is_err());
        assert!(validate_source("mysql", &json!({}), None).is_err());
        assert!(validate_source("events", &json!({}), Some(&json!({"token": "x"}))).is_err());
    }

    #[test]
    fn project_field_rules() {
        assert!(project_fields(&json!({}), false).is_err());
        assert!(project_fields(&json!({"name": "  "}), false).is_err());
        assert!(project_fields(&json!({"name": "x".repeat(81)}), false).is_err());
        assert!(project_fields(&json!({"name": "A", "logo_url": "http://x.com/l.png"}), false).is_err());
        assert!(project_fields(&json!({"name": "A", "logo_url": "https://x.com/l.png", "github_repo": "a/b"}), false).is_ok());
        let p = project_fields(&json!({"description": null}), true).unwrap();
        assert_eq!(p.len(), 1);
        assert!(p["description"].is_null());
    }
}

/// The whole app (session middleware + every route) over an in-memory DB.
#[cfg(test)]
mod integration {
    use actix_web::{test, web, App};
    use serde_json::{json, Value};

    use crate::auth::session;
    use crate::db::DbPool;

    async fn pool() -> DbPool {
        std::env::set_var("JWT_SECRET", "test-secret-0123456789abcdef0123456789"); // gitleaks:allow (test-only value)
        std::env::set_var("BLOCRA_CREDENTIALS_KEY", "test-credentials-key-not-for-production"); // gitleaks:allow (test-only value)
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        for e in ["a@x.io", "b@x.io"] {
            sqlx::query("INSERT INTO users (email, username) VALUES (?, ?)").bind(e).bind(e).execute(&pool).await.unwrap();
        }
        pool
    }

    struct User {
        cookie: String,
        csrf: String,
    }

    async fn login(pool: &DbPool, id: i64) -> User {
        let (token, csrf) = session::create(pool, id).await.unwrap();
        User { cookie: format!("{}={token}", session::session_cookie_name()), csrf }
    }

    macro_rules! app {
        ($pool:expr) => {
            test::init_service(
                App::new().app_data(web::Data::new($pool.clone())).wrap(session::SessionMiddleware).configure(crate::routes::configure),
            )
            .await
        };
    }

    /// (status, body) for a session request; `csrf` false leaves the header off.
    macro_rules! call {
        ($app:expr, $method:ident, $uri:expr, $user:expr, $csrf:expr, $body:expr) => {{
            let mut r = test::TestRequest::$method().uri($uri).insert_header(("cookie", $user.cookie.clone()));
            if $csrf {
                r = r.insert_header((session::CSRF_HEADER, $user.csrf.clone()));
            }
            let body: Option<Value> = $body;
            if let Some(b) = body {
                r = r.set_json(b);
            }
            let res = test::call_service(&$app, r.to_request()).await;
            let status = res.status().as_u16();
            let bytes = test::read_body(res).await;
            (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
        }};
    }

    macro_rules! bearer {
        ($app:expr, $method:ident, $uri:expr, $key:expr, $body:expr) => {{
            let mut r = test::TestRequest::$method().uri($uri).insert_header(("authorization", format!("Bearer {}", $key)));
            let body: Option<Value> = $body;
            if let Some(b) = body {
                r = r.set_json(b);
            }
            let res = test::call_service(&$app, r.to_request()).await;
            let status = res.status().as_u16();
            let bytes = test::read_body(res).await;
            (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
        }};
    }

    #[actix_web::test]
    async fn projects_sources_keys_and_events_end_to_end() {
        let pool = pool().await;
        let app = app!(pool);
        let a = login(&pool, 1).await;
        let b = login(&pool, 2).await;

        // CSRF is required on session writes.
        let (s, _) = call!(app, post, "/api/projects", a, false, Some(json!({"name": "Alpha"})));
        assert_eq!(s, 403, "no CSRF header");
        let (s, body) = call!(app, post, "/api/projects", a, true, Some(json!({"name": "Alpha", "github_repo": "a/b"})));
        assert_eq!(s, 200, "{body}");
        let pid = body["project"]["id"].as_i64().unwrap();
        let p = format!("/api/projects/{pid}");

        // Someone else's project is invisible: 404 everywhere.
        for (s, _) in [
            call!(app, get, &p, b, true, None),
            call!(app, patch, &p, b, true, Some(json!({"name": "mine"}))),
            call!(app, get, &format!("{p}/sources"), b, true, None),
            call!(app, post, &format!("{p}/sources"), b, true, Some(json!({"kind": "events", "name": "e", "config": {}}))),
            call!(app, get, &format!("{p}/keys"), b, true, None),
            call!(app, post, &format!("{p}/keys"), b, true, Some(json!({"name": "k", "kind": "secret", "scopes": ["events:write"]}))),
            call!(app, delete, &p, b, true, None),
        ] {
            assert_eq!(s, 404);
        }
        let (_, list) = call!(app, get, "/api/projects", b, true, None);
        assert_eq!(list["projects"], json!([]));

        // Sources: secrets sealed, never returned.
        let (s, body) = call!(app, post, &format!("{p}/sources"), a, true, Some(json!({
            "kind": "postgres", "name": "db",
            "config": {"host": "db.example.com", "database": "app", "user": "ro"},
            "secret": {"password": "hunter2-very-secret"}})));
        assert_eq!(s, 200, "{body}");
        assert_eq!(body["source"]["has_secret"], true);
        let (_, sources) = call!(app, get, &format!("{p}/sources"), a, true, None);
        assert!(!sources.to_string().contains("hunter2"));
        let (sealed,): (String,) = sqlx::query_as("SELECT secret_enc FROM project_sources WHERE kind = 'postgres'").fetch_one(&pool).await.unwrap();
        assert!(!sealed.contains("hunter2"));
        let (s, body) = call!(app, post, &format!("{p}/sources"), a, true, Some(json!({"kind": "file", "name": "f", "config": {"filename": "u.csv"}})));
        assert_eq!(s, 200);
        let file_sid = body["source"]["id"].as_i64().unwrap();
        sqlx::query("INSERT INTO source_rows (source_id, row_index, data) VALUES (?, 0, '{}')").bind(file_sid).execute(&pool).await.unwrap();

        // Keys.
        let (s, body) = call!(app, post, &format!("{p}/keys"), a, true, Some(json!({"name": "pk", "kind": "publishable", "scopes": ["events:write"]})));
        assert_eq!(s, 400, "publishable keys can't write: {body}");
        let (_, body) = call!(app, post, &format!("{p}/keys"), a, true, Some(json!({"name": "server", "kind": "secret", "scopes": ["events:write"]})));
        let sk = body["token"].as_str().unwrap().to_string();
        assert!(sk.starts_with("blc_sk_"));
        let sk_id = body["key"]["id"].as_i64().unwrap();
        let (_, body) = call!(app, post, &format!("{p}/keys"), a, true, Some(json!({"name": "embed", "kind": "publishable", "scopes": ["metrics:read"]})));
        let pk = body["token"].as_str().unwrap().to_string();
        let pk_id = body["key"]["id"].as_i64().unwrap();
        let (_, keys) = call!(app, get, &format!("{p}/keys"), a, true, None);
        assert!(!keys.to_string().contains(&sk) && !keys.to_string().contains(&pk), "tokens are shown once");

        // Events: wrong scope 403, then idempotent ingest.
        let batch = json!({"events": [
            {"name": "signup", "idempotency_key": "u1"},
            {"name": "deposit", "idempotency_key": "d1", "amount": "10.5", "asset": "XLM"},
            {"name": "signup", "idempotency_key": "u1"},
            {"name": "", "idempotency_key": "bad"},
        ]});
        let (s, _) = bearer!(app, post, "/api/v1/events", pk, Some(batch.clone()));
        assert_eq!(s, 403);
        let (s, _) = bearer!(app, post, "/api/v1/events", "blc_sk_nope", Some(batch.clone()));
        assert_eq!(s, 401);
        let (s, body) = bearer!(app, post, "/api/v1/events", sk, Some(batch.clone()));
        assert_eq!(s, 200, "{body}");
        assert_eq!((body["accepted"].as_u64(), body["duplicates"].as_u64()), (Some(2), Some(1)));
        assert_eq!(body["rejected"][0]["index"], 3);
        let (_, body) = bearer!(app, post, "/api/v1/events", sk, Some(batch.clone()));
        assert_eq!((body["accepted"].as_u64(), body["duplicates"].as_u64()), (Some(0), Some(3)));

        // Bearer requests ignore the session cookie, so need no CSRF token.
        let r = test::TestRequest::post()
            .uri("/api/v1/events")
            .insert_header(("cookie", a.cookie.clone()))
            .insert_header(("authorization", format!("Bearer {sk}")))
            .set_json(json!({"events": [{"name": "x", "idempotency_key": "c1"}]}))
            .to_request();
        assert_eq!(test::call_service(&app, r).await.status().as_u16(), 200);
        // A secret key from a foreign web page is refused.
        let r = test::TestRequest::get()
            .uri("/api/v1/project")
            .insert_header(("origin", "https://evil.example"))
            .insert_header(("authorization", format!("Bearer {sk}")))
            .to_request();
        assert_eq!(test::call_service(&app, r).await.status().as_u16(), 403);

        // Metrics count each event once.
        let (s, _) = bearer!(app, get, "/api/v1/metrics", sk, None);
        assert_eq!(s, 403, "secret key lacks metrics:read");
        let (s, m) = bearer!(app, get, "/api/v1/metrics", pk, None);
        assert_eq!(s, 200, "{m}");
        assert_eq!(m["total"], 3);
        assert_eq!(m["amounts"][0]["sum"], 10.5);
        let (s, proj) = bearer!(app, get, "/api/v1/project", pk, None);
        assert_eq!(s, 200);
        assert_eq!(proj["project"]["name"], "Alpha");
        assert!(!proj.to_string().contains("db.example.com"), "private hosts stay private");

        // Revoked and expired keys answer 401.
        let (s, _) = call!(app, delete, &format!("{p}/keys/{sk_id}"), b, true, None);
        assert_eq!(s, 404, "B can't revoke A's key");
        let (s, _) = call!(app, delete, &format!("{p}/keys/{sk_id}"), a, true, None);
        assert_eq!(s, 200);
        let (s, _) = bearer!(app, post, "/api/v1/events", sk, Some(batch.clone()));
        assert_eq!(s, 401);
        sqlx::query("UPDATE api_keys SET expires_at = 1 WHERE id = ?").bind(pk_id).execute(&pool).await.unwrap();
        let (s, _) = bearer!(app, get, "/api/v1/metrics", pk, None);
        assert_eq!(s, 401);

        // Deleting a source deletes its data.
        let (esid,): (i64,) = sqlx::query_as("SELECT id FROM project_sources WHERE kind = 'events'").fetch_one(&pool).await.unwrap();
        let (s, _) = call!(app, delete, &format!("{p}/sources/{esid}"), b, true, None);
        assert_eq!(s, 404);
        let (s, _) = call!(app, delete, &format!("{p}/sources/{esid}"), a, true, None);
        assert_eq!(s, 200);
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM app_events").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
        let (s, _) = call!(app, delete, &format!("{p}/sources/{file_sid}"), a, true, None);
        assert_eq!(s, 200);
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM source_rows").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);

        // Deleting the project deletes everything in it.
        let (s, _) = call!(app, delete, &p, a, true, None);
        assert_eq!(s, 200);
        for t in ["projects", "project_sources", "api_keys"] {
            let (n,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {t}"))).fetch_one(&pool).await.unwrap();
            assert_eq!(n, 0, "{t}");
        }
    }
}
