use crate::{db::DbPool, models::activity_log::*, errors::AppError};
use actix_web::HttpRequest;
use serde::{Deserialize, Serialize};
use crate::utils::jwt;

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct ActivityQuery {
    pub user_id: Option<i64>,
    pub activity_type: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AdminDashboardResponse {
    pub stats: AdminStats,
    pub recent_activities: Vec<ActivityLog>,
    pub top_users: Vec<UserActivity>,
}

// Get admin dashboard overview
pub async fn get_admin_dashboard(
    pool: &DbPool,
    req: &HttpRequest,
) -> Result<AdminDashboardResponse, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    
    // Check if user is admin
    let user: crate::models::user::User = sqlx::query_as(
        "SELECT * FROM users WHERE id = ?"
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    if user.role != "admin" {
        return Err(AppError::Unauthorized("Admin access required".to_string()));
    }

    // Get stats
    let total_users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await?;

    let active_users_today: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT user_id) FROM activity_logs 
         WHERE DATE(created_at) = DATE('now')"
    )
    .fetch_one(pool)
    .await?;

    let total_queries_today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM query_logs 
         WHERE DATE(created_at) = DATE('now')"
    )
    .fetch_one(pool)
    .await?;

    let total_reports_today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM report_logs 
         WHERE DATE(created_at) = DATE('now')"
    )
    .fetch_one(pool)
    .await?;

    // Most queried contracts
    let most_queried: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT contract_address, COUNT(*) as query_count, COUNT(DISTINCT user_id) as unique_users
         FROM query_logs 
         WHERE contract_address IS NOT NULL
         GROUP BY contract_address
         ORDER BY query_count DESC
         LIMIT 10"
    )
    .fetch_all(pool)
    .await?;

    let most_queried_contracts = most_queried.into_iter()
        .map(|(addr, count, users)| ContractStats {
            contract_address: addr,
            query_count: count,
            unique_users: users,
        })
        .collect();

    let stats = AdminStats {
        total_users,
        active_users_today,
        total_queries_today,
        total_reports_today,
        most_queried_contracts,
    };

    // Recent activities
    let recent_activities: Vec<ActivityLog> = sqlx::query_as(
        "SELECT * FROM activity_logs 
         ORDER BY created_at DESC 
         LIMIT 50"
    )
    .fetch_all(pool)
    .await?;

    // Top users by activity
    type TopUser = (i64, Option<String>, Option<String>, i64, i64, i64);
    let top_users_data: Vec<TopUser> = sqlx::query_as(
        "SELECT 
            u.id,
            u.email,
            u.username,
            COUNT(DISTINCT CASE WHEN a.activity_type = 'login' THEN a.id END) as login_count,
            COUNT(DISTINCT q.id) as query_count,
            COUNT(DISTINCT r.id) as report_count
         FROM users u
         LEFT JOIN activity_logs a ON u.id = a.user_id
         LEFT JOIN query_logs q ON u.id = q.user_id
         LEFT JOIN report_logs r ON u.id = r.user_id
         GROUP BY u.id
         ORDER BY (login_count + query_count + report_count) DESC
         LIMIT 10"
    )
    .fetch_all(pool)
    .await?;

    let mut top_users = Vec::new();
    for (uid, email, username, logins, queries, reports) in top_users_data {
        let last_activity: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT created_at FROM activity_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT 1"
        )
        .bind(uid)
        .fetch_optional(pool)
        .await?;

        let recent: Vec<ActivityLog> = sqlx::query_as(
            "SELECT * FROM activity_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT 5"
        )
        .bind(uid)
        .fetch_all(pool)
        .await?;

        top_users.push(UserActivity {
            user_id: uid,
            email,
            username,
            total_logins: logins,
            total_queries: queries,
            total_reports: reports,
            last_activity,
            recent_activities: recent,
        });
    }

    Ok(AdminDashboardResponse {
        stats,
        recent_activities,
        top_users,
    })
}

// Get all users with their activity
pub async fn get_all_users(
    pool: &DbPool,
    req: &HttpRequest,
) -> Result<Vec<UserActivity>, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    
    // Check if user is admin
    let user: crate::models::user::User = sqlx::query_as(
        "SELECT * FROM users WHERE id = ?"
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    if user.role != "admin" {
        return Err(AppError::Unauthorized("Admin access required".to_string()));
    }

    let users_data: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, email, username FROM users ORDER BY created_at DESC"
    )
    .fetch_all(pool)
    .await?;

    let mut result = Vec::new();
    for (uid, email, username) in users_data {
        let logins: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_logs WHERE user_id = ? AND activity_type = 'login'"
        )
        .bind(uid)
        .fetch_one(pool)
        .await?;

        let queries: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM query_logs WHERE user_id = ?"
        )
        .bind(uid)
        .fetch_one(pool)
        .await?;

        let reports: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM report_logs WHERE user_id = ?"
        )
        .bind(uid)
        .fetch_one(pool)
        .await?;

        let last_activity: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT created_at FROM activity_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT 1"
        )
        .bind(uid)
        .fetch_optional(pool)
        .await?;

        let recent: Vec<ActivityLog> = sqlx::query_as(
            "SELECT * FROM activity_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT 10"
        )
        .bind(uid)
        .fetch_all(pool)
        .await?;

        result.push(UserActivity {
            user_id: uid,
            email,
            username,
            total_logins: logins,
            total_queries: queries,
            total_reports: reports,
            last_activity,
            recent_activities: recent,
        });
    }

    Ok(result)
}

// Get user activity details
pub async fn get_user_activity(
    pool: &DbPool,
    req: &HttpRequest,
    target_user_id: i64,
) -> Result<UserActivity, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    
    // Check if user is admin
    let user: crate::models::user::User = sqlx::query_as(
        "SELECT * FROM users WHERE id = ?"
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    if user.role != "admin" {
        return Err(AppError::Unauthorized("Admin access required".to_string()));
    }

    let target_user: crate::models::user::User = sqlx::query_as(
        "SELECT * FROM users WHERE id = ?"
    )
    .bind(target_user_id)
    .fetch_one(pool)
    .await?;

    let logins: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_logs WHERE user_id = ? AND activity_type = 'login'"
    )
    .bind(target_user_id)
    .fetch_one(pool)
    .await?;

    let queries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM query_logs WHERE user_id = ?"
    )
    .bind(target_user_id)
    .fetch_one(pool)
    .await?;

    let reports: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM report_logs WHERE user_id = ?"
    )
    .bind(target_user_id)
    .fetch_one(pool)
    .await?;

    let last_activity: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT created_at FROM activity_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT 1"
    )
    .bind(target_user_id)
    .fetch_optional(pool)
    .await?;

    let recent: Vec<ActivityLog> = sqlx::query_as(
        "SELECT * FROM activity_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT 50"
    )
    .bind(target_user_id)
    .fetch_all(pool)
    .await?;

    Ok(UserActivity {
        user_id: target_user_id,
        email: target_user.email,
        username: target_user.username,
        total_logins: logins,
        total_queries: queries,
        total_reports: reports,
        last_activity,
        recent_activities: recent,
    })
}

// Get query logs
pub async fn get_query_logs(
    pool: &DbPool,
    req: &HttpRequest,
    user_id_filter: Option<i64>,
    limit: Option<i64>,
) -> Result<Vec<QueryLog>, AppError> {
    let user_id = jwt::extract_user_id(req)?;
    
    // Check if user is admin
    let user: crate::models::user::User = sqlx::query_as(
        "SELECT * FROM users WHERE id = ?"
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    if user.role != "admin" {
        return Err(AppError::Unauthorized("Admin access required".to_string()));
    }

    let limit = limit.unwrap_or(100).min(1000);

    let logs: Vec<QueryLog> = if let Some(uid) = user_id_filter {
        sqlx::query_as(
            "SELECT * FROM query_logs WHERE user_id = ? ORDER BY created_at DESC LIMIT ?"
        )
        .bind(uid)
        .bind(limit)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT * FROM query_logs ORDER BY created_at DESC LIMIT ?"
        )
        .bind(limit)
        .fetch_all(pool)
        .await?
    };

    Ok(logs)
}


/// Fails unless the request comes from an admin account.
pub async fn require_admin(pool: &DbPool, req: &HttpRequest) -> Result<(), AppError> {
    let user_id = jwt::extract_user_id(req)?;
    let role: Option<(String,)> = sqlx::query_as("SELECT role FROM users WHERE id = ?").bind(user_id).fetch_optional(pool).await?;
    match role {
        Some((r,)) if r == "admin" => Ok(()),
        _ => Err(AppError::Forbidden("Admin access required".to_string())),
    }
}

/// One row of a "where sign-ups come from" breakdown.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SourceCount {
    pub value: String,
    pub users: i64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SignupSources {
    pub total_users: i64,
    pub last_30_days: i64,
    pub answered: i64,
    pub heard_about: Vec<SourceCount>,
    pub utm_source: Vec<SourceCount>,
    pub utm_campaign: Vec<SourceCount>,
    pub referrer: Vec<SourceCount>,
    pub landing_path: Vec<SourceCount>,
    /// Sign-ups per day for the last 30 days (days with none are omitted).
    pub daily: Vec<SourceCount>,
}

/// Answers to "How did you hear about BlocRA?" and the first-touch referrer
/// and utm values captured at sign-up, for the admin page.
pub async fn signup_sources(pool: &DbPool, req: &HttpRequest) -> Result<SignupSources, AppError> {
    require_admin(pool, req).await?;
    async fn top(pool: &DbPool, column: &'static str) -> Result<Vec<SourceCount>, AppError> {
        // `column` is one of the constant names below, never user input.
        let rows: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {column}, COUNT(*) AS n FROM users WHERE {column} IS NOT NULL AND {column} != ''
             GROUP BY {column} ORDER BY n DESC, {column} LIMIT 12"
        )))
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().map(|(value, users)| SourceCount { value, users }).collect())
    }
    let (total_users, last_30_days, answered): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),
                COALESCE(SUM(created_at >= datetime('now', '-30 days')), 0),
                COALESCE(SUM(heard_about IS NOT NULL), 0)
         FROM users",
    )
    .fetch_one(pool)
    .await?;
    let daily: Vec<(String, i64)> = sqlx::query_as(
        "SELECT date(created_at) AS d, COUNT(*) FROM users WHERE created_at >= datetime('now', '-30 days') GROUP BY d ORDER BY d",
    )
    .fetch_all(pool)
    .await?;
    Ok(SignupSources {
        total_users,
        last_30_days,
        answered,
        heard_about: top(pool, "heard_about").await?,
        utm_source: top(pool, "utm_source").await?,
        utm_campaign: top(pool, "utm_campaign").await?,
        referrer: top(pool, "referrer").await?,
        landing_path: top(pool, "landing_path").await?,
        daily: daily.into_iter().map(|(value, users)| SourceCount { value, users }).collect(),
    })
}
