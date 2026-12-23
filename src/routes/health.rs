use std::sync::OnceLock;
use std::time::Instant;

use actix_web::{web, HttpResponse, Responder};
use serde_json::json;

/// When this process started serving (set when the routes are first built).
static STARTED: OnceLock<Instant> = OnceLock::new();

/// Seconds since the server started.
fn uptime_secs() -> u64 {
    STARTED.get_or_init(Instant::now).elapsed().as_secs()
}

/// Liveness: always 200 while the process answers.
#[utoipa::path(
    get,
    path = "/api/health",
    tag = "health",
    responses((status = 200, description = "The server is up", body = crate::routes::openapi::Health))
)]
pub(crate) async fn health_check() -> impl Responder {
    HttpResponse::Ok().json(json!({
        "status": "OK",
        "uptime": uptime_secs(),
        "timestamp": chrono::Utc::now().to_rfc3339(),
    }))
}

async fn root() -> impl Responder {
    HttpResponse::Ok().json(json!({
        "success": true,
        "message": "Welcome to BlocRA Rust API"
    }))
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    STARTED.get_or_init(Instant::now);
    cfg.service(
        web::resource("/health")
            .route(web::get().to(health_check))
    )
    .service(
        web::resource("/")
            .route(web::get().to(root))
    );
}

#[cfg(test)]
mod tests {
    use actix_web::{test, App};

    /// Uptime is seconds since start, not a Unix timestamp.
    #[actix_web::test]
    async fn uptime_counts_from_start() {
        let app = test::init_service(App::new().configure(super::configure)).await;
        let body: serde_json::Value =
            test::call_and_read_body_json(&app, test::TestRequest::get().uri("/health").to_request()).await;
        let uptime = body["uptime"].as_u64().expect("uptime is a number");
        assert!(uptime < 3600, "uptime looks like a timestamp: {uptime}");
    }
}
