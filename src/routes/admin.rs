use actix_web::{web, HttpResponse, Responder, HttpRequest};
use crate::{handlers::admin as admin_handler, db::DbPool};
use serde::Deserialize;

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/admin")
            .route("/dashboard", web::get().to(get_dashboard))
            .route("/users", web::get().to(get_all_users))
            .route("/users/{user_id}", web::get().to(get_user_activity))
            .route("/query-logs", web::get().to(get_query_logs))
            .route("/feedback", web::get().to(get_feedback))
            .route("/signups", web::get().to(get_signups))
    );
}

// Admins are signed-in people whose verified email is in ADMIN_EMAILS
// (see auth::oauth). The old shared ADMIN_PASSWORD login is gone.

async fn get_dashboard(
    pool: web::Data<DbPool>,
    req: HttpRequest,
) -> impl Responder {
    match admin_handler::get_admin_dashboard(&pool, &req).await {
        Ok(dashboard) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "data": dashboard
        })),
        Err(e) => HttpResponse::Unauthorized().json(serde_json::json!({
            "success": false,
            "message": e.to_string()
        }))
    }
}

async fn get_all_users(
    pool: web::Data<DbPool>,
    req: HttpRequest,
) -> impl Responder {
    match admin_handler::get_all_users(&pool, &req).await {
        Ok(users) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "data": users
        })),
        Err(e) => HttpResponse::Unauthorized().json(serde_json::json!({
            "success": false,
            "message": e.to_string()
        }))
    }
}

async fn get_user_activity(
    pool: web::Data<DbPool>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> impl Responder {
    let user_id = path.into_inner();
    match admin_handler::get_user_activity(&pool, &req, user_id).await {
        Ok(activity) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "data": activity
        })),
        Err(e) => HttpResponse::Unauthorized().json(serde_json::json!({
            "success": false,
            "message": e.to_string()
        }))
    }
}

#[derive(Deserialize)]
struct QueryLogsQuery {
    user_id: Option<i64>,
    limit: Option<i64>,
}

async fn get_query_logs(
    pool: web::Data<DbPool>,
    req: HttpRequest,
    query: web::Query<QueryLogsQuery>,
) -> impl Responder {
    match admin_handler::get_query_logs(&pool, &req, query.user_id, query.limit).await {
        Ok(logs) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "data": logs
        })),
        Err(e) => HttpResponse::Unauthorized().json(serde_json::json!({
            "success": false,
            "message": e.to_string()
        }))
    }
}

#[derive(Deserialize)]
struct FeedbackQuery {
    limit: Option<i64>,
}

async fn get_feedback(pool: web::Data<DbPool>, req: HttpRequest, query: web::Query<FeedbackQuery>) -> impl Responder {
    if let Err(e) = admin_handler::require_admin(&pool, &req).await {
        return HttpResponse::Unauthorized().json(serde_json::json!({ "success": false, "message": e.to_string() }));
    }
    match crate::handlers::feedback::list_feedback(&pool, query.limit.unwrap_or(100)).await {
        Ok(entries) => HttpResponse::Ok().json(serde_json::json!({ "success": true, "data": entries })),
        Err(e) => HttpResponse::InternalServerError().json(serde_json::json!({ "success": false, "message": e.to_string() })),
    }
}

/// GET /api/admin/signups: where sign-ups come from.
#[utoipa::path(
    get,
    path = "/api/admin/signups",
    tag = "admin",
    security(("session" = [])),
    responses(
        (status = 200, description = "Sign-up sources (admins only)", body = crate::routes::openapi::Signups),
        (status = 401, description = "Not signed in", body = crate::routes::openapi::Failure),
        (status = 403, description = "Signed in, but not an admin", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn get_signups(pool: web::Data<DbPool>, req: HttpRequest) -> HttpResponse {
    use actix_web::ResponseError;
    match admin_handler::signup_sources(&pool, &req).await {
        Ok(data) => HttpResponse::Ok().json(serde_json::json!({ "success": true, "data": data })),
        Err(e) => e.error_response(),
    }
}
