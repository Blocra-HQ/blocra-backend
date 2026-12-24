//! Signed daily snapshots of the agent-payment figures.
//!
//! Once the scanner has read past the end of a UTC day, that day's figures
//! and coverage are written as canonical JSON (object keys sorted, no
//! whitespace), signed with the BlocRA attestation key, and stored. The
//! sha256 of the canonical JSON is what goes into the on-chain report
//! registry (testnet); a publication is recorded only after its transaction
//! is checked on the network: it succeeded, called the registry contract,
//! and carried this snapshot's hash.

use base64::Engine;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;

use crate::errors::AppError;
use crate::services::agent_payments::{self, METHOD};
use crate::services::attestation::Attestor;
use crate::services::facilitators::Registry;

/// The report registry contract on testnet (blocra-contracts).
pub const DEFAULT_REGISTRY: &str = "CD7UABTKAOO2EZ2A543GIIHQED6PPMIPK2NU47W5GKCRDJ26UPZ45CPW";
const DEFAULT_REGISTRY_RPC: &str = "https://soroban-testnet.stellar.org";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_payment_snapshots (
    network TEXT NOT NULL,
    day TEXT NOT NULL,
    report_json TEXT NOT NULL,
    attestation TEXT NOT NULL,
    payload_sha256 TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    registry_contract TEXT,
    registry_tx_hash TEXT,
    published_at INTEGER,
    PRIMARY KEY (network, day)
);
"#;

pub async fn ensure_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(SCHEMA).execute(pool).await.map(|_| ())
}

/// `v` with every object's keys in sorted order, so its compact JSON is
/// the same however it was built.
pub fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonical(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// The day's report (canonical).
pub async fn build_report(pool: &SqlitePool, registry: &Registry, network: &str, day: &str) -> Result<Value, sqlx::Error> {
    let coverage = agent_payments::coverage(pool, network, Some((day, day))).await?;
    let payments = agent_payments::payments_between(pool, network, day, day).await?;
    let figures = agent_payments::figures(&payments);
    let mut per_facilitator: Map<String, Value> = Map::new();
    for p in payments.iter().filter(|p| p.protocol == "x402" && p.confidence == "confirmed") {
        let id = p.facilitator.clone().unwrap_or_default();
        let e = per_facilitator.entry(id).or_insert_with(|| json!({ "payments": 0, "self_payments": 0 }));
        e["payments"] = json!(e["payments"].as_i64().unwrap_or(0) + 1);
        if p.self_payment {
            e["self_payments"] = json!(e["self_payments"].as_i64().unwrap_or(0) + 1);
        }
    }
    Ok(canonical(&json!({
        "kind": "blocra.agent_payments.daily",
        "method": METHOD,
        "network": network,
        "day": day,
        "registry_version": registry.version,
        "coverage": coverage,
        "figures": figures,
        "x402_by_facilitator": per_facilitator,
    })))
}

/// Signs and stores a snapshot for every day the scanner has finished that
/// has none yet. Returns the days snapshotted.
pub async fn create_due(pool: &SqlitePool, registry: &Registry, network: &str, attestor: &Attestor) -> Result<Vec<String>, sqlx::Error> {
    if !attestor.is_configured() {
        return Ok(vec![]);
    }
    let Some(through) = agent_payments::scanned_through(pool).await? else { return Ok(vec![]) };
    let ts: Option<i64> = sqlx::query_scalar("SELECT timestamp FROM blocks WHERE chain = 'stellar' AND block_number <= ? ORDER BY block_number DESC LIMIT 1")
        .bind(through)
        .fetch_optional(pool)
        .await?;
    let Some(ts) = ts else { return Ok(vec![]) };
    let current = crate::services::analytics::day_of(ts);
    let due: Vec<(String,)> = sqlx::query_as(
        "SELECT day FROM agent_payment_scan WHERE day < ?
           AND day NOT IN (SELECT day FROM agent_payment_snapshots WHERE network = ?) ORDER BY day",
    )
    .bind(&current)
    .bind(network)
    .fetch_all(pool)
    .await?;
    let mut made = vec![];
    for (day,) in due {
        let report = build_report(pool, registry, network, &day).await?;
        let Some(envelope) = attestor.sign(&report) else { continue };
        sqlx::query(
            "INSERT OR IGNORE INTO agent_payment_snapshots (network, day, report_json, attestation, payload_sha256, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(network)
        .bind(&day)
        .bind(envelope["report_json"].as_str().unwrap_or_default())
        .bind(envelope["attestation"].to_string())
        .bind(envelope["attestation"]["payload_sha256"].as_str().unwrap_or_default())
        .bind(crate::services::analytics::now())
        .execute(pool)
        .await?;
        made.push(day);
    }
    Ok(made)
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Snapshot {
    pub network: String,
    pub day: String,
    /// The signed bytes: the report as canonical compact JSON.
    pub report_json: String,
    /// `{algorithm, signer, signature, payload_sha256, method_version, signed_at}`.
    #[schema(value_type = Object)]
    pub attestation: Value,
    pub payload_sha256: String,
    /// Report registry contract the hash was published to (testnet).
    pub registry_contract: Option<String>,
    /// Testnet transaction that published the hash.
    pub registry_tx_hash: Option<String>,
    pub published_at: Option<i64>,
}

pub async fn list(pool: &SqlitePool, network: &str, day: Option<&str>, limit: i64) -> Result<Vec<Snapshot>, sqlx::Error> {
    type Row = (String, String, String, String, String, Option<String>, Option<String>, Option<i64>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT network, day, report_json, attestation, payload_sha256, registry_contract, registry_tx_hash, published_at
         FROM agent_payment_snapshots WHERE network = ? AND (?2 IS NULL OR day = ?2) ORDER BY day DESC LIMIT ?3",
    )
    .bind(network)
    .bind(day)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Snapshot {
            network: r.0,
            day: r.1,
            report_json: r.2,
            attestation: serde_json::from_str(&r.3).unwrap_or(Value::Null),
            payload_sha256: r.4,
            registry_contract: r.5,
            registry_tx_hash: r.6,
            published_at: r.7,
        })
        .collect())
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether a transaction envelope (raw XDR bytes) calls `contract` with
/// `digest` among its arguments.
pub fn envelope_publishes(envelope: &[u8], contract: &str, digest_hex: &str) -> bool {
    let (Ok(c), Some(d)) = (stellar_strkey::Contract::from_string(contract), unhex(digest_hex)) else { return false };
    d.len() == 32 && contains(envelope, &c.0) && contains(envelope, &d)
}

pub fn registry_contract() -> String {
    std::env::var("REPORT_REGISTRY_CONTRACT").unwrap_or_else(|_| DEFAULT_REGISTRY.to_string())
}

/// Checks `tx_hash` on the registry's network and records it as the day's
/// publication.
pub async fn record_publication(pool: &SqlitePool, network: &str, day: &str, tx_hash: &str) -> Result<Snapshot, AppError> {
    let snap = list(pool, network, Some(day), 1).await?.pop().ok_or_else(|| AppError::NotFound(format!("No snapshot for {day}")))?;
    if snap.registry_tx_hash.is_some() {
        return Err(AppError::BadRequest("This snapshot's publication is already recorded".into()));
    }
    if tx_hash.len() != 64 || unhex(tx_hash).is_none() {
        return Err(AppError::BadRequest("tx_hash must be 64 hex characters".into()));
    }
    let rpc = std::env::var("REPORT_REGISTRY_RPC_URL").unwrap_or_else(|_| DEFAULT_REGISTRY_RPC.to_string());
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "getTransaction", "params": { "hash": tx_hash } });
    let r: Value = reqwest::Client::new()
        .post(&rpc)
        .json(&body)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("registry RPC: {e}")))?
        .json()
        .await
        .map_err(|e| AppError::Internal(format!("registry RPC: {e}")))?;
    let result = &r["result"];
    if result["status"].as_str() != Some("SUCCESS") {
        return Err(AppError::BadRequest(format!("Transaction is not a successful one on the registry network (status {})", result["status"])));
    }
    let envelope = result["envelopeXdr"]
        .as_str()
        .and_then(|e| base64::engine::general_purpose::STANDARD.decode(e).ok())
        .ok_or_else(|| AppError::BadRequest("Transaction has no envelope".into()))?;
    let contract = registry_contract();
    if !envelope_publishes(&envelope, &contract, &snap.payload_sha256) {
        return Err(AppError::BadRequest("Transaction does not publish this snapshot's hash to the report registry".into()));
    }
    sqlx::query(
        "UPDATE agent_payment_snapshots SET registry_contract = ?, registry_tx_hash = ?, published_at = ?
         WHERE network = ? AND day = ? AND registry_tx_hash IS NULL",
    )
    .bind(&contract)
    .bind(tx_hash.to_ascii_lowercase())
    .bind(crate::services::analytics::now())
    .bind(network)
    .bind(day)
    .execute(pool)
    .await?;
    list(pool, network, Some(day), 1).await?.pop().ok_or_else(|| AppError::Internal("snapshot vanished".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use sha2::{Digest, Sha256};

    #[test]
    fn canonical_sorts_keys_at_every_level() {
        let v = json!({ "b": 1, "a": { "z": [ { "y": 1, "x": 2 } ], "c": null } });
        assert_eq!(canonical(&v).to_string(), r#"{"a":{"c":null,"z":[{"x":2,"y":1}]},"b":1}"#);
    }

    #[test]
    fn snapshot_signature_verifies() {
        let a = Attestor::with_seed([42; 32]);
        let payments = vec![];
        let report = canonical(&json!({
            "kind": "blocra.agent_payments.daily", "method": METHOD, "network": "stellar:pubnet", "day": "2026-12-23",
            "registry_version": 1, "coverage": agent_payments::Coverage::default(),
            "figures": agent_payments::figures(&payments), "x402_by_facilitator": {},
        }));
        let env = a.sign(&report).unwrap();
        let text = env["report_json"].as_str().unwrap();
        // The signed text is the canonical form: re-canonicalising changes nothing.
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(canonical(&parsed).to_string(), text);
        assert_eq!(parsed["figures"]["x402_payments"], 0);

        let att = &env["attestation"];
        let pk = stellar_strkey::ed25519::PublicKey::from_string(att["signer"].as_str().unwrap()).unwrap();
        let vk = VerifyingKey::from_bytes(&pk.0).unwrap();
        let sig = Signature::from_slice(&unhex(att["signature"].as_str().unwrap()).unwrap()).unwrap();
        assert!(vk.verify(text.as_bytes(), &sig).is_ok());
        assert!(vk.verify(text.replace("2026-12-23", "2026-12-22").as_bytes(), &sig).is_err());
        let digest: String = Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(att["payload_sha256"], digest);
    }

    #[test]
    fn publication_must_carry_contract_and_hash() {
        let c = stellar_strkey::Contract::from_string(DEFAULT_REGISTRY).unwrap().0;
        let digest = [7u8; 32];
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let mut env = vec![0u8; 10];
        env.extend_from_slice(&c);
        env.extend_from_slice(&[1, 2, 3]);
        env.extend_from_slice(&digest);
        assert!(envelope_publishes(&env, DEFAULT_REGISTRY, &hex));
        assert!(!envelope_publishes(&env, DEFAULT_REGISTRY, &"08".repeat(32)));
        assert!(!envelope_publishes(&env[..40], DEFAULT_REGISTRY, &hex));
        assert!(!envelope_publishes(&env, DEFAULT_REGISTRY, "zz"));
    }
}
