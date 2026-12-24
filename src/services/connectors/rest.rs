//! REST API sources: config `{url, openapi_url?, auth: none|api_key_header|bearer,
//! header_name?}`, secret `{token}`. Requests go through the SSRF guard.
use serde_json::{Map, Value};

use super::{stats_from_rows, Source, SourceSchema, TableSchema};
use crate::errors::AppError;
use crate::services::ssrf;

/// Auth headers for the source, from its sealed secret.
pub fn auth_headers(source: &Source) -> Result<Vec<(String, String)>, AppError> {
    let auth = source.cfg_str("auth").unwrap_or_else(|| "none".into());
    if auth == "none" {
        return Ok(vec![]);
    }
    let secret = source.secret()?;
    let token = secret
        .get("token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AppError::BadRequest("This source needs a token; add it in the source settings".into()))?;
    match auth.as_str() {
        "bearer" => Ok(vec![("authorization".into(), format!("Bearer {token}"))]),
        "api_key_header" => {
            let name = source.cfg_str("header_name").unwrap_or_else(|| "x-api-key".into());
            let valid = !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !valid || ["host", "content-length", "transfer-encoding", "connection"].contains(&name.to_ascii_lowercase().as_str()) {
                return Err(AppError::BadRequest("That header name can't be used for the API key".into()));
            }
            Ok(vec![(name, token.to_string())])
        }
        other => Err(AppError::BadRequest(format!("Unknown auth type {other}"))),
    }
}

async fn fetch_json(source: &Source, url: &str) -> Result<(Value, bool), AppError> {
    let checked = ssrf::check_url(url).await?;
    let res = ssrf::get(&checked, &auth_headers(source)?).await?;
    if (300..400).contains(&res.status) {
        return Err(AppError::BadRequest(format!("{} answered with a redirect ({}); use the final URL", checked.host, res.status)));
    }
    if res.status == 401 || res.status == 403 {
        return Err(AppError::BadRequest(format!("{} refused the credentials ({})", checked.host, res.status)));
    }
    if res.status >= 400 {
        return Err(AppError::BadRequest(format!("{} answered {}", checked.host, res.status)));
    }
    if res.truncated {
        return Err(AppError::BadRequest("The response is larger than 2 MB; point the source at a smaller endpoint".into()));
    }
    let v = serde_json::from_slice(&res.body).map_err(|_| AppError::BadRequest("The response isn't JSON".into()))?;
    Ok((v, res.truncated))
}

/// The shape of a JSON value: keys and types, never values.
pub fn shape(v: &Value, depth: usize) -> Value {
    match v {
        Value::Null => "null".into(),
        Value::Bool(_) => "boolean".into(),
        Value::Number(_) => "number".into(),
        Value::String(_) => "string".into(),
        Value::Array(a) => {
            if depth == 0 {
                return "array".into();
            }
            match a.first() {
                Some(first) => Value::Array(vec![shape(first, depth - 1)]),
                None => Value::Array(vec![]),
            }
        }
        Value::Object(o) => {
            if depth == 0 {
                return "object".into();
            }
            Value::Object(o.iter().take(100).map(|(k, v)| (k.clone(), shape(v, depth - 1))).collect())
        }
    }
}

/// The array of records in a response: the top level, or the first array
/// under a common envelope key (`data`, `items`, `results`, ...).
pub fn records(v: &Value) -> (String, Vec<Map<String, Value>>) {
    let pick = |a: &Vec<Value>| a.iter().filter_map(|r| r.as_object().cloned()).collect::<Vec<_>>();
    if let Value::Array(a) = v {
        return ("$".into(), pick(a));
    }
    if let Value::Object(o) = v {
        for key in ["data", "items", "results", "records", "rows", "_embedded"] {
            if let Some(Value::Array(a)) = o.get(key) {
                return (format!("$.{key}"), pick(a));
            }
        }
        if let Some((k, Value::Array(a))) = o.iter().find(|(_, v)| matches!(v, Value::Array(a) if a.iter().any(Value::is_object))) {
            return (format!("$.{k}"), pick(a));
        }
        return ("$".into(), vec![o.clone()]);
    }
    ("$".into(), vec![])
}

pub async fn test(source: &Source) -> Result<Value, AppError> {
    let url = source.cfg_str("url").ok_or_else(|| AppError::BadRequest("Add the API URL".into()))?;
    let (body, _) = fetch_json(source, &url).await?;
    let (path, recs) = records(&body);
    let mut out = serde_json::json!({
        "detail": format!("Connected; found {} record(s) at {path}", recs.len()),
        "shape": shape(&body, 4),
    });
    if let Some(spec_url) = source.cfg_str("openapi_url") {
        out["openapi"] = match openapi_summary(source, &spec_url).await {
            Ok(s) => s,
            Err(e) => serde_json::json!({ "error": e.to_string() }),
        };
    }
    Ok(out)
}

/// Title, version and GET paths of an OpenAPI document (no examples).
pub async fn openapi_summary(source: &Source, spec_url: &str) -> Result<Value, AppError> {
    let (spec, _) = fetch_json(source, spec_url).await?;
    let paths: Vec<String> = spec
        .get("paths")
        .and_then(|p| p.as_object())
        .map(|p| p.iter().filter(|(_, ops)| ops.get("get").is_some()).map(|(k, _)| k.clone()).take(200).collect())
        .unwrap_or_default();
    Ok(serde_json::json!({
        "title": spec.pointer("/info/title"),
        "version": spec.pointer("/info/version"),
        "openapi": spec.get("openapi").or_else(|| spec.get("swagger")),
        "get_paths": paths,
    }))
}

pub async fn schema(source: &Source) -> Result<SourceSchema, AppError> {
    let url = source.cfg_str("url").ok_or_else(|| AppError::BadRequest("Add the API URL".into()))?;
    let (body, _) = fetch_json(source, &url).await?;
    let (path, recs) = records(&body);
    Ok(SourceSchema {
        source_id: source.id,
        kind: "rest".into(),
        tables: vec![TableSchema {
            name: path,
            row_count: Some(recs.len() as i64),
            sampled: "one response".into(),
            columns: stats_from_rows(&recs),
        }],
        notes: vec!["Statistics describe a single response of the endpoint.".into()],
    })
}

/// Fetches the source and returns the records at `path` (for recipes).
pub async fn fetch_records(source: &Source) -> Result<Value, AppError> {
    let url = source.cfg_str("url").ok_or_else(|| AppError::BadRequest("Add the API URL".into()))?;
    Ok(fetch_json(source, &url).await?.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_hides_values() {
        let v = serde_json::json!({"data": [{"email": "a@b.c", "amount": 3, "tags": ["x"]}], "next": null});
        let s = shape(&v, 4).to_string();
        assert!(!s.contains("a@b.c") && !s.contains('3') && !s.contains("\"x\""), "{s}");
        assert!(s.contains("\"email\":\"string\""));
    }

    #[test]
    fn finds_records_under_envelopes() {
        let (p, r) = records(&serde_json::json!({"meta": {}, "results": [{"a": 1}, {"a": 2}]}));
        assert_eq!((p.as_str(), r.len()), ("$.results", 2));
        let (p, r) = records(&serde_json::json!([{"a": 1}]));
        assert_eq!((p.as_str(), r.len()), ("$", 1));
    }
}
