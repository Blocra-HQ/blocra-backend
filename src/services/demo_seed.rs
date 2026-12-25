//! DEMO seed for the one-command demo (`docker compose up` in
//! Blocra-HQ/blocra-full-orbit). With `BLOCRA_DEMO_SEED=1` the server, on
//! start, creates a labelled DEMO user and the project "Demo Merchant
//! (testnet)" with:
//!
//! - the merchant's Stellar testnet account as a payments source,
//! - the merchant's Postgres database (read-only role) when
//!   `BLOCRA_DEMO_PG_HOST` and `BLOCRA_DEMO_PG_PASSWORD` are set,
//! - the app events its store really sent during the 24 Dec 2026 testnet
//!   scenario run (`src/demo/demo_merchant.json`),
//!
//! then builds the 2026-12 Proof Report (payments read live from testnet
//! Horizon), and logs a public share link:
//! `Demo Merchant Proof Report: <PUBLIC_URL>/r/<token>`.
//!
//! Off by default, and refused on Render: a hosted server must never grow a
//! demo account. Safe to run on every start: the data is created once, and
//! each start logs a fresh share link to the latest report.

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::errors::AppError;
use crate::routes::proof_reports::{create_share, store_report, MAX_SHARE_DAYS};
use crate::services::analytics::Analytics;
use crate::services::attestation::Attestor;
use crate::services::credentials;
use crate::services::proof_report::{self, Context};
use crate::services::stellar::StellarService;
use crate::services::time_range::CalendarPeriod;

pub const DEMO_EMAIL: &str = "demo@blocra.invalid";
pub const PROJECT_NAME: &str = "Demo Merchant (testnet)";
const FIXTURE: &str = include_str!("../demo/demo_merchant.json");

#[derive(Deserialize)]
pub(crate) struct Fixture {
    pub merchant: String,
    pub period: String,
    pub events: Vec<FixtureEvent>,
}

#[derive(Deserialize)]
pub(crate) struct FixtureEvent {
    pub name: String,
    pub key: String,
    pub at: i64,
    pub account: Option<String>,
    pub tx_hash: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    pub props: Value,
}

pub(crate) fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).expect("src/demo/demo_merchant.json is valid")
}

/// `BLOCRA_DEMO_SEED=1`, and not on a hosted platform.
pub fn enabled() -> bool {
    std::env::var("BLOCRA_DEMO_SEED").map(|v| v.trim() == "1").unwrap_or(false) && std::env::var("RENDER").is_err() && std::env::var("DYNO").is_err()
}

/// The merchant's Postgres, from the compose file: `(host, port, database, user, password)`.
fn postgres_from_env() -> Option<(String, u16, String, String, String)> {
    let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    Some((
        get("BLOCRA_DEMO_PG_HOST")?,
        get("BLOCRA_DEMO_PG_PORT").and_then(|p| p.parse().ok()).unwrap_or(5432),
        get("BLOCRA_DEMO_PG_DATABASE").unwrap_or_else(|| "demo_merchant".into()),
        get("BLOCRA_DEMO_PG_USER").unwrap_or_else(|| "blocra_reader".into()),
        get("BLOCRA_DEMO_PG_PASSWORD")?,
    ))
}

/// Creates the demo user, project, sources and events if missing. Returns
/// `(user_id, project_id, created)`.
pub(crate) async fn ensure_data(db: &SqlitePool, postgres: Option<(String, u16, String, String, String)>) -> Result<(i64, i64, bool), AppError> {
    let fx = fixture();
    let user: i64 = match sqlx::query_scalar::<_, i64>("SELECT id FROM users WHERE email = ?").bind(DEMO_EMAIL).fetch_optional(db).await? {
        Some(u) => u,
        None => sqlx::query_scalar("INSERT INTO users (email, username, role) VALUES (?, 'DEMO user', 'user') RETURNING id").bind(DEMO_EMAIL).fetch_one(db).await?,
    };
    if let Some(p) = sqlx::query_scalar::<_, i64>("SELECT id FROM projects WHERE owner_id = ? AND name = ?").bind(user).bind(PROJECT_NAME).fetch_optional(db).await? {
        return Ok((user, p, false));
    }
    // The project and its sources date from the scenario run, so payments
    // from earlier runs count as "before reporting began", as they did live.
    let t0 = fx.events.iter().map(|e| e.at).min().unwrap_or(0);
    let mut tx = db.begin().await?;
    let pid: i64 = sqlx::query_scalar(
        "INSERT INTO projects (owner_id, name, description, created_at, updated_at) VALUES (?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(user)
    .bind(PROJECT_NAME)
    .bind("DEMO. A small shop on Stellar testnet (Blocra-HQ/blocra-demo-merchant), seeded from its real 24 Dec 2026 scenario run.")
    .bind(t0)
    .bind(t0)
    .fetch_one(&mut *tx)
    .await?;
    // Payments land on this account; the report reads them from testnet Horizon.
    sqlx::query(
        // Not marked verified: nobody signed an ownership proof for the seed.
        "INSERT INTO project_sources (project_id, kind, name, config, status, created_at, updated_at)
         VALUES (?, 'events', 'Store events and merchant account (DEMO, testnet)', ?, 'ok', ?, ?)",
    )
    .bind(pid)
    .bind(json!({ "receiving_account": fx.merchant, "network": "testnet", "demo": true }).to_string())
    .bind(t0)
    .bind(t0)
    .execute(&mut *tx)
    .await?;
    if let Some((host, port, database, user_name, password)) = postgres {
        let sid: i64 = sqlx::query_scalar(
            "INSERT INTO project_sources (project_id, kind, name, config, created_at, updated_at) VALUES (?, 'postgres', 'Store database (DEMO, read-only role)', ?, ?, ?) RETURNING id",
        )
        .bind(pid)
        .bind(json!({ "host": host, "port": port, "database": database, "user": user_name, "sslmode": "disable" }).to_string())
        .bind(t0)
        .bind(t0)
        .fetch_one(&mut *tx)
        .await?;
        if credentials::configured() {
            let sealed = credentials::seal(json!({ "password": password }).to_string().as_bytes(), &credentials::source_aad(sid))?;
            sqlx::query("UPDATE project_sources SET secret_enc = ? WHERE id = ?").bind(sealed).bind(sid).execute(&mut *tx).await?;
        }
    }
    for e in &fx.events {
        sqlx::query(
            "INSERT OR IGNORE INTO app_events (project_id, name, idempotency_key, occurred_at, received_at, account, tx_hash, amount, asset, properties)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(pid)
        .bind(&e.name)
        .bind(&e.key)
        .bind(e.at)
        .bind(e.at)
        .bind(&e.account)
        .bind(&e.tx_hash)
        .bind(&e.amount)
        .bind(&e.asset)
        .bind(e.props.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok((user, pid, true))
}

/// Seeds (once), builds the report if there is none, and returns a fresh share URL.
pub async fn run(db: &SqlitePool, store: &Analytics) -> Result<String, AppError> {
    let (user, pid, _) = ensure_data(db, postgres_from_env()).await?;
    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM proof_reports WHERE project_id = ? ORDER BY id DESC LIMIT 1").bind(pid).fetch_optional(db).await?;
    let report_id = match existing {
        Some(id) => id,
        None => {
            let period = CalendarPeriod::parse(&fixture().period).map_err(|e| AppError::Internal(format!("demo period: {e}")))?;
            let stellar = StellarService::testnet();
            let attestor = Attestor::from_env();
            let ctx = Context { db, store, stellar: &stellar, signer: attestor.signer(), online: !cfg!(test) };
            // Testnet Horizon can blip; a report without settlement data would mislead.
            let mut report = proof_report::build(&ctx, user, pid, &period, &[]).await?;
            for _ in 0..2 {
                if !report.methodology.notes.iter().any(|n| n.contains("Horizon could not be reached")) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                report = proof_report::build(&ctx, user, pid, &period, &[]).await?;
            }
            store_report(db, &attestor, user, &report).await?
        }
    };
    let (_, url, _, _) = create_share(db, user, report_id, MAX_SHARE_DAYS).await?;
    Ok(url)
}

/// Runs the seed in the background so the server starts at once.
pub fn spawn(db: SqlitePool, store: Analytics) {
    actix_web::rt::spawn(async move {
        log::info!("BLOCRA_DEMO_SEED=1: seeding the DEMO Merchant project (testnet)…");
        match run(&db, &store).await {
            Ok(url) => log::info!("Demo Merchant Proof Report: {url}"),
            Err(e) => log::error!("Demo seed failed: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::reconcile;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        pool
    }

    #[test]
    fn never_on_render() {
        std::env::set_var("BLOCRA_DEMO_SEED", "1");
        std::env::set_var("RENDER", "true");
        assert!(!enabled());
        std::env::remove_var("RENDER");
        std::env::remove_var("BLOCRA_DEMO_SEED");
    }

    #[test]
    fn fixture_is_the_scenario_stream() {
        let fx = fixture();
        assert_eq!(fx.period, "2026-12");
        let names: Vec<&str> = fx.events.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names.iter().filter(|n| **n == "order_created").count(), 6);
        assert_eq!(names.iter().filter(|n| **n == "payment_settled").count(), 3);
        assert_eq!(names.iter().filter(|n| **n == "payment_failed").count(), 1);
        assert_eq!(names.iter().filter(|n| **n == "payment_underpaid").count(), 1);
        assert!(fx.events.iter().all(|e| e.tx_hash.as_deref().is_none_or(|h| h.len() == 64)));
    }

    #[actix_web::test]
    async fn seeds_once_and_groups_into_six_orders() {
        let db = pool().await;
        let (u, p, created) = ensure_data(&db, None).await.unwrap();
        assert!(created);
        let (u2, p2, created2) = ensure_data(&db, None).await.unwrap();
        assert_eq!((u, p, created2), (u2, p2, false), "second start reuses the data");
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_events WHERE project_id = ?").bind(p).fetch_one(&db).await.unwrap();
        assert_eq!(n, 11);
        let cfg: String = sqlx::query_scalar("SELECT config FROM project_sources WHERE project_id = ? AND kind = 'events'").bind(p).fetch_one(&db).await.unwrap();
        assert!(cfg.contains("GBCMJJ2U3YICMOY2EHFTZZB2AY34CDCZTZX5JZN7Y6ZFJDPY7FJM7SZZ"));
        let verified: Option<i64> = sqlx::query_scalar("SELECT verified_at FROM project_sources WHERE project_id = ? AND kind = 'events'").bind(p).fetch_one(&db).await.unwrap();
        assert!(verified.is_none(), "the seed proves no ownership, so it claims none");
        // The same grouping the report uses: one recorded payment per order.
        let events: Vec<reconcile::AppEvent> = fixture()
            .events
            .into_iter()
            .enumerate()
            .map(|(i, e)| reconcile::AppEvent {
                id: i as i64 + 1,
                name: e.name,
                idempotency_key: e.key,
                at: e.at,
                account: e.account,
                tx_hash: e.tx_hash,
                amount: e.amount,
                asset: e.asset,
                properties: e.props,
            })
            .collect();
        let recorded = reconcile::group_events(&events);
        assert_eq!(recorded.len(), 6);
    }

    #[actix_web::test]
    async fn postgres_source_is_stored_without_a_plain_password() {
        std::env::set_var("BLOCRA_CREDENTIALS_KEY", "test-credentials-key-not-for-production");
        let db = pool().await;
        let (_, p, _) = ensure_data(&db, Some(("demo-merchant-db".into(), 5432, "demo_merchant".into(), "blocra_reader".into(), "pw-not-real".into()))).await.unwrap();
        let (cfg, sealed): (String, Option<String>) =
            sqlx::query_as("SELECT config, secret_enc FROM project_sources WHERE project_id = ? AND kind = 'postgres'").bind(p).fetch_one(&db).await.unwrap();
        assert!(cfg.contains("demo-merchant-db") && !cfg.contains("pw-not-real"));
        assert!(sealed.is_some_and(|s| !s.contains("pw-not-real")));
    }
}
