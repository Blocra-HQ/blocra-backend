//! Step 4 (W2): testing, uploading to, describing and profiling a project's
//! sources, and its metric recipes. Projects and sources themselves are
//! created by the projects routes (W1).
//!
//! Every route needs a session and checks the caller owns the project;
//! someone else's project or source is a 404, never a 403.
//!
//! Routes are plain resources (not a `/projects` scope) so they coexist
//! with the projects routes whatever order they are registered in.
use actix_multipart::Multipart;
use actix_web::{web, HttpRequest, HttpResponse};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::ai::AiService;
use crate::services::analytics::{now, Analytics};
use crate::services::connectors::{self, file};
use crate::services::profiling::{self, Recipe};
use crate::utils::jwt::extract_user_id;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.route("/projects/{id}/sources/{sid}/test", web::post().to(test_source))
        .route("/projects/{id}/sources/{sid}/upload", web::post().to(upload))
        .route("/projects/{id}/sources/{sid}/schema", web::get().to(schema))
        .route("/projects/{id}/sources/{sid}/profile", web::post().to(profile))
        .service(
            web::resource("/projects/{id}/recipes")
                .app_data(web::JsonConfig::default().limit(64 * 1024))
                .route(web::get().to(list_recipes))
                .route(web::post().to(create_recipe)),
        )
        .service(
            web::resource("/projects/{id}/recipes/{rid}")
                .app_data(web::JsonConfig::default().limit(64 * 1024))
                .route(web::patch().to(update_recipe))
                .route(web::delete().to(delete_recipe)),
        )
        .route("/projects/{id}/recipes/{rid}/run", web::post().to(run_recipe));
}

type Res = Result<HttpResponse, AppError>;

fn ok(mut v: Value) -> HttpResponse {
    v["success"] = json!(true);
    HttpResponse::Ok().json(v)
}

/// POST /api/projects/{id}/sources/{sid}/test
#[utoipa::path(
    post,
    path = "/api/projects/{id}/sources/{sid}/test",
    tag = "sources",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id"), ("sid" = i64, Path, description = "Source id")),
    responses(
        (status = 200, description = "`ok` false with `detail` when the source can't be reached or the role can write; the source's status is updated", body = crate::routes::openapi::SourceTest),
        (status = 401, description = "Not signed in", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or source for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn test_source(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<(i64, i64)>) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, sid) = path.into_inner();
    let source = connectors::owned_source(&pool, user, pid, sid).await?;
    let result = connectors::test(&pool, &source).await;
    connectors::record_status(&pool, source.id, &result).await?;
    Ok(match result {
        Ok(info) => ok(json!({ "ok": true, "detail": info.get("detail").cloned().unwrap_or(json!("Connected")), "info": info })),
        Err(AppError::BadRequest(m)) => ok(json!({ "ok": false, "detail": m })),
        Err(e) => return Err(e),
    })
}

/// POST /api/projects/{id}/sources/{sid}/upload (multipart, field `file`)
#[utoipa::path(
    post,
    path = "/api/projects/{id}/sources/{sid}/upload",
    tag = "sources",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id"), ("sid" = i64, Path, description = "Source id of kind `file`")),
    request_body(content_type = "multipart/form-data", description = "One CSV or JSON file (≤ 5 MB, ≤ 50,000 rows). Replaces earlier uploads."),
    responses(
        (status = 200, description = "Rows stored", body = crate::routes::openapi::SourceUpload),
        (status = 400, description = "Not a file source, too large, too many rows or unreadable", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or source for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn upload(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<(i64, i64)>, mut payload: Multipart) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, sid) = path.into_inner();
    let source = connectors::owned_source(&pool, user, pid, sid).await?;
    if source.kind != "file" {
        return Err(AppError::BadRequest("Only file sources take uploads".into()));
    }
    let mut data: Vec<u8> = Vec::new();
    let mut filename = String::new();
    if let Some(item) = payload.next().await {
        let mut field = item.map_err(|_| AppError::BadRequest("Couldn't read the upload".into()))?;
        filename = field.content_disposition().and_then(|cd| cd.get_filename()).unwrap_or_default().to_string();
        while let Some(chunk) = field.next().await {
            let chunk = chunk.map_err(|_| AppError::BadRequest("The upload was interrupted".into()))?;
            if data.len() + chunk.len() > file::MAX_BYTES {
                return Err(AppError::BadRequest("Files can be at most 5 MB".into()));
            }
            data.extend_from_slice(&chunk);
        }
    }
    if data.is_empty() {
        return Err(AppError::BadRequest("No file uploaded".into()));
    }
    let rows = file::parse(&filename, &data)?;
    let n = file::store(&pool, source.id, &rows).await?;
    let mut config = source.config.clone();
    if !config.is_object() {
        config = json!({});
    }
    let shown: String = filename.rsplit(['/', '\\']).next().unwrap_or("").chars().take(120).collect();
    config["filename"] = json!(shown);
    let t = now();
    sqlx::query("UPDATE project_sources SET config = ?, status = 'ok', last_error = NULL, last_checked_at = ?, updated_at = ? WHERE id = ?")
        .bind(config.to_string())
        .bind(t)
        .bind(t)
        .bind(source.id)
        .execute(pool.get_ref())
        .await?;
    let columns = rows.first().map(|r| r.len()).unwrap_or(0);
    Ok(ok(json!({ "rows": n, "columns": columns, "filename": shown })))
}

/// GET /api/projects/{id}/sources/{sid}/schema
#[utoipa::path(
    get,
    path = "/api/projects/{id}/sources/{sid}/schema",
    tag = "sources",
    security(("session" = [])),
    params(("id" = i64, Path, description = "Project id"), ("sid" = i64, Path, description = "Source id")),
    responses(
        (status = 200, description = "Tables, column types and statistics (no raw rows)", body = crate::routes::openapi::SourceSchemaResponse),
        (status = 400, description = "The source can't be read", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or source for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn schema(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<(i64, i64)>) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, sid) = path.into_inner();
    let source = connectors::owned_source(&pool, user, pid, sid).await?;
    let s = connectors::schema(&pool, &source).await?;
    // Flat list for the Projects UI; `schema` keeps the per-table detail.
    let multi = s.tables.len() > 1;
    let columns: Vec<Value> = s
        .tables
        .iter()
        .flat_map(|t| {
            t.columns.iter().map(move |c| {
                json!({
                    "name": if multi { format!("{}.{}", t.name, c.name) } else { c.name.clone() },
                    "type": c.data_type,
                    "stats": {
                        "count": c.count, "nulls": c.nulls, "distinct": c.distinct,
                        "min": c.min, "max": c.max, "sum": c.sum, "mean": c.mean,
                        "top_values": c.top_values,
                    },
                })
            })
        })
        .collect();
    Ok(ok(json!({ "columns": columns, "schema": s })))
}

/// POST /api/projects/{id}/sources/{sid}/profile
#[utoipa::path(
    post,
    path = "/api/projects/{id}/sources/{sid}/profile",
    tag = "sources",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id"), ("sid" = i64, Path, description = "Source id")),
    responses(
        (status = 200, description = "Proposed recipes (not saved). `proposer` is `ai` or `rules`; the AI sees schema and statistics only", body = crate::routes::openapi::ProfileResponse),
        (status = 400, description = "The source can't be read", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or source for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn profile(pool: web::Data<DbPool>, ai: web::Data<AiService>, req: HttpRequest, path: web::Path<(i64, i64)>) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, sid) = path.into_inner();
    let source = connectors::owned_source(&pool, user, pid, sid).await?;
    let s = connectors::schema(&pool, &source).await?;
    let proposal = profiling::propose(&ai, &s).await;
    Ok(ok(json!({
        "source_id": source.id,
        "recipes": proposal.recipes,
        "proposer": proposal.proposer,
        "model": proposal.model,
        "notes": proposal.notes,
    })))
}

fn recipe_json(r: &sqlx::sqlite::SqliteRow) -> Value {
    json!({
        "id": r.get::<i64, _>("id"),
        "project_id": r.get::<i64, _>("project_id"),
        "source_id": r.get::<Option<i64>, _>("source_id"),
        "name": r.get::<String, _>("name"),
        "category": r.get::<String, _>("category"),
        "kind": r.get::<String, _>("kind"),
        "definition": serde_json::from_str::<Value>(&r.get::<String, _>("definition")).unwrap_or(Value::Null),
        "origin": r.get::<String, _>("origin"),
        "created_at": r.get::<i64, _>("created_at"),
        "updated_at": r.get::<i64, _>("updated_at"),
    })
}

/// GET /api/projects/{id}/recipes
#[utoipa::path(
    get,
    path = "/api/projects/{id}/recipes",
    tag = "recipes",
    security(("session" = [])),
    params(("id" = i64, Path, description = "Project id")),
    responses(
        (status = 200, description = "The project's recipes", body = crate::routes::openapi::RecipeList),
        (status = 404, description = "No such project for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn list_recipes(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<i64>) -> Res {
    let user = extract_user_id(&req)?;
    let pid = path.into_inner();
    connectors::owned_project(&pool, user, pid).await?;
    let rows = sqlx::query("SELECT * FROM metric_recipes WHERE project_id = ? ORDER BY id").bind(pid).fetch_all(pool.get_ref()).await?;
    Ok(ok(json!({ "recipes": rows.iter().map(recipe_json).collect::<Vec<_>>() })))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub(crate) struct NewRecipe {
    source_id: i64,
    name: String,
    /// users | payments | revenue | retention | failures | funnel | matching | other
    category: String,
    /// sql | jsonpath
    kind: String,
    #[schema(value_type = Object)]
    definition: Value,
    /// ai (accepted from /profile) or user. Default user.
    #[serde(default)]
    origin: Option<String>,
}

/// POST /api/projects/{id}/recipes
#[utoipa::path(
    post,
    path = "/api/projects/{id}/recipes",
    tag = "recipes",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id")),
    request_body = NewRecipe,
    responses(
        (status = 200, description = "Created", body = crate::routes::openapi::RecipeOne),
        (status = 400, description = "Invalid recipe", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or source for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn create_recipe(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<i64>, body: web::Json<NewRecipe>) -> Res {
    let user = extract_user_id(&req)?;
    let pid = path.into_inner();
    let b = body.into_inner();
    connectors::owned_source(&pool, user, pid, b.source_id).await?;
    let origin = b.origin.unwrap_or_else(|| "user".into());
    if origin != "ai" && origin != "user" {
        return Err(AppError::BadRequest("origin must be ai or user".into()));
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metric_recipes WHERE project_id = ?").bind(pid).fetch_one(pool.get_ref()).await?;
    if count >= 200 {
        return Err(AppError::BadRequest("A project can have at most 200 recipes".into()));
    }
    let r = Recipe { name: b.name.trim().to_string(), category: b.category, kind: b.kind, definition: b.definition, reason: String::new() };
    profiling::validate_recipe(&r)?;
    let t = now();
    let row = sqlx::query(
        "INSERT INTO metric_recipes (project_id, source_id, name, category, kind, definition, origin, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING *",
    )
    .bind(pid)
    .bind(b.source_id)
    .bind(&r.name)
    .bind(&r.category)
    .bind(&r.kind)
    .bind(r.definition.to_string())
    .bind(origin)
    .bind(t)
    .bind(t)
    .fetch_one(pool.get_ref())
    .await?;
    Ok(ok(json!({ "recipe": recipe_json(&row) })))
}

async fn owned_recipe(pool: &DbPool, user: i64, pid: i64, rid: i64) -> Result<sqlx::sqlite::SqliteRow, AppError> {
    connectors::owned_project(pool, user, pid).await?;
    sqlx::query("SELECT * FROM metric_recipes WHERE id = ? AND project_id = ?")
        .bind(rid)
        .bind(pid)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound("Recipe not found".into()))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub(crate) struct RecipePatch {
    name: Option<String>,
    category: Option<String>,
    kind: Option<String>,
    #[schema(value_type = Option<Object>)]
    definition: Option<Value>,
}

/// PATCH /api/projects/{id}/recipes/{rid}
#[utoipa::path(
    patch,
    path = "/api/projects/{id}/recipes/{rid}",
    tag = "recipes",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id"), ("rid" = i64, Path, description = "Recipe id")),
    request_body = RecipePatch,
    responses(
        (status = 200, description = "Updated; an edited AI recipe becomes origin `user`", body = crate::routes::openapi::RecipeOne),
        (status = 400, description = "Invalid recipe", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or recipe for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn update_recipe(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<(i64, i64)>, body: web::Json<RecipePatch>) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, rid) = path.into_inner();
    let cur = owned_recipe(&pool, user, pid, rid).await?;
    let p = body.into_inner();
    let r = Recipe {
        name: p.name.map(|n| n.trim().to_string()).unwrap_or_else(|| cur.get("name")),
        category: p.category.unwrap_or_else(|| cur.get("category")),
        kind: p.kind.unwrap_or_else(|| cur.get("kind")),
        definition: p.definition.unwrap_or_else(|| serde_json::from_str(&cur.get::<String, _>("definition")).unwrap_or(Value::Null)),
        reason: String::new(),
    };
    profiling::validate_recipe(&r)?;
    let row = sqlx::query(
        "UPDATE metric_recipes SET name = ?, category = ?, kind = ?, definition = ?, origin = 'user', updated_at = ?
         WHERE id = ? AND project_id = ? RETURNING *",
    )
    .bind(&r.name)
    .bind(&r.category)
    .bind(&r.kind)
    .bind(r.definition.to_string())
    .bind(now())
    .bind(rid)
    .bind(pid)
    .fetch_one(pool.get_ref())
    .await?;
    Ok(ok(json!({ "recipe": recipe_json(&row) })))
}

/// DELETE /api/projects/{id}/recipes/{rid}
#[utoipa::path(
    delete,
    path = "/api/projects/{id}/recipes/{rid}",
    tag = "recipes",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id"), ("rid" = i64, Path, description = "Recipe id")),
    responses(
        (status = 200, description = "Deleted", body = crate::routes::openapi::Ok),
        (status = 404, description = "No such project or recipe for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn delete_recipe(pool: web::Data<DbPool>, req: HttpRequest, path: web::Path<(i64, i64)>) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, rid) = path.into_inner();
    owned_recipe(&pool, user, pid, rid).await?;
    sqlx::query("DELETE FROM metric_recipes WHERE id = ? AND project_id = ?").bind(rid).bind(pid).execute(pool.get_ref()).await?;
    Ok(ok(json!({})))
}

/// POST /api/projects/{id}/recipes/{rid}/run
#[utoipa::path(
    post,
    path = "/api/projects/{id}/recipes/{rid}/run",
    tag = "recipes",
    security(("session" = []), ("csrf" = [])),
    params(("id" = i64, Path, description = "Project id"), ("rid" = i64, Path, description = "Recipe id")),
    responses(
        (status = 200, description = "The metric's value, an optional per-day series and the SQL or path that produced it", body = crate::routes::openapi::RecipeRun),
        (status = 400, description = "The source couldn't be read or the query failed", body = crate::routes::openapi::Failure),
        (status = 404, description = "No such project or recipe for this user", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn run_recipe(pool: web::Data<DbPool>, analytics: web::Data<Analytics>, req: HttpRequest, path: web::Path<(i64, i64)>) -> Res {
    let user = extract_user_id(&req)?;
    let (pid, rid) = path.into_inner();
    let r = owned_recipe(&pool, user, pid, rid).await?;
    let sid: Option<i64> = r.get("source_id");
    let sid = sid.ok_or_else(|| AppError::BadRequest("This recipe's source was removed".into()))?;
    let source = connectors::owned_source(&pool, user, pid, sid).await?;
    let def: Value = serde_json::from_str(&r.get::<String, _>("definition")).unwrap_or(Value::Null);
    let result = profiling::run(&pool, &analytics, &source, &r.get::<String, _>("kind"), &def).await?;
    Ok(ok(serde_json::to_value(result).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::session;
    use actix_web::{test, App};

    const BOUNDARY: &str = "----blocra-test-boundary";

    fn multipart(filename: &str, body: &str) -> Vec<u8> {
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: text/csv\r\n\r\n{body}\r\n--{BOUNDARY}--\r\n"
        )
        .into_bytes()
    }

    #[actix_web::test]
    async fn sources_and_recipes_end_to_end() {
        std::env::set_var("BLOCRA_CREDENTIALS_KEY", "test-credentials-key-not-for-production");
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let dir = std::env::temp_dir().join(format!("blocra-w2-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let aurl = format!("sqlite:{}?mode=rwc", dir.join("analytics.db").display());
        let analytics = Analytics::open(&aurl).await.unwrap();
        // One known on-chain transaction for the matching recipe.
        let side = sqlx::SqlitePool::connect(&aurl).await.unwrap();
        let known_tx = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
        sqlx::query("INSERT INTO transactions (chain, block_number, timestamp, hash, sender) VALUES ('stellar', 1, 0, ?, 'GABC')")
            .bind(known_tx)
            .execute(&side)
            .await
            .unwrap();

        let mut ids = vec![];
        for email in ["owner@example.com", "other@example.com"] {
            let id: i64 = sqlx::query_scalar("INSERT INTO users (email) VALUES (?) RETURNING id").bind(email).fetch_one(&pool).await.unwrap();
            ids.push(id);
        }
        let (owner, other) = (ids[0], ids[1]);
        sqlx::query("INSERT INTO projects (id, owner_id, name, created_at, updated_at) VALUES (7, ?, 'Shop', 0, 0)").bind(owner).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO project_sources (id, project_id, kind, name, config, created_at, updated_at) VALUES
                     (11, 7, 'file', 'Payments CSV', '{}', 0, 0),
                     (12, 7, 'rest', 'API', '{\"url\":\"http://example.com/data\"}', 0, 0),
                     (13, 7, 'rest', 'Metadata', '{\"url\":\"https://169.254.169.254/latest/meta-data\"}', 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        let (tok_a, csrf_a) = session::create(&pool, owner).await.unwrap();
        let (tok_b, csrf_b) = session::create(&pool, other).await.unwrap();
        let cookie = |t: &str| format!("{}={t}", session::session_cookie_name());

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(pool.clone()))
                .app_data(web::Data::new(analytics.clone()))
                .app_data(web::Data::new(AiService::from_env()))
                .wrap(session::SessionMiddleware)
                .service(web::scope("/api").configure(configure)),
        )
        .await;
        macro_rules! call {
            ($req:expr) => {{
                let res = test::call_service(&app, $req.to_request()).await;
                let status = res.status().as_u16();
                let body: Value = serde_json::from_slice(&test::read_body(res).await).unwrap_or(Value::Null);
                (status, body)
            }};
        }
        let a = |r: test::TestRequest| r.insert_header(("cookie", cookie(&tok_a))).insert_header(("x-csrf-token", csrf_a.clone()));

        // No session: 401. Someone else's project: 404, never 403.
        let (s, _) = call!(test::TestRequest::get().uri("/api/projects/7/recipes"));
        assert_eq!(s, 401);
        let (s, _) = call!(test::TestRequest::get().uri("/api/projects/7/sources/11/schema").insert_header(("cookie", cookie(&tok_b))));
        assert_eq!(s, 404);
        let (s, _) = call!(test::TestRequest::post().uri("/api/projects/7/sources/11/profile").insert_header(("cookie", cookie(&tok_b))).insert_header(("x-csrf-token", csrf_b.clone())));
        assert_eq!(s, 404);
        // A session without the CSRF header can't write.
        let (s, _) = call!(test::TestRequest::post().uri("/api/projects/7/sources/11/test").insert_header(("cookie", cookie(&tok_a))));
        assert_eq!(s, 403);

        // Upload a CSV.
        let csv = format!(
            "customer_email,amount,status,created_at,tx_hash\n\
             alice@example.com,12.5,paid,2026-12-01T10:00:00Z,{known_tx}\n\
             bob@example.com,3,failed,2026-12-02T11:00:00Z,ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100\n\
             alice@example.com,4,paid,2026-12-03T09:00:00Z,\n"
        );
        let (s, body) = call!(a(test::TestRequest::post().uri("/api/projects/7/sources/11/upload"))
            .insert_header(("content-type", format!("multipart/form-data; boundary={BOUNDARY}")))
            .set_payload(multipart("payments.csv", &csv)));
        assert_eq!(s, 200, "{body}");
        assert_eq!(body["rows"], 3);
        let (s, body) = call!(a(test::TestRequest::post().uri("/api/projects/7/sources/11/test")));
        assert_eq!((s, &body["ok"]), (200, &json!(true)), "{body}");

        // Schema: types and statistics.
        let (s, body) = call!(a(test::TestRequest::get().uri("/api/projects/7/sources/11/schema")));
        assert_eq!(s, 200, "{body}");
        let cols = body["schema"]["tables"][0]["columns"].as_array().unwrap();
        let amount = cols.iter().find(|c| c["name"] == "amount").unwrap();
        assert_eq!((amount["data_type"].as_str(), amount["sum"].as_f64()), (Some("number"), Some(19.5)));
        let flat = body["columns"].as_array().unwrap().iter().find(|c| c["name"] == "amount").unwrap().clone();
        assert_eq!((flat["type"].as_str(), flat["stats"]["sum"].as_f64(), flat["stats"]["nulls"].as_i64()), (Some("number"), Some(19.5), Some(0)));

        // Profile: rule-based without AI_BASE_URL.
        let (s, body) = call!(a(test::TestRequest::post().uri("/api/projects/7/sources/11/profile")));
        assert_eq!(s, 200, "{body}");
        if std::env::var("AI_BASE_URL").is_err() {
            assert_eq!(body["proposer"], "rules");
        }
        let recipes = body["recipes"].as_array().unwrap().clone();
        let pick = |cat: &str| recipes.iter().find(|r| r["category"] == cat).unwrap_or_else(|| panic!("no {cat} recipe")).clone();

        // Save, run, list, patch, delete.
        let mut created = vec![];
        for cat in ["revenue", "matching", "failures", "users"] {
            let r = pick(cat);
            let (s, body) = call!(a(test::TestRequest::post().uri("/api/projects/7/recipes")).set_json(json!({
                "source_id": 11, "name": r["name"], "category": r["category"], "kind": r["kind"], "definition": r["definition"], "origin": "ai"
            })));
            assert_eq!(s, 200, "{body}");
            created.push((cat, body["recipe"]["id"].as_i64().unwrap()));
        }
        let mut values = std::collections::HashMap::new();
        for (cat, id) in &created {
            let (s, body) = call!(a(test::TestRequest::post().uri(&format!("/api/projects/7/recipes/{id}/run"))));
            assert_eq!(s, 200, "{cat}: {body}");
            assert!(body["sql_or_path"].is_string());
            values.insert(*cat, body["value"].clone());
        }
        assert_eq!(values["revenue"], json!(16.5), "paid only");
        assert_eq!(values["matching"], json!(1), "one tx hash is on-chain");
        assert_eq!(values["failures"], json!(1));
        assert_eq!(values["users"], json!(2));

        // A write disguised as a recipe is refused.
        let (s, _) = call!(a(test::TestRequest::post().uri("/api/projects/7/recipes")).set_json(json!({
            "source_id": 11, "name": "x", "category": "other", "kind": "sql", "definition": {"sql": "DELETE FROM rows"}
        })));
        assert_eq!(s, 400);
        // Other user's recipe access: 404.
        let rid = created[0].1;
        let (s, _) = call!(test::TestRequest::post().uri(&format!("/api/projects/7/recipes/{rid}/run")).insert_header(("cookie", cookie(&tok_b))).insert_header(("x-csrf-token", csrf_b.clone())));
        assert_eq!(s, 404);
        let (s, body) = call!(a(test::TestRequest::patch().uri(&format!("/api/projects/7/recipes/{rid}"))).set_json(json!({"name": "Paid revenue"})));
        assert_eq!((s, body["recipe"]["origin"].as_str()), (200, Some("user")), "{body}");
        let (s, _) = call!(a(test::TestRequest::delete().uri(&format!("/api/projects/7/recipes/{rid}"))));
        assert_eq!(s, 200);
        let (_, body) = call!(a(test::TestRequest::get().uri("/api/projects/7/recipes")));
        assert_eq!(body["recipes"].as_array().unwrap().len(), 3);

        // REST sources: http and metadata URLs are refused, and the source records the error.
        for sid in [12, 13] {
            let (s, body) = call!(a(test::TestRequest::post().uri(&format!("/api/projects/7/sources/{sid}/test"))));
            assert_eq!((s, &body["ok"]), (200, &json!(false)), "{body}");
        }
        let status: String = sqlx::query_scalar("SELECT status FROM project_sources WHERE id = 13").fetch_one(&pool).await.unwrap();
        assert_eq!(status, "error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
