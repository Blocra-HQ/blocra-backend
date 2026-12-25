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

/// One payment the project's backend recorded: an order (or payment) and
/// the events about it, grouped by order key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recorded {
    /// The event that carries the payment (or the only event).
    pub event_id: i64,
    pub name: String,
    pub at: i64,
    pub account: Option<String>,
    pub tx_hash: Option<String>,
    /// What the backend says was paid.
    pub amount: Option<String>,
    /// What was owed: `expected_amount`, or the order's amount.
    pub expected: Option<String>,
    pub asset: Option<String>,
    pub memo: Option<String>,
    /// The order key the events were grouped by, if any.
    pub order: Option<String>,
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
    /// True for a payment received by one of the project's accounts (so it
    /// counts as unrecorded if nothing matches it); false for payments the
    /// account sent and for hash lookups.
    pub listed: bool,
}

/// One row of the drill-down list.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct ReconRecord {
    /// `matched`, `failed`, `missing`, `mismatch` or `unrecorded`.
    pub bucket: String,
    /// The app event's id; null for unrecorded payments.
    pub record_id: Option<String>,
    pub event_name: Option<String>,
    /// The order the record belongs to (`properties.order_id` or similar).
    pub order_id: Option<String>,
    pub tx_hash: Option<String>,
    /// Explorer link for the transaction.
    pub tx_url: Option<String>,
    pub account: Option<String>,
    /// For recorded rows the amount owed; for unrecorded rows the amount paid.
    pub amount: Option<String>,
    /// The amount that settled on-chain, when known.
    pub settled_amount: Option<String>,
    pub asset: Option<String>,
    /// RFC 3339, UTC.
    pub occurred_at: Option<String>,
    /// For matched rows: `tx_hash`, `memo` or `account_amount`.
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
    /// Recorded → failed → missing → underpaid → unrecorded → settled in full.
    pub waterfall: ChartSpec,
    pub buckets: Vec<BucketSummary>,
    /// Drill-down rows, at most [`MAX_ITEMS`] per bucket (`count` is the full number).
    pub records: Vec<ReconRecord>,
    pub match_rules: Vec<String>,
    pub narrative: String,
    /// Recorded payments (orders), after grouping.
    pub recorded: usize,
    /// Payments that settled as recorded (matched) plus unrecorded ones.
    pub settled: usize,
    /// How matched records were matched: counts per method.
    pub matched_by: HashMap<String, usize>,
    /// Share of recorded payments that settled in full, %, or null with none recorded.
    pub settled_pct: Option<f64>,
    /// Unrecorded payments are counted from here (RFC 3339): when the project
    /// started reporting to BlocRA.
    pub reporting_started_at: Option<String>,
    /// Payments received before reporting began: not counted as unrecorded.
    pub before_reporting: usize,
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

fn num(a: Option<&str>) -> Option<f64> {
    a.and_then(norm_amount)?.parse().ok()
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
        total += num(r.amount.as_deref())?;
    }
    let total = norm_amount(&format!("{total:.7}"))?;
    Some(format!("{total} {}", assets.into_iter().next()?.split(':').next()?))
}

pub fn match_rules() -> Vec<String> {
    vec![
        "Events about the same order (same order_id, payment_id or invoice_id, or the same order in the idempotency key) are one recorded payment; the event with the transaction hash is the payment.".into(),
        "1. Same transaction hash.".into(),
        "2. Same memo, in the same asset, settled no earlier than a day before the record.".into(),
        "3. Same account and amount, in the same asset, within a day of the recorded time.".into(),
        "A payment on the network matches one record at most.".into(),
        "A matched payment whose settled amount differs from the amount owed (expected_amount, or the order's amount) is underpaid, not matched.".into(),
    ]
}

/// An app event as stored, for grouping into recorded payments.
#[derive(Debug, Clone, Default)]
pub struct AppEvent {
    pub id: i64,
    pub name: String,
    pub idempotency_key: String,
    pub at: i64,
    pub account: Option<String>,
    pub tx_hash: Option<String>,
    pub amount: Option<String>,
    pub asset: Option<String>,
    pub properties: Value,
}

/// The order an event belongs to: `order_id`, `payment_id` or `invoice_id`
/// in its properties, else the middle of an idempotency key shaped like
/// `name:ORDER[:...]` (e.g. `payment_settled:1026:<hash>`).
pub fn order_key(e: &AppEvent) -> Option<String> {
    for k in ["order_id", "payment_id", "invoice_id"] {
        match &e.properties[k] {
            Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_string()),
            Value::Number(n) => return Some(n.to_string()),
            _ => {}
        }
    }
    let mut parts = e.idempotency_key.split(':');
    let (_, order) = (parts.next()?, parts.next()?);
    (!order.is_empty()).then(|| order.to_string())
}

fn prop_str(p: &Value, k: &str) -> Option<String> {
    match &p[k] {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Groups payment-like events (a tx hash or an amount) into one recorded
/// payment per order. The latest event with a transaction hash is the
/// payment; the amount owed is its `expected_amount`, else the amount of
/// the order's events without a hash (e.g. `order_created`).
pub fn group_events(events: &[AppEvent]) -> Vec<Recorded> {
    let mut groups: Vec<(Option<String>, Vec<&AppEvent>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for e in events.iter().filter(|e| e.tx_hash.is_some() || e.amount.is_some()) {
        match order_key(e) {
            Some(k) => match index.get(&k) {
                Some(&i) => groups[i].1.push(e),
                None => {
                    index.insert(k.clone(), groups.len());
                    groups.push((Some(k), vec![e]));
                }
            },
            None => groups.push((None, vec![e])),
        }
    }
    groups
        .into_iter()
        .map(|(order, evs)| {
            let payment = evs.iter().rev().find(|e| e.tx_hash.is_some()).or(evs.last()).copied().unwrap_or(evs[0]);
            let order_event = evs.iter().find(|e| e.tx_hash.is_none() && e.amount.is_some());
            let expected = prop_str(&payment.properties, "expected_amount")
                .or_else(|| order_event.and_then(|e| e.amount.clone()))
                .or_else(|| payment.amount.clone());
            let pick = |f: &dyn Fn(&AppEvent) -> Option<String>| f(payment).or_else(|| evs.iter().find_map(|e| f(e)));
            Recorded {
                event_id: payment.id,
                name: payment.name.clone(),
                at: evs.iter().map(|e| e.at).min().unwrap_or(payment.at),
                account: pick(&|e| e.account.clone()),
                tx_hash: payment.tx_hash.clone(),
                amount: payment.amount.clone(),
                expected,
                asset: pick(&|e| e.asset.clone()),
                memo: pick(&|e| prop_str(&e.properties, "memo")),
                order,
            }
        })
        .collect()
}

/// Puts every recorded and settled payment in its bucket. Unrecorded
/// payments count only from `since` (when the project started reporting).
pub fn reconcile(recorded: &[Recorded], settled: &[Settled], network: &str, since: Option<i64>) -> Reconciliation {
    let mut used: HashSet<usize> = HashSet::new();
    let mut by_hash: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, s) in settled.iter().enumerate() {
        by_hash.entry(s.tx_hash.as_str()).or_default().push(i);
    }
    let (mut matched, mut failed, mut missing, mut mismatch) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut methods: HashMap<String, usize> = HashMap::new();

    let item = |bucket: &str, r: &Recorded, s: Option<&Settled>, paid: Option<String>, how: Option<&str>| {
        let hash = s.map(|s| s.tx_hash.clone()).or_else(|| r.tx_hash.clone());
        ReconRecord {
            bucket: bucket.into(),
            record_id: Some(r.event_id.to_string()),
            event_name: Some(r.name.clone()),
            order_id: r.order.clone(),
            tx_url: hash.as_deref().map(|h| tx_url(network, h)),
            tx_hash: hash,
            account: r.account.clone().or_else(|| s.and_then(|s| s.from.clone())),
            amount: r.expected.clone().or_else(|| r.amount.clone()),
            settled_amount: paid,
            asset: r.asset.clone().or_else(|| s.and_then(|s| s.asset.clone())),
            occurred_at: iso(r.at),
            matched_by: how.map(str::to_string),
            note: None,
        }
    };

    for r in recorded {
        let asset = norm_asset(r.asset.as_deref());
        let owed = num(r.expected.as_deref()).or_else(|| num(r.amount.as_deref()));
        // The payments a record matched, with how.
        let mut found: Option<(Vec<usize>, &str)> = None;
        // 1. Transaction hash.
        if let Some(h) = r.tx_hash.as_deref().map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()) {
            if let Some(ix) = by_hash.get(h.as_str()) {
                let ix: Vec<usize> = ix.iter().copied().filter(|i| !used.contains(i)).collect();
                if !ix.is_empty() {
                    found = Some((ix, "tx_hash"));
                }
            }
        }
        // 2. Memo, same asset (any amount: the amount check comes after).
        if found.is_none() {
            if let Some(m) = r.memo.as_deref().filter(|m| !m.is_empty()) {
                if let Some(i) = (0..settled.len()).find(|i| {
                    let s = &settled[*i];
                    !used.contains(i)
                        && s.successful
                        && s.memo.as_deref() == Some(m)
                        && norm_asset(s.asset.as_deref()) == asset
                        && s.at >= r.at - MATCH_WINDOW_SECS
                }) {
                    found = Some((vec![i], "memo"));
                }
            }
        }
        // 3. Account and amount, within a day.
        if found.is_none() {
            if let (Some(acc), Some(owed)) = (r.account.as_deref(), owed) {
                if let Some(i) = (0..settled.len()).find(|i| {
                    let s = &settled[*i];
                    !used.contains(i)
                        && s.successful
                        && (s.from.as_deref() == Some(acc) || s.to.as_deref() == Some(acc))
                        && (s.at - r.at).abs() <= MATCH_WINDOW_SECS
                        && norm_asset(s.asset.as_deref()) == asset
                        && num(s.amount.as_deref()).is_some_and(|a| (a - owed).abs() < 1e-7)
                }) {
                    found = Some((vec![i], "account_amount"));
                }
            }
        }
        let Some((ix, how)) = found else {
            let mut it = item("missing", r, None, None, None);
            it.note = Some(if r.tx_hash.is_some() { "No such transaction on the network" } else { "Recorded, never settled" }.into());
            missing.push(it);
            continue;
        };
        for &i in &ix {
            used.insert(i);
        }
        let first = &settled[ix[0]];
        if !ix.iter().any(|&i| settled[i].successful) {
            let mut it = item("failed", r, Some(first), None, None);
            it.note = Some("The transaction is on the ledger but failed".into());
            failed.push(it);
            continue;
        }
        // What settled in the record's asset (None when Horizon gave no amount).
        let amounts: Vec<f64> = ix
            .iter()
            .map(|&i| &settled[i])
            .filter(|s| s.successful && s.amount.is_some() && norm_asset(s.asset.as_deref()) == asset)
            .filter_map(|s| num(s.amount.as_deref()))
            .collect();
        let paid = (!amounts.is_empty()).then(|| amounts.iter().sum::<f64>());
        let paid_s = paid.and_then(|p| norm_amount(&format!("{p:.7}")));
        match (paid, owed) {
            (Some(p), Some(o)) if (p - o).abs() >= 1e-7 => {
                let mut it = item("underpaid", r, Some(first), paid_s.clone(), Some(how));
                it.note = Some(format!(
                    "{} {} of {} owed",
                    if p < o { "Underpaid:" } else { "Overpaid:" },
                    paid_s.unwrap_or_default(),
                    norm_amount(&format!("{o:.7}")).unwrap_or_default()
                ));
                mismatch.push(it);
            }
            _ => {
                *methods.entry(how.into()).or_default() += 1;
                let mut it = item("matched", r, Some(first), paid_s, Some(how));
                if paid.is_none() {
                    it.note = Some("Settled; the amount was not checked (no payment amount on the network record)".into());
                }
                matched.push(it);
            }
        }
    }

    let mut before_reporting = 0;
    let mut unrecorded: Vec<ReconRecord> = Vec::new();
    for (i, s) in settled.iter().enumerate() {
        if !s.listed || !s.successful || used.contains(&i) {
            continue;
        }
        if since.is_some_and(|t| s.at < t) {
            before_reporting += 1;
            continue;
        }
        unrecorded.push(ReconRecord {
            bucket: "unrecorded".into(),
            record_id: None,
            event_name: None,
            order_id: s.memo.clone(),
            tx_hash: Some(s.tx_hash.clone()),
            tx_url: Some(tx_url(network, &s.tx_hash)),
            account: s.from.clone(),
            amount: s.amount.clone(),
            settled_amount: s.amount.clone(),
            asset: s.asset.clone(),
            occurred_at: iso(s.at),
            matched_by: None,
            note: Some("Received on-chain, never recorded by your backend".into()),
        });
    }

    let (nm, nf, nmi, nx, nu) = (matched.len(), failed.len(), missing.len(), mismatch.len(), unrecorded.len());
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
        summary("matched", "Matched", &matched, "Recorded by your backend and settled on-chain in full"),
        summary("failed", "Failed", &failed, "Recorded; the transaction failed on-chain"),
        summary("missing", "Missing", &missing, "Recorded but never settled"),
        summary("underpaid", "Underpaid", &mismatch, "Settled, but not the amount owed"),
        summary("unrecorded", "Unrecorded", &unrecorded, "Received by your accounts, never recorded"),
    ];
    let mut narrative = format!(
        "Your backend recorded {} payment{}; {nm} settled on-chain in full{}.",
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
    if nx > 0 {
        narrative.push_str(&format!(" {nx} settled for a different amount than owed."));
    }
    if nu > 0 {
        narrative.push_str(&format!(" {nu} received without a record."));
    }
    let records: Vec<ReconRecord> = [failed, missing, mismatch, unrecorded, matched]
        .into_iter()
        .flat_map(|mut b| {
            b.truncate(MAX_ITEMS);
            b
        })
        .collect();
    Reconciliation {
        waterfall: waterfall(recorded.len(), nf, nmi, nx, nu, settled_total),
        buckets,
        records,
        match_rules: match_rules(),
        narrative,
        recorded: recorded.len(),
        settled: settled_total,
        matched_by: methods,
        settled_pct,
        reporting_started_at: since.and_then(iso),
        before_reporting,
    }
}

/// Recorded → failed → missing → underpaid → unrecorded → settled in full.
fn waterfall(recorded: usize, failed: usize, missing: usize, mismatch: usize, unrecorded: usize, settled: usize) -> ChartSpec {
    let step = |key: &str, label: &str, value: f64, kind: StepType| WaterfallStep { key: key.into(), label: label.into(), value, kind };
    ChartSpec::Waterfall(WaterfallChart {
        title: "Recorded by your backend vs settled on-chain".into(),
        description: Some("Payments: failed, missing and underpaid subtract; unrecorded adds".into()),
        unit: Some("payments".into()),
        format: Some(ValueFormat::Number),
        note: Some("Recorded: one per order or payment your backend reported. Settled: payments found on the network.".into()),
        steps: vec![
            step("recorded", "Recorded", recorded as f64, StepType::Total),
            step("failed", "Failed", -(failed as f64), StepType::Delta),
            step("missing", "Missing", -(missing as f64), StepType::Delta),
            step("underpaid", "Underpaid", -(mismatch as f64), StepType::Delta),
            step("unrecorded", "Unrecorded", unrecorded as f64, StepType::Delta),
            step("settled", "Settled in full", settled as f64, StepType::Total),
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
                    // Only payments the account received can be "unrecorded".
                    listed: p["to"].as_str() == Some(acc.as_str()),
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
    use serde_json::json;

    const H1: &str = "aa00000000000000000000000000000000000000000000000000000000000001";
    const H2: &str = "aa00000000000000000000000000000000000000000000000000000000000002";
    const H3: &str = "aa00000000000000000000000000000000000000000000000000000000000003";
    const H4: &str = "aa00000000000000000000000000000000000000000000000000000000000004";
    const H5: &str = "aa00000000000000000000000000000000000000000000000000000000000005";
    const H6: &str = "aa00000000000000000000000000000000000000000000000000000000000006";
    const H7: &str = "aa00000000000000000000000000000000000000000000000000000000000007";
    const GA: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const GB: &str = "GBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
    const SHOP: &str = "GSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOPSHOP";
    const USDC: &str = "USDC:GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5";
    const T0: i64 = 1_798_000_000;

    fn count(r: &Reconciliation, key: &str) -> usize {
        r.buckets.iter().find(|b| b.key == key).unwrap().count
    }

    fn rows<'a>(r: &'a Reconciliation, key: &str) -> Vec<&'a ReconRecord> {
        r.records.iter().filter(|x| x.bucket == key).collect()
    }

    fn paid(hash: &str, from: &str, amount: &str, memo: Option<&str>, ok: bool, at: i64) -> Settled {
        Settled {
            id: format!("op-{hash}"),
            tx_hash: hash.into(),
            at,
            from: Some(from.into()),
            to: Some(SHOP.into()),
            amount: Some(amount.into()),
            asset: Some(USDC.into()),
            memo: memo.map(str::to_string),
            successful: ok,
            listed: true,
        }
    }

    /// Mirrors the demo merchant's real stream: order_created, then one of
    /// payment_settled / payment_failed / payment_underpaid per order, with
    /// a shared order_id; one order is never paid.
    fn merchant_events() -> Vec<AppEvent> {
        let mut out = Vec::new();
        let mut id = 0;
        let mut ev = |name: &str, key: String, at: i64, account: &str, tx: Option<&str>, amount: &str, props: Value| {
            id += 1;
            out.push(AppEvent {
                id,
                name: name.into(),
                idempotency_key: key,
                at,
                account: Some(account.into()),
                tx_hash: tx.map(str::to_string),
                amount: Some(amount.into()),
                asset: Some(USDC.into()),
                properties: props,
            });
        };
        type Order<'a> = (u32, &'a str, &'a str, Option<(&'a str, &'a str, &'a str)>);
        let orders: [Order; 6] = [
            (1026, GA, "12.0000000", Some(("payment_settled", H1, "12"))),
            (1027, GB, "25.0000000", Some(("payment_settled", H2, "25"))),
            (1028, GA, "3.5000000", Some(("payment_settled", H3, "3.5"))),
            (1029, GB, "25.0000000", None),
            (1030, GA, "12.0000000", Some(("payment_failed", H4, "12.0000000"))),
            (1031, GB, "12.0000000", Some(("payment_underpaid", H5, "10"))),
        ];
        for (n, (order, acc, amount, pay)) in orders.into_iter().enumerate() {
            let at = T0 + n as i64 * 10;
            ev("order_created", format!("order_created:{order}"), at, acc, None, amount, json!({ "memo": order.to_string(), "order_id": order }));
            if let Some((name, hash, paid)) = pay {
                ev(name, format!("{name}:{order}:{hash}"), at + 5, acc, Some(hash), paid,
                   json!({ "expected_amount": amount, "memo": order.to_string(), "order_id": order }));
            }
        }
        out
    }

    fn merchant_chain() -> Vec<Settled> {
        vec![
            paid(H1, GA, "12.0000000", Some("1026"), true, T0 + 6),
            paid(H2, GB, "25.0000000", Some("1027"), true, T0 + 16),
            paid(H3, GA, "3.5000000", Some("1028"), true, T0 + 26),
            paid(H4, GA, "12.0000000", Some("1030"), false, T0 + 46),
            paid(H5, GB, "10.0000000", Some("1031"), true, T0 + 56),
            paid(H6, GB, "7.0000000", Some("9999"), true, T0 + 60), // received, never recorded
            paid(H7, GA, "5.0000000", Some("900"), true, T0 - 86_400), // an earlier run, before reporting
        ]
    }

    #[test]
    fn merchant_stream_reconciles_per_order() {
        let recorded = group_events(&merchant_events());
        assert_eq!(recorded.len(), 6, "one record per order, not per event");
        assert_eq!(recorded[0].order.as_deref(), Some("1026"));
        assert_eq!(recorded[0].tx_hash.as_deref(), Some(H1));
        assert_eq!(recorded[5].expected.as_deref(), Some("12.0000000"));
        let r = reconcile(&recorded, &merchant_chain(), "testnet", Some(T0));
        assert_eq!(count(&r, "matched"), 3);
        assert_eq!(count(&r, "failed"), 1);
        assert_eq!(rows(&r, "failed")[0].order_id.as_deref(), Some("1030"));
        assert_eq!(count(&r, "missing"), 1);
        assert_eq!(rows(&r, "missing")[0].order_id.as_deref(), Some("1029"));
        assert_eq!(count(&r, "underpaid"), 1);
        let under = rows(&r, "underpaid")[0];
        assert_eq!((under.order_id.as_deref(), under.amount.as_deref(), under.settled_amount.as_deref()), (Some("1031"), Some("12.0000000"), Some("10")));
        assert!(under.note.as_deref().unwrap().starts_with("Underpaid"));
        // The bucket and its labels say "underpaid", like the merchant's payment_underpaid event.
        let b = r.buckets.iter().find(|b| b.key == "underpaid").unwrap();
        assert_eq!(b.label, "Underpaid");
        assert!(r.buckets.iter().all(|b| b.key != "mismatch"));
        assert!(serde_json::to_string(&r.waterfall).unwrap().contains("\"Underpaid\""));
        assert_eq!(count(&r, "unrecorded"), 1);
        assert_eq!(rows(&r, "unrecorded")[0].tx_hash.as_deref(), Some(H6));
        assert_eq!(r.before_reporting, 1, "the earlier run is not unrecorded");
        assert_eq!((r.recorded, r.settled), (6, 4));
        assert_eq!(r.settled_pct, Some(50.0));
        assert_eq!(r.buckets[0].amount.as_deref(), Some("40.5 USDC"), "12 + 25 + 3.5");
        // recorded - failed - missing - mismatch + unrecorded = settled in full
        assert_eq!(6 - 1 - 1 - 1 + 1, r.settled);
        assert_eq!(validate(&r.waterfall), Ok(()));
        // Each transaction matched once.
        let hashes: Vec<_> = r.records.iter().filter_map(|x| x.tx_hash.clone()).collect();
        let unique: HashSet<_> = hashes.iter().collect();
        assert_eq!(hashes.len(), unique.len());
    }

    #[test]
    fn without_a_start_everything_unmatched_is_unrecorded() {
        let r = reconcile(&group_events(&merchant_events()), &merchant_chain(), "testnet", None);
        assert_eq!((count(&r, "unrecorded"), r.before_reporting), (2, 0));
    }

    #[test]
    fn order_keys() {
        let e = |key: &str, props: Value| AppEvent { idempotency_key: key.into(), properties: props, ..Default::default() };
        assert_eq!(order_key(&e("x", json!({ "order_id": 7 }))).as_deref(), Some("7"));
        assert_eq!(order_key(&e("x", json!({ "invoice_id": "inv-1" }))).as_deref(), Some("inv-1"));
        assert_eq!(order_key(&e("payment_settled:1026:abc", json!({}))).as_deref(), Some("1026"));
        assert_eq!(order_key(&e("plain-key", json!({}))), None);
    }

    #[test]
    fn single_events_without_orders_still_reconcile() {
        let ev = |id: i64, tx: &str| AppEvent {
            id,
            name: "payment".into(),
            idempotency_key: format!("k{id}"),
            at: T0,
            account: Some(GA.into()),
            tx_hash: Some(tx.into()),
            amount: Some("1".into()),
            asset: Some(USDC.into()),
            properties: json!({}),
        };
        let recorded = group_events(&[ev(1, H1), ev(2, H2)]);
        assert_eq!(recorded.len(), 2);
        let r = reconcile(&recorded, &[paid(H1, GA, "1", None, true, T0)], "testnet", Some(T0));
        assert_eq!((count(&r, "matched"), count(&r, "missing")), (1, 1));
    }

    #[test]
    fn account_match_needs_same_amount_asset_and_day() {
        let rec = Recorded { event_id: 1, name: "payment".into(), at: T0, account: Some(GA.into()), amount: Some("1".into()), asset: Some(USDC.into()), ..Default::default() };
        let mut s = paid("x", GA, "1.5", None, true, T0);
        assert_eq!(count(&reconcile(std::slice::from_ref(&rec), std::slice::from_ref(&s), "testnet", None), "missing"), 1);
        s.amount = Some("1".into());
        s.asset = Some("XLM".into());
        assert_eq!(count(&reconcile(std::slice::from_ref(&rec), std::slice::from_ref(&s), "testnet", None), "missing"), 1);
        s.asset = Some(USDC.into());
        s.at = T0 + 2 * 86_400;
        assert_eq!(count(&reconcile(std::slice::from_ref(&rec), std::slice::from_ref(&s), "testnet", None), "missing"), 1);
        s.at = T0;
        assert_eq!(count(&reconcile(&[rec], &[s], "testnet", None), "matched"), 1);
    }

    #[test]
    fn hash_lookups_and_outgoing_payments_are_not_unrecorded() {
        let mut s = paid(H1, GA, "1", None, true, T0);
        s.listed = false;
        let r = reconcile(&[], &[s], "mainnet", None);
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
