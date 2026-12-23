//! Account handlers: the signed-in account, its profile picture and
//! details, linked sign-in methods, the sign-up question and deletion.
//! Signing in itself is `auth::oauth` + `auth::session`.
use crate::{db::DbPool, models::user::*, utils::jwt, errors::AppError};
use actix_web::HttpRequest;
use actix_multipart::Multipart;
use futures_util::StreamExt;
use std::io::Write;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct UpdateProfilePayload {
    pub username: Option<String>,
    pub profile_picture: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Identity {
    pub provider: String,
    pub subject: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Me {
    pub user: UserResponse,
    pub identities: Vec<Identity>,
    /// The "How did you hear about BlocRA?" question is still unanswered.
    pub needs_onboarding: bool,
}

pub async fn get_current_user(pool: &DbPool, req: &HttpRequest) -> Result<UserResponse, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?").bind(user_id).fetch_one(pool).await?;
    Ok(user.into())
}

pub async fn identities(pool: &DbPool, user_id: i64) -> Result<Vec<Identity>, AppError> {
    type Row = (String, String, Option<String>, Option<String>, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT provider, subject, email, display_name, created_at FROM user_identities WHERE user_id = ? ORDER BY created_at",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(provider, subject, email, display_name, created_at)| Identity { provider, subject, email, display_name, created_at })
        .collect())
}

pub async fn me(pool: &DbPool, req: &HttpRequest) -> Result<Me, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?").bind(user_id).fetch_one(pool).await?;
    let (heard,): (Option<String>,) = sqlx::query_as("SELECT heard_about FROM users WHERE id = ?").bind(user_id).fetch_one(pool).await?;
    Ok(Me { user: user.into(), identities: identities(pool, user_id).await?, needs_onboarding: heard.is_none() })
}

#[derive(Debug, Deserialize)]
pub struct OnboardingPayload {
    pub heard_about: String,
}

/// Saves the answer to "How did you hear about BlocRA?".
pub async fn onboarding(pool: &DbPool, req: &HttpRequest, payload: OnboardingPayload) -> Result<(), AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let answer: String = payload.heard_about.trim().chars().take(120).collect();
    if answer.is_empty() {
        return Err(AppError::BadRequest("Please choose an answer".into()));
    }
    sqlx::query("UPDATE users SET heard_about = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?").bind(answer).bind(user_id).execute(pool).await?;
    Ok(())
}

/// Unlinks a sign-in method. At least one of Google or GitHub must remain,
/// so nobody locks themselves out.
pub async fn unlink(pool: &DbPool, req: &HttpRequest, provider: &str) -> Result<(), AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let ids = identities(pool, user_id).await?;
    if !ids.iter().any(|i| i.provider == provider) {
        return Err(AppError::NotFound(format!("No {provider} account is linked")));
    }
    let sign_ins_left = ids.iter().filter(|i| i.provider != provider && (i.provider == "google" || i.provider == "github")).count();
    if provider != "wallet" && sign_ins_left == 0 {
        return Err(AppError::BadRequest("Link another sign-in method first, so you can still sign in".into()));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM user_identities WHERE user_id = ? AND provider = ?").bind(user_id).bind(provider).execute(&mut *tx).await?;
    if provider == "wallet" {
        sqlx::query("UPDATE users SET wallet_address = NULL WHERE id = ?").bind(user_id).execute(&mut *tx).await?;
    }
    if provider == "google" {
        sqlx::query("UPDATE users SET google_id = NULL WHERE id = ?").bind(user_id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Links a Stellar account whose signed challenge `auth::stellar_wallet`
/// just verified. Connecting a wallet never signs anyone in.
pub async fn link_wallet(pool: &DbPool, req: &HttpRequest, account: &str) -> Result<(), AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let owner: Option<(i64,)> = sqlx::query_as("SELECT user_id FROM user_identities WHERE provider = 'wallet' AND subject = ?")
        .bind(account)
        .fetch_optional(pool)
        .await?;
    if let Some((owner,)) = owner {
        if owner != user_id {
            return Err(AppError::Forbidden("That wallet is already connected to another BlocRA account".into()));
        }
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM user_identities WHERE user_id = ? AND provider = 'wallet'").bind(user_id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO user_identities (user_id, provider, subject, created_at) VALUES (?, 'wallet', ?, ?)")
        .bind(user_id)
        .bind(account)
        .bind(chrono::Utc::now().timestamp())
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE users SET wallet_address = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?").bind(account).bind(user_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Deletes the account and everything tied to it: sessions, sign-in methods,
/// queries, dashboards, logs, feedback, wallet challenges and uploaded
/// pictures. Reports already published on-chain stay on-chain.
pub async fn delete_account(pool: &DbPool, req: &HttpRequest) -> Result<(), AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let user: User = sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::Unauthorized("Account not found".to_string()))?;
    let mut tx = pool.begin().await?;
    // contract_queries.user_id is TEXT, so it has no cascade.
    sqlx::query("DELETE FROM contract_queries WHERE user_id = ?").bind(user_id.to_string()).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM dashboard_widgets WHERE dashboard_id IN (SELECT id FROM dashboards WHERE user_id = ?)")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    // Constant table names only.
    for table in ["dashboards", "widget_preferences", "activity_logs", "query_logs", "report_logs", "feedback", "sessions", "user_identities"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE user_id = ?"))).bind(user_id).execute(&mut *tx).await?;
    }
    if let Some(wallet) = &user.wallet_address {
        sqlx::query("DELETE FROM wallet_challenges WHERE account = ?").bind(wallet).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM users WHERE id = ?").bind(user_id).execute(&mut *tx).await?;
    tx.commit().await?;
    remove_profile_images(user_id, None);
    Ok(())
}

/// Deletes a user's uploaded pictures (`profile_<id>_*`), except `keep`.
fn remove_profile_images(user_id: i64, keep: Option<&str>) {
    let prefix = format!("profile_{user_id}_");
    if let Ok(dir) = std::fs::read_dir("uploads/profiles") {
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && Some(name.as_str()) != keep {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ImageUploadResponse {
    pub success: bool,
    pub profile_picture: String,
}

/// Largest accepted profile picture.
pub const MAX_PROFILE_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// File extension for a JPEG, PNG or WebP image, by its magic bytes.
pub fn image_extension(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

pub async fn upload_profile_image(
    pool: &DbPool,
    req: &HttpRequest,
    mut payload: Multipart,
) -> Result<ImageUploadResponse, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    
    // Create uploads directory if it doesn't exist
    std::fs::create_dir_all("uploads/profiles")
        .map_err(|e| AppError::BadRequest(format!("Failed to create upload directory: {}", e)))?;

    // Read the first file field into memory, capped at MAX_PROFILE_IMAGE_BYTES.
    let mut data: Vec<u8> = Vec::new();
    if let Some(item) = payload.next().await {
        let mut field = item.map_err(|e| AppError::BadRequest(format!("Failed to read field: {}", e)))?;
        while let Some(chunk) = field.next().await {
            let chunk = chunk.map_err(|e| AppError::BadRequest(format!("Failed to read chunk: {}", e)))?;
            if data.len() + chunk.len() > MAX_PROFILE_IMAGE_BYTES {
                return Err(AppError::BadRequest(format!(
                    "Image is larger than {} MB", MAX_PROFILE_IMAGE_BYTES / 1024 / 1024
                )));
            }
            data.extend_from_slice(&chunk);
        }
    }
    if data.is_empty() {
        return Err(AppError::BadRequest("No file uploaded".to_string()));
    }

    // Trust the bytes, not the client's filename or content type.
    let ext = image_extension(&data)
        .ok_or_else(|| AppError::BadRequest("Only JPEG, PNG or WebP images are allowed".to_string()))?;
    let filename = format!("profile_{}_{}.{}", user_id, uuid::Uuid::new_v4().simple(), ext);
    let file_path = format!("uploads/profiles/{}", filename);
    let mut file = std::fs::File::create(&file_path)
        .map_err(|e| AppError::BadRequest(format!("Failed to create file: {}", e)))?;
    file.write_all(&data)
        .map_err(|e| AppError::BadRequest(format!("Failed to write file: {}", e)))?;



    // Replace, don't accumulate: remove this user's older pictures.
    remove_profile_images(user_id, Some(filename.as_str()));

    // Update user profile picture in database
    let profile_picture_url = format!("/{}", file_path);
    sqlx::query(
        "UPDATE users SET profile_picture = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?"
    )
    .bind(&profile_picture_url)
    .bind(user_id)
    .execute(pool)
    .await?;

    Ok(ImageUploadResponse {
        success: true,
        profile_picture: profile_picture_url,
    })
}

/// Cleans and checks a profile update: a display name of at most 60
/// characters and a picture that is empty, a generated avatar
/// (`generated:<seed>`) or an uploaded image. Email comes only from a
/// verified provider and can't be edited.
fn validate_profile_update(mut p: UpdateProfilePayload) -> Result<UpdateProfilePayload, AppError> {
    if let Some(name) = p.username.as_mut() {
        *name = name.trim().to_string();
        if name.chars().count() > 60 {
            return Err(AppError::BadRequest("The display name can be at most 60 characters".into()));
        }
    }
    if let Some(picture) = p.profile_picture.as_deref() {
        let generated = picture.strip_prefix("generated:").is_some_and(|seed| !seed.is_empty() && seed.len() <= 128);
        let uploaded = picture.starts_with("/uploads/profiles/") && !picture.contains("..");
        if !(picture.is_empty() || generated || uploaded) {
            return Err(AppError::BadRequest("Upload a picture, or choose a generated avatar".into()));
        }
    }
    Ok(p)
}

pub async fn update_profile(
    pool: &DbPool,
    req: &HttpRequest,
    payload: UpdateProfilePayload,
) -> Result<UserResponse, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let payload = validate_profile_update(payload)?;

    let mut query = String::from("UPDATE users SET updated_at = CURRENT_TIMESTAMP");
    let mut has_updates = false;

    if payload.username.is_some() {
        query.push_str(", username = ?");
        has_updates = true;
    }
    if payload.profile_picture.is_some() {
        query.push_str(", profile_picture = ?");
        has_updates = true;
    }

    if !has_updates {
        return Err(AppError::BadRequest("No fields to update".to_string()));
    }

    query.push_str(" WHERE id = ? RETURNING *");

    let mut q = sqlx::query_as::<_, User>(sqlx::AssertSqlSafe(query.as_str()));
    
    if let Some(username) = payload.username {
        q = q.bind(username);
    }
    if let Some(profile_picture) = payload.profile_picture {
        q = q.bind(profile_picture);
    }
    
    q = q.bind(user_id);

    let user = q.fetch_one(pool).await?;

    Ok(user.into())
}

#[cfg(test)]
mod upload_tests {
    use super::image_extension;

    #[test]
    fn detects_images_by_content() {
        assert_eq!(image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_extension(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(image_extension(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(image_extension(b"<html><script>"), None);
        assert_eq!(image_extension(b""), None);
    }
}
