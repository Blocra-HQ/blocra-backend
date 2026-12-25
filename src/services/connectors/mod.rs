//! Connectors for a project's own data: REST APIs, read-only Postgres,
//! uploaded files and app events. Each can be tested, described (schema and
//! column statistics, never raw rows) and queried by metric recipes.
//!
//! Every outbound connection goes through [`crate::services::ssrf`].
pub mod file;
pub mod postgres;
pub mod rest;

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::Row;

use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::credentials;

/// A source row, loaded only after checking the caller owns its project.
#[derive(Debug, Clone)]
pub struct Source {
    pub id: i64,
    pub project_id: i64,
    pub kind: String,
    pub config: Value,
    secret_enc: Option<String>,
}

impl Source {
    /// The decrypted secret JSON (`{}` when the source has none).
    pub fn secret(&self) -> Result<Value, AppError> {
        match &self.secret_enc {
            None => Ok(Value::Object(Map::new())),
            Some(sealed) => {
                let bytes = credentials::open(sealed, &credentials::source_aad(self.id))?;
                serde_json::from_slice(&bytes).map_err(|_| AppError::Internal("stored secret is not JSON".into()))
            }
        }
    }

    pub fn cfg_str(&self, key: &str) -> Option<String> {
        self.config.get(key).and_then(|v| v.as_str()).map(str::to_string).filter(|s| !s.trim().is_empty())
    }
}

/// Checks the project belongs to `user_id`. Someone else's project is
/// "not found", so ids don't reveal what exists.
pub async fn owned_project(pool: &DbPool, user_id: i64, project_id: i64) -> Result<(), AppError> {
    let found: Option<(i64,)> = sqlx::query_as("SELECT id FROM projects WHERE id = ? AND owner_id = ?")
        .bind(project_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    found.map(|_| ()).ok_or_else(|| AppError::NotFound("Project not found".into()))
}

/// Loads a source of a project the caller owns.
pub async fn owned_source(pool: &DbPool, user_id: i64, project_id: i64, source_id: i64) -> Result<Source, AppError> {
    let row = sqlx::query(
        "SELECT s.id, s.project_id, s.kind, s.config, s.secret_enc
         FROM project_sources s JOIN projects p ON p.id = s.project_id
         WHERE s.id = ? AND s.project_id = ? AND p.owner_id = ?",
    )
    .bind(source_id)
    .bind(project_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound("Source not found".into()))?;
    Ok(Source {
        id: row.get("id"),
        project_id: row.get("project_id"),
        kind: row.get("kind"),
        config: serde_json::from_str(&row.get::<String, _>("config")).unwrap_or(Value::Object(Map::new())),
        secret_enc: row.get("secret_enc"),
    })
}

/// Records the outcome of a check on the source row.
pub async fn record_status(pool: &DbPool, source_id: i64, result: &Result<Value, AppError>) -> Result<(), AppError> {
    let now = crate::services::analytics::now();
    let (status, err) = match result {
        Ok(_) => ("ok", None),
        Err(AppError::BadRequest(m)) => ("error", Some(m.clone())),
        Err(_) => ("error", Some("The check failed on our side".to_string())),
    };
    sqlx::query("UPDATE project_sources SET status = ?, last_error = ?, last_checked_at = ?, updated_at = ? WHERE id = ?")
        .bind(status)
        .bind(err)
        .bind(now)
        .bind(now)
        .bind(source_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Statistics for one column. `top_values` and text `min`/`max` are real
/// values: shown to the owner, never sent to the AI (see [`for_prompt`]).
#[derive(Debug, Clone, Serialize, Default, utoipa::ToSchema)]
pub struct ColumnStats {
    pub name: String,
    /// number | integer | text | boolean | timestamp | json | mixed | empty
    pub data_type: String,
    pub count: i64,
    pub nulls: i64,
    pub distinct: Option<i64>,
    pub min: Option<String>,
    pub max: Option<String>,
    pub sum: Option<f64>,
    pub mean: Option<f64>,
    pub top_values: Vec<TopValue>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TopValue {
    pub value: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TableSchema {
    /// Table name, JSON path or "events".
    pub name: String,
    pub row_count: Option<i64>,
    /// What the statistics were computed over, e.g. "all rows" or "first 10,000 rows".
    pub sampled: String,
    pub columns: Vec<ColumnStats>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct SourceSchema {
    pub source_id: i64,
    pub kind: String,
    pub tables: Vec<TableSchema>,
    pub notes: Vec<String>,
}

/// The schema as the AI may see it: names, types, counts and numeric
/// aggregates. Values that come from rows (top values, text min/max) are
/// removed.
pub fn for_prompt(schema: &SourceSchema) -> Value {
    let tables: Vec<Value> = schema
        .tables
        .iter()
        .map(|t| {
            let cols: Vec<Value> = t
                .columns
                .iter()
                .map(|c| {
                    let numeric = matches!(c.data_type.as_str(), "number" | "integer");
                    let mut o = serde_json::json!({
                        "name": c.name,
                        "type": c.data_type,
                        "count": c.count,
                        "nulls": c.nulls,
                        "distinct": c.distinct,
                    });
                    if numeric {
                        o["min"] = c.min.as_deref().and_then(|v| v.parse::<f64>().ok()).map(Value::from).unwrap_or(Value::Null);
                        o["max"] = c.max.as_deref().and_then(|v| v.parse::<f64>().ok()).map(Value::from).unwrap_or(Value::Null);
                        o["sum"] = c.sum.map(Value::from).unwrap_or(Value::Null);
                        o["mean"] = c.mean.map(Value::from).unwrap_or(Value::Null);
                    }
                    o
                })
                .collect();
            serde_json::json!({ "table": t.name, "rows": t.row_count, "columns": cols })
        })
        .collect();
    serde_json::json!({ "source_kind": schema.kind, "tables": tables })
}

fn looks_like_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && b[..4].iter().all(u8::is_ascii_digit)
}

fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                "null"
            } else if t.parse::<i64>().is_ok() {
                "integer"
            } else if t.parse::<f64>().map(|f| f.is_finite()).unwrap_or(false) {
                "number"
            } else if looks_like_timestamp(t) {
                "timestamp"
            } else {
                "text"
            }
        }
        Value::Array(_) | Value::Object(_) => "json",
    }
}

fn as_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Column statistics over JSON objects (uploaded rows, REST arrays). At
/// most 200 columns; distinct counts stop growing past 100 000.
pub fn stats_from_rows(rows: &[Map<String, Value>]) -> Vec<ColumnStats> {
    let mut order: Vec<String> = Vec::new();
    for r in rows {
        for k in r.keys() {
            if !order.contains(k) && order.len() < 200 {
                order.push(k.clone());
            }
        }
    }
    order
        .iter()
        .map(|name| {
            let mut kinds: BTreeMap<&'static str, i64> = BTreeMap::new();
            let mut nulls = 0i64;
            let mut counts: HashMap<String, i64> = HashMap::new();
            let (mut sum, mut nums) = (0f64, 0i64);
            let (mut min_n, mut max_n) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_s, mut max_s): (Option<String>, Option<String>) = (None, None);
            for r in rows {
                let v = r.get(name).unwrap_or(&Value::Null);
                let k = value_kind(v);
                if k == "null" {
                    nulls += 1;
                    continue;
                }
                *kinds.entry(k).or_default() += 1;
                let d = display(v);
                if counts.len() < 100_000 || counts.contains_key(&d) {
                    *counts.entry(d.clone()).or_default() += 1;
                }
                if let Some(n) = as_number(v) {
                    sum += n;
                    nums += 1;
                    min_n = min_n.min(n);
                    max_n = max_n.max(n);
                }
                if min_s.as_ref().map(|m| d < *m).unwrap_or(true) {
                    min_s = Some(d.clone());
                }
                if max_s.as_ref().map(|m| d > *m).unwrap_or(true) {
                    max_s = Some(d);
                }
            }
            let present: i64 = kinds.values().sum();
            let data_type = match kinds.len() {
                0 => "empty".to_string(),
                1 => kinds.keys().next().unwrap().to_string(),
                _ if kinds.keys().all(|k| *k == "integer" || *k == "number") => "number".to_string(),
                _ => "mixed".to_string(),
            };
            let numeric = (data_type == "number" || data_type == "integer") && nums == present;
            let mut top: Vec<TopValue> = counts.iter().map(|(v, c)| TopValue { value: v.chars().take(80).collect(), count: *c }).collect();
            top.sort_by(|a, b| b.count.cmp(&a.count).then(a.value.cmp(&b.value)));
            top.truncate(5);
            ColumnStats {
                name: name.clone(),
                data_type,
                count: present,
                nulls,
                distinct: Some(counts.len() as i64),
                min: if numeric { Some(trim_float(min_n)) } else { min_s.map(|s| s.chars().take(80).collect()) },
                max: if numeric { Some(trim_float(max_n)) } else { max_s.map(|s| s.chars().take(80).collect()) },
                sum: numeric.then_some(sum),
                mean: (numeric && nums > 0).then(|| sum / nums as f64),
                top_values: top,
            }
        })
        .collect()
}

fn trim_float(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// Schema of the project's app events (from the SDK or `/api/v1/events`).
pub async fn events_schema(pool: &DbPool, source: &Source) -> Result<SourceSchema, AppError> {
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_events WHERE project_id = ?")
        .bind(source.project_id)
        .fetch_one(pool)
        .await?;
    let mut columns = Vec::new();
    for (col, ty) in [("name", "text"), ("account", "text"), ("tx_hash", "text"), ("amount", "number"), ("asset", "text"), ("occurred_at", "timestamp")] {
        // Column names come from the fixed list above, never from input.
        let sql = format!(
            "SELECT COUNT({col}), COUNT(DISTINCT {col}), MIN({col}), MAX({col}),
                    {sum} FROM app_events WHERE project_id = ?",
            sum = if col == "amount" { "SUM(CAST(amount AS REAL))" } else { "NULL" }
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(source.project_id).fetch_one(pool).await?;
        let count: i64 = row.get(0);
        let top: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT CAST({col} AS TEXT), COUNT(*) c FROM app_events WHERE project_id = ? AND {col} IS NOT NULL GROUP BY 1 ORDER BY c DESC LIMIT 5"
        )))
        .bind(source.project_id)
        .fetch_all(pool)
        .await?;
        let min: Option<String> = row.try_get::<Option<String>, _>(2).ok().flatten().or_else(|| row.try_get::<Option<i64>, _>(2).ok().flatten().map(|v| v.to_string()));
        let max: Option<String> = row.try_get::<Option<String>, _>(3).ok().flatten().or_else(|| row.try_get::<Option<i64>, _>(3).ok().flatten().map(|v| v.to_string()));
        let sum: Option<f64> = row.try_get(4).ok().flatten();
        columns.push(ColumnStats {
            name: col.to_string(),
            data_type: ty.to_string(),
            count,
            nulls: total - count,
            distinct: Some(row.get(1)),
            min,
            max,
            sum,
            mean: sum.filter(|_| count > 0).map(|s| s / count as f64),
            top_values: top.into_iter().map(|(value, count)| TopValue { value, count }).collect(),
        });
    }
    // Property keys used in the events (key names only, with how often).
    let keys: Vec<(String, i64)> = sqlx::query_as(
        "SELECT j.key, COUNT(*) FROM app_events e, json_each(e.properties) j
         WHERE e.project_id = ? GROUP BY j.key ORDER BY COUNT(*) DESC LIMIT 50",
    )
    .bind(source.project_id)
    .fetch_all(pool)
    .await?;
    for (key, count) in keys {
        columns.push(ColumnStats {
            name: format!("properties.{key}"),
            data_type: "json".into(),
            count,
            nulls: total - count,
            ..Default::default()
        });
    }
    Ok(SourceSchema {
        source_id: source.id,
        kind: source.kind.clone(),
        tables: vec![TableSchema { name: "events".into(), row_count: Some(total), sampled: "all events".into(), columns }],
        notes: vec![],
    })
}

/// The schema of any source.
pub async fn schema(pool: &DbPool, source: &Source) -> Result<SourceSchema, AppError> {
    match source.kind.as_str() {
        "rest" => rest::schema(source).await,
        "postgres" => postgres::schema(source).await,
        "file" => file::schema(pool, source).await,
        "events" => events_schema(pool, source).await,
        other => Err(AppError::BadRequest(format!("A {other} source has no table schema"))),
    }
}

/// Checks that the source can be reached and read.
pub async fn test(pool: &DbPool, source: &Source) -> Result<Value, AppError> {
    match source.kind.as_str() {
        "rest" => rest::test(source).await,
        "postgres" => postgres::test(source).await,
        "file" => {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM source_rows WHERE source_id = ?").bind(source.id).fetch_one(pool).await?;
            if n == 0 {
                Err(AppError::BadRequest("No file uploaded yet".into()))
            } else {
                Ok(serde_json::json!({ "rows": n }))
            }
        }
        "events" => {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_events WHERE project_id = ?").bind(source.project_id).fetch_one(pool).await?;
            Ok(serde_json::json!({ "events": n, "detail": if n == 0 { "No events received yet. Send one with the SDK or POST /api/v1/events." } else { "Receiving events" } }))
        }
        "github" => {
            let repo = source.config["repo"].as_str().unwrap_or_default();
            crate::services::ownership::github_repo_info(repo).await
        }
        other => Err(AppError::BadRequest(format!("Testing a {other} source isn't supported here"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(v: Value) -> Vec<Map<String, Value>> {
        v.as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect()
    }

    #[test]
    fn stats_infer_types_and_aggregate() {
        let r = rows(serde_json::json!([
            {"user": "alice@example.com", "amount": "5.5", "status": "paid", "at": "2026-12-01T10:00:00Z"},
            {"user": "bob@example.com", "amount": 4, "status": "failed", "at": "2026-12-02T10:00:00Z"},
            {"user": "alice@example.com", "amount": null, "status": "paid"}
        ]));
        let s = stats_from_rows(&r);
        let amount = s.iter().find(|c| c.name == "amount").unwrap();
        assert_eq!(amount.data_type, "number");
        assert_eq!(amount.nulls, 1);
        assert_eq!(amount.sum, Some(9.5));
        let user = s.iter().find(|c| c.name == "user").unwrap();
        assert_eq!(user.data_type, "text");
        assert_eq!(user.distinct, Some(2));
        assert_eq!(user.top_values[0].value, "alice@example.com");
        let at = s.iter().find(|c| c.name == "at").unwrap();
        assert_eq!(at.data_type, "timestamp");
        assert_eq!(at.nulls, 1);
    }

    #[test]
    fn prompt_view_has_no_row_values() {
        let r = rows(serde_json::json!([
            {"email": "alice@example.com", "memo": "order-7731", "amount": 12.5, "tx_hash": "abc123def456"},
            {"email": "carol@example.org", "memo": "order-7732", "amount": 3, "tx_hash": "fff999eee888"}
        ]));
        let schema = SourceSchema {
            source_id: 1,
            kind: "file".into(),
            tables: vec![TableSchema { name: "upload".into(), row_count: Some(2), sampled: "all rows".into(), columns: stats_from_rows(&r) }],
            notes: vec![],
        };
        let text = for_prompt(&schema).to_string();
        for secret_value in ["alice@example.com", "carol@example.org", "order-7731", "abc123def456", "fff999eee888"] {
            assert!(!text.contains(secret_value), "prompt leaked {secret_value}: {text}");
        }
        assert!(text.contains("\"email\"") && text.contains("\"sum\":15.5"), "{text}");
    }
}
