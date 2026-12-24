//! Agent payments (x402 and MPP) read from the collected ledgers, with the
//! facilitator registry and signed daily snapshots.

use actix_web::{web, HttpResponse};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use crate::errors::AppError;
use crate::services::agent_payments::{self as ap, Coverage, Figures, Payment, PaymentFilter, METHOD};
use crate::services::analytics::{day_of, now, Analytics};
use crate::services::facilitators::{self, Evidence, MppRegistry};
use crate::services::snapshots::{self, Snapshot};

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/agent-payments")
            .route("/summary", web::get().to(summary))
            .route("/daily", web::get().to(daily))
            .route("/facilitators", web::get().to(facilitators_list))
            .route("/payments", web::get().to(payments))
            .route("/snapshots", web::get().to(snapshots_list))
            .route("/snapshots/{day}/publication", web::post().to(publication)),
    );
}

/// Tables are created by the scanner; make sure they exist when it isn't running.
async fn ready(store: &Analytics) -> Result<&sqlx::SqlitePool, AppError> {
    static DONE: OnceCell<()> = OnceCell::const_new();
    let pool = store.writer();
    DONE.get_or_try_init(|| async {
        ap::ensure_schema(pool).await?;
        snapshots::ensure_schema(pool).await
    })
    .await?;
    Ok(pool)
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct DaysQuery {
    /// Days back from today (UTC), 1 to 365 (default 30).
    days: Option<i64>,
}

fn day_range(days: Option<i64>) -> Result<(String, String), AppError> {
    let days = days.unwrap_or(30);
    if !(1..=365).contains(&days) {
        return Err(AppError::BadRequest("days must be 1 to 365".into()));
    }
    Ok((day_of(now() - (days - 1) * 86_400), day_of(now())))
}

/// Previous window of the same length, for change percentages.
fn previous_range(days: Option<i64>) -> (String, String) {
    let days = days.unwrap_or(30);
    (day_of(now() - (2 * days - 1) * 86_400), day_of(now() - days * 86_400))
}

/// Confirmed payments: x402 plus MPP channel (possible ones never count).
fn confirmed(payments: &[Payment]) -> i64 {
    payments.iter().filter(|p| p.confidence == "confirmed").count() as i64
}

fn pct(now: f64, before: f64) -> Option<f64> {
    (before > 0.0).then(|| ((now - before) / before * 1000.0).round() / 10.0)
}

/// `USDC` from `USDC:G...`; `XLM` stays.
fn asset_code(asset: &Option<String>) -> Option<String> {
    asset.as_deref().map(|a| a.split(':').next().unwrap_or(a).to_string())
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct RegistryInfo {
    pub version: u32,
    pub updated: String,
    pub method: String,
    pub sources: Vec<String>,
    pub mpp: MppRegistry,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Summary {
    pub window_days: i64,
    /// Confirmed payments (x402 and MPP channel), self-payments included;
    /// see `figures` for the split.
    pub payments: i64,
    /// Confirmed organic volume of `volume_token`, in whole units.
    pub volume: f64,
    /// Asset code of `volume_token` (e.g. `USDC`); null when there is no volume.
    pub volume_asset: Option<String>,
    pub volume_token: Option<String>,
    /// Distinct x402 payers and payees.
    pub payers: i64,
    pub payees: i64,
    /// Facilitators with at least one confirmed payment in the window.
    pub facilitators: i64,
    /// Against the previous window of the same length; null when that window
    /// had nothing to compare with.
    pub payments_change_pct: Option<f64>,
    pub volume_change_pct: Option<f64>,
    /// Day of the newest signed snapshot.
    pub last_snapshot: Option<String>,
    pub network: String,
    pub method: String,
    pub from_day: String,
    pub to_day: String,
    /// The ledgers these figures were read from. Nothing outside this range
    /// was read, so it says nothing about activity there.
    pub coverage: Coverage,
    /// The newest ledger read so far.
    pub scanned_through: Option<i64>,
    pub figures: Figures,
    pub registry: RegistryInfo,
    pub notes: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/api/agent-payments/summary",
    tag = "agent-payments",
    params(DaysQuery),
    responses(
        (status = 200, description = "x402 and MPP payment figures over the scanned ledgers, with their coverage", body = Summary),
        (status = 400, description = "Invalid days", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn summary(q: web::Query<DaysQuery>, store: web::Data<Analytics>) -> Result<HttpResponse, AppError> {
    let pool = ready(&store).await?;
    let (from, to) = day_range(q.days)?;
    let (pfrom, pto) = previous_range(q.days);
    let network = facilitators::collected_network();
    let coverage = ap::coverage(pool, network, Some((&from, &to))).await?;
    let list = ap::payments_between(pool, network, &from, &to).await?;
    let before = ap::payments_between(pool, network, &pfrom, &pto).await?;
    let figures = ap::figures(&list);
    let top = ap::top_token(&list);
    let volume = top.as_ref().map(|(t, _)| ap::volume_of(&list, t)).unwrap_or(0.0);
    let volume_before = top.as_ref().map(|(t, _)| ap::volume_of(&before, t)).unwrap_or(0.0);
    let active: std::collections::HashSet<&str> =
        list.iter().filter(|p| p.confidence == "confirmed").filter_map(|p| p.facilitator.as_deref()).collect();
    let last_snapshot = snapshots::list(pool, network, None, 1).await?.pop().map(|s| s.day);
    let mut notes = vec![
        "Possible payments (mpp_channel_possible, mpp_charge_possible) are never counted as confirmed.".to_string(),
        "Payments through facilitators that do not publish their submitting accounts are not attributed.".to_string(),
    ];
    if coverage.ledgers_scanned == 0 {
        notes.push("No ledgers have been scanned in this period yet, so there are no figures for it.".into());
    } else if confirmed(&list) == 0 {
        notes.push("No confirmed agent payments were found in the scanned ledgers.".into());
    }
    let reg = facilitators::registry();
    Ok(HttpResponse::Ok().json(Summary {
        window_days: q.days.unwrap_or(30),
        payments: confirmed(&list),
        volume,
        volume_asset: top.as_ref().and_then(|(_, a)| asset_code(a)),
        volume_token: top.as_ref().map(|(t, _)| t.clone()),
        payers: figures.x402_payers,
        payees: figures.x402_payees,
        facilitators: active.len() as i64,
        payments_change_pct: pct(confirmed(&list) as f64, confirmed(&before) as f64),
        volume_change_pct: pct(volume, volume_before),
        last_snapshot,
        network: network.into(),
        method: METHOD.into(),
        from_day: from,
        to_day: to,
        coverage,
        scanned_through: ap::scanned_through(pool).await?,
        figures,
        registry: RegistryInfo {
            version: reg.version,
            updated: reg.updated.clone(),
            method: reg.method.clone(),
            sources: reg.sources.clone(),
            mpp: reg.mpp.clone(),
        },
        notes,
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct AgentDay {
    /// UTC day, YYYY-MM-DD.
    pub date: String,
    /// Confirmed payments (x402 + MPP channel).
    pub payments: i64,
    /// Confirmed organic volume of the window's main token (summary's
    /// `volume_token`), in whole units.
    pub volume: f64,
    /// Confirmed x402 payments.
    pub x402: i64,
    /// Confirmed MPP channel payments.
    pub mpp: i64,
    pub coverage: Coverage,
    pub figures: Figures,
}

#[utoipa::path(
    get,
    path = "/api/agent-payments/daily",
    tag = "agent-payments",
    params(DaysQuery),
    responses(
        (status = 200, description = "Figures per UTC day, oldest first, each with the ledgers it was read from; only days with scanned ledgers are listed", body = Vec<AgentDay>),
        (status = 400, description = "Invalid days", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn daily(q: web::Query<DaysQuery>, store: web::Data<Analytics>) -> Result<HttpResponse, AppError> {
    let pool = ready(&store).await?;
    let (from, to) = day_range(q.days)?;
    let network = facilitators::collected_network();
    let rows = ap::daily(pool, network, &from, &to).await?;
    let all: Vec<Payment> = rows.iter().flat_map(|r| r.2.iter().cloned()).collect();
    let top = ap::top_token(&all).map(|(t, _)| t);
    let days: Vec<AgentDay> = rows
        .into_iter()
        .map(|(date, coverage, list)| {
            let figures = ap::figures(&list);
            AgentDay {
                date,
                payments: confirmed(&list),
                volume: top.as_deref().map(|t| ap::volume_of(&list, t)).unwrap_or(0.0),
                x402: figures.x402_payments,
                mpp: figures.mpp_channel_payments,
                coverage,
                figures,
            }
        })
        .collect();
    Ok(HttpResponse::Ok().json(days))
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct FacilitatorEntry {
    /// Registry id.
    pub id: String,
    pub name: String,
    /// The first published signer account; null when none is published.
    pub address: Option<String>,
    /// `x402`.
    pub protocol: String,
    /// Confirmed payments it settled in the window.
    pub payments: i64,
    pub self_payments: i64,
    /// Confirmed organic volume of the window's main token, whole units.
    pub volume: f64,
    pub payers: i64,
    /// Whether this server's collected network is the facilitator's.
    pub collected: bool,
    pub operator: String,
    pub network: String,
    pub endpoint: String,
    pub schemes: Vec<String>,
    pub signers: Vec<String>,
    pub signers_unknown: Option<String>,
    pub evidence: Vec<Evidence>,
}

#[utoipa::path(
    get,
    path = "/api/agent-payments/facilitators",
    tag = "agent-payments",
    params(DaysQuery),
    responses(
        (status = 200, description = "Every registry facilitator with its sources and its payments in the window, busiest first", body = Vec<FacilitatorEntry>),
        (status = 400, description = "Invalid days", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn facilitators_list(q: web::Query<DaysQuery>, store: web::Data<Analytics>) -> Result<HttpResponse, AppError> {
    let pool = ready(&store).await?;
    let (from, to) = day_range(q.days)?;
    let network = facilitators::collected_network();
    let list = ap::payments_between(pool, network, &from, &to).await?;
    let top = ap::top_token(&list).map(|(t, _)| t);
    let mut out: Vec<FacilitatorEntry> = facilitators::registry()
        .facilitators
        .iter()
        .map(|f| {
            let mine: Vec<Payment> =
                list.iter().filter(|p| p.confidence == "confirmed" && p.facilitator.as_deref() == Some(f.id.as_str())).cloned().collect();
            let payers: std::collections::HashSet<&str> = mine.iter().map(|p| p.payer.as_str()).collect();
            FacilitatorEntry {
                id: f.id.clone(),
                name: format!("{} ({})", f.name, if f.network == "stellar:pubnet" { "mainnet" } else { "testnet" }),
                address: f.signers.first().cloned(),
                protocol: "x402".into(),
                payments: mine.len() as i64,
                self_payments: mine.iter().filter(|p| p.self_payment).count() as i64,
                volume: top.as_deref().map(|t| ap::volume_of(&mine, t)).unwrap_or(0.0),
                payers: payers.len() as i64,
                collected: f.network == network,
                operator: f.operator.clone(),
                network: f.network.clone(),
                endpoint: f.endpoint.clone(),
                schemes: f.schemes.clone(),
                signers: f.signers.clone(),
                signers_unknown: f.signers_unknown.clone(),
                evidence: f.evidence.clone(),
            }
        })
        .collect();
    out.sort_by(|a, b| b.payments.cmp(&a.payments).then(b.collected.cmp(&a.collected)));
    Ok(HttpResponse::Ok().json(out))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct PaymentsQuery {
    /// `x402`, `mpp_channel` or `mpp_charge`.
    protocol: Option<String>,
    /// `confirmed` or `possible`.
    confidence: Option<String>,
    /// Registry facilitator id.
    facilitator: Option<String>,
    /// `true` for self-payments only, `false` to leave them out.
    self_payment: Option<bool>,
    /// Payments to or from this address.
    address: Option<String>,
    /// Only payments in ledgers before this one (for paging).
    before_ledger: Option<i64>,
    /// 1 to 500 (default 100).
    limit: Option<i64>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Payments {
    pub network: String,
    pub payments: Vec<Payment>,
}

#[utoipa::path(
    get,
    path = "/api/agent-payments/payments",
    tag = "agent-payments",
    params(PaymentsQuery),
    responses(
        (status = 200, description = "Detected payments, newest first", body = Payments),
        (status = 400, description = "Invalid filter", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn payments(q: web::Query<PaymentsQuery>, store: web::Data<Analytics>) -> Result<HttpResponse, AppError> {
    let pool = ready(&store).await?;
    let q = q.into_inner();
    if q.protocol.as_deref().is_some_and(|p| !matches!(p, "x402" | "mpp_channel" | "mpp_charge")) {
        return Err(AppError::BadRequest("protocol must be x402, mpp_channel or mpp_charge".into()));
    }
    if q.confidence.as_deref().is_some_and(|c| !matches!(c, "confirmed" | "possible")) {
        return Err(AppError::BadRequest("confidence must be confirmed or possible".into()));
    }
    let limit = q.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(AppError::BadRequest("limit must be 1 to 500".into()));
    }
    let network = facilitators::collected_network();
    let filter = PaymentFilter {
        protocol: q.protocol,
        confidence: q.confidence,
        facilitator: q.facilitator,
        self_payment: q.self_payment,
        address: q.address,
        before_ledger: q.before_ledger,
        limit,
    };
    let payments = ap::list_payments(pool, network, &filter).await?;
    Ok(HttpResponse::Ok().json(Payments { network: network.into(), payments }))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct SnapshotsQuery {
    /// One day (YYYY-MM-DD).
    day: Option<String>,
    /// 1 to 365 (default 30).
    limit: Option<i64>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct SnapshotEntry {
    /// UTC day the snapshot covers.
    pub date: String,
    /// Confirmed payments that day.
    pub payments: i64,
    /// Confirmed organic volume that day of the day's main token, whole units.
    pub volume: f64,
    /// sha256 of `report_json`, the hash published to the report registry.
    pub sha256: String,
    /// Ed25519 signature over `report_json`, hex.
    pub signature: Option<String>,
    /// Signing key (G...), also at /api/attestation/key.
    pub signer: Option<String>,
    /// Explorer link to the testnet registry publication; null until published.
    pub url: Option<String>,
    #[serde(flatten)]
    pub snapshot: Snapshot,
}

#[utoipa::path(
    get,
    path = "/api/agent-payments/snapshots",
    tag = "agent-payments",
    params(SnapshotsQuery),
    responses(
        (status = 200, description = "Signed daily snapshots, newest first, with their testnet registry publications", body = Vec<SnapshotEntry>),
        (status = 400, description = "Invalid day or limit", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn snapshots_list(q: web::Query<SnapshotsQuery>, store: web::Data<Analytics>) -> Result<HttpResponse, AppError> {
    let pool = ready(&store).await?;
    let limit = q.limit.unwrap_or(30);
    if !(1..=365).contains(&limit) {
        return Err(AppError::BadRequest("limit must be 1 to 365".into()));
    }
    if let Some(d) = &q.day {
        chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").map_err(|_| AppError::BadRequest("day must be YYYY-MM-DD".into()))?;
    }
    let network = facilitators::collected_network();
    let out: Vec<SnapshotEntry> = snapshots::list(pool, network, q.day.as_deref(), limit)
        .await?
        .into_iter()
        .map(|s| {
            let report: serde_json::Value = serde_json::from_str(&s.report_json).unwrap_or_default();
            let f = &report["figures"];
            let n = |k: &str| f[k].as_i64().unwrap_or(0);
            // The day's main token: the volume entry with most payments.
            let volume = f["volume"]
                .as_array()
                .and_then(|v| v.iter().max_by_key(|e| e["payments"].as_i64().unwrap_or(0)))
                .and_then(|e| e["units"].as_str())
                .and_then(|u| u.parse::<f64>().ok())
                .unwrap_or(0.0);
            SnapshotEntry {
                date: s.day.clone(),
                payments: n("x402_payments") + n("mpp_channel_payments"),
                volume,
                sha256: s.payload_sha256.clone(),
                signature: s.attestation["signature"].as_str().map(String::from),
                signer: s.attestation["signer"].as_str().map(String::from),
                url: s.registry_tx_hash.as_ref().map(|h| format!("https://stellar.expert/explorer/testnet/tx/{h}")),
                snapshot: s,
            }
        })
        .collect();
    Ok(HttpResponse::Ok().json(out))
}
#[derive(Deserialize, utoipa::ToSchema)]
pub(crate) struct PublicationBody {
    /// Hash of the transaction that published the snapshot's payload hash
    /// to the report registry.
    tx_hash: String,
}

#[utoipa::path(
    post,
    path = "/api/agent-payments/snapshots/{day}/publication",
    tag = "agent-payments",
    params(("day" = String, Path, description = "Snapshot day (YYYY-MM-DD)")),
    request_body = PublicationBody,
    responses(
        (status = 200, description = "Recorded: the transaction succeeded on the registry network and carries this snapshot's hash", body = Snapshot),
        (status = 400, description = "The transaction does not publish this snapshot, or it is already recorded", body = crate::routes::openapi::Failure),
        (status = 404, description = "No snapshot for that day", body = crate::routes::openapi::Failure),
    )
)]
pub(crate) async fn publication(
    path: web::Path<String>,
    body: web::Json<PublicationBody>,
    store: web::Data<Analytics>,
) -> Result<HttpResponse, AppError> {
    let pool = ready(&store).await?;
    let snap = snapshots::record_publication(pool, facilitators::collected_network(), &path.into_inner(), body.tx_hash.trim()).await?;
    Ok(HttpResponse::Ok().json(snap))
}
