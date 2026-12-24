//! Uploaded CSV / JSON files, stored as JSON objects in `source_rows`.
use serde_json::{Map, Value};

use super::{stats_from_rows, Source, SourceSchema, TableSchema};
use crate::db::DbPool;
use crate::errors::AppError;

pub const MAX_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_ROWS: usize = 50_000;
const MAX_COLUMNS: usize = 200;

/// Parses an upload into rows. `filename` picks the format; content that
/// starts with `[` or `{` is read as JSON either way.
pub fn parse(filename: &str, bytes: &[u8]) -> Result<Vec<Map<String, Value>>, AppError> {
    if bytes.len() > MAX_BYTES {
        return Err(AppError::BadRequest("Files can be at most 5 MB".into()));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| AppError::BadRequest("The file must be UTF-8 text".into()))?;
    let text = text.trim_start_matches('\u{feff}');
    let lower = filename.to_ascii_lowercase();
    let first = text.trim_start().chars().next();
    let rows = if lower.ends_with(".json") || lower.ends_with(".ndjson") || lower.ends_with(".jsonl") || matches!(first, Some('[') | Some('{')) {
        parse_json(text)?
    } else if lower.ends_with(".csv") || lower.ends_with(".tsv") || lower.ends_with(".txt") || lower.is_empty() {
        parse_csv(text, if lower.ends_with(".tsv") { b'\t' } else { b',' })?
    } else {
        return Err(AppError::BadRequest("Upload a .csv or .json file".into()));
    };
    if rows.is_empty() {
        return Err(AppError::BadRequest("The file has no rows".into()));
    }
    if rows.len() > MAX_ROWS {
        return Err(AppError::BadRequest(format!("Files can have at most {MAX_ROWS} rows; this one has {}", rows.len())));
    }
    Ok(rows)
}

fn parse_csv(text: &str, delimiter: u8) -> Result<Vec<Map<String, Value>>, AppError> {
    let mut rdr = csv::ReaderBuilder::new().delimiter(delimiter).flexible(true).from_reader(text.as_bytes());
    let headers: Vec<String> = rdr
        .headers()
        .map_err(|_| AppError::BadRequest("Couldn't read the CSV header row".into()))?
        .iter()
        .enumerate()
        .map(|(i, h)| if h.trim().is_empty() { format!("column_{}", i + 1) } else { h.trim().to_string() })
        .collect();
    if headers.len() > MAX_COLUMNS {
        return Err(AppError::BadRequest(format!("Files can have at most {MAX_COLUMNS} columns")));
    }
    let mut rows = Vec::new();
    for (i, rec) in rdr.records().enumerate() {
        if rows.len() > MAX_ROWS {
            break;
        }
        let rec = rec.map_err(|_| AppError::BadRequest(format!("CSV row {} couldn't be read", i + 2)))?;
        let mut m = Map::new();
        for (h, v) in headers.iter().zip(rec.iter()) {
            m.insert(h.clone(), if v.is_empty() { Value::Null } else { Value::String(v.to_string()) });
        }
        rows.push(m);
    }
    Ok(rows)
}

fn parse_json(text: &str) -> Result<Vec<Map<String, Value>>, AppError> {
    let objects = |vals: Vec<Value>| -> Result<Vec<Map<String, Value>>, AppError> {
        vals.into_iter()
            .take(MAX_ROWS + 1)
            .map(|v| match v {
                Value::Object(o) if o.len() <= MAX_COLUMNS => Ok(o),
                Value::Object(_) => Err(AppError::BadRequest(format!("Rows can have at most {MAX_COLUMNS} fields"))),
                _ => Err(AppError::BadRequest("Every row must be a JSON object".into())),
            })
            .collect()
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(a)) => objects(a),
        Ok(v @ Value::Object(_)) => {
            let (_, recs) = super::rest::records(&v);
            Ok(recs)
        }
        Ok(_) => Err(AppError::BadRequest("Upload an array of JSON objects".into())),
        // Newline-delimited JSON.
        Err(_) => {
            let vals: Result<Vec<Value>, _> = text.lines().filter(|l| !l.trim().is_empty()).map(serde_json::from_str).collect();
            objects(vals.map_err(|_| AppError::BadRequest("The file isn't valid JSON".into()))?)
        }
    }
}

/// Replaces the source's rows with `rows`, in one transaction.
pub async fn store(pool: &DbPool, source_id: i64, rows: &[Map<String, Value>]) -> Result<i64, AppError> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM source_rows WHERE source_id = ?").bind(source_id).execute(&mut *tx).await?;
    for (i, r) in rows.iter().enumerate() {
        sqlx::query("INSERT INTO source_rows (source_id, row_index, data) VALUES (?, ?, ?)")
            .bind(source_id)
            .bind(i as i64)
            .bind(Value::Object(r.clone()).to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(rows.len() as i64)
}

pub async fn load(pool: &DbPool, source_id: i64) -> Result<Vec<Map<String, Value>>, AppError> {
    let raw: Vec<String> = sqlx::query_scalar("SELECT data FROM source_rows WHERE source_id = ? ORDER BY row_index LIMIT ?")
        .bind(source_id)
        .bind(MAX_ROWS as i64)
        .fetch_all(pool)
        .await?;
    Ok(raw.into_iter().filter_map(|r| serde_json::from_str::<Value>(&r).ok()?.as_object().cloned()).collect())
}

pub async fn schema(pool: &DbPool, source: &Source) -> Result<SourceSchema, AppError> {
    let rows = load(pool, source.id).await?;
    if rows.is_empty() {
        return Err(AppError::BadRequest("No file uploaded yet".into()));
    }
    Ok(SourceSchema {
        source_id: source.id,
        kind: "file".into(),
        tables: vec![TableSchema {
            name: source.cfg_str("filename").unwrap_or_else(|| "upload".into()),
            row_count: Some(rows.len() as i64),
            sampled: "all rows".into(),
            columns: stats_from_rows(&rows),
        }],
        notes: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csv_json_and_ndjson() {
        let csv = parse("p.csv", b"\xef\xbb\xbfemail,amount\na@x.io,5\nb@x.io,\n").unwrap();
        assert_eq!(csv.len(), 2);
        assert_eq!(csv[1]["amount"], Value::Null);
        assert_eq!(parse("p.json", br#"[{"a":1},{"a":2}]"#).unwrap().len(), 2);
        assert_eq!(parse("p.json", br#"{"data":[{"a":1}]}"#).unwrap().len(), 1);
        assert_eq!(parse("p.jsonl", b"{\"a\":1}\n{\"a\":2}\n").unwrap().len(), 2);
    }

    #[test]
    fn enforces_limits() {
        assert!(parse("p.csv", &vec![b'a'; MAX_BYTES + 1]).is_err());
        let mut big = String::from("n\n");
        for i in 0..=MAX_ROWS {
            big.push_str(&format!("{i}\n"));
        }
        assert!(parse("p.csv", big.as_bytes()).unwrap_err().to_string().contains("at most"));
        assert!(parse("p.exe", b"MZ").is_err());
        assert!(parse("p.json", b"[1,2]").is_err());
    }
}
