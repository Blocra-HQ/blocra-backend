//! Feedback from the app (Settings -> Help & feedback), stored for admins
//! (GET /api/admin/feedback).

use actix_web::{web, HttpRequest};
use serde::{Deserialize, Serialize};

use crate::db::DbPool;
use crate::errors::AppError;
use crate::utils::jwt;

/// Longest message kept, in characters.
const MAX_MESSAGE: usize = 4000;

#[derive(Debug, Deserialize)]
pub struct FeedbackPayload {
    pub name: String,
    pub feedback: String,
    pub user_email: Option<String>,
    /// Page the feedback was sent from, e.g. "/settings".
    pub page: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct FeedbackResponse {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct FeedbackEntry {
    pub id: i64,
    pub user_id: Option<i64>,
    pub name: String,
    pub email: Option<String>,
    pub message: String,
    pub page: Option<String>,
    pub created_at: String,
}

fn clip(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

pub async fn submit_feedback(pool: &DbPool, req: &HttpRequest, payload: web::Json<FeedbackPayload>) -> Result<FeedbackResponse, AppError> {
    let message = clip(&payload.feedback, MAX_MESSAGE);
    if message.chars().count() < 5 {
        return Err(AppError::BadRequest("Write a few words of feedback".into()));
    }
    // Signed-in senders are linked to their account; anyone may send.
    let user_id = jwt::extract_user_id(req).ok();
    let name = clip(&payload.name, 100);
    sqlx::query("INSERT INTO feedback (user_id, name, email, message, page) VALUES (?, ?, ?, ?, ?)")
        .bind(user_id)
        .bind(if name.is_empty() { "Anonymous".to_string() } else { name })
        .bind(payload.user_email.as_deref().map(|e| clip(e, 200)).filter(|e| !e.is_empty()))
        .bind(&message)
        .bind(payload.page.as_deref().map(|p| clip(p, 200)))
        .execute(pool)
        .await?;
    log::info!("Feedback received ({} characters)", message.chars().count());
    Ok(FeedbackResponse { success: true, message: "Thank you for your feedback!".to_string() })
}

/// Newest feedback first, for admins.
pub async fn list_feedback(pool: &DbPool, limit: i64) -> Result<Vec<FeedbackEntry>, AppError> {
    Ok(sqlx::query_as(
        "SELECT id, user_id, name, email, message, page, CAST(created_at AS TEXT) AS created_at FROM feedback ORDER BY id DESC LIMIT ?",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?)
}
