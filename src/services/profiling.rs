//! Profiling: proposes metric recipes for a source from its schema and
//! column statistics, and runs recipes.
//!
//! The AI (when `AI_BASE_URL` is set) only ever sees [`connectors::for_prompt`]:
//! column names, types, counts, null/distinct counts and numeric aggregates.
//! Never rows, top values or text min/max. Without AI, a deterministic
//! rule-based proposer is used and the response says so.
//!
//! Recipe kinds:
//! - `sql`: `{ "sql": "SELECT ...", "series"?: {"x": col, "y": col} }`.
//!   Postgres sources run it read-only on the source database. File and
//!   events sources run it in a private in-memory SQLite copy of that
//!   source's data only (`rows` view / `events` table), read-only, 5 s cap.
//! - `jsonpath`: `{ "path": "$.data", "agg": "count|count_distinct|sum|avg|min|max",
//!   "field"?: col, "where"?: {"field": col, "in": [..]}, "by_day"?: col }`
//!   over REST responses, uploaded rows or events.
//! - matching (either kind, category `matching`): `{ "match": {"field": col,
//!   "by": "tx_hash|account"} }` counts how many of the source's values
//!   appear in the collected Stellar data.
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteRow};
use sqlx::{Column, Connection, Row, TypeInfo, ValueRef};

use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::ai::{AiService, ChatMessage};
use crate::services::analytics::{validate_query, Analytics};
use crate::services::connectors::{self, ColumnStats, Source, SourceSchema};

pub const CATEGORIES: [&str; 8] = ["users", "payments", "revenue", "retention", "failures", "funnel", "matching", "other"];
const SANDBOX_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESULT_ROWS: usize = 1_000;

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Recipe {
    pub name: String,
    pub category: String,
    /// sql | jsonpath
    pub kind: String,
    #[schema(value_type = Object)]
    pub definition: Value,
    /// One line on why this metric fits the data.
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Proposal {
    /// "ai" (model named in `model`) or "rules" (deterministic, no AI).
    pub proposer: String,
    pub model: Option<String>,
    pub recipes: Vec<Recipe>,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------- proposing

fn has(name: &str, words: &[&str]) -> bool {
    let n = name.to_ascii_lowercase();
    words.iter().any(|w| n == *w || n.ends_with(&format!("_{w}")) || n.starts_with(&format!("{w}_")) || n.contains(w))
}

fn find(cols: &[ColumnStats], pred: impl Fn(&ColumnStats) -> bool) -> Option<&ColumnStats> {
    cols.iter().find(|c| pred(c))
}

fn is_num(c: &ColumnStats) -> bool {
    matches!(c.data_type.as_str(), "number" | "integer")
}

/// How a source's tables are queried, per kind.
#[derive(Clone, Copy, PartialEq)]
enum Dialect {
    Postgres,
    Sqlite,
    JsonPath,
}

fn q(d: Dialect, ident: &str) -> String {
    let _ = d;
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn table_ref(d: Dialect, kind: &str, table: &str) -> String {
    match (d, kind) {
        (Dialect::Postgres, _) => table.split_once('.').map(|(s, t)| format!("{}.{}", q(d, s), q(d, t))).unwrap_or_else(|| q(d, table)),
        (_, "events") => "events".into(),
        _ => "rows".into(),
    }
}

fn day_expr(d: Dialect, col: &str) -> String {
    match d {
        Dialect::Postgres => format!("date_trunc('day', {}::timestamptz)::date::text", q(d, col)),
        _ => format!("substr({}, 1, 10)", q(d, col)),
    }
}

fn num_expr(d: Dialect, col: &str) -> String {
    match d {
        Dialect::Postgres => format!("{}::numeric", q(d, col)),
        _ => format!("CAST({} AS REAL)", q(d, col)),
    }
}

const FAILED: [&str; 8] = ["failed", "failure", "error", "declined", "rejected", "cancelled", "canceled", "reverted"];

/// Deterministic proposals from names and types. Same schema in, same
/// recipes out.
pub fn propose_rules(schema: &SourceSchema) -> Vec<Recipe> {
    let dialect = match schema.kind.as_str() {
        "postgres" => Dialect::Postgres,
        "rest" => Dialect::JsonPath,
        _ => Dialect::Sqlite,
    };
    let mut out = Vec::new();
    for t in &schema.tables {
        let cols = &t.columns;
        let from = table_ref(dialect, &schema.kind, &t.name);
        let label = if schema.tables.len() > 1 { format!(" ({})", t.name) } else { String::new() };
        let user = find(cols, |c| has(&c.name, &["user_id", "customer_id", "email", "user", "customer", "account", "wallet", "address", "sender", "payer"]) && !has(&c.name, &["hash"]));
        let amount = find(cols, |c| is_num(c) && has(&c.name, &["amount", "price", "total", "revenue", "value", "paid", "fee", "volume"]));
        let time = find(cols, |c| c.data_type == "timestamp" || has(&c.name, &["created_at", "occurred_at", "paid_at", "timestamp", "date", "time"]));
        let status = find(cols, |c| !is_num(c) && has(&c.name, &["status", "state", "result", "outcome"]));
        let event = find(cols, |c| !is_num(c) && (c.name == "name" && schema.kind == "events" || has(&c.name, &["event", "action", "step", "stage"])));
        let tx = find(cols, |c| has(&c.name, &["tx_hash", "transaction_hash", "txid", "tx_id", "hash"]));
        let memo = find(cols, |c| has(&c.name, &["memo"]));
        let n = |c: &ColumnStats| c.name.clone();

        let mut push = |name: String, category: &str, sql: Option<String>, jp: Value, reason: String| {
            let (kind, definition) = match (dialect, sql) {
                (Dialect::JsonPath, _) | (_, None) => ("jsonpath", jp),
                (_, Some(sql)) => ("sql", serde_json::json!({ "sql": sql })),
            };
            out.push(Recipe { name: format!("{name}{label}"), category: category.into(), kind: kind.into(), definition, reason });
        };
        let path = if dialect == Dialect::JsonPath { t.name.clone() } else { "$".into() };

        if let Some(u) = user {
            push(
                "Unique users".into(),
                "users",
                Some(format!("SELECT COUNT(DISTINCT {}) AS value FROM {from}", q(dialect, &u.name))),
                serde_json::json!({ "path": path, "agg": "count_distinct", "field": n(u) }),
                format!("{} identifies who acted", u.name),
            );
            if let Some(tc) = time {
                push(
                    "Daily active users".into(),
                    "users",
                    Some(format!(
                        "SELECT {d} AS day, COUNT(DISTINCT {u}) AS value FROM {from} WHERE {t} IS NOT NULL GROUP BY 1 ORDER BY 1",
                        d = day_expr(dialect, &tc.name), u = q(dialect, &u.name), t = q(dialect, &tc.name)
                    )),
                    serde_json::json!({ "path": path, "agg": "count_distinct", "field": n(u), "by_day": n(tc) }),
                    format!("{} per day of {}", u.name, tc.name),
                );
                if dialect != Dialect::JsonPath {
                    let d = day_expr(dialect, &tc.name);
                    let (u, tq) = (q(dialect, &u.name), q(dialect, &tc.name));
                    push(
                        "Returning users (active on 2+ days)".into(),
                        "retention",
                        Some(format!(
                            "SELECT COUNT(*) AS value FROM (SELECT {u} FROM {from} WHERE {u} IS NOT NULL AND {tq} IS NOT NULL GROUP BY {u} HAVING COUNT(DISTINCT {d}) >= 2) r"
                        )),
                        Value::Null,
                        "users seen on more than one day".into(),
                    );
                }
            }
        }
        if let Some(a) = amount {
            let paid_filter = status.map(|s| {
                format!(" WHERE LOWER({}) NOT IN ({})", q(dialect, &s.name), FAILED.iter().map(|f| format!("'{f}'")).collect::<Vec<_>>().join(", "))
            });
            push(
                "Revenue".into(),
                "revenue",
                Some(format!("SELECT SUM({}) AS value FROM {from}{}", num_expr(dialect, &a.name), paid_filter.clone().unwrap_or_default())),
                serde_json::json!({ "path": path, "agg": "sum", "field": n(a) }),
                format!("sum of {}{}", a.name, if paid_filter.is_some() { ", excluding failed" } else { "" }),
            );
            push(
                "Payments".into(),
                "payments",
                Some(format!("SELECT COUNT({}) AS value FROM {from}", q(dialect, &a.name))),
                serde_json::json!({ "path": path, "agg": "count", "field": n(a) }),
                format!("rows with an {}", a.name),
            );
            if let Some(tc) = time {
                push(
                    "Revenue per day".into(),
                    "revenue",
                    Some(format!(
                        "SELECT {d} AS day, SUM({v}) AS value FROM {from} WHERE {t} IS NOT NULL GROUP BY 1 ORDER BY 1",
                        d = day_expr(dialect, &tc.name), v = num_expr(dialect, &a.name), t = q(dialect, &tc.name)
                    )),
                    serde_json::json!({ "path": path, "agg": "sum", "field": n(a), "by_day": n(tc) }),
                    format!("{} summed per day of {}", a.name, tc.name),
                );
            }
        }
        if let Some(s) = status {
            push(
                "Failures".into(),
                "failures",
                Some(format!(
                    "SELECT COUNT(*) AS value FROM {from} WHERE LOWER({}) IN ({})",
                    q(dialect, &s.name),
                    FAILED.iter().map(|f| format!("'{f}'")).collect::<Vec<_>>().join(", ")
                )),
                serde_json::json!({ "path": path, "agg": "count", "where": { "field": n(s), "in": FAILED } }),
                format!("{} values that mean failure", s.name),
            );
        }
        if let Some(e) = event {
            push(
                "Funnel steps".into(),
                "funnel",
                Some(format!(
                    "SELECT {e} AS step, COUNT(*) AS value FROM {from} WHERE {e} IS NOT NULL GROUP BY 1 ORDER BY 2 DESC LIMIT 20",
                    e = q(dialect, &e.name)
                )),
                Value::Null,
                format!("how many times each {} happened", e.name),
            );
        }
        let account_like = user.filter(|u| has(&u.name, &["account", "wallet", "address", "sender", "payer"]));
        for (col, by) in [(tx, "tx_hash"), (account_like, "account"), (memo, "memo")] {
            if let Some(c) = col {
                out.push(Recipe {
                    name: format!("On-chain matches by {by}{label}"),
                    category: "matching".into(),
                    kind: if dialect == Dialect::JsonPath { "jsonpath".into() } else { "sql".into() },
                    definition: serde_json::json!({ "match": { "field": c.name, "by": by, "table": t.name } }),
                    reason: format!("{} can be looked up in the collected Stellar data", c.name),
                });
            }
        }
    }
    // Funnel recipes without SQL (REST) are dropped: jsonpath has no group-by.
    out.retain(|r| !r.definition.is_null());
    out
}

/// The text the model sees. Built only from [`connectors::for_prompt`].
pub fn build_prompt(schema: &SourceSchema) -> (String, Value) {
    let dialect = match schema.kind.as_str() {
        "postgres" => "PostgreSQL; refer to tables as schema.table",
        "rest" => "none: use kind \"jsonpath\" only",
        "events" => "SQLite; the table is `events` (name, account, tx_hash, amount, asset, occurred_at, properties JSON)",
        _ => "SQLite; the table is `rows` with the columns listed",
    };
    let instructions = format!(
        "Propose up to 10 business metrics for this data source. You get only column names, types and aggregate \
statistics, not rows. Categories: {cats}. SQL dialect: {dialect}. Reply with only a JSON array; each item: \
{{\"name\": str, \"category\": str, \"kind\": \"sql\"|\"jsonpath\", \"definition\": obj, \"reason\": str}}. \
For sql the definition is {{\"sql\": \"SELECT ... AS value ...\"}} (one read-only SELECT; per-day series return columns day, value). \
For jsonpath it is {{\"path\": \"$\" or \"$.key\", \"agg\": \"count|count_distinct|sum|avg|min|max\", \"field\": col, \"by_day\": col?}}. \
For on-chain matching use {{\"match\": {{\"field\": col, \"by\": \"tx_hash\"|\"account\"}}}} with category \"matching\".",
        cats = CATEGORIES.join(", ")
    );
    (instructions, serde_json::json!({ "source_schema": connectors::for_prompt(schema) }))
}

/// Checks a recipe's shape. SQL is checked by the same validator as the
/// SQL editor (one SELECT / WITH statement).
pub fn validate_recipe(r: &Recipe) -> Result<(), AppError> {
    if r.name.trim().is_empty() || r.name.len() > 120 {
        return Err(AppError::BadRequest("Recipe names are 1–120 characters".into()));
    }
    if !CATEGORIES.contains(&r.category.as_str()) {
        return Err(AppError::BadRequest(format!("category must be one of {}", CATEGORIES.join(", "))));
    }
    if r.definition.to_string().len() > 20_000 {
        return Err(AppError::BadRequest("Recipe definition is too long".into()));
    }
    if let Some(m) = r.definition.get("match") {
        let by = m.get("by").and_then(Value::as_str).unwrap_or("");
        if m.get("field").and_then(Value::as_str).is_none() || !["tx_hash", "account", "memo"].contains(&by) {
            return Err(AppError::BadRequest("match needs field and by (tx_hash, account or memo)".into()));
        }
        return Ok(());
    }
    match r.kind.as_str() {
        "sql" => {
            let sql = r.definition.get("sql").and_then(Value::as_str).ok_or_else(|| AppError::BadRequest("sql recipes need definition.sql".into()))?;
            validate_query(sql).map(|_| ())
        }
        "jsonpath" => {
            let agg = r.definition.get("agg").and_then(Value::as_str).unwrap_or("count");
            if !["count", "count_distinct", "sum", "avg", "min", "max"].contains(&agg) {
                return Err(AppError::BadRequest("agg must be count, count_distinct, sum, avg, min or max".into()));
            }
            if agg != "count" && r.definition.get("field").and_then(Value::as_str).is_none() {
                return Err(AppError::BadRequest(format!("{agg} needs a field")));
            }
            let path = r.definition.get("path").and_then(Value::as_str).unwrap_or("$");
            if !path.starts_with('$') {
                return Err(AppError::BadRequest("path must start with $".into()));
            }
            Ok(())
        }
        _ => Err(AppError::BadRequest("kind must be sql or jsonpath".into())),
    }
}

fn parse_ai_recipes(text: &str) -> Vec<Recipe> {
    let start = text.find('[');
    let end = text.rfind(']');
    let (Some(s), Some(e)) = (start, end) else { return vec![] };
    let Ok(items) = serde_json::from_str::<Vec<Value>>(&text[s..=e]) else { return vec![] };
    items
        .into_iter()
        .filter_map(|v| serde_json::from_value::<Recipe>(v).ok())
        .filter(|r| validate_recipe(r).is_ok())
        .take(12)
        .collect()
}

/// Proposes recipes: the AI when configured (falling back to rules if its
/// answer is unusable), otherwise rules.
pub async fn propose(ai: &AiService, schema: &SourceSchema) -> Proposal {
    let mut notes = vec!["Proposals use the schema and column statistics only; no rows were shared.".to_string()];
    if ai.is_configured() {
        let (instructions, context) = build_prompt(schema);
        match ai.chat(vec![ChatMessage { role: "user".into(), content: instructions }], Some(context)).await {
            Ok(answer) => {
                let recipes = parse_ai_recipes(&answer);
                if !recipes.is_empty() {
                    return Proposal { proposer: "ai".into(), model: Some(ai.model().to_string()), recipes, notes };
                }
                notes.push("The AI's answer had no usable recipes; showing rule-based proposals instead.".into());
            }
            Err(e) => {
                log::warn!("profiling AI call failed: {e}");
                notes.push("The AI couldn't be reached; showing rule-based proposals instead.".into());
            }
        }
    } else {
        notes.push("AI is not configured on this server; these are rule-based proposals.".into());
    }
    Proposal { proposer: "rules".into(), model: None, recipes: propose_rules(schema), notes }
}

// ------------------------------------------------------------------ running

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RunResult {
    #[schema(value_type = Object)]
    pub value: Value,
    #[schema(value_type = Option<Vec<Object>>)]
    pub series: Option<Vec<Value>>,
    pub sql_or_path: String,
    pub detail: Option<String>,
}

fn sqlite_row_json(row: &SqliteRow) -> Map<String, Value> {
    let mut map = Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let v = match row.try_get_raw(i) {
            Ok(raw) if raw.is_null() => Value::Null,
            Ok(raw) => match raw.type_info().name() {
                "INTEGER" => row.try_get::<i64, _>(i).map(Value::from).unwrap_or(Value::Null),
                "REAL" => row.try_get::<f64, _>(i).map(Value::from).unwrap_or(Value::Null),
                _ => row.try_get::<String, _>(i).map(Value::from).unwrap_or(Value::Null),
            },
            Err(_) => Value::Null,
        };
        map.insert(col.name().to_string(), v);
    }
    map
}

/// name, account, tx_hash, amount, asset, occurred_at, properties.
type EventRow = (String, Option<String>, Option<String>, Option<String>, Option<String>, i64, String);

/// A private in-memory database holding only this source's data.
async fn sandbox(pool: &DbPool, source: &Source) -> Result<SqliteConnection, AppError> {
    let mut conn = SqliteConnection::connect_with(&SqliteConnectOptions::new().in_memory(true))
        .await
        .map_err(|e| AppError::Internal(format!("sandbox: {e}")))?;
    if source.kind == "events" {
        sqlx::raw_sql(
            "CREATE TABLE events (name TEXT, account TEXT, tx_hash TEXT, amount TEXT, asset TEXT, occurred_at TEXT, properties TEXT)",
        )
        .execute(&mut conn)
        .await?;
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT name, account, tx_hash, amount, asset, occurred_at, properties FROM app_events WHERE project_id = ? ORDER BY id LIMIT 200000",
        )
        .bind(source.project_id)
        .fetch_all(pool)
        .await?;
        let mut tx = conn.begin().await?;
        for r in rows {
            let at = chrono::DateTime::from_timestamp(r.5, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string());
            sqlx::query("INSERT INTO events VALUES (?, ?, ?, ?, ?, ?, ?)")
                .bind(r.0).bind(r.1).bind(r.2).bind(r.3).bind(r.4).bind(at).bind(r.6)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    } else {
        sqlx::raw_sql("CREATE TABLE source_rows (row_index INTEGER, data TEXT)").execute(&mut conn).await?;
        let rows = connectors::file::load(pool, source.id).await?;
        let mut cols: Vec<String> = Vec::new();
        let mut tx = conn.begin().await?;
        for (i, r) in rows.iter().enumerate() {
            for k in r.keys() {
                if !cols.contains(k) && cols.len() < 200 {
                    cols.push(k.clone());
                }
            }
            sqlx::query("INSERT INTO source_rows VALUES (?, ?)").bind(i as i64).bind(Value::Object(r.clone()).to_string()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        let select: Vec<String> = cols
            .iter()
            .map(|c| {
                let key = c.replace('\\', "\\\\").replace('"', "\\\"").replace('\'', "''");
                format!("json_extract(data, '$.\"{key}\"') AS \"{}\"", c.replace('"', "\"\""))
            })
            .collect();
        let view = if select.is_empty() { "SELECT row_index FROM source_rows".to_string() } else { format!("SELECT {} FROM source_rows", select.join(", ")) };
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE VIEW rows AS {view}"))).execute(&mut conn).await?;
    }
    sqlx::raw_sql("PRAGMA query_only = ON").execute(&mut conn).await?;
    Ok(conn)
}

/// Runs validated SQL on the sandbox with an interrupt after 5 s.
async fn sandbox_query(conn: &mut SqliteConnection, sql: &str) -> Result<Vec<Map<String, Value>>, AppError> {
    let sql = validate_query(sql)?;
    let wrapped = format!("SELECT * FROM ({sql}\n) LIMIT {}", MAX_RESULT_ROWS);
    let handle = conn.lock_handle().await?.as_raw_handle().as_ptr() as usize;
    let query = sqlx::query(sqlx::AssertSqlSafe(wrapped)).fetch_all(&mut *conn);
    tokio::pin!(query);
    let rows = tokio::select! {
        r = &mut query => r.map_err(|e| match e {
            sqlx::Error::Database(d) => AppError::BadRequest(format!("SQL error: {}", d.message())),
            other => AppError::BadRequest(format!("SQL error: {other}")),
        })?,
        _ = tokio::time::sleep(SANDBOX_TIMEOUT) => {
            // SAFETY: the handle belongs to `conn`, which outlives this call.
            unsafe { libsqlite3_sys::sqlite3_interrupt(handle as *mut libsqlite3_sys::sqlite3) };
            let _ = query.await;
            return Err(AppError::BadRequest(format!("The query ran longer than {} s", SANDBOX_TIMEOUT.as_secs())));
        }
    };
    Ok(rows.iter().map(sqlite_row_json).collect())
}

/// Picks `value` and `series` from query rows: one row → its `value` (or
/// first numeric) column; several rows → a series of {x, y} from the first
/// two columns (or `series.x` / `series.y`), and value = sum of y.
pub fn shape_result(rows: &[Map<String, Value>], def: &Value) -> (Value, Option<Vec<Value>>) {
    let first_num = |r: &Map<String, Value>| {
        r.get("value").cloned().filter(|v| !v.is_null()).or_else(|| r.values().find(|v| v.is_number()).cloned())
    };
    if rows.len() <= 1 && def.get("series").is_none() {
        return (rows.first().and_then(first_num).unwrap_or(Value::Null), None);
    }
    let keys: Vec<String> = rows.first().map(|r| r.keys().cloned().collect()).unwrap_or_default();
    let x = def.pointer("/series/x").and_then(Value::as_str).map(str::to_string).or_else(|| keys.iter().find(|k| *k != "value").cloned());
    let y = def.pointer("/series/y").and_then(Value::as_str).map(str::to_string).or_else(|| Some("value".to_string()).filter(|v| keys.contains(v)).or_else(|| keys.get(1).cloned()));
    let (Some(x), Some(y)) = (x, y) else { return (rows.first().and_then(first_num).unwrap_or(Value::Null), None) };
    let series: Vec<Value> = rows.iter().map(|r| serde_json::json!({ "x": r.get(&x), "y": r.get(&y) })).collect();
    let total: f64 = rows.iter().filter_map(|r| r.get(&y).and_then(as_f64)).sum();
    (serde_json::json!(total), Some(series))
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `$`, `$.a`, `$.a.b`, `$.a[0].b`: enough for API envelopes.
pub fn json_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    let rest = path.strip_prefix('$')?;
    for part in rest.split('.').filter(|p| !p.is_empty()) {
        let (key, idx) = match part.split_once('[') {
            Some((k, i)) => (k, i.trim_end_matches(']').parse::<usize>().ok()),
            None => (part, None),
        };
        if !key.is_empty() {
            cur = cur.get(key)?;
        }
        if let Some(i) = idx {
            cur = cur.get(i)?;
        }
    }
    Some(cur)
}

/// Aggregates records per a jsonpath definition.
pub fn aggregate(records: &[Map<String, Value>], def: &Value) -> (Value, Option<Vec<Value>>) {
    let agg = def.get("agg").and_then(Value::as_str).unwrap_or("count");
    let field = def.get("field").and_then(Value::as_str);
    let filter = def.get("where");
    let keep = |r: &&Map<String, Value>| match filter {
        Some(w) => {
            let f = w.get("field").and_then(Value::as_str).unwrap_or("");
            let vals: Vec<String> = w.get("in").and_then(Value::as_array).map(|a| a.iter().map(|v| v.as_str().map(str::to_lowercase).unwrap_or_else(|| v.to_string())).collect()).unwrap_or_default();
            r.get(f).map(|v| vals.contains(&v.as_str().map(str::to_lowercase).unwrap_or_else(|| v.to_string()))).unwrap_or(false)
        }
        None => true,
    };
    let compute = |rs: &[&Map<String, Value>]| -> Value {
        let vals = || rs.iter().filter_map(|r| field.and_then(|f| r.get(f))).filter(|v| !v.is_null());
        match agg {
            "count" => match field {
                Some(_) => Value::from(vals().count()),
                None => Value::from(rs.len()),
            },
            "count_distinct" => Value::from(vals().map(|v| v.to_string()).collect::<HashSet<_>>().len()),
            _ => {
                let nums: Vec<f64> = vals().filter_map(as_f64).collect();
                if nums.is_empty() {
                    return Value::Null;
                }
                let r = match agg {
                    "sum" => nums.iter().sum(),
                    "avg" => nums.iter().sum::<f64>() / nums.len() as f64,
                    "min" => nums.iter().cloned().fold(f64::INFINITY, f64::min),
                    _ => nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
                };
                serde_json::json!(r)
            }
        }
    };
    let kept: Vec<&Map<String, Value>> = records.iter().filter(keep).collect();
    let value = compute(&kept);
    let series = def.get("by_day").and_then(Value::as_str).map(|day_field| {
        let mut by: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
        for r in &kept {
            if let Some(d) = r.get(day_field).and_then(Value::as_str).filter(|s| s.len() >= 10) {
                by.entry(d[..10].to_string()).or_default().push(r);
            }
        }
        by.into_iter().map(|(d, rs)| serde_json::json!({ "x": d, "y": compute(&rs) })).collect()
    });
    (value, series)
}

/// Distinct non-empty values of `field` in the source (for matching).
async fn distinct_values(pool: &DbPool, source: &Source, field: &str, table: Option<&str>) -> Result<Vec<String>, AppError> {
    let rows: Vec<Map<String, Value>> = match source.kind.as_str() {
        "postgres" => {
            let table = table.ok_or_else(|| AppError::BadRequest("match needs the table for a database source".into()))?;
            let (s, t) = table.split_once('.').unwrap_or(("public", table));
            let qi = |x: &str| format!("\"{}\"", x.replace('"', "\"\""));
            let sql = format!("SELECT DISTINCT {f}::text AS v FROM {}.{} WHERE {f} IS NOT NULL", qi(s), qi(t), f = qi(field));
            connectors::postgres::run(source, &sql).await?
        }
        "rest" => {
            let body = connectors::rest::fetch_records(source).await?;
            connectors::rest::records(&body).1
        }
        "events" => {
            let mut c = sandbox(pool, source).await?;
            let col = ["account", "tx_hash", "asset", "name"].iter().find(|c| **c == field).ok_or_else(|| AppError::BadRequest("Events can be matched on account or tx_hash".into()))?;
            sandbox_query(&mut c, &format!("SELECT DISTINCT {col} AS v FROM events WHERE {col} IS NOT NULL")).await?
        }
        _ => connectors::file::load(pool, source.id).await?,
    };
    let key = if matches!(source.kind.as_str(), "postgres" | "events") { "v" } else { field };
    let set: HashSet<String> = rows
        .iter()
        .filter_map(|r| r.get(key).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "null")
        .collect();
    let mut v: Vec<String> = set.into_iter().collect();
    v.sort();
    v.truncate(10_000);
    Ok(v)
}

async fn run_match(pool: &DbPool, analytics: &Analytics, source: &Source, m: &Value) -> Result<RunResult, AppError> {
    let field = m.get("field").and_then(Value::as_str).unwrap_or_default();
    let by = m.get("by").and_then(Value::as_str).unwrap_or_default();
    if by == "memo" {
        return Err(AppError::BadRequest("Memo matching isn't available yet: the collected Stellar data doesn't store memos".into()));
    }
    let values = distinct_values(pool, source, field, m.get("table").and_then(Value::as_str)).await?;
    let mut matched = 0i64;
    for chunk in values.chunks(500) {
        let reps = if by == "tx_hash" { 2 } else { 3 };
        let marks2 = vec!["?"; chunk.len()].join(",");
        let sql2 = match by {
            "tx_hash" => format!("SELECT COUNT(DISTINCT h) FROM (SELECT hash h FROM transactions WHERE hash IN ({marks2}) UNION ALL SELECT tx_hash FROM token_transfers WHERE tx_hash IN ({marks2}))"),
            _ => format!("SELECT COUNT(DISTINCT a) FROM (SELECT sender a FROM transactions WHERE sender IN ({marks2}) UNION ALL SELECT from_address FROM token_transfers WHERE from_address IN ({marks2}) UNION ALL SELECT to_address FROM token_transfers WHERE to_address IN ({marks2}))"),
        };
        let mut q2 = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql2));
        for _ in 0..reps {
            for v in chunk {
                q2 = q2.bind(if by == "tx_hash" { v.to_ascii_lowercase() } else { v.clone() });
            }
        }
        matched += q2.fetch_one(analytics.reader()).await?;
    }
    Ok(RunResult {
        value: Value::from(matched),
        series: None,
        sql_or_path: format!("match {field} by {by} against collected Stellar transactions and transfers"),
        detail: Some(format!("{matched} of {} distinct {field} value(s) found on-chain in the collected data", values.len())),
    })
}

/// Runs a stored recipe against its source.
pub async fn run(pool: &DbPool, analytics: &Analytics, source: &Source, kind: &str, def: &Value) -> Result<RunResult, AppError> {
    if let Some(m) = def.get("match") {
        return run_match(pool, analytics, source, m).await;
    }
    match kind {
        "sql" => {
            let sql = def.get("sql").and_then(Value::as_str).ok_or_else(|| AppError::BadRequest("Recipe has no SQL".into()))?;
            let rows = match source.kind.as_str() {
                "postgres" => connectors::postgres::run(source, sql).await?,
                "file" | "events" => {
                    let mut c = sandbox(pool, source).await?;
                    sandbox_query(&mut c, sql).await?
                }
                other => return Err(AppError::BadRequest(format!("SQL recipes can't run on a {other} source; use jsonpath"))),
            };
            let (value, series) = shape_result(&rows, def);
            Ok(RunResult { value, series, sql_or_path: sql.to_string(), detail: None })
        }
        "jsonpath" => {
            let path = def.get("path").and_then(Value::as_str).unwrap_or("$");
            let records: Vec<Map<String, Value>> = match source.kind.as_str() {
                "rest" => {
                    let body = connectors::rest::fetch_records(source).await?;
                    match json_path(&body, path) {
                        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_object().cloned()).collect(),
                        Some(Value::Object(o)) => vec![o.clone()],
                        _ => return Err(AppError::BadRequest(format!("{path} isn't in the response"))),
                    }
                }
                "file" => connectors::file::load(pool, source.id).await?,
                "events" => {
                    let mut c = sandbox(pool, source).await?;
                    sandbox_query(&mut c, "SELECT * FROM events").await?
                }
                other => return Err(AppError::BadRequest(format!("Recipes can't run on a {other} source"))),
            };
            let (value, series) = aggregate(&records, def);
            Ok(RunResult { value, series, sql_or_path: def.to_string(), detail: None })
        }
        _ => Err(AppError::BadRequest("Unknown recipe kind".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::connectors::{stats_from_rows, TableSchema};

    fn schema(kind: &str, rows: Value) -> SourceSchema {
        let rows: Vec<Map<String, Value>> = rows.as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect();
        SourceSchema {
            source_id: 1,
            kind: kind.into(),
            tables: vec![TableSchema { name: if kind == "postgres" { "shop.payments".into() } else { "upload".into() }, row_count: Some(rows.len() as i64), sampled: "all rows".into(), columns: stats_from_rows(&rows) }],
            notes: vec![],
        }
    }

    fn sample() -> Value {
        serde_json::json!([
            {"customer_email": "alice@example.com", "amount": 12.5, "status": "paid", "created_at": "2026-12-01T10:00:00Z", "tx_hash": "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90", "memo": "order-7731"},
            {"customer_email": "bob@example.com", "amount": 3, "status": "failed", "created_at": "2026-12-02T11:00:00Z", "tx_hash": "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100", "memo": "order-7732"}
        ])
    }

    #[test]
    fn the_prompt_never_contains_row_values() {
        let s = schema("file", sample());
        let (instructions, context) = build_prompt(&s);
        let prompt = format!("{instructions}\n{context}");
        for v in ["alice@example.com", "bob@example.com", "paid", "failed", "order-7731", "order-7732", "a1b2c3d4e5f6", "ffeeddccbbaa", "2026-12-01", "2026-12-02T11"] {
            assert!(!context.to_string().contains(v), "context leaked {v}");
            // "failed"/"paid" appear in instructions only as generic words? They must not.
            if !["paid", "failed"].contains(&v) {
                assert!(!prompt.contains(v), "prompt leaked {v}");
            }
        }
        assert!(context.to_string().contains("customer_email"));
        // Numeric aggregates are allowed (they are aggregates, not rows).
        assert!(context.to_string().contains("15.5"));
    }

    #[test]
    fn rules_are_deterministic_and_cover_categories() {
        let s = schema("file", sample());
        let a = propose_rules(&s);
        let b = propose_rules(&s);
        assert_eq!(serde_json::to_string(&a).unwrap(), serde_json::to_string(&b).unwrap());
        let cats: HashSet<&str> = a.iter().map(|r| r.category.as_str()).collect();
        for c in ["users", "payments", "revenue", "retention", "failures", "matching"] {
            assert!(cats.contains(c), "missing {c}: {cats:?}");
        }
        for r in &a {
            validate_recipe(r).unwrap_or_else(|e| panic!("{} invalid: {e}", r.name));
        }
        // Postgres dialect quotes schema.table.
        let pg = propose_rules(&schema("postgres", sample()));
        assert!(pg.iter().any(|r| r.definition["sql"].as_str().unwrap_or("").contains("\"shop\".\"payments\"")));
        // REST gets jsonpath recipes only.
        assert!(propose_rules(&schema("rest", sample())).iter().all(|r| r.kind == "jsonpath"));
    }

    #[test]
    fn ai_answers_are_validated() {
        let text = r#"Here: [{"name":"Revenue","category":"revenue","kind":"sql","definition":{"sql":"SELECT SUM(amount) AS value FROM rows"},"reason":"x"},
                     {"name":"Bad","category":"revenue","kind":"sql","definition":{"sql":"DELETE FROM rows"}},
                     {"name":"Odd","category":"vibes","kind":"jsonpath","definition":{"agg":"count"}}]"#;
        let r = parse_ai_recipes(text);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "Revenue");
    }

    #[test]
    fn jsonpath_aggregation_and_series() {
        let rows: Vec<Map<String, Value>> = sample().as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect();
        let (v, s) = aggregate(&rows, &serde_json::json!({"agg": "sum", "field": "amount", "by_day": "created_at"}));
        assert_eq!(v, serde_json::json!(15.5));
        assert_eq!(s.unwrap().len(), 2);
        let (v, _) = aggregate(&rows, &serde_json::json!({"agg": "count", "where": {"field": "status", "in": ["FAILED"]}}));
        assert_eq!(v, serde_json::json!(1), "status filters ignore case");
        let (v, _) = aggregate(&rows, &serde_json::json!({"agg": "count", "where": {"field": "status", "in": ["failed"]}}));
        assert_eq!(v, serde_json::json!(1));
        let body = serde_json::json!({"data": {"items": [{"a": 1}]}});
        assert_eq!(json_path(&body, "$.data.items[0].a"), Some(&serde_json::json!(1)));
    }

    #[tokio::test]
    async fn sandbox_runs_rule_recipes_and_is_read_only() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        sqlx::query("INSERT INTO users (email, username) VALUES ('u@x.io', 'u')").execute(&pool).await.unwrap();
        let owner: i64 = sqlx::query_scalar("SELECT id FROM users LIMIT 1").fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO projects (id, owner_id, name, created_at, updated_at) VALUES (1, ?, 'p', 0, 0)").bind(owner).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO project_sources (id, project_id, kind, name, created_at, updated_at) VALUES (1, 1, 'file', 'f', 0, 0)").execute(&pool).await.unwrap();
        let rows: Vec<Map<String, Value>> = sample().as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect();
        connectors::file::store(&pool, 1, &rows).await.unwrap();
        let source = connectors::owned_source(&pool, owner, 1, 1).await.unwrap();
        let mut c = sandbox(&pool, &source).await.unwrap();
        let out = sandbox_query(&mut c, "SELECT SUM(amount) AS value FROM rows WHERE status = 'paid'").await.unwrap();
        assert_eq!(out[0]["value"], serde_json::json!(12.5));
        // Writes and other tables are not reachable.
        assert!(sandbox_query(&mut c, "DELETE FROM source_rows").await.is_err());
        assert!(sandbox_query(&mut c, "SELECT * FROM users").await.is_err());
        // Every rule recipe runs.
        for r in propose_rules(&schema("file", sample())).into_iter().filter(|r| r.definition.get("match").is_none()) {
            let sql = r.definition["sql"].as_str().unwrap();
            sandbox_query(&mut c, sql).await.unwrap_or_else(|e| panic!("{}: {e}\n{sql}", r.name));
        }
        // Timeout.
        let slow = sandbox_query(&mut c, "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT COUNT(*) FROM n").await;
        assert!(slow.unwrap_err().to_string().contains("longer than"));
    }
}
