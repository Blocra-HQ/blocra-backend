//! The registry of known agent-payment facilitators and MPP channel code.
//!
//! The registry is `src/config/facilitators.json`, versioned with the code. Every
//! entry names where its facts came from (an evidence URL and the date it
//! was captured): an x402 facilitator's signer accounts come from its own
//! `/supported` endpoint, and the facilitator itself from the official x402
//! pages. Entries whose signer accounts are not published have none, and
//! their payments are not attributed.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const REGISTRY_JSON: &str = include_str!("../config/facilitators.json");

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Evidence {
    pub url: String,
    /// Date (UTC, YYYY-MM-DD) the source was read.
    pub captured_at: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Facilitator {
    pub id: String,
    pub name: String,
    pub operator: String,
    /// CAIP-2 style network: `stellar:pubnet` (mainnet) or `stellar:testnet`.
    pub network: String,
    pub endpoint: String,
    pub schemes: Vec<String>,
    /// Accounts that submit the facilitator's settlement transactions.
    pub signers: Vec<String>,
    /// Why `signers` is empty, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signers_unknown: Option<String>,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ChannelWasm {
    /// sha256 of the contract code, hex.
    pub hash: String,
    pub name: String,
    pub note: String,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct MppRegistry {
    pub channel_wasm_hashes: Vec<ChannelWasm>,
    /// Event names a one-way channel contract emits.
    pub channel_events: Vec<String>,
    pub charge_note: String,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Registry {
    pub version: u32,
    /// Date (UTC) the registry was last updated.
    pub updated: String,
    pub method: String,
    pub sources: Vec<String>,
    pub facilitators: Vec<Facilitator>,
    pub mpp: MppRegistry,
}

impl Registry {
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// Signer account -> facilitator id, for one network.
    pub fn signers(&self, network: &str) -> HashMap<String, String> {
        self.facilitators
            .iter()
            .filter(|f| f.network == network)
            .flat_map(|f| f.signers.iter().map(move |s| (s.clone(), f.id.clone())))
            .collect()
    }

    pub fn is_channel_wasm(&self, hash: &str) -> bool {
        self.mpp.channel_wasm_hashes.iter().any(|w| w.hash.eq_ignore_ascii_case(hash))
    }

    /// Problems that make the registry unusable as evidence: an entry
    /// without a source, or a malformed account or hash.
    pub fn problems(&self) -> Vec<String> {
        let mut out = vec![];
        let ok_evidence = |e: &[Evidence]| {
            !e.is_empty()
                && e.iter().all(|e| {
                    e.url.starts_with("https://")
                        && chrono::NaiveDate::parse_from_str(&e.captured_at, "%Y-%m-%d").is_ok()
                })
        };
        for f in &self.facilitators {
            if !ok_evidence(&f.evidence) {
                out.push(format!("{}: missing or malformed evidence", f.id));
            }
            if !matches!(f.network.as_str(), "stellar:pubnet" | "stellar:testnet") {
                out.push(format!("{}: unknown network {}", f.id, f.network));
            }
            for s in &f.signers {
                if stellar_strkey::ed25519::PublicKey::from_string(s).is_err() {
                    out.push(format!("{}: bad signer {s}", f.id));
                }
            }
            if f.signers.is_empty() && f.signers_unknown.is_none() {
                out.push(format!("{}: no signers and no reason given", f.id));
            }
        }
        for w in &self.mpp.channel_wasm_hashes {
            if !ok_evidence(&w.evidence) {
                out.push(format!("wasm {}: missing or malformed evidence", w.hash));
            }
            if w.hash.len() != 64 || !w.hash.chars().all(|c| c.is_ascii_hexdigit()) {
                out.push(format!("wasm {}: not a sha256 hex", w.hash));
            }
        }
        out
    }
}

/// The registry shipped with this build.
pub fn registry() -> &'static Registry {
    static REG: OnceLock<Registry> = OnceLock::new();
    REG.get_or_init(|| Registry::parse(REGISTRY_JSON).expect("src/config/facilitators.json is valid"))
}

/// The network the collector reads, as named in the registry.
pub fn collected_network() -> &'static str {
    match std::env::var("STELLAR_NETWORK").as_deref() {
        Ok("testnet") => "stellar:testnet",
        _ => "stellar:pubnet",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_has_evidence() {
        let r = registry();
        assert!(r.version >= 1);
        assert!(!r.facilitators.is_empty());
        assert_eq!(r.problems(), Vec::<String>::new());
        for f in &r.facilitators {
            assert!(!f.evidence.is_empty(), "{} has no evidence", f.id);
        }
        assert!(!r.mpp.channel_wasm_hashes.is_empty());
    }

    #[test]
    fn evidence_checks_catch_gaps() {
        let mut r = registry().clone();
        r.facilitators[0].evidence.clear();
        r.mpp.channel_wasm_hashes[0].hash = "xyz".into();
        assert_eq!(r.problems().len(), 2);
    }

    #[test]
    fn signers_are_per_network() {
        let r = registry();
        let main = r.signers("stellar:pubnet");
        let test = r.signers("stellar:testnet");
        assert!(!main.is_empty() && !test.is_empty());
        assert!(main.values().all(|id| id.ends_with("mainnet")));
        assert!(test.values().all(|id| id.ends_with("testnet")));
    }
}
