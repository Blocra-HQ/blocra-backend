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
use serde_json::Value;
use utoipa::ToSchema;

use crate::errors::AppError;
use crate::services::chart_grammar::{ChartSpec, StepType, ValueFormat, WaterfallChart, WaterfallStep};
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

/// One row of the drill-down list.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct ReconRecord {
    /// `matched`, `failed`, `missing` or `unrecorded`.
    pub bucket: String,
    /// The app event's id; null for unrecorded payments.
    pub record_id: Option<String>,
    pub event_name: Option<String>,
    pub tx_hash: Option<String>,
    /// Explorer link for the transaction.
    pub tx_url: Option<String>,
    pub account: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    /// RFC 3339, UTC.
    pub occurred_at: Option<String>,
    /// For matched rows: `tx_hash`, `memo_amount` or `account_amount`.
    pub matched_by: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct BucketSummary {
    pub key: String,
    pub label: String,
    pub count: usize,
    /// Sum of amounts when every row is in one asset, e.g. `125.5 XLM`.
    pub amount: Option<String>,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct Reconciliation {
    /// Recorded → failed → missing → unrecorded → settled.
    pub waterfall: ChartSpec,
    pub buckets: Vec<BucketSummary>,
    /// Drill-down rows, at most [`MAX_ITEMS`] per bucket (`count` is the full number).
    pub records: Vec<ReconRecord>,
    pub match_rules: Vec<String>,
    pub narrative: String,
    pub recorded: usize,
    pub settled: usize,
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

fn iso(ts: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(ts, 0).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// The sum of a bucket's amounts, when they are all in one asset.
fn bucket_amount(rows: &[ReconRecord]) -> Option<String> {
    let assets: HashSet<String> = rows.iter().map(|r| norm_asset(r.asset.as_deref())).collect();
    if rows.is_empty() || assets.len() != 1 {
        return None;
    }
    let mut total = 0.0;
    for r in rows {
        total += r.amount.as_deref().and_then(norm_amount)?.parse::<f64>().ok()?;
    }
    let total = norm_amount(&format!("{total:.7}"))?;
    Some(format!("{total} {}", assets.into_iter().next()?.split(':').next()?))
}

pub fn match_rules() -> Vec<String> {
    vec![
        "1. Same transaction hash.".into(),
        "2. Same memo and amount, in the same asset.".into(),
        "3. Same account and amount, in the same asset, within a day of the recorded time.".into(),
        "A payment on the network matches one record at most.".into(),
    ]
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

    let item = |bucket: &str, r: &Recorded, s: Option<&Settled>, how: Option<&str>| {
        let hash = s.map(|s| s.tx_hash.clone()).or_else(|| r.tx_hash.clone());
        ReconRecord {
            bucket: bucket.into(),
            record_id: Some(r.event_id.to_string()),
            event_name: Some(r.name.clone()),
            tx_url: hash.as_deref().map(|h| tx_url(network, h)),
            tx_hash: hash,
            account: r.account.clone().or_else(|| s.and_then(|s| s.from.clone())),
            amount: r.amount.clone().or_else(|| s.and_then(|s| s.amount.clone())),
            asset: r.asset.clone().or_else(|| s.and_then(|s| s.asset.clone())),
            occurred_at: iso(r.at),
            matched_by: how.map(str::to_string),
            note: None,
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
                    matched.push(item("matched", r, ix.first().map(|&i| &settled[i]), Some("tx_hash")));
                } else {
                    let mut it = item("failed", r, ix.first().map(|&i| &settled[i]), None);
                    it.note = Some("The transaction is on the ledger but failed".into());
                    failed.push(it);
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
                matched.push(item("matched", r, Some(s), Some(how)));
            }
            None => {
                let mut it = item("missing", r, None, None);
                it.note = Some(if r.tx_hash.is_some() { "No such transaction on the network" } else { "No matching payment found" }.into());
                missing.push(it);
            }
        }
    }

    let unrecorded: Vec<ReconRecord> = settled
        .iter()
        .enumerate()
        .filter(|(i, s)| s.listed && s.successful && !used.contains(i))
        .map(|(_, s)| ReconRecord {
            bucket: "unrecorded".into(),
            record_id: None,
            event_name: None,
            tx_hash: Some(s.tx_hash.clone()),
            tx_url: Some(tx_url(network, &s.tx_hash)),
            account: s.from.clone(),
            amount: s.amount.clone(),
            asset: s.asset.clone(),
            occurred_at: iso(s.at),
            matched_by: None,
            note: Some("Settled on-chain, never recorded by your backend".into()),
        })
        .collect();

    let (nm, nf, nmi, nu) = (matched.len(), failed.len(), missing.len(), unrecorded.len());
    let settled_total = nm + nu;
    let settled_pct = (!recorded.is_empty()).then(|| (nm as f64 / recorded.len() as f64 * 1000.0).round() / 10.0);
    let summary = |key: &str, label: &str, rows: &[ReconRecord], description: &str| BucketSummary {
        key: key.into(),
        label: label.into(),
        count: rows.len(),
        amount: bucket_amount(rows),
        description: description.into(),
    };
    let buckets = vec![
        summary("matched", "Matched", &matched, "Recorded by your backend and settled on-chain"),
        summary("failed", "Failed", &failed, "Recorded; the transaction failed on-chain"),
        summary("missing", "Missing", &missing, "Recorded but never settled"),
        summary("unrecorded", "Unrecorded", &unrecorded, "Settled to or from your accounts, never recorded"),
    ];
    let mut narrative = format!(
        "Your backend recorded {} payment{}; {nm} settled on-chain{}.",
        recorded.len(),
        if recorded.len() == 1 { "" } else { "s" },
        settled_pct.map(|p| format!(" ({p}%)")).unwrap_or_default()
    );
    if nf > 0 {
        narrative.push_str(&format!(" {nf} failed on-chain."));
    }
    if nmi > 0 {
        narrative.push_str(&format!(" {nmi} never settled."));
    }
    if nu > 0 {
        narrative.push_str(&format!(" {nu} settled without a record."));
    }
    let records: Vec<ReconRecord> = [failed, missing, unrecorded, matched]
        .into_iter()
        .flat_map(|mut b| {
            b.truncate(MAX_ITEMS);
            b
        })
        .collect();
    Reconciliation {
        waterfall: waterfall(recorded.len(), nf, nmi, nu, settled_total),
        buckets,
        records,
        match_rules: match_rules(),
        narrative,
        recorded: recorded.len(),
        settled: settled_total,
        matched_by: methods,
        settled_pct,
    }
}

/// Recorded → failed → missing → unrecorded → settled, as a waterfall.
fn waterfall(recorded: usize, failed: usize, missing: usize, unrecorded: usize, settled: usize) -> ChartSpec {
    let step = |key: &str, label: &str, value: f64, kind: StepType| WaterfallStep { key: key.into(), label: label.into(), value, kind };
    ChartSpec::Waterfall(WaterfallChart {
        title: "Recorded by your backend vs settled on-chain".into(),
        description: Some("Payments: failed and missing subtract, unrecorded adds".into()),
        unit: Some("payments".into()),
        format: Some(ValueFormat::Number),
        note: Some("Recorded: app events with a transaction hash or amount. Settled: payments found on the network.".into()),
        steps: vec![
            step("recorded", "Recorded", recorded as f64, StepType::Total),
            step("failed", "Failed", -(failed as f64), StepType::Delta),
            step("missing", "Missing", -(missing as f64), StepType::Delta),
            step("unrecorded", "Unrecorded", unrecorded as f64, StepType::Delta),
            step("settled", "Settled", settled as f64, StepType::Total),
        ],
    })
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

    fn count(r: &Reconciliation, key: &str) -> usize {
        r.buckets.iter().find(|b| b.key == key).unwrap().count
    }

    fn rows<'a>(r: &'a Reconciliation, key: &str) -> Vec<&'a ReconRecord> {
        r.records.iter().filter(|x| x.bucket == key).collect()
    }

    /// The fixture: one of each bucket and each matching method.
    fn fixture() -> Reconciliation {
        let recorded = vec![
            rec(1, Some(H1), Some(GA), "10", None),      // matched by hash
            rec(2, Some(H2), Some(GA), "5", None),       // tx failed on-chain
            rec(3, Some(H3), Some(GB), "7", None),       // recorded, never settled
            rec(4, None, None, "3.5", Some("order-42")), // matched by memo + amount
            rec(5, None, Some(GB), "2.0000000", None),   // matched by account + amount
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
        assert_eq!(count(&r, "matched"), 3);
        assert_eq!(count(&r, "failed"), 1);
        assert_eq!(rows(&r, "failed")[0].record_id.as_deref(), Some("2"));
        assert_eq!(count(&r, "missing"), 1, "recorded, never settled");
        assert_eq!(rows(&r, "missing")[0].tx_hash.as_deref(), Some(H3));
        assert_eq!(count(&r, "unrecorded"), 1, "settled, never recorded");
        let u = rows(&r, "unrecorded")[0];
        assert_eq!(u.tx_hash.as_deref(), Some(H4));
        assert_eq!(u.tx_url.as_deref(), Some(&*format!("https://stellar.expert/explorer/testnet/tx/{H4}")));
        assert_eq!(u.amount.as_deref(), Some("99"));
        assert_eq!(r.buckets[0].amount.as_deref(), Some("15.5 XLM"), "matched: 10 + 3.5 + 2");
        assert_eq!(r.matched_by.get("tx_hash"), Some(&1));
        assert_eq!(r.matched_by.get("memo_amount"), Some(&1));
        assert_eq!(r.matched_by.get("account_amount"), Some(&1));
        assert_eq!(r.settled_pct, Some(60.0));
        assert_eq!(rows(&r, "matched")[0].occurred_at.as_deref(), Some("1970-01-12T13:46:40Z"));
        // recorded - failed - missing + unrecorded = settled
        assert_eq!(r.recorded - count(&r, "failed") - count(&r, "missing") + count(&r, "unrecorded"), r.settled);
        assert_eq!(validate(&r.waterfall), Ok(()));
        assert!(r.narrative.contains("1 never settled"));
    }

    #[test]
    fn account_match_needs_same_amount_asset_and_day() {
        let recorded = vec![rec(1, None, Some(GA), "1", None)];
        let mut s = paid("p", "x", GA, "1.5", None, true);
        assert_eq!(count(&reconcile(&recorded, &[s.clone()], "testnet"), "missing"), 1);
        s.amount = Some("1".into());
        s.asset = Some("USDC:GISSUER".into());
        assert_eq!(count(&reconcile(&recorded, &[s.clone()], "testnet"), "missing"), 1);
        s.asset = None;
        s.at = 1_000_000 + 2 * 86_400;
        assert_eq!(count(&reconcile(&recorded, &[s.clone()], "testnet"), "missing"), 1);
        s.at = 1_000_000;
        assert_eq!(count(&reconcile(&recorded, &[s], "testnet"), "matched"), 1);
    }

    #[test]
    fn a_payment_matches_once() {
        let recorded = vec![rec(1, None, Some(GA), "1", None), rec(2, None, Some(GA), "1", None)];
        let r = reconcile(&recorded, &[paid("p", "x", GA, "1", None, true)], "testnet");
        assert_eq!((count(&r, "matched"), count(&r, "missing")), (1, 1));
    }

    #[test]
    fn hash_lookups_are_not_unrecorded() {
        let mut s = paid("h", H1, GA, "1", None, true);
        s.listed = false;
        let r = reconcile(&[], &[s], "mainnet");
        assert_eq!((count(&r, "unrecorded"), r.settled, r.settled_pct), (0, 0, None));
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
