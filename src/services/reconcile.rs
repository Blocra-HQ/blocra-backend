//! Reconciliation: what the project's backend recorded (app events sent to
//! BlocRA) against what actually settled on the network.
//!
//! Each recorded payment is matched to an on-chain payment in this order:
//! 1. by transaction hash;
//! 2. by memo and amount (same asset);
//! 3. by account and amount (same asset) within a day of the recorded time.
//!
//! Then every record lands in exactly one bucket:
//! - **matched**: recorded and settled;
//! - **failed**: recorded, and its transaction is on the ledger but failed;
//! - **missing**: recorded but never settled;
//! - **unrecorded**: settled to or from the project's accounts but never
//!   recorded by its backend.
//!
//! So `recorded - failed - missing + unrecorded = settled`, which is the
//! waterfall the report draws.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use utoipa::ToSchema;

use crate::errors::AppError;
use crate::services::chart_grammar::{Axis, ChartKind, ChartSpec, Scale, Series};
use crate::services::stellar::StellarService;

/// A payment the project's backend recorded (an app event).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recorded {
    pub event_id: i64,
    pub name: String,
    pub at: i64,
    pub account: Option<String>,
    pub tx_hash: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    pub memo: Option<String>,
}

/// A payment or transaction seen on the network.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settled {
    /// Payment operation id, or the hash for a transaction lookup.
    pub id: String,
    pub tx_hash: String,
    pub at: i64,
    pub from: Option<String>,
    pub to: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    pub memo: Option<String>,
    pub successful: bool,
    /// True when it came from listing the project's accounts (so it counts
    /// as unrecorded if nothing matches it); false for a hash lookup.
    pub listed: bool,
}

/// One row of a drill-down list.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct Item {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    /// Explorer link for the transaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    /// Unix seconds.
    pub at: i64,
    /// `tx_hash`, `memo_amount` or `account_amount` for matched rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct Bucket {
    pub count: usize,
    /// Rows, at most [`MAX_ITEMS`]; `count` is the full number.
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct Reconciliation {
    pub recorded: usize,
    pub settled: usize,
    pub matched: Bucket,
    pub failed: Bucket,
    pub missing: Bucket,
    pub unrecorded: Bucket,
    /// How matched records were matched: counts per method.
    pub matched_by: HashMap<String, usize>,
    /// Share of recorded payments that settled, %, or null with none recorded.
    pub settled_pct: Option<f64>,
}

pub const MAX_ITEMS: usize = 200;
const MATCH_WINDOW_SECS: i64 = 86_400;

/// A decimal amount in a comparable form: `10.5000000` and `10.5` agree.
pub fn norm_amount(a: &str) -> Option<String> {
    let a = a.trim().trim_start_matches('+');
    let (neg, a) = a.strip_prefix('-').map(|r| (true, r)).unwrap_or((false, a));
    let (int, frac) = a.split_once('.').unwrap_or((a, ""));
    if int.is_empty() && frac.is_empty() || !int.chars().chain(frac.chars()).all(|c| c.is_ascii_digit()) {
        return None;
    }
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    let body = if frac.is_empty() { int.to_string() } else { format!("{int}.{frac}") };
    Some(if neg && body != "0" { format!("-{body}") } else { body })
}

/// `native`, `XLM` and empty are all lumens.
fn norm_asset(a: Option<&str>) -> String {
    match a.map(str::trim) {
        None | Some("") | Some("native") => "XLM".into(),
        Some(x) if x.eq_ignore_ascii_case("xlm") => "XLM".into(),
        Some(x) => x.to_ascii_uppercase(),
    }
}

pub fn tx_url(network: &str, hash: &str) -> String {
    let net = if network == "testnet" { "testnet" } else { "public" };
    format!("https://stellar.expert/explorer/{net}/tx/{hash}")
}

fn bucket(mut items: Vec<Item>) -> Bucket {
    let count = items.len();
    items.truncate(MAX_ITEMS);
    Bucket { count, items }
}

/// Puts every recorded and settled payment in its bucket.
pub fn reconcile(recorded: &[Recorded], settled: &[Settled], network: &str) -> Reconciliation {
    let mut used: HashSet<usize> = HashSet::new();
    let mut by_hash: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, s) in settled.iter().enumerate() {
        by_hash.entry(s.tx_hash.as_str()).or_default().push(i);
    }
    let mut matched = Vec::new();
    let mut failed = Vec::new();
    let mut missing = Vec::new();
    let mut methods: HashMap<String, usize> = HashMap::new();

    let item = |r: &Recorded, s: Option<&Settled>, how: Option<&str>| {
        let hash = s.map(|s| s.tx_hash.clone()).or_else(|| r.tx_hash.clone());
        Item {
            event_id: Some(r.event_id),
            event_name: Some(r.name.clone()),
            tx_url: hash.as_deref().map(|h| tx_url(network, h)),
            tx_hash: hash,
            account: r.account.clone().or_else(|| s.and_then(|s| s.from.clone())),
            amount: r.amount.clone().or_else(|| s.and_then(|s| s.amount.clone())),
            asset: r.asset.clone().or_else(|| s.and_then(|s| s.asset.clone())),
            at: r.at,
            matched_by: how.map(str::to_string),
        }
    };

    for r in recorded {
        let amount = r.amount.as_deref().and_then(norm_amount);
        let asset = norm_asset(r.asset.as_deref());
        // 1. Transaction hash.
        if let Some(h) = r.tx_hash.as_deref().map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()) {
            if let Some(ix) = by_hash.get(h.as_str()) {
                let ok = ix.iter().any(|&i| settled[i].successful);
                for &i in ix {
                    used.insert(i);
                }
                if ok {
                    *methods.entry("tx_hash".into()).or_default() += 1;
                    matched.push(item(r, ix.first().map(|&i| &settled[i]), Some("tx_hash")));
                } else {
                    failed.push(item(r, ix.first().map(|&i| &settled[i]), None));
                }
                continue;
            }
        }
        let same_payment = |s: &Settled| {
            s.successful
                && amount.is_some()
                && s.amount.as_deref().and_then(norm_amount) == amount
                && norm_asset(s.asset.as_deref()) == asset
        };
        // 2. Memo and amount.
        let by_memo = r.memo.as_deref().filter(|m| !m.is_empty()).and_then(|m| {
            settled.iter().enumerate().find(|(i, s)| !used.contains(i) && s.memo.as_deref() == Some(m) && same_payment(s))
        });
        // 3. Account and amount, within a day.
        let by_account = || {
            let acc = r.account.as_deref()?;
            settled.iter().enumerate().find(|(i, s)| {
                !used.contains(i)
                    && (s.from.as_deref() == Some(acc) || s.to.as_deref() == Some(acc))
                    && (s.at - r.at).abs() <= MATCH_WINDOW_SECS
                    && same_payment(s)
            })
        };
        let found = by_memo.map(|f| (f, "memo_amount")).or_else(|| by_account().map(|f| (f, "account_amount")));
        match found {
            Some(((i, s), how)) => {
                used.insert(i);
                *methods.entry(how.into()).or_default() += 1;
                matched.push(item(r, Some(s), Some(how)));
            }
            None => missing.push(item(r, None, None)),
        }
    }

    let unrecorded: Vec<Item> = settled
        .iter()
        .enumerate()
        .filter(|(i, s)| s.listed && s.successful && !used.contains(i))
        .map(|(_, s)| Item {
            event_id: None,
            event_name: None,
            tx_hash: Some(s.tx_hash.clone()),
            tx_url: Some(tx_url(network, &s.tx_hash)),
            account: s.from.clone(),
            amount: s.amount.clone(),
            asset: s.asset.clone(),
            at: s.at,
            matched_by: None,
        })
        .collect();

    let settled_total = matched.len() + unrecorded.len();
    let settled_pct = (!recorded.is_empty()).then(|| (matched.len() as f64 / recorded.len() as f64 * 1000.0).round() / 10.0);
    Reconciliation {
        recorded: recorded.len(),
        settled: settled_total,
        matched: bucket(matched),
        failed: bucket(failed),
        missing: bucket(missing),
        unrecorded: bucket(unrecorded),
        matched_by: methods,
        settled_pct,
    }
}

impl Reconciliation {
    /// Recorded → failed → missing → unrecorded → settled, as a waterfall.
    pub fn waterfall(&self) -> ChartSpec {
        let row = |k: &str, v: i64, step: &str| {
            let mut m = Map::new();
            m.insert("stage".into(), json!(k));
            m.insert("payments".into(), json!(v));
            m.insert("step".into(), json!(step));
            m
        };
        ChartSpec {
            kind: ChartKind::Waterfall,
            title: "Recorded by your backend vs settled on-chain".into(),
            subtitle: Some("Payments; failed and missing subtract, unrecorded adds".into()),
            x: Axis { field: "stage".into(), label: "".into(), scale: Scale::Category, unit: None, min: None },
            y: Axis { field: "payments".into(), label: "Payments".into(), scale: Scale::Linear, unit: Some("payments".into()), min: Some(0.0) },
            series: vec![Series { field: "payments".into(), name: "Payments".into(), unit: Some("payments".into()) }],
            data: vec![
                row("Recorded", self.recorded as i64, "total"),
                row("Failed", -(self.failed.count as i64), "delta"),
                row("Missing", -(self.missing.count as i64), "delta"),
                row("Unrecorded", self.unrecorded.count as i64, "delta"),
                row("Settled", self.settled as i64, "total"),
            ],
            step_field: Some("step".into()),
        }
    }
}

fn unix(rfc3339: Option<&str>) -> i64 {
    rfc3339.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp()).unwrap_or(0)
}

fn payment_asset(p: &Value) -> Option<String> {
    match p["asset_type"].as_str() {
        Some("native") => Some("XLM".into()),
        Some(_) => Some(format!("{}:{}", p["asset_code"].as_str()?, p["asset_issuer"].as_str()?)),
        None => None,
    }
}

/// What the network says, read from Horizon.
#[derive(Debug, Default)]
pub struct Fetched {
    pub settled: Vec<Settled>,
    /// True if a listing stopped at the page limit before the period end.
    pub truncated: bool,
    /// Hash lookups skipped because of the lookup limit.
    pub lookups_skipped: usize,
}

const MAX_PAGES_PER_ACCOUNT: usize = 25;
const MAX_HASH_LOOKUPS: usize = 300;

/// Lists payments to and from `accounts` in `[from, to)` and looks up
/// every recorded transaction hash not seen in those listings.
pub async fn fetch_settled(
    stellar: &StellarService,
    accounts: &[String],
    recorded: &[Recorded],
    from: i64,
    to: i64,
) -> Result<Fetched, AppError> {
    let mut out = Fetched::default();
    for acc in accounts.iter().filter(|a| a.starts_with('G') && a.len() == 56) {
        let mut cursor = String::new();
        let mut pages = 0;
        'pages: loop {
            if pages == MAX_PAGES_PER_ACCOUNT {
                out.truncated = true;
                break;
            }
            pages += 1;
            let path = format!("/accounts/{acc}/payments?order=asc&limit=200&join=transactions&include_failed=true{cursor}");
            let Some(page) = stellar.horizon_json(&path).await? else { break };
            let records = page["_embedded"]["records"].as_array().cloned().unwrap_or_default();
            if records.is_empty() {
                break;
            }
            for p in &records {
                cursor = format!("&cursor={}", p["paging_token"].as_str().unwrap_or(""));
                let at = unix(p["created_at"].as_str());
                if at < from {
                    continue;
                }
                if at >= to {
                    break 'pages;
                }
                if !matches!(p["type"].as_str(), Some("payment" | "path_payment_strict_send" | "path_payment_strict_receive")) {
                    continue;
                }
                let tx = &p["transaction"];
                out.settled.push(Settled {
                    id: p["id"].as_str().unwrap_or_default().to_string(),
                    tx_hash: p["transaction_hash"].as_str().unwrap_or_default().to_ascii_lowercase(),
                    at,
                    from: p["from"].as_str().map(str::to_string),
                    to: p["to"].as_str().map(str::to_string),
                    amount: p["amount"].as_str().map(str::to_string),
                    asset: payment_asset(p),
                    memo: tx["memo"].as_str().map(str::to_string),
                    successful: p["transaction_successful"].as_bool().unwrap_or(true),
                    listed: true,
                });
            }
            if records.len() < 200 {
                break;
            }
        }
    }
    let known: HashSet<String> = out.settled.iter().map(|s| s.tx_hash.clone()).collect();
    let mut wanted: Vec<String> = recorded
        .iter()
        .filter_map(|r| r.tx_hash.as_deref())
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()) && !known.contains(h))
        .collect();
    wanted.sort();
    wanted.dedup();
    if wanted.len() > MAX_HASH_LOOKUPS {
        out.lookups_skipped = wanted.len() - MAX_HASH_LOOKUPS;
        wanted.truncate(MAX_HASH_LOOKUPS);
    }
    for h in wanted {
        if let Some(tx) = stellar.horizon_json(&format!("/transactions/{h}")).await? {
            out.settled.push(Settled {
                id: h.clone(),
                tx_hash: h,
                at: unix(tx["created_at"].as_str()),
                from: tx["source_account"].as_str().map(str::to_string),
                to: None,
                amount: None,
                asset: None,
                memo: tx["memo"].as_str().map(str::to_string),
                successful: tx["successful"].as_bool().unwrap_or(false),
                listed: false,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::chart_grammar::validate;

    const H1: &str = "aa00000000000000000000000000000000000000000000000000000000000001";
    const H2: &str = "aa00000000000000000000000000000000000000000000000000000000000002";
    const H3: &str = "aa00000000000000000000000000000000000000000000000000000000000003";
    const H4: &str = "aa00000000000000000000000000000000000000000000000000000000000004";
    const GA: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const GB: &str = "GBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
    const SHOP: &str = "GSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOP";

    fn rec(id: i64, hash: Option<&str>, account: Option<&str>, amount: &str, memo: Option<&str>) -> Recorded {
        Recorded {
            event_id: id,
            name: "payment".into(),
            at: 1_000_000,
            account: account.map(str::to_string),
            tx_hash: hash.map(str::to_string),
            amount: Some(amount.into()),
            asset: Some("XLM".into()),
            memo: memo.map(str::to_string),
        }
    }

    fn paid(id: &str, hash: &str, from: &str, amount: &str, memo: Option<&str>, ok: bool) -> Settled {
        Settled {
            id: id.into(),
            tx_hash: hash.into(),
            at: 1_000_100,
            from: Some(from.into()),
            to: Some(SHOP.into()),
            amount: Some(amount.into()),
            asset: Some("native".into()),
            memo: memo.map(str::to_string),
            successful: ok,
            listed: true,
        }
    }

    /// The fixture: one of each bucket and each matching method.
    fn fixture() -> Reconciliation {
        let recorded = vec![
            rec(1, Some(H1), Some(GA), "10", None),       // matched by hash
            rec(2, Some(H2), Some(GA), "5", None),        // tx failed on-chain
            rec(3, Some(H3), Some(GB), "7", None),        // recorded, never settled
            rec(4, None, None, "3.5", Some("order-42")),  // matched by memo + amount
            rec(5, None, Some(GB), "2.0000000", None),    // matched by account + amount
        ];
        let settled = vec![
            paid("p1", H1, GA, "10.0000000", None, true),
            paid("p2", H2, GA, "5.0000000", None, false),
            paid("p4", "cc01", GB, "3.5000000", Some("order-42"), true),
            paid("p5", "cc02", GB, "2", None, true),
            paid("p6", H4, GB, "99", None, true), // settled, never recorded
        ];
        reconcile(&recorded, &settled, "testnet")
    }

    #[test]
    fn buckets_on_the_fixture() {
        let r = fixture();
        assert_eq!((r.recorded, r.settled), (5, 4));
        assert_eq!(r.matched.count, 3);
        assert_eq!(r.failed.count, 1);
        assert_eq!(r.failed.items[0].event_id, Some(2));
        assert_eq!(r.missing.count, 1, "recorded, never settled");
        assert_eq!(r.missing.items[0].tx_hash.as_deref(), Some(H3));
        assert_eq!(r.unrecorded.count, 1, "settled, never recorded");
        assert_eq!(r.unrecorded.items[0].tx_hash.as_deref(), Some(H4));
        assert_eq!(r.unrecorded.items[0].tx_url.as_deref(), Some(&*format!("https://stellar.expert/explorer/testnet/tx/{H4}")));
        assert_eq!(r.matched_by.get("tx_hash"), Some(&1));
        assert_eq!(r.matched_by.get("memo_amount"), Some(&1));
        assert_eq!(r.matched_by.get("account_amount"), Some(&1));
        assert_eq!(r.settled_pct, Some(60.0));
        // recorded - failed - missing + unrecorded = settled
        assert_eq!(r.recorded - r.failed.count - r.missing.count + r.unrecorded.count, r.settled);
        assert_eq!(validate(&r.waterfall()), Ok(()));
    }

    #[test]
    fn account_match_needs_same_amount_asset_and_day() {
        let recorded = vec![rec(1, None, Some(GA), "1", None)];
        let mut s = paid("p", "x", GA, "1.5", None, true);
        assert_eq!(reconcile(&recorded, &[s.clone()], "testnet").missing.count, 1);
        s.amount = Some("1".into());
        s.asset = Some("USDC:GISSUER".into());
        assert_eq!(reconcile(&recorded, &[s.clone()], "testnet").missing.count, 1);
        s.asset = None;
        s.at = 1_000_000 + 2 * 86_400;
        assert_eq!(reconcile(&recorded, &[s.clone()], "testnet").missing.count, 1);
        s.at = 1_000_000;
        assert_eq!(reconcile(&recorded, &[s], "testnet").matched.count, 1);
    }

    #[test]
    fn a_payment_matches_once() {
        let recorded = vec![rec(1, None, Some(GA), "1", None), rec(2, None, Some(GA), "1", None)];
        let r = reconcile(&recorded, &[paid("p", "x", GA, "1", None, true)], "testnet");
        assert_eq!((r.matched.count, r.missing.count), (1, 1));
    }

    #[test]
    fn hash_lookups_are_not_unrecorded() {
        let mut s = paid("h", H1, GA, "1", None, true);
        s.listed = false;
        let r = reconcile(&[], &[s], "mainnet");
        assert_eq!((r.unrecorded.count, r.settled, r.settled_pct), (0, 0, None));
    }

    #[test]
    fn amounts_normalise() {
        assert_eq!(norm_amount("10.5000000").as_deref(), Some("10.5"));
        assert_eq!(norm_amount("0010").as_deref(), Some("10"));
        assert_eq!(norm_amount(".50").as_deref(), Some("0.5"));
        assert_eq!(norm_amount("-0.0").as_deref(), Some("0"));
        assert_eq!(norm_amount("1e5"), None);
        assert_eq!(norm_amount(""), None);
    }
}
