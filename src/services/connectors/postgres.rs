//! Read-only Postgres sources: config `{host, port, database, user, sslmode}`,
//! secret `{password}`.
//!
//! - The host goes through the SSRF guard and the connection is pinned to
//!   the checked address (`hostaddr`), with the name kept for TLS.
//! - The role must not be able to change anything: superuser, CREATEROLE,
//!   CREATEDB, replication, BYPASSRLS, the pg_write_all_data / server file
//!   roles, CREATE on the database or a schema, and INSERT / UPDATE /
//!   DELETE / TRUNCATE / TRIGGER / REFERENCES on any table are all refused.
//! - Every query runs in `BEGIN READ ONLY` with `SET LOCAL statement_timeout`
//!   and a row limit, and is rolled back.
use std::net::IpAddr;
use std::time::Duration;

use serde_json::{Map, Value};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{Connection, Row};

use super::{stats_from_rows, Source, SourceSchema, TableSchema};
use crate::errors::AppError;
use crate::services::ssrf;

pub const STATEMENT_TIMEOUT_MS: u64 = 5_000;
pub const MAX_ROWS: i64 = 1_000;
const SAMPLE_ROWS: i64 = 2_000;
const MAX_TABLES: usize = 25;

#[derive(Debug, Clone)]
pub struct PgTarget {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
    pub sslmode: PgSslMode,
}

fn ssl_mode(s: Option<String>) -> Result<PgSslMode, AppError> {
    Ok(match s.as_deref().unwrap_or("require") {
        "disable" => PgSslMode::Disable,
        "prefer" => PgSslMode::Prefer,
        "require" => PgSslMode::Require,
        "verify-ca" => PgSslMode::VerifyCa,
        "verify-full" => PgSslMode::VerifyFull,
        other => return Err(AppError::BadRequest(format!("Unknown sslmode {other}"))),
    })
}

pub fn target(source: &Source) -> Result<PgTarget, AppError> {
    let host = source.cfg_str("host").ok_or_else(|| AppError::BadRequest("Add the database host".into()))?;
    let port = match source.config.get("port") {
        None | Some(Value::Null) => 5432,
        Some(Value::Number(n)) => n.as_u64().and_then(|p| u16::try_from(p).ok()).ok_or_else(|| AppError::BadRequest("Invalid port".into()))?,
        Some(Value::String(s)) => s.parse().map_err(|_| AppError::BadRequest("Invalid port".into()))?,
        _ => return Err(AppError::BadRequest("Invalid port".into())),
    };
    let password = source.secret()?.get("password").and_then(|p| p.as_str()).unwrap_or_default().to_string();
    Ok(PgTarget {
        host,
        port,
        database: source.cfg_str("database").ok_or_else(|| AppError::BadRequest("Add the database name".into()))?,
        user: source.cfg_str("user").ok_or_else(|| AppError::BadRequest("Add the database user".into()))?,
        password,
        sslmode: ssl_mode(source.cfg_str("sslmode"))?,
    })
}

/// Connects after the SSRF check, pinned to the checked address.
pub async fn connect(t: &PgTarget) -> Result<PgConnection, AppError> {
    let addrs = ssrf::resolve_public(&t.host, t.port).await?;
    connect_to(t, addrs[0].ip()).await
}

/// Connects to `addr` without the address check. Only [`connect`] and
/// tests call this.
pub(crate) async fn connect_to(t: &PgTarget, addr: IpAddr) -> Result<PgConnection, AppError> {
    let opts = PgConnectOptions::new_without_pgpass()
        .host(&t.host)
        .hostaddr(addr)
        .port(t.port)
        .database(&t.database)
        .username(&t.user)
        .password(&t.password)
        .ssl_mode(t.sslmode)
        .application_name("blocra-readonly");
    match tokio::time::timeout(Duration::from_secs(10), PgConnection::connect_with(&opts)).await {
        Err(_) => Err(AppError::BadRequest(format!("Connecting to {} timed out", t.host))),
        Ok(Err(e)) => Err(AppError::BadRequest(connect_error(&e, &t.host))),
        Ok(Ok(c)) => Ok(c),
    }
}

fn connect_error(e: &sqlx::Error, host: &str) -> String {
    match e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("28P01") || d.code().as_deref() == Some("28000") => {
            "The database refused the user name or password".into()
        }
        sqlx::Error::Database(d) if d.code().as_deref() == Some("3D000") => "That database doesn't exist".into(),
        sqlx::Error::Tls(_) => format!("TLS with {host} failed; check sslmode"),
        _ => format!("Couldn't connect to {host}"),
    }
}

/// Every reason the connected role could change data, empty if read-only.
pub async fn write_capabilities(conn: &mut PgConnection) -> Result<Vec<String>, AppError> {
    let mut found = Vec::new();
    let r = sqlx::query(
        "SELECT rolsuper, rolcreaterole, rolcreatedb, rolreplication, rolbypassrls
         FROM pg_roles WHERE rolname = current_user",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| AppError::BadRequest(format!("Couldn't read the role's attributes: {}", short(&e))))?;
    for (i, label) in ["superuser", "CREATEROLE", "CREATEDB", "REPLICATION", "BYPASSRLS"].iter().enumerate() {
        if r.get::<bool, _>(i) {
            found.push(format!("role has {label}"));
        }
    }
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT r FROM unnest(ARRAY['pg_write_all_data','pg_write_server_files','pg_read_server_files',
                                    'pg_execute_server_program','pg_signal_backend','pg_checkpoint']) r
         WHERE EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r) AND pg_has_role(current_user, r, 'MEMBER')",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| AppError::BadRequest(format!("Couldn't read role memberships: {}", short(&e))))?;
    found.extend(roles.into_iter().map(|r| format!("member of {r}")));
    let db_create: bool = sqlx::query_scalar("SELECT has_database_privilege(current_database(), 'CREATE')")
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| AppError::BadRequest(short(&e)))?;
    if db_create {
        found.push("can CREATE schemas in the database".into());
    }
    let schemas: Vec<String> = sqlx::query_scalar(
        "SELECT nspname::text FROM pg_namespace
         WHERE nspname NOT IN ('pg_catalog', 'information_schema') AND nspname NOT LIKE 'pg\\_toast%'
           AND nspname NOT LIKE 'pg\\_temp%' AND has_schema_privilege(oid, 'CREATE')
         ORDER BY 1 LIMIT 5",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| AppError::BadRequest(short(&e)))?;
    found.extend(schemas.into_iter().map(|s| format!("can CREATE in schema {s}")));
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
           AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_toast%'
           AND has_table_privilege(c.oid, 'INSERT, UPDATE, DELETE, TRUNCATE, TRIGGER, REFERENCES')
         ORDER BY 1 LIMIT 5",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| AppError::BadRequest(short(&e)))?;
    found.extend(tables.into_iter().map(|t| format!("can write to {t}")));
    Ok(found)
}

fn short(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(d) => d.message().chars().take(200).collect(),
        _ => "query failed".into(),
    }
}

/// Connects and refuses roles that can write.
pub async fn connect_read_only(t: &PgTarget) -> Result<PgConnection, AppError> {
    let mut conn = connect(t).await?;
    ensure_read_only(&mut conn).await?;
    Ok(conn)
}

pub(crate) async fn ensure_read_only(conn: &mut PgConnection) -> Result<(), AppError> {
    let caps = write_capabilities(conn).await?;
    if !caps.is_empty() {
        return Err(AppError::BadRequest(format!(
            "This role can change data ({}). Create a read-only role: GRANT CONNECT, USAGE and SELECT only.",
            caps.join("; ")
        )));
    }
    Ok(())
}

/// Runs one SELECT in a read-only transaction with a timeout and a row
/// limit; returns rows as JSON objects.
pub async fn read_query(conn: &mut PgConnection, sql: &str, limit: i64) -> Result<Vec<Map<String, Value>>, AppError> {
    let sql = sql.trim().trim_end_matches(';').trim();
    let head = sql.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    if head != "select" && head != "with" {
        return Err(AppError::BadRequest("Only SELECT queries can run against a database source".into()));
    }
    if sql.contains(';') {
        return Err(AppError::BadRequest("Send a single statement".into()));
    }
    sqlx::raw_sql("BEGIN TRANSACTION READ ONLY").execute(&mut *conn).await.map_err(|e| AppError::BadRequest(short(&e)))?;
    let result = async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL statement_timeout = {STATEMENT_TIMEOUT_MS}")))
            .execute(&mut *conn)
            .await?;
        // Prepared (extended protocol): Postgres refuses multiple statements.
        let wrapped = format!("SELECT row_to_json(q)::text FROM ({sql}\n) q LIMIT {}", limit.clamp(1, MAX_ROWS));
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(wrapped)).fetch_all(&mut *conn).await
    }
    .await;
    let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
    let rows = result.map_err(|e| match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("57014") => {
            AppError::BadRequest(format!("The query ran longer than {} s", STATEMENT_TIMEOUT_MS / 1000))
        }
        sqlx::Error::Database(d) if d.code().as_deref() == Some("25006") => AppError::BadRequest("Database sources are read-only".into()),
        _ => AppError::BadRequest(format!("Query failed: {}", short(&e))),
    })?;
    Ok(rows.into_iter().filter_map(|r| serde_json::from_str::<Value>(&r).ok()?.as_object().cloned()).collect())
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

async fn list_tables(conn: &mut PgConnection) -> Result<Vec<(String, String, i64)>, AppError> {
    let rows: Vec<(String, String, f32)> = sqlx::query_as(
        "SELECT n.nspname::text, c.relname::text, c.reltuples FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
           AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_toast%'
           AND has_table_privilege(c.oid, 'SELECT')
         ORDER BY 1, 2 LIMIT 200",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| AppError::BadRequest(short(&e)))?;
    Ok(rows.into_iter().map(|(s, t, n)| (s, t, n.max(-1.0) as i64)).collect())
}

pub async fn test(source: &Source) -> Result<Value, AppError> {
    let t = target(source)?;
    let mut conn = connect_read_only(&t).await?;
    let tables = list_tables(&mut conn).await?;
    let _ = conn.close().await;
    let names: Vec<String> = tables.iter().map(|(s, t, _)| format!("{s}.{t}")).collect();
    Ok(serde_json::json!({
        "detail": format!("Connected read-only; {} readable table(s)", names.len()),
        "tables": names,
    }))
}

pub async fn schema(source: &Source) -> Result<SourceSchema, AppError> {
    let t = target(source)?;
    let mut conn = connect_read_only(&t).await?;
    let result = schema_on(&mut conn, source.id).await;
    let _ = conn.close().await;
    result
}

pub(crate) async fn schema_on(conn: &mut PgConnection, source_id: i64) -> Result<SourceSchema, AppError> {
    let tables = list_tables(conn).await?;
    let mut out = Vec::new();
    let mut notes = Vec::new();
    if tables.len() > MAX_TABLES {
        notes.push(format!("Showing the first {MAX_TABLES} of {} tables", tables.len()));
    }
    for (schema, table, estimate) in tables.into_iter().take(MAX_TABLES) {
        let sql = format!("SELECT * FROM {}.{}", quote_ident(&schema), quote_ident(&table));
        match read_query(conn, &sql, SAMPLE_ROWS).await {
            Ok(rows) => out.push(TableSchema {
                name: format!("{schema}.{table}"),
                row_count: Some(if estimate >= 0 && estimate as usize > rows.len() { estimate } else { rows.len() as i64 }),
                sampled: if rows.len() as i64 >= SAMPLE_ROWS { format!("first {SAMPLE_ROWS} rows") } else { "all rows".into() },
                columns: stats_from_rows(&rows),
            }),
            Err(e) => notes.push(format!("{schema}.{table}: {e}")),
        }
    }
    Ok(SourceSchema { source_id, kind: "postgres".into(), tables: out, notes })
}

/// Runs a recipe query against the source.
pub async fn run(source: &Source, sql: &str) -> Result<Vec<Map<String, Value>>, AppError> {
    let t = target(source)?;
    let mut conn = connect_read_only(&t).await?;
    let rows = read_query(&mut conn, sql, MAX_ROWS).await;
    let _ = conn.close().await;
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(host: &str) -> Source {
        Source {
            id: 1,
            project_id: 1,
            kind: "postgres".into(),
            config: serde_json::json!({"host": host, "database": "x", "user": "u", "sslmode": "disable"}),
            secret_enc: None,
        }
    }

    #[tokio::test]
    async fn refuses_private_hosts_before_connecting() {
        for host in ["127.0.0.1", "localhost", "10.1.2.3", "169.254.169.254", "::1"] {
            let err = connect(&target(&src(host)).unwrap()).await.unwrap_err();
            assert!(err.to_string().contains("public hosts"), "{host}: {err}");
        }
    }

    /// Live test against the local Postgres. Needs a superuser over the
    /// Unix socket (peer auth); creates a throwaway database and two roles
    /// with random names and drops them afterwards. Run with
    /// `BLOCRA_PG_LIVE_TEST=1 cargo test postgres_live -- --nocapture`.
    #[tokio::test]
    async fn postgres_live_read_only_role_works_and_writable_role_is_refused() {
        if std::env::var("BLOCRA_PG_LIVE_TEST").is_err() {
            eprintln!("skipping: set BLOCRA_PG_LIVE_TEST=1 to run against the local Postgres");
            return;
        }
        let socket = std::env::var("BLOCRA_PG_SOCKET").unwrap_or_else(|_| "/var/run/postgresql".into());
        let admin_opts = |db: &str| PgConnectOptions::new_without_pgpass().socket(&socket).database(db).username(&std::env::var("USER").unwrap());
        let tag = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
        let (db, ro, rw) = (format!("blocra_w2_{tag}"), format!("blocra_w2_ro_{tag}"), format!("blocra_w2_rw_{tag}"));
        let pw = uuid::Uuid::new_v4().simple().to_string();

        let mut admin = PgConnection::connect_with(&admin_opts("postgres")).await.expect("superuser socket connection");
        for stmt in [
            format!("CREATE DATABASE {db}"),
            format!("CREATE ROLE {ro} LOGIN PASSWORD '{pw}'"),
            format!("CREATE ROLE {rw} LOGIN PASSWORD '{pw}'"),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(stmt)).execute(&mut admin).await.unwrap();
        }
        let (db2, ro2, rw2, pw2, admin_db) = (db.clone(), ro.clone(), rw.clone(), pw.clone(), admin_opts(&db));
        let outcome = async move {
            let (db, ro, rw, pw) = (db2, ro2, rw2, pw2);
            let mut a = PgConnection::connect_with(&admin_db).await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "REVOKE ALL ON DATABASE {db} FROM PUBLIC;
                 GRANT CONNECT ON DATABASE {db} TO {ro}, {rw};
                 REVOKE CREATE ON SCHEMA public FROM PUBLIC;
                 CREATE SCHEMA shop;
                 CREATE TABLE shop.payments (id serial PRIMARY KEY, email text, amount numeric, status text, paid_at timestamptz);
                 INSERT INTO shop.payments (email, amount, status, paid_at) VALUES
                   ('a@example.com', 10.5, 'paid', '2026-12-01'), ('b@example.com', 4, 'failed', '2026-12-02'),
                   ('a@example.com', 7, 'paid', '2026-12-03');
                 GRANT USAGE ON SCHEMA shop TO {ro}, {rw};
                 GRANT SELECT ON ALL TABLES IN SCHEMA shop TO {ro};
                 GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA shop TO {rw};"
            )))
            .execute(&mut a)
            .await
            .unwrap();
            let _ = a.close().await;

            let addr: IpAddr = "127.0.0.1".parse().unwrap();
            let t = |user: &str| PgTarget {
                host: "127.0.0.1".into(),
                port: 5432,
                database: db.clone(),
                user: user.into(),
                password: pw.clone(),
                sslmode: PgSslMode::Prefer,
            };

            // Writable role: refused, with the reason.
            let mut w = connect_to(&t(&rw), addr).await.expect("rw connects");
            let err = ensure_read_only(&mut w).await.unwrap_err().to_string();
            assert!(err.contains("can write to shop.payments"), "{err}");
            let _ = w.close().await;

            // Read-only role: accepted; schema has statistics; queries work.
            let mut r = connect_to(&t(&ro), addr).await.expect("ro connects");
            ensure_read_only(&mut r).await.expect("read-only role accepted");
            let s = schema_on(&mut r, 1).await.unwrap();
            let pay = s.tables.iter().find(|t| t.name == "shop.payments").expect("payments table");
            let amount = pay.columns.iter().find(|c| c.name == "amount").unwrap();
            assert_eq!(amount.sum, Some(21.5));
            let rows = read_query(&mut r, "SELECT status, count(*) n FROM shop.payments GROUP BY 1 ORDER BY 1", 10).await.unwrap();
            assert_eq!(rows.len(), 2);
            // Writes and multi-statements are refused even if attempted.
            assert!(read_query(&mut r, "DELETE FROM shop.payments", 10).await.is_err());
            assert!(read_query(&mut r, "SELECT 1; DELETE FROM shop.payments", 10).await.is_err());
            assert!(read_query(&mut r, "WITH d AS (DELETE FROM shop.payments RETURNING 1) SELECT * FROM d", 10).await.is_err());
            // Statement timeout.
            let slow = read_query(&mut r, "SELECT pg_sleep(7)", 1).await.unwrap_err().to_string();
            assert!(slow.contains("longer than"), "{slow}");
            let _ = r.close().await;
        };
        // Clean up even if an assertion failed.
        let result = tokio::spawn(outcome).await;
        for stmt in [format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"), format!("DROP ROLE IF EXISTS {ro}"), format!("DROP ROLE IF EXISTS {rw}")] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(stmt)).execute(&mut admin).await.unwrap();
        }
        if let Err(e) = result {
            std::panic::resume_unwind(e.into_panic());
        }
    }
}
