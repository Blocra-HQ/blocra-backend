//! Proof Reports: a project's signed report for a calendar period.
//!
//! A report joins what happened on-chain (the project's contracts and
//! assets, from BlocRA's collected ledgers) with what the project's own
//! backend recorded (app events sent with the SDK or API), and says where
//! the two disagree. Every number is computed here from stored data; the
//! narrative is fixed sentence templates filled with those numbers, so the
//! report never states a figure that wasn't measured. Every chart is a
//! [`ChartSpec`] checked by the chart grammar before the report is kept.
//!
//! The JSON is the `ProofReport` type in the frontend's
//! `src/types/proofReport.ts`; keep the two in step.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;
use utoipa::ToSchema;

use crate::errors::AppError;
use crate::services::analytics::{day_of, now, Analytics};
use crate::services::chart_grammar::{
    self, AxisType, ChartSpec, ComparisonChart, FunnelChart, FunnelStep, HeatmapChart, Metric, Origin, Panel, RankChart,
    RankItem, SmallMultiplesChart, ValueFormat, XAxis,
};
use crate::services::reconcile::{self, Reconciliation, Recorded};
use crate::services::reports::{self, ReportPeriod};
use crate::services::stellar::StellarService;
use crate::services::time_range::CalendarPeriod;

/// Version of the Proof Report method; in the report and its attestation.
pub const METHOD_VERSION: &str = "proof/1";

/// Event names counted as sign-ups and wallet connections in the funnel.
pub const SIGNUP_EVENTS: &[&str] = &["signup", "sign_up", "signed_up", "user_signed_up", "user_created", "registration"];
pub const WALLET_EVENTS: &[&str] = &["wallet_connected", "wallet_connect", "connect_wallet", "wallet_linked"];

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProofReport {
    pub version: u32,
    /// Always `proof_report`.
    #[serde(rename = "type")]
    pub kind: String,
    pub method_version: String,
    pub chain: String,
    /// `testnet` or `mainnet`.
    pub network: String,
    pub generated_at: String,
    pub title: String,
    /// True for testnet data (demo projects): label it as such.
    pub demo: bool,
    /// What the report is about (read by `blocra verify`).
    pub subject: ReportSubject,
    pub project: ReportProject,
    pub period: PeriodInfo,
    /// The period the changes compare against.
    pub previous_period: Option<PeriodRef>,
    pub cover: Cover,
    pub sections: Vec<Section>,
    pub reconciliation: Option<Reconciliation>,
    pub methodology: Methodology,
    pub coverage: Coverage,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReportSubject {
    pub kind: String,
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReportProject {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub logo_url: Option<String>,
    pub github_repo: Option<String>,
    /// On-chain subjects: contract ids (C...), `XLM` or `CODE:ISSUER`.
    pub subjects: Vec<String>,
    /// Stellar accounts whose payments were reconciled.
    pub accounts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PeriodRef {
    /// `quarter`, `month`, `year` or `custom`.
    pub kind: String,
    /// e.g. `2026-Q3`, `2026-07`, `2026`, `2026-07-01..2026-08-15`.
    pub label: String,
    /// First day, UTC.
    pub from: String,
    /// Last day (inclusive), UTC.
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PeriodInfo {
    pub kind: String,
    pub label: String,
    pub from: String,
    pub to: String,
    pub days: i64,
    /// The periods compared, oldest first (this one last).
    pub compared: Vec<String>,
}

fn period_ref(p: &CalendarPeriod) -> PeriodRef {
    PeriodRef { kind: p.kind.clone(), label: p.label.clone(), from: p.from.clone(), to: p.to.clone() }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Headline {
    pub key: String,
    pub label: String,
    pub value: Option<f64>,
    pub unit: Option<String>,
    pub format: ValueFormat,
    pub previous: Option<f64>,
    /// Relative change vs the previous period, in percent.
    pub change_pct: Option<f64>,
    /// e.g. `vs 2026-Q2`.
    pub change_label: Option<String>,
    pub up_is_good: bool,
    pub source: Origin,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Cover {
    /// Exactly three headline numbers.
    pub headlines: Vec<Headline>,
    /// True when at least one source was proven to belong to the owner.
    pub owner_verified: bool,
    /// The account or identity that proved it (first verified source).
    pub owner_verified_by: Option<String>,
    pub verified_sources: Vec<VerifiedSource>,
    pub verification: Verification,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Verification {
    /// `signed` (BlocRA signed it) or `unsigned` (this server has no key).
    pub status: String,
    pub signer: Option<String>,
    pub method_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VerifiedSource {
    pub source_id: i64,
    pub name: String,
    pub kind: String,
    /// Unix seconds.
    pub verified_at: i64,
    pub verified_by: Option<String>,
    pub method: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Section {
    /// `comparison`, `trends`, `funnel`, `retention`, `ecosystem`, `reconciliation`.
    pub id: String,
    pub title: String,
    /// Sentences built from the section's figures only.
    pub narrative: String,
    /// The section's main chart; absent when there is nothing to draw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart: Option<ChartSpec>,
    /// More charts for the section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub charts: Vec<ChartSpec>,
    /// True when the section has no data for this project and period.
    pub empty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Methodology {
    pub counted: Vec<String>,
    pub excluded: Vec<String>,
    pub unknown: Vec<String>,
    pub notes: Vec<String>,
    pub method_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LedgerGap {
    pub from_ledger: i64,
    pub to_ledger: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct Coverage {
    /// Share of the period's ledgers BlocRA holds, 0-100 (null without any).
    pub pct: Option<f64>,
    pub from_ledger: Option<i64>,
    pub to_ledger: Option<i64>,
    pub caption: String,
    /// Ledger ranges missing between collected days.
    pub gaps: Vec<LedgerGap>,
    /// First day of collected ledgers (any subject).
    pub collection_started: Option<String>,
    pub days_in_period: i64,
    /// Days of the period with collected ledgers.
    pub days_collected: i64,
    pub ledgers_collected: i64,
    /// False while the period is still running.
    pub period_complete: bool,
    pub events_received: i64,
    pub payments_recorded: i64,
    pub reconciliation_truncated: bool,
    pub hash_lookups_skipped: usize,
    /// Unrecorded payments count from here (RFC 3339): the project's first
    /// app event or source, whichever is earlier.
    pub reporting_started_at: Option<String>,
    /// Payments received before reporting began (not counted as unrecorded).
    pub settlements_before_reporting: usize,
}

pub struct Context<'a> {
    pub db: &'a SqlitePool,
    pub store: &'a Analytics,
    pub stellar: &'a StellarService,
    /// The signer's public key, when this server signs.
    pub signer: Option<String>,
    /// False in tests: don't call Horizon.
    pub online: bool,
}

fn bad(m: impl Into<String>) -> AppError {
    AppError::BadRequest(m.into())
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn change_pct(now: f64, before: Option<f64>) -> Option<f64> {
    before.filter(|b| *b != 0.0).map(|b| ((now - b) / b * 1000.0).round() / 10.0)
}

fn pct(part: f64, whole: f64) -> Option<f64> {
    (whole > 0.0).then(|| (part / whole * 1000.0).round() / 10.0)
}

fn fmt_n(v: f64) -> String {
    if v.fract() == 0.0 {
        let s = format!("{}", v.abs() as i64);
        let mut out = String::new();
        for (i, c) in s.chars().enumerate() {
            if i > 0 && (s.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        if v < 0.0 {
            format!("-{out}")
        } else {
            out
        }
    } else {
        format!("{v:.1}")
    }
}

fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{} {}", fmt_n(n as f64), if n == 1 { one } else { many })
}

/// A project's on-chain subject from a source, or None for other kinds.
fn subject_of(kind: &str, config: &Value) -> Option<String> {
    match kind {
        "stellar_contract" => config["contract_id"].as_str().map(|c| c.trim().to_ascii_uppercase()),
        "stellar_asset" => {
            let code = config["code"].as_str()?.trim();
            match config["issuer"].as_str().map(str::trim).filter(|i| !i.is_empty()) {
                Some(issuer) => Some(reports::normalize_subject(&format!("{code}:{issuer}"))),
                None => Some(reports::normalize_subject(code)),
            }
        }
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

fn subject_kind(s: &str) -> &'static str {
    if s.starts_with('C') && s.len() == 56 {
        "contract"
    } else {
        "asset"
    }
}

#[derive(Default, Debug, Clone)]
struct OnChain {
    active: i64,
    calls: i64,
    failed: i64,
}

async fn onchain(store: &SqlitePool, subjects: &[String], from: &str, to: &str) -> Result<OnChain, AppError> {
    if subjects.is_empty() {
        return Ok(OnChain::default());
    }
    let sql = format!(
        "SELECT COUNT(DISTINCT account), COALESCE(SUM(calls), 0), COALESCE(SUM(failed), 0) FROM activity_daily
         WHERE subject IN ({}) AND day BETWEEN ? AND ?",
        placeholders(subjects.len())
    );
    let mut q = sqlx::query_as::<_, (i64, i64, i64)>(sqlx::AssertSqlSafe(sql));
    for s in subjects {
        q = q.bind(s);
    }
    let (active, calls, failed) = q.bind(from).bind(to).fetch_one(store).await?;
    Ok(OnChain { active, calls, failed })
}

/// (events, recorded payments) in [from, to); payments are counted per order.
async fn recorded_counts(db: &SqlitePool, project: i64, from: i64, to: i64) -> Result<(i64, i64), AppError> {
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_events WHERE project_id = ? AND occurred_at >= ? AND occurred_at < ?")
        .bind(project)
        .bind(from)
        .bind(to)
        .fetch_one(db)
        .await?;
    let payments = recorded_payments(db, project, from, to).await?.len() as i64;
    Ok((events, payments))
}

fn day_list(from: &str, to: &str) -> Vec<String> {
    let p = |d: &str| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok();
    let (Some(mut d), Some(end)) = (p(from), p(to)) else { return vec![] };
    let mut out = Vec::new();
    while d <= end {
        out.push(d.to_string());
        match d.succ_opt() {
            Some(n) => d = n,
            None => break,
        }
    }
    out
}

struct Cmp {
    period: CalendarPeriod,
    chain: OnChain,
    events: i64,
    payments: i64,
}

/// Builds the report for a project the owner owns (404 otherwise).
pub async fn build(
    ctx: &Context<'_>,
    owner_id: i64,
    project_id: i64,
    period: &CalendarPeriod,
    extra_accounts: &[String],
) -> Result<ProofReport, AppError> {
    type ProjectRow = (i64, String, Option<String>, Option<String>, Option<String>);
    let project: Option<ProjectRow> =
        sqlx::query_as("SELECT id, name, description, logo_url, github_repo FROM projects WHERE id = ? AND owner_id = ?")
            .bind(project_id)
            .bind(owner_id)
            .fetch_optional(ctx.db)
            .await?;
    let (pid, name, description, logo_url, github_repo) = project.ok_or_else(|| AppError::NotFound("Project not found".into()))?;

    let today = day_of(now());
    if period.from > today {
        return Err(bad(format!("{} hasn't started yet", period.label)));
    }

    // Sources: on-chain subjects, payment accounts, owner verification.
    type SourceRow = (i64, String, String, String, Option<i64>, Option<String>, Option<String>);
    let sources: Vec<SourceRow> = sqlx::query_as(
        "SELECT id, kind, name, config, verified_at, verified_by, verify_method FROM project_sources WHERE project_id = ? ORDER BY id",
    )
    .bind(pid)
    .fetch_all(ctx.db)
    .await?;
    let mut subjects: Vec<String> = Vec::new();
    let mut accounts: Vec<String> = Vec::new();
    let mut verified = Vec::new();
    let is_account = |a: &str| reports::is_strkey(a) && a.starts_with('G');
    for (sid, kind, sname, config, vat, vby, vmethod) in &sources {
        let cfg: Value = serde_json::from_str(config).unwrap_or(Value::Null);
        if let Some(s) = subject_of(kind, &cfg) {
            if !subjects.contains(&s) {
                subjects.push(s);
            }
        }
        for k in ["account", "receiving_account"] {
            if let Some(a) = cfg[k].as_str().map(|a| a.trim().to_ascii_uppercase()).filter(|a| is_account(a)) {
                if !accounts.contains(&a) {
                    accounts.push(a);
                }
            }
        }
        if let Some(at) = vat {
            verified.push(VerifiedSource {
                source_id: *sid,
                name: sname.clone(),
                kind: kind.clone(),
                verified_at: *at,
                verified_by: vby.clone(),
                method: vmethod.clone(),
            });
        }
    }
    for a in extra_accounts {
        let a = a.trim().to_ascii_uppercase();
        if !is_account(&a) {
            return Err(bad(format!("'{a}' is not a Stellar account (G...)")));
        }
        if !accounts.contains(&a) {
            accounts.push(a);
        }
    }
    if accounts.len() > 5 {
        return Err(bad("Reconcile at most 5 accounts"));
    }
    let has_chain = !subjects.is_empty();

    let store = ctx.store.reader();
    let periods = period.with_previous(3);
    let (cur_from, cur_to) = period.bounds();

    // Period comparison figures.
    let mut cmp: Vec<Cmp> = Vec::new();
    for p in &periods {
        let (a, b) = p.bounds();
        let chain = onchain(store, &subjects, &p.from, &p.to).await?;
        let (events, payments) = recorded_counts(ctx.db, pid, a, b).await?;
        cmp.push(Cmp { period: p.clone(), chain, events, payments });
    }
    let cur = cmp.last().ok_or_else(|| AppError::Internal("no periods".into()))?;
    let prev = cmp.len().checked_sub(2).map(|i| &cmp[i]);

    // Coverage of collected ledgers in the period.
    let first_day: Option<String> = sqlx::query_scalar("SELECT MIN(day) FROM collected_days").fetch_one(store).await?;
    let collected: Vec<(String, i64, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT day, ledgers, first_ledger, last_ledger FROM collected_days WHERE day BETWEEN ? AND ? AND first_ledger IS NOT NULL ORDER BY day",
    )
    .bind(&period.from)
    .bind(&period.to)
    .fetch_all(store)
    .await?;
    let collected_days: HashSet<String> = collected.iter().map(|c| c.0.clone()).collect();
    let ledgers: i64 = collected.iter().map(|c| c.1).sum();
    let from_ledger = collected.iter().filter_map(|c| c.2).min();
    let to_ledger = collected.iter().filter_map(|c| c.3).max();
    let span = match (from_ledger, to_ledger) {
        (Some(a), Some(b)) => b - a + 1,
        _ => 0,
    };
    let coverage_pct = (span > 0).then(|| (ledgers as f64 / span as f64 * 1000.0).round().min(1000.0) / 10.0);
    let gaps: Vec<LedgerGap> = collected
        .windows(2)
        .filter_map(|w| match (w[0].3, w[1].2) {
            (Some(last), Some(next)) if next > last + 1 => Some(LedgerGap { from_ledger: last + 1, to_ledger: next - 1 }),
            _ => None,
        })
        .collect();

    // Daily series.
    let last_day = if period.to.as_str() > today.as_str() { today.clone() } else { period.to.clone() };
    let days = day_list(&period.from, &last_day);
    let mut daily_chain: HashMap<String, (i64, i64, i64)> = HashMap::new();
    if has_chain {
        let sql = format!(
            "SELECT day, COUNT(DISTINCT account), SUM(calls), SUM(failed) FROM activity_daily
             WHERE subject IN ({}) AND day BETWEEN ? AND ? GROUP BY day",
            placeholders(subjects.len())
        );
        let mut q = sqlx::query_as::<_, (String, i64, i64, i64)>(sqlx::AssertSqlSafe(sql));
        for s in &subjects {
            q = q.bind(s);
        }
        for (d, a, c, f) in q.bind(&period.from).bind(&period.to).fetch_all(store).await? {
            daily_chain.insert(d, (a, c, f));
        }
    }
    let mut daily_events: HashMap<String, (i64, i64)> = sqlx::query_as::<_, (String, i64)>(
        "SELECT date(occurred_at, 'unixepoch'), COUNT(*) FROM app_events WHERE project_id = ? AND occurred_at >= ? AND occurred_at < ? GROUP BY 1",
    )
    .bind(pid)
    .bind(cur_from)
    .bind(cur_to)
    .fetch_all(ctx.db)
    .await?
    .into_iter()
    .map(|(d, e)| (d, (e, 0)))
    .collect();
    // Recorded payments per day: one per order, on the day it was first recorded.
    let recorded = recorded_payments(ctx.db, pid, cur_from, cur_to).await?;
    for r in &recorded {
        daily_events.entry(day_of(r.at)).or_default().1 += 1;
    }

    // New accounts: first seen in all collected data during the period.
    let new_accounts: i64 = if has_chain {
        let sql = format!(
            "SELECT COUNT(*) FROM (SELECT account, MIN(day) AS f FROM activity_daily WHERE subject IN ({}) GROUP BY account)
             WHERE f BETWEEN ? AND ?",
            placeholders(subjects.len())
        );
        let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
        for s in &subjects {
            q = q.bind(s);
        }
        q.bind(&period.from).bind(&period.to).fetch_one(store).await?
    } else {
        0
    };

    // Reconciliation.
    let since = reporting_start(ctx.db, pid).await?;
    let mut notes: Vec<String> = Vec::new();
    let mut fetched = reconcile::Fetched::default();
    if ctx.online && (!accounts.is_empty() || recorded.iter().any(|r| r.tx_hash.is_some())) {
        match reconcile::fetch_settled(ctx.stellar, &accounts, &recorded, cur_from, cur_to).await {
            Ok(f) => fetched = f,
            Err(_) => notes.push(
                "Horizon could not be reached, so settlement was not checked: every recorded payment shows as missing.".into(),
            ),
        }
    } else if !ctx.online && !recorded.is_empty() {
        notes.push("Settlement was not checked on the network for this report.".into());
    }
    let rec = (!recorded.is_empty() || !fetched.settled.is_empty())
        .then(|| reconcile::reconcile(&recorded, &fetched.settled, &ctx.stellar.network, since));
    let before_reporting = rec.as_ref().map(|r| r.before_reporting).unwrap_or(0);
    if let Some(r) = rec.as_ref().filter(|r| r.before_reporting > 0) {
        notes.push(format!(
            "{} payments received before the project started reporting ({}) are not counted as unrecorded.",
            r.before_reporting,
            r.reporting_started_at.clone().unwrap_or_default()
        ));
    }

    let mut sections = vec![
        comparison_section(&cmp, period, has_chain),
        trends_section(period, &days, &daily_chain, &collected_days, &daily_events, has_chain, new_accounts, cur.payments),
        funnel(ctx.db, store, pid, cur_from, cur_to, &subjects, &period.to, rec.as_ref()).await?,
        retention(store, &subjects, period, &last_day).await?,
        ecosystem(ctx.store, &subjects, period).await?,
    ];
    sections.push(match &rec {
        Some(r) => Section {
            id: "reconciliation".into(),
            title: "Recorded vs settled".into(),
            narrative: r.narrative.clone(),
            chart: Some(r.waterfall.clone()),
            charts: vec![],
            empty: false,
        },
        None => Section {
            id: "reconciliation".into(),
            title: "Recorded vs settled".into(),
            narrative: "No payments were recorded by your backend in this period and none settled to the project's accounts, so there is nothing to reconcile.".into(),
            chart: None,
            charts: vec![],
            empty: true,
        },
    });

    // Every chart must pass the grammar before the report exists.
    for s in &sections {
        for c in s.chart.iter().chain(s.charts.iter()) {
            if let Err(e) = chart_grammar::validate(c) {
                return Err(AppError::Internal(format!(
                    "chart \"{}\" in section {} breaks the chart grammar: {}",
                    c.title(),
                    s.id,
                    e.join("; ")
                )));
            }
        }
    }

    // Cover: three headline numbers.
    let change_label = prev.map(|p| format!("vs {}", p.period.label));
    let headline = |key: &str, label: &str, value: Option<f64>, unit: &str, format: ValueFormat, previous: Option<f64>, up: bool, source: Origin| Headline {
        key: key.into(),
        label: label.into(),
        value,
        unit: Some(unit.into()),
        format,
        previous,
        change_pct: value.and_then(|v| change_pct(v, previous)),
        change_label: previous.and(change_label.clone()),
        up_is_good: up,
        source,
    };
    let mut headlines = if has_chain {
        vec![
            headline("active_accounts", "Active accounts", Some(cur.chain.active as f64), "accounts", ValueFormat::Number, prev.map(|p| p.chain.active as f64), true, Origin::Onchain),
            headline("transactions", "Transactions", Some(cur.chain.calls as f64), "transactions", ValueFormat::Number, prev.map(|p| p.chain.calls as f64), true, Origin::Onchain),
        ]
    } else {
        vec![
            headline("events", "App events recorded", Some(cur.events as f64), "events", ValueFormat::Number, prev.map(|p| p.events as f64), true, Origin::Backend),
            headline("payments_recorded", "Payments recorded", Some(cur.payments as f64), "payments", ValueFormat::Number, prev.map(|p| p.payments as f64), true, Origin::Backend),
        ]
    };
    headlines.push(match rec.as_ref().and_then(|r| r.settled_pct) {
        Some(p) => headline("settled_pct", "Recorded payments settled", Some(p), "%", ValueFormat::Percent, None, true, Origin::Computed),
        None => headline("new_accounts", "New accounts", has_chain.then_some(new_accounts as f64), "accounts", ValueFormat::Number, None, true, Origin::Onchain),
    });

    let period_complete = period.to < today;
    if !period_complete {
        notes.push(format!("{} is still running: figures cover {} to {}.", period.label, period.from, last_day));
    }
    if fetched.truncated {
        notes.push("An account had more payments than BlocRA reads per report; the unrecorded list may be incomplete.".into());
    }
    if fetched.lookups_skipped > 0 {
        notes.push(format!("{} recorded transaction hashes were not looked up (limit reached).", fetched.lookups_skipped));
    }
    let caption = match coverage_pct {
        Some(p) => format!(
            "BlocRA holds ledgers for {} of the {} days so far ({p}% of ledgers in that span).",
            collected.len(),
            days.len()
        ),
        None if !has_chain && rec.is_some() => format!(
            "No contract or asset is connected; recorded payments are checked live against {} Horizon.",
            ctx.stellar.network
        ),
        None if !has_chain => "No contract or asset is connected, so this report has no ledger figures.".into(),
        None => "BlocRA holds no ledgers for this period; on-chain figures are empty.".into(),
    };
    let testnet = ctx.stellar.network == "testnet";

    Ok(ProofReport {
        version: 1,
        kind: "proof_report".into(),
        method_version: METHOD_VERSION.into(),
        chain: "stellar".into(),
        network: ctx.stellar.network.clone(),
        generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        title: format!("{name} · {}", period.label),
        demo: testnet,
        subject: ReportSubject { kind: "project".into(), id: format!("project:{pid}"), label: name.clone() },
        project: ReportProject { id: pid, name, description, logo_url, github_repo, subjects, accounts },
        period: PeriodInfo {
            kind: period.kind.clone(),
            label: period.label.clone(),
            from: period.from.clone(),
            to: period.to.clone(),
            days: period.days(),
            compared: periods.iter().map(|p| p.label.clone()).collect(),
        },
        previous_period: prev.map(|p| period_ref(&p.period)),
        cover: Cover {
            headlines,
            owner_verified: !verified.is_empty(),
            owner_verified_by: verified.first().and_then(|v| v.verified_by.clone()),
            verified_sources: verified,
            verification: Verification {
                status: if ctx.signer.is_some() { "signed" } else { "unsigned" }.into(),
                signer: ctx.signer.clone(),
                method_version: METHOD_VERSION.into(),
            },
        },
        sections,
        reconciliation: rec,
        methodology: methodology(notes, testnet),
        coverage: Coverage {
            pct: coverage_pct,
            from_ledger,
            to_ledger,
            caption,
            gaps,
            collection_started: first_day,
            days_in_period: period.days(),
            days_collected: collected.len() as i64,
            ledgers_collected: ledgers,
            period_complete,
            events_received: cur.events,
            payments_recorded: cur.payments,
            reconciliation_truncated: fetched.truncated,
            hash_lookups_skipped: fetched.lookups_skipped,
            reporting_started_at: since.and_then(|t| chrono::DateTime::from_timestamp(t, 0)).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            settlements_before_reporting: before_reporting,
        },
    })
}

fn comparison_section(cmp: &[Cmp], period: &CalendarPeriod, has_chain: bool) -> Section {
    let metric = |label: &str, f: &dyn Fn(&Cmp) -> Option<f64>, format: ValueFormat, unit: Option<&str>, up: bool| Metric {
        label: label.into(),
        values: cmp.iter().map(f).collect(),
        format: Some(format),
        unit: unit.map(str::to_string),
        up_is_good: Some(up),
    };
    let mut metrics = Vec::new();
    if has_chain {
        metrics.push(metric("Active accounts", &|c| Some(c.chain.active as f64), ValueFormat::Number, Some("accounts"), true));
        metrics.push(metric("Transactions", &|c| Some(c.chain.calls as f64), ValueFormat::Number, Some("transactions"), true));
        metrics.push(metric("Failed transactions", &|c| pct(c.chain.failed as f64, c.chain.calls as f64), ValueFormat::Percent, Some("%"), false));
    }
    metrics.push(metric("App events recorded", &|c| Some(c.events as f64), ValueFormat::Number, Some("events"), true));
    metrics.push(metric("Payments recorded", &|c| Some(c.payments as f64), ValueFormat::Number, Some("payments"), true));

    let cur = &cmp[cmp.len() - 1];
    let mut narrative = Vec::new();
    if let Some(p) = cmp.len().checked_sub(2).map(|i| &cmp[i]) {
        if has_chain {
            narrative.push(match change_pct(cur.chain.active as f64, Some(p.chain.active as f64)) {
                Some(ch) => format!(
                    "Active accounts {} {}% in {} ({} → {}).",
                    if ch >= 0.0 { "rose" } else { "fell" },
                    fmt_n(ch.abs()),
                    period.label,
                    fmt_n(p.chain.active as f64),
                    fmt_n(cur.chain.active as f64)
                ),
                None => format!("{} in {}; none in {}.", plural(cur.chain.active, "active account", "active accounts"), period.label, p.period.label),
            });
        }
        narrative.push(format!(
            "Your backend recorded {} in {} ({} in {}).",
            plural(cur.events, "event", "events"),
            period.label,
            fmt_n(p.events as f64),
            p.period.label
        ));
    }
    let empty = cmp.iter().all(|c| c.chain.active == 0 && c.events == 0);
    Section {
        id: "comparison".into(),
        title: "Period comparison".into(),
        narrative: narrative.join(" "),
        chart: (!empty).then(|| {
            ChartSpec::Comparison(ComparisonChart {
                title: format!("{} and the periods before", period.label),
                description: None,
                unit: None,
                format: None,
                note: Some("On-chain: the project's contracts and assets. App events: what your backend sent to BlocRA.".into()),
                periods: cmp.iter().map(|c| c.period.label.clone()).collect(),
                metrics,
            })
        }),
        charts: vec![],
        empty,
    }
}

#[allow(clippy::too_many_arguments)]
fn trends_section(
    period: &CalendarPeriod,
    days: &[String],
    daily_chain: &HashMap<String, (i64, i64, i64)>,
    collected_days: &HashSet<String>,
    daily_events: &HashMap<String, (i64, i64)>,
    has_chain: bool,
    new_accounts: i64,
    payments: i64,
) -> Section {
    let mut panels = Vec::new();
    let panel = |title: &str, field: &str, unit: &str| Panel { title: title.into(), field: field.into(), format: Some(ValueFormat::Number), unit: Some(unit.into()) };
    let chain_shown = has_chain && !daily_chain.is_empty();
    if chain_shown {
        panels.push(panel("Active accounts", "active_accounts", "accounts"));
        panels.push(panel("Transactions", "transactions", "transactions"));
        panels.push(panel("Failed transactions", "failed", "transactions"));
    }
    if !daily_events.is_empty() {
        panels.push(panel("App events recorded", "events", "events"));
        if payments > 0 {
            panels.push(panel("Payments recorded", "payments", "payments"));
        }
    }
    let data: Vec<Map<String, Value>> = days
        .iter()
        .map(|d| {
            let mut row = Map::new();
            row.insert("day".into(), json!(d));
            // Days without collected ledgers are gaps (null), not zeros.
            let known = collected_days.contains(d) || daily_chain.contains_key(d);
            let c = daily_chain.get(d).copied().unwrap_or_default();
            let v = |x: i64| if known { json!(x) } else { Value::Null };
            for p in &panels {
                let val = match p.field.as_str() {
                    "active_accounts" => v(c.0),
                    "transactions" => v(c.1),
                    "failed" => v(c.2),
                    "events" => json!(daily_events.get(d).map(|e| e.0).unwrap_or(0)),
                    _ => json!(daily_events.get(d).map(|e| e.1).unwrap_or(0)),
                };
                row.insert(p.field.clone(), val);
            }
            row
        })
        .collect();
    let mut narrative = Vec::new();
    if let Some((d, (a, _, _))) = daily_chain.iter().max_by(|x, y| x.1 .0.cmp(&y.1 .0).then(y.0.cmp(x.0))) {
        narrative.push(format!("The busiest day on-chain was {d}, with {}.", plural(*a, "active account", "active accounts")));
    }
    if has_chain {
        narrative.push(format!("{} used the project for the first time in {}.", plural(new_accounts, "account", "accounts"), period.label));
    }
    if panels.is_empty() {
        narrative.push("No daily activity was recorded in this period.".into());
    }
    let empty = panels.is_empty();
    Section {
        id: "trends".into(),
        title: "Daily trends".into(),
        narrative: narrative.join(" "),
        chart: (!empty).then(|| {
            ChartSpec::SmallMultiples(SmallMultiplesChart {
                title: "Per UTC day".into(),
                description: Some(format!("{} to {}", period.from, days.last().cloned().unwrap_or_default())),
                unit: None,
                format: None,
                note: Some("Gaps are days without collected ledgers.".into()),
                x: XAxis { field: "day".into(), kind: AxisType::Time },
                panels,
                data,
            })
        }),
        charts: vec![],
        empty,
    }
}

/// Payment-like app events (a tx hash or amount) in [from, to).
async fn payment_events(db: &SqlitePool, project: i64, from: i64, to: i64) -> Result<Vec<reconcile::AppEvent>, AppError> {
    type Row = (i64, String, String, i64, Option<String>, Option<String>, Option<String>, Option<String>, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, name, idempotency_key, occurred_at, account, tx_hash, amount, asset, properties FROM app_events
         WHERE project_id = ? AND occurred_at >= ? AND occurred_at < ? AND (tx_hash IS NOT NULL OR amount IS NOT NULL)
         ORDER BY occurred_at, id LIMIT 20000",
    )
    .bind(project)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, idempotency_key, at, account, tx_hash, amount, asset, props)| reconcile::AppEvent {
            id,
            name,
            idempotency_key,
            at,
            account,
            tx_hash,
            amount,
            asset,
            properties: serde_json::from_str(&props).unwrap_or(Value::Null),
        })
        .collect())
}

/// Recorded payments in [from, to): one per order (see reconcile::group_events).
async fn recorded_payments(db: &SqlitePool, project: i64, from: i64, to: i64) -> Result<Vec<Recorded>, AppError> {
    Ok(reconcile::group_events(&payment_events(db, project, from, to).await?))
}

/// When the project started reporting: its first app event or its first
/// source, whichever is earlier.
async fn reporting_start(db: &SqlitePool, project: i64) -> Result<Option<i64>, AppError> {
    let (e, s): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT (SELECT MIN(occurred_at) FROM app_events WHERE project_id = ?), (SELECT MIN(created_at) FROM project_sources WHERE project_id = ?)",
    )
    .bind(project)
    .bind(project)
    .fetch_one(db)
    .await?;
    Ok(match (e, s) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    })
}

/// Sign-ups → wallet connected → first on-chain transaction, as a cohort
/// of the users who signed up in the period.
#[allow(clippy::too_many_arguments)]
async fn funnel(
    db: &SqlitePool,
    store: &SqlitePool,
    project: i64,
    from: i64,
    to: i64,
    subjects: &[String],
    last_day: &str,
    rec: Option<&Reconciliation>,
) -> Result<Section, AppError> {
    let names: Vec<&str> = SIGNUP_EVENTS.iter().chain(WALLET_EVENTS).copied().collect();
    let sql = format!(
        "SELECT name, account, properties, idempotency_key FROM app_events
         WHERE project_id = ? AND occurred_at >= ? AND occurred_at < ? AND lower(name) IN ({}) LIMIT 50000",
        placeholders(names.len())
    );
    let mut q = sqlx::query_as::<_, (String, Option<String>, String, String)>(sqlx::AssertSqlSafe(sql)).bind(project).bind(from).bind(to);
    for n in &names {
        q = q.bind(*n);
    }
    let rows = q.fetch_all(db).await?;
    let user_key = |props: &Value| -> Option<String> {
        match &props["user_id"] {
            Value::String(s) if !s.is_empty() => Some(format!("u:{s}")),
            Value::Number(n) => Some(format!("u:{n}")),
            _ => None,
        }
    };
    let mut signups: HashSet<String> = HashSet::new();
    let mut wallet_of: HashMap<String, String> = HashMap::new();
    for (name, account, props, idem) in &rows {
        let props: Value = serde_json::from_str(props).unwrap_or(Value::Null);
        let account = account
            .clone()
            .or_else(|| props["account"].as_str().map(str::to_string))
            .or_else(|| props["wallet"].as_str().map(str::to_string))
            .map(|a| a.trim().to_ascii_uppercase());
        let key = user_key(&props).or_else(|| account.as_ref().map(|a| format!("a:{a}")));
        if SIGNUP_EVENTS.contains(&name.to_ascii_lowercase().as_str()) {
            signups.insert(key.unwrap_or_else(|| format!("e:{idem}")));
        } else if let (Some(k), Some(a)) = (key, account) {
            wallet_of.insert(k, a.clone());
            wallet_of.insert(format!("a:{a}"), a);
        }
    }
    let connected: Vec<String> = signups.iter().filter_map(|k| wallet_of.get(k).cloned()).collect::<HashSet<_>>().into_iter().collect();
    let mut transacted: HashSet<String> = HashSet::new();
    if let Some(r) = rec {
        for it in r.records.iter().filter(|x| x.bucket == "matched" || x.bucket == "underpaid") {
            if let Some(a) = &it.account {
                transacted.insert(a.to_ascii_uppercase());
            }
        }
    }
    if !subjects.is_empty() {
        for chunk in connected.chunks(400) {
            let sql = format!(
                "SELECT DISTINCT account FROM activity_daily WHERE subject IN ({}) AND day <= ? AND account IN ({})",
                placeholders(subjects.len()),
                placeholders(chunk.len())
            );
            let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
            for s in subjects {
                q = q.bind(s);
            }
            q = q.bind(last_day);
            for a in chunk {
                q = q.bind(a);
            }
            transacted.extend(q.fetch_all(store).await?);
        }
    }
    let (s1, s2) = (signups.len() as i64, connected.len() as i64);
    let s3 = connected.iter().filter(|a| transacted.contains(*a)).count() as i64;
    let title = "From sign-up to first transaction".to_string();
    if s1 == 0 {
        return Ok(Section {
            id: "funnel".into(),
            title,
            narrative: format!(
                "No sign-up events were recorded in this period. Send {} and {} events to see this funnel.",
                SIGNUP_EVENTS[0], WALLET_EVENTS[0]
            ),
            chart: None,
            charts: vec![],
            empty: true,
        });
    }
    let step = |label: &str, value: i64, source: Origin| FunnelStep { label: label.into(), value: value as f64, source: Some(source) };
    Ok(Section {
        id: "funnel".into(),
        title,
        narrative: format!(
            "{} signed up; {} connected a wallet ({}%) and {} made an on-chain transaction ({}% of sign-ups).",
            plural(s1, "user", "users"),
            fmt_n(s2 as f64),
            fmt_n(pct(s2 as f64, s1 as f64).unwrap_or(0.0)),
            fmt_n(s3 as f64),
            fmt_n(pct(s3 as f64, s1 as f64).unwrap_or(0.0))
        ),
        chart: Some(ChartSpec::Funnel(FunnelChart {
            title: "Sign-up to first on-chain transaction".into(),
            description: Some("Users who signed up in the period".into()),
            unit: Some("users".into()),
            format: Some(ValueFormat::Number),
            note: Some("Sign-ups and wallets from your backend's events; transactions from the network.".into()),
            steps: vec![
                step("Signed up", s1, Origin::Backend),
                step("Connected a wallet", s2, Origin::Backend),
                step("First on-chain transaction", s3, Origin::Onchain),
            ],
        })),
        charts: vec![],
        empty: false,
    })
}

/// Weekly (or, for periods over 92 days, monthly) cohorts of accounts
/// first seen in the period, and the share active in each later bucket.
async fn retention(store: &SqlitePool, subjects: &[String], period: &CalendarPeriod, last_day: &str) -> Result<Section, AppError> {
    let monthly = period.days() > 92;
    let unit = if monthly { "month" } else { "week" };
    let empty = |msg: String| Section { id: "retention".into(), title: "Retention".into(), narrative: msg, chart: None, charts: vec![], empty: true };
    if subjects.is_empty() {
        return Ok(empty("Retention needs a connected contract or asset.".into()));
    }
    let bucket = |col: &str| {
        if monthly {
            format!("substr({col}, 1, 7) || '-01'")
        } else {
            format!("date({col}, '-6 days', 'weekday 1')")
        }
    };
    let ph = placeholders(subjects.len());
    let sql = format!(
        "WITH firsts AS (SELECT account, MIN(day) AS f FROM activity_daily WHERE subject IN ({ph}) GROUP BY account),
              acts AS (SELECT DISTINCT account, {b} AS b FROM activity_daily WHERE subject IN ({ph}) AND day BETWEEN ? AND ?)
         SELECT {c} AS cohort, acts.b, COUNT(*) FROM acts JOIN firsts USING (account)
         WHERE firsts.f BETWEEN ? AND ? GROUP BY cohort, acts.b ORDER BY cohort, acts.b",
        b = bucket("day"),
        c = bucket("firsts.f"),
    );
    let mut q = sqlx::query_as::<_, (String, String, i64)>(sqlx::AssertSqlSafe(sql));
    for s in subjects.iter().chain(subjects) {
        q = q.bind(s);
    }
    let rows = q.bind(&period.from).bind(&period.to).bind(&period.from).bind(&period.to).fetch_all(store).await?;
    let p = |d: &str| NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap_or_default();
    let offset = |c: NaiveDate, d: NaiveDate| {
        if monthly {
            (d.year() - c.year()) as i64 * 12 + d.month() as i64 - c.month() as i64
        } else {
            (d - c).num_days().div_euclid(7)
        }
    };
    let mut cohorts: BTreeMap<String, (i64, BTreeMap<i64, i64>)> = BTreeMap::new();
    for (cohort, b, n) in rows {
        let off = offset(p(&cohort), p(&b));
        let e = cohorts.entry(cohort).or_default();
        if off == 0 {
            e.0 = n;
        }
        if off >= 0 {
            e.1.insert(off, n);
        }
    }
    cohorts.retain(|_, c| c.0 > 0);
    if cohorts.is_empty() {
        return Ok(empty(format!("No accounts were first seen in {}.", period.label)));
    }
    let last = p(last_day);
    // Each cohort reaches as many buckets as the period has left after it.
    let reach: Vec<i64> = cohorts.keys().map(|c| offset(p(c), last)).collect();
    let width = reach.iter().copied().max().unwrap_or(0).max(0) + 1;
    let values: Vec<Vec<Option<f64>>> = cohorts
        .values()
        .zip(&reach)
        .map(|((size, cells), r)| {
            (0..width)
                .map(|o| (o <= *r).then(|| ((*cells.get(&o).unwrap_or(&0) as f64 / *size as f64) * 1000.0).round().min(1000.0) / 1000.0))
                .collect()
        })
        .collect();
    let next: Vec<f64> = values.iter().filter_map(|r| r.get(1).copied().flatten()).collect();
    let mut narrative = format!("{} {unit}ly cohorts of new accounts.", cohorts.len());
    if !next.is_empty() {
        narrative.push_str(&format!(
            " On average {}% of new accounts came back the {unit} after their first.",
            fmt_n((next.iter().sum::<f64>() / next.len() as f64 * 1000.0).round() / 10.0)
        ));
    }
    let label = if monthly { "Month" } else { "Week" };
    Ok(Section {
        id: "retention".into(),
        title: "Retention".into(),
        narrative,
        chart: Some(ChartSpec::Heatmap(HeatmapChart {
            title: format!("Share of new accounts active, by {unit} since first use"),
            description: Some(format!("Cohorts by first {unit}, {}", period.label)),
            unit: Some("%".into()),
            format: Some(ValueFormat::Percent),
            note: Some(format!("Rows: the {unit} accounts were first seen. Blank: not reached yet.")),
            row_totals: Some(cohorts.values().map(|c| c.0 as f64).collect()),
            rows: cohorts.keys().cloned().collect(),
            columns: (0..width).map(|o| format!("{label} {o}")).collect(),
            values,
        })),
        charts: vec![],
        empty: false,
    })
}

/// Rank of each subject (up to 3) by active accounts among all subjects of
/// its kind in the period, with the leaders from the traction report logic.
async fn ecosystem(store: &Analytics, subjects: &[String], period: &CalendarPeriod) -> Result<Section, AppError> {
    let db = store.reader();
    let mut charts = Vec::new();
    let mut narrative = Vec::new();
    for s in subjects.iter().take(3) {
        let kind = subject_kind(s);
        let (of, active): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(CASE WHEN subject = ? THEN a END) FROM
               (SELECT subject, COUNT(DISTINCT account) AS a FROM activity_daily WHERE kind = ? AND day BETWEEN ? AND ? GROUP BY subject)",
        )
        .bind(s)
        .bind(kind)
        .bind(&period.from)
        .bind(&period.to)
        .fetch_one(db)
        .await?;
        let Some(active) = active else { continue };
        let position: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) + 1 FROM (SELECT subject, COUNT(DISTINCT account) AS a FROM activity_daily
             WHERE kind = ? AND day BETWEEN ? AND ? GROUP BY subject) WHERE a > ?",
        )
        .bind(kind)
        .bind(&period.from)
        .bind(&period.to)
        .bind(active)
        .fetch_one(db)
        .await?;
        let span = ReportPeriod::Span { from: period.from.clone(), to: period.to.clone(), label: period.label.clone() };
        let leaders = reports::top_subjects(store, kind, &span, 10).await.unwrap_or_default();
        let mut items: Vec<RankItem> = leaders
            .iter()
            .map(|l| RankItem {
                label: l["label"].as_str().unwrap_or_default().to_string(),
                value: l["active_accounts"].as_f64().unwrap_or(0.0),
                highlight: Some(l["id"].as_str() == Some(s.as_str())),
            })
            .collect();
        if !leaders.iter().any(|l| l["id"].as_str() == Some(s.as_str())) {
            items.push(RankItem { label: format!("This project (#{position})"), value: active as f64, highlight: Some(true) });
        }
        narrative.push(format!(
            "{s} ranked #{position} of {of} {kind}s by active accounts in {} (top {}%).",
            period.label,
            ((position as f64 / of.max(1) as f64) * 100.0).ceil().max(1.0) as i64
        ));
        charts.push(ChartSpec::Rank(RankChart {
            title: format!("Rank among {kind}s by active accounts"),
            description: Some(s.clone()),
            unit: Some("accounts".into()),
            format: Some(ValueFormat::Number),
            note: Some(format!("Every {kind} active on the network in {}.", period.label)),
            position,
            of,
            items,
        }));
    }
    if subjects.is_empty() {
        narrative.push("No contract or asset is connected to this project, so there is no ecosystem rank.".into());
    } else if charts.is_empty() {
        narrative.push(format!("The project's contracts and assets had no collected activity in {}.", period.label));
    }
    let mut charts = charts.into_iter();
    let chart = charts.next();
    Ok(Section {
        id: "ecosystem".into(),
        title: "Ecosystem rank".into(),
        narrative: narrative.join(" "),
        empty: chart.is_none(),
        chart,
        charts: charts.collect(),
    })
}

pub fn methodology(notes: Vec<String>, testnet: bool) -> Methodology {
    let mut notes = notes;
    if testnet {
        notes.insert(0, "Testnet data: this report shows test activity, not real money.".into());
    }
    Methodology {
        counted: vec![
            "Periods are UTC calendar quarters, months or years (or the dates given); changes compare with the period just before.".into(),
            "On-chain: every Stellar ledger BlocRA collects from Horizon, for the contracts and assets connected to the project. An account is active on a day when it signed or sent a call or payment for one of them.".into(),
            "App events: what the project's backend sent to BlocRA (SDK or API), by the time they occurred. An event with a transaction hash or amount is a recorded payment.".into(),
            "Recorded payments are counted per order: events sharing an order_id (or payment_id, invoice_id, or the order in the idempotency key), such as order_created then payment_settled, are one payment.".into(),
            "Reconciliation matches each recorded payment to the network by transaction hash, then memo, then account and amount within a day; one transaction matches one record. A payment that settled for a different amount than owed (expected_amount, or the order amount) is underpaid.".into(),
            format!("The funnel follows users who signed up in the period ({}), connected a wallet ({}) and transacted on-chain, joined by user_id or account.", SIGNUP_EVENTS.join(", "), WALLET_EVENTS.join(", ")),
            "Retention groups accounts by the week (month, for periods over 92 days) they were first seen in all collected data.".into(),
            "Ecosystem rank compares active accounts with every contract or asset of the same kind active in the period.".into(),
        ],
        excluded: vec![
            "App events outside the period, and on-chain activity of contracts or assets not connected to the project.".into(),
            "Payments received before the project started reporting (its first app event or source): they are listed in coverage, not as unrecorded.".into(),
            "Days without collected ledgers: they are gaps, not zeros.".into(),
        ],
        unknown: vec![
            "Users who never connect a wallet can't be seen on-chain.".into(),
            "Unrecorded payments are only found among payments received by the project's accounts; contract calls are matched by transaction hash.".into(),
            "Ledgers BlocRA did not collect (see coverage).".into(),
        ],
        notes: {
            notes.push("Narrative sentences are fixed templates filled with the figures above; nothing is estimated or written by AI.".into());
            notes
        },
        method_version: METHOD_VERSION.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_from_sources() {
        assert_eq!(subject_of("stellar_contract", &json!({"contract_id": " cabc "})).as_deref(), Some("CABC"));
        assert_eq!(subject_of("stellar_asset", &json!({"code": "xlm"})).as_deref(), Some("XLM"));
        assert_eq!(subject_of("rest", &json!({"url": "x"})), None);
        assert_eq!(subject_of("stellar_contract", &json!({})), None);
    }

    #[test]
    fn numbers_read_well() {
        assert_eq!(fmt_n(1234567.0), "1,234,567");
        assert_eq!(fmt_n(-1200.0), "-1,200");
        assert_eq!(fmt_n(12.34), "12.3");
        assert_eq!(plural(1, "user", "users"), "1 user");
        assert_eq!(change_pct(150.0, Some(100.0)), Some(50.0));
        assert_eq!(change_pct(1.0, Some(0.0)), None);
        assert_eq!(day_list("2026-02-27", "2026-03-01"), ["2026-02-27", "2026-02-28", "2026-03-01"]);
    }
}
