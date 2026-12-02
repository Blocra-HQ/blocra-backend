use actix_web::{web, HttpRequest, HttpResponse};

use crate::db::DbPool;
use crate::handlers::feedback::{self, FeedbackPayload};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(web::scope("/feedback").route("/submit", web::post().to(submit_feedback)));
}

async fn submit_feedback(
    pool: web::Data<DbPool>,
    req: HttpRequest,
    payload: web::Json<FeedbackPayload>,
) -> Result<HttpResponse, actix_web::Error> {
    let response = feedback::submit_feedback(&pool, &req, payload).await?;
    Ok(HttpResponse::Ok().json(response))
}
