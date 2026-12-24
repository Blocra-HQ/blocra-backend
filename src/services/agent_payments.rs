//! Agent payments (x402 and MPP) found in the collected ledgers.
//!
//! The analytics store keeps raw transactions, operations, contract events
//! and token transfers for a few hours only, so a scanner reads each new
//! range of collected ledgers soon after it is stored, keeps the payments it
//! finds in `agent_payments`, and records which ledgers it read per day in
//! `agent_payment_scan`. Every figure is therefore stated over a known ledger
//! range; a day the scanner did not read shows no coverage, not zero activity.
//!
//! Rules (method `agent-payments/1`):
//! - **x402** (confirmed): a token `transfer` in a successful transaction
//!   submitted by a registry facilitator's signer account, whose `from` is
//!   neither the submitter nor another signer of that network. The payer is
//!   `from`, the account (or smart wallet) that authorized the transfer.
//! - **MPP channel**: a `withdraw` event `{to, amount}` from a contract
//!   whose code hash is a registry one-way-channel hash (confirmed); the same
//!   event shape from a contract with other or unknown code is possible.
//! - **MPP charge** (possible only): a single relayed `transfer` call on a
//!   token, authorized by `from`, submitted by an account that is not a
//!   registry facilitator. It may equally be x402 through an unlisted
//!   facilitator or any sponsored transfer, so it is never counted as
//!   confirmed. Push-mode charges look like ordinary transfers and are not
//!   counted at all.
//! - **Self-payment**: payer and payee are the same address. Counted apart
//!   from organic payments.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sqlx::SqlitePool;

use crate::services::facilitators::Registry;
use crate::services::soroban_rpc::SorobanRpc;

pub const METHOD: &str = "agent-payments/1";
/// Ledgers read per scan step.
const CHUNK: i64 = 1_000;
/// Ledgers left unread behind the newest stored one, in case the collector
/// is still writing them.
const LAG: i64 = 2;
/// Code-hash lookups per scan step, to keep RPC use small.
const WASM_LOOKUPS: usize = 40;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS agent_payments (
    id TEXT PRIMARY KEY,
    network TEXT NOT NULL,
    block_number INTEGER NOT NULL,
    timestamp INTEGER NOT NULL,
    day TEXT NOT NULL,
    tx_hash TEXT NOT NULL,
    protocol TEXT NOT NULL,
    confidence TEXT NOT NULL,
    facilitator TEXT,
    submitter TEXT,
    payer TEXT NOT NULL,
    payee TEXT NOT NULL,
    token TEXT NOT NULL,
    asset TEXT,
    amount TEXT NOT NULL,
    self_payment INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_payments_by_day ON agent_payments (day, protocol, confidence);
CREATE INDEX IF NOT EXISTS agent_payments_by_block ON agent_payments (block_number);
CREATE TABLE IF NOT EXISTS agent_payment_scan (
    day TEXT PRIMARY KEY,
    first_ledger INTEGER NOT NULL,
    last_ledger INTEGER NOT NULL,
    ledgers INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS agent_payment_state (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS contract_wasm (contract TEXT PRIMARY KEY, wasm_hash TEXT, checked_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS token_transfers_by_tx ON token_transfers (tx_hash);
CREATE INDEX IF NOT EXISTS events_by_block ON events (chain, block_number);
"#;

pub async fn ensure_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(SCHEMA).execute(pool).await.map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct Payment {
    /// Id of the token-transfer or channel event it was read from.
    pub id: String,
    pub block_number: i64,
    pub timestamp: i64,
    pub day: String,
    pub tx_hash: String,
    /// `x402`, `mpp_channel` or `mpp_charge`.
    pub protocol: String,
    /// `confirmed` or `possible`; only confirmed payments are counted as such.
    pub confidence: String,
    /// Registry id of the facilitator (x402 only).
    pub facilitator: Option<String>,
    /// The account that submitted the transaction.
    pub submitter: Option<String>,
    pub payer: String,
    pub payee: String,
    /// Token contract.
    pub token: String,
    /// `CODE:ISSUER` or `XLM` for Stellar asset contracts.
    pub asset: Option<String>,
    /// Exact amount in the token's smallest unit.
    pub amount: String,
    pub self_payment: bool,
}

/// One token transfer with its transaction's context, as read from the store.
#[derive(Debug, Clone, Default)]
pub struct TransferRow {
    pub id: String,
    pub block_number: i64,
    pub timestamp: i64,
    pub tx_hash: String,
    pub sender: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub token: String,
    pub asset: Option<String>,
    pub amount: String,
    /// First account that authorized the transaction's contract call.
    pub user_account: Option<String>,
    /// Contract and function of the transaction's contract call.
    pub op_contract: Option<String>,
    pub op_function: Option<String>,
    /// Transfers in the transaction not sent by its submitter.
    pub transfers_in_tx: i64,
}

/// A `withdraw` event from a possible channel contract.
#[derive(Debug, Clone, Default)]
pub struct WithdrawRow {
    pub id: String,
    pub block_number: i64,
    pub timestamp: i64,
    pub tx_hash: String,
    pub contract: String,
    pub data: Value,
    pub sender: Option<String>,
    pub token: Option<String>,
    pub asset: Option<String>,
}

/// x402 or MPP charge, from a token transfer; `None` for anything else.
pub fn classify_transfer(row: &TransferRow, signers: &HashMap<String, String>) -> Option<Payment> {
    let from = row.from.as_deref()?;
    let to = row.to.as_deref()?;
    if from == row.sender {
        return None;
    }
    let (protocol, confidence, facilitator) = if let Some(fid) = signers.get(&row.sender) {
        if signers.contains_key(from) {
            return None; // the facilitator moving its own funds
        }
        ("x402", "confirmed", Some(fid.clone()))
    } else if from.starts_with('G')
        && row.op_function.as_deref() == Some("transfer")
        && row.op_contract.as_deref() == Some(row.token.as_str())
        && row.transfers_in_tx == 1
        && row.user_account.as_deref() == Some(from)
    {
        ("mpp_charge", "possible", None)
    } else {
        return None;
    };
    Some(Payment {
        id: row.id.clone(),
        block_number: row.block_number,
        timestamp: row.timestamp,
        day: crate::services::analytics::day_of(row.timestamp),
        tx_hash: row.tx_hash.clone(),
        protocol: protocol.into(),
        confidence: confidence.into(),
        facilitator,
        submitter: Some(row.sender.clone()),
        payer: from.into(),
        payee: to.into(),
        token: row.token.clone(),
        asset: row.asset.clone(),
        amount: row.amount.clone(),
        self_payment: from == to,
    })
}

/// MPP channel payment from a `withdraw` event; confirmed only when the
/// contract's code hash is a registry channel hash.
pub fn classify_withdraw(row: &WithdrawRow, wasm_hash: Option<&str>, registry: &Registry) -> Option<Payment> {
    let to = row.data.get("to")?.as_str()?;
    let amount = match row.data.get("amount")? {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if row.data.as_object().map(|o| o.len()) != Some(2) {
        return None;
    }
    let confirmed = wasm_hash.is_some_and(|h| registry.is_channel_wasm(h));
    Some(Payment {
        id: row.id.clone(),
        block_number: row.block_number,
        timestamp: row.timestamp,
        day: crate::services::analytics::day_of(row.timestamp),
        tx_hash: row.tx_hash.clone(),
        protocol: "mpp_channel".into(),
        confidence: if confirmed { "confirmed" } else { "possible" }.into(),
        facilitator: None,
        submitter: row.sender.clone(),
        payer: row.contract.clone(),
        payee: to.into(),
        token: row.token.clone().unwrap_or_default(),
        asset: row.asset.clone(),
        amount,
        // The channel's funder is not in the event; a channel paying its
        // own funder can't be told apart here.
        self_payment: false,
    })
}

async fn state(pool: &SqlitePool, key: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM agent_payment_state WHERE key = ?").bind(key).fetch_optional(pool).await
}

/// The contract's code hash (hex), `None` for asset contracts or when the
/// instance can't be read.
async fn fetch_wasm_hash(rpc: &SorobanRpc, id: &str) -> Option<String> {
    use stellar_xdr::{
        ContractDataDurability, ContractExecutable, ContractId, Hash, LedgerEntryData, LedgerKey, LedgerKeyContractData,
        Limits, ReadXdr, ScAddress, ScVal, WriteXdr,
    };
    let raw = stellar_strkey::Contract::from_string(id).ok()?.0;
    let key = LedgerKey::ContractData(LedgerKeyContractData {
        contract: ScAddress::Contract(ContractId(Hash(raw))),
        key: ScVal::LedgerKeyContractInstance,
        durability: ContractDataDurability::Persistent,
    })
    .to_xdr_base64(Limits::none())
    .ok()?;
    let entry = rpc.ledger_entries(&[key]).await.ok()?.pop().flatten()?;
    let LedgerEntryData::ContractData(data) = LedgerEntryData::from_xdr_base64(&entry, Limits::depth(64)).ok()? else {
        return None;
    };
    let ScVal::ContractInstance(instance) = &data.val else { return None };
    match &instance.executable {
        ContractExecutable::Wasm(h) => Some(h.0.iter().map(|b| format!("{b:02x}")).collect()),
        _ => None,
    }
}

/// What one scan step read.
#[derive(Debug, Default, Serialize)]
pub struct ScanStep {
    pub from_ledger: i64,
    pub to_ledger: i64,
    pub found: usize,
}

/// Reads the next range of collected ledgers (at most CHUNK) and stores the
/// payments in it. `None` when there is nothing new to read.
pub async fn scan_once(
    pool: &SqlitePool,
    registry: &Registry,
    network: &str,
    rpc: Option<&SorobanRpc>,
) -> Result<Option<ScanStep>, sqlx::Error> {
    let newest: Option<i64> =
        sqlx::query_scalar("SELECT MAX(block_number) FROM blocks WHERE chain = 'stellar'").fetch_one(pool).await?;
    let Some(newest) = newest else { return Ok(None) };
    let done = match state(pool, "scanned_through").await? {
        Some(v) => v,
        // Start where raw transactions still exist: earlier ledgers can't be read.
        None => match sqlx::query_scalar::<_, Option<i64>>("SELECT MIN(block_number) FROM transactions WHERE chain = 'stellar'")
            .fetch_one(pool)
            .await?
        {
            Some(first) => first - 1,
            None => return Ok(None),
        },
    };
    let upto = (newest - LAG).min(done + CHUNK);
    if upto <= done {
        return Ok(None);
    }

    let signers = registry.signers(network);
    let mut payments: Vec<Payment> = vec![];

    let transfers = sqlx::query_as::<_, (String, i64, i64, String, String, Option<String>, Option<String>, String, Option<String>, String, Option<String>, Option<String>, Option<String>)>(
        "SELECT tt.id, tt.block_number, tt.timestamp, tt.tx_hash, t.sender, tt.from_address, tt.to_address,
                tt.token, tt.asset, tt.amount, tt.user_account,
                (SELECT o.contract FROM operations o WHERE o.chain = 'stellar' AND o.block_number = t.block_number
                   AND o.tx_hash = t.hash AND o.contract IS NOT NULL LIMIT 1),
                (SELECT o.function FROM operations o WHERE o.chain = 'stellar' AND o.block_number = t.block_number
                   AND o.tx_hash = t.hash AND o.contract IS NOT NULL LIMIT 1)
         FROM transactions t JOIN token_transfers tt ON tt.tx_hash = t.hash AND tt.chain = 'stellar'
         WHERE t.chain = 'stellar' AND t.block_number > ? AND t.block_number <= ? AND t.successful = 1
           AND tt.kind = 'transfer' AND t.sender IS NOT NULL AND tt.from_address IS NOT t.sender",
    )
    .bind(done)
    .bind(upto)
    .fetch_all(pool)
    .await?;
    let mut per_tx: HashMap<String, i64> = HashMap::new();
    for r in &transfers {
        *per_tx.entry(r.3.clone()).or_default() += 1;
    }
    for r in transfers {
        let row = TransferRow {
            transfers_in_tx: per_tx[&r.3],
            id: r.0,
            block_number: r.1,
            timestamp: r.2,
            tx_hash: r.3,
            sender: r.4,
            from: r.5,
            to: r.6,
            token: r.7,
            asset: r.8,
            amount: r.9,
            user_account: r.10,
            op_contract: r.11,
            op_function: r.12,
        };
        payments.extend(classify_transfer(&row, &signers));
    }

    let withdraws = sqlx::query_as::<_, (String, i64, i64, String, String, Option<String>, Option<String>, Option<String>, Option<String>)>(
        "SELECT e.id, e.block_number, e.timestamp, e.tx_hash, e.contract, e.data,
                (SELECT t.sender FROM transactions t WHERE t.chain = 'stellar' AND t.hash = e.tx_hash),
                (SELECT tt.token FROM token_transfers tt WHERE tt.tx_hash = e.tx_hash AND tt.from_address = e.contract AND tt.kind = 'transfer' LIMIT 1),
                (SELECT tt.asset FROM token_transfers tt WHERE tt.tx_hash = e.tx_hash AND tt.from_address = e.contract AND tt.kind = 'transfer' LIMIT 1)
         FROM events e WHERE e.chain = 'stellar' AND e.block_number > ? AND e.block_number <= ? AND e.name = 'withdraw'",
    )
    .bind(done)
    .bind(upto)
    .fetch_all(pool)
    .await?;
    let rows: Vec<WithdrawRow> = withdraws
        .into_iter()
        .map(|r| WithdrawRow {
            id: r.0,
            block_number: r.1,
            timestamp: r.2,
            tx_hash: r.3,
            contract: r.4,
            data: r.5.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null),
            sender: r.6,
            token: r.7,
            asset: r.8,
        })
        .collect();
    // Only events shaped like a channel withdrawal need their contract's code.
    let shaped: Vec<&WithdrawRow> =
        rows.iter().filter(|r| r.data.get("to").is_some() && r.data.get("amount").is_some()).collect();
    let contracts: HashSet<&str> = shaped.iter().map(|r| r.contract.as_str()).collect();
    let mut hashes: HashMap<String, Option<String>> = HashMap::new();
    for c in &contracts {
        let cached: Option<(Option<String>,)> =
            sqlx::query_as("SELECT wasm_hash FROM contract_wasm WHERE contract = ?").bind(c).fetch_optional(pool).await?;
        if let Some((h,)) = cached {
            hashes.insert(c.to_string(), h);
        }
    }
    if let Some(rpc) = rpc {
        let missing: Vec<&str> = contracts.iter().copied().filter(|c| !hashes.contains_key(*c)).take(WASM_LOOKUPS).collect();
        for c in missing {
            let h = fetch_wasm_hash(rpc, c).await;
            sqlx::query("INSERT OR REPLACE INTO contract_wasm (contract, wasm_hash, checked_at) VALUES (?, ?, ?)")
                .bind(c)
                .bind(h.as_deref())
                .bind(crate::services::analytics::now())
                .execute(pool)
                .await?;
            hashes.insert(c.to_string(), h);
        }
    }
    for r in shaped {
        let h = hashes.get(&r.contract).cloned().flatten();
        payments.extend(classify_withdraw(r, h.as_deref(), registry));
    }

    let mut tx = pool.begin().await?;
    for p in &payments {
        sqlx::query(
            "INSERT OR IGNORE INTO agent_payments
             (id, network, block_number, timestamp, day, tx_hash, protocol, confidence, facilitator, submitter, payer, payee,
              token, asset, amount, self_payment)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&p.id)
        .bind(network)
        .bind(p.block_number)
        .bind(p.timestamp)
        .bind(&p.day)
        .bind(&p.tx_hash)
        .bind(&p.protocol)
        .bind(&p.confidence)
        .bind(&p.facilitator)
        .bind(&p.submitter)
        .bind(&p.payer)
        .bind(&p.payee)
        .bind(&p.token)
        .bind(&p.asset)
        .bind(&p.amount)
        .bind(p.self_payment as i64)
        .execute(&mut *tx)
        .await?;
    }
    // Coverage: only ledgers whose contract events were collected count.
    sqlx::query(
        "INSERT INTO agent_payment_scan (day, first_ledger, last_ledger, ledgers)
         SELECT strftime('%Y-%m-%d', timestamp, 'unixepoch'), MIN(block_number), MAX(block_number), COUNT(*)
         FROM blocks WHERE chain = 'stellar' AND events_collected = 1 AND block_number > ? AND block_number <= ?
         GROUP BY 1
         ON CONFLICT (day) DO UPDATE SET first_ledger = MIN(first_ledger, excluded.first_ledger),
           last_ledger = MAX(last_ledger, excluded.last_ledger), ledgers = ledgers + excluded.ledgers",
    )
    .bind(done)
    .bind(upto)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO agent_payment_state (key, value) VALUES ('scanned_through', ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value")
        .bind(upto)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(ScanStep { from_ledger: done + 1, to_ledger: upto, found: payments.len() }))
}

/// Scans until caught up (bounded, so one call can't run forever).
pub async fn scan(pool: &SqlitePool, registry: &Registry, network: &str, rpc: Option<&SorobanRpc>) -> Result<usize, sqlx::Error> {
    let mut found = 0;
    for _ in 0..50 {
        match scan_once(pool, registry, network, rpc).await? {
            Some(step) => found += step.found,
            None => break,
        }
    }
    Ok(found)
}

/// Ledger range read for a set of days.
#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct Coverage {
    pub network: String,
    pub first_day: Option<String>,
    pub last_day: Option<String>,
    pub first_ledger: Option<i64>,
    pub last_ledger: Option<i64>,
    /// Ledgers read with their contract events.
    pub ledgers_scanned: i64,
    /// Ledgers in that range (last - first + 1); more than `ledgers_scanned`
    /// means some ledgers in the range were not read.
    pub ledgers_in_range: i64,
}

pub async fn coverage(pool: &SqlitePool, network: &str, days: Option<(&str, &str)>) -> Result<Coverage, sqlx::Error> {
    let (from, to) = days.unwrap_or(("0000-00-00", "9999-99-99"));
    type Row = (Option<String>, Option<String>, Option<i64>, Option<i64>, Option<i64>);
    let (fd, ld, fl, ll, n): Row = sqlx::query_as(
        "SELECT MIN(day), MAX(day), MIN(first_ledger), MAX(last_ledger), SUM(ledgers) FROM agent_payment_scan WHERE day >= ? AND day <= ?",
    )
    .bind(from)
    .bind(to)
    .fetch_one(pool)
    .await?;
    Ok(Coverage {
        network: network.into(),
        first_day: fd,
        last_day: ld,
        ledgers_scanned: n.unwrap_or(0),
        ledgers_in_range: match (fl, ll) {
            (Some(a), Some(b)) => b - a + 1,
            _ => 0,
        },
        first_ledger: fl,
        last_ledger: ll,
    })
}

/// Figures for a set of payments (one day, or a range).
#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct Figures {
    /// Confirmed x402 payments.
    pub x402_payments: i64,
    /// Of those, paid by an address to itself.
    pub x402_self_payments: i64,
    /// x402 payments between different addresses.
    pub x402_organic_payments: i64,
    pub x402_payers: i64,
    pub x402_payees: i64,
    /// Confirmed MPP channel payments (withdrawals from registry channel code).
    pub mpp_channel_payments: i64,
    /// Channel-shaped withdrawals from contracts with other code. Not confirmed.
    pub mpp_channel_possible: i64,
    /// Relayed single transfers that may be MPP charges. Not confirmed.
    pub mpp_charge_possible: i64,
    /// Confirmed volume per token (x402 and MPP channel), organic payments only.
    pub volume: Vec<TokenVolume>,
}

#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
pub struct TokenVolume {
    pub token: String,
    pub asset: Option<String>,
    /// Exact sum in the token's smallest unit.
    pub amount: String,
    /// The same in whole units, for Stellar asset contracts (7 decimals).
    pub units: Option<String>,
    pub payments: i64,
}

fn units(raw: i128) -> String {
    let sign = if raw < 0 { "-" } else { "" };
    let a = raw.unsigned_abs();
    format!("{sign}{}.{:07}", a / 10_000_000, a % 10_000_000)
}

/// Figures over stored payments, from a list read from the store.
pub fn figures(payments: &[Payment]) -> Figures {
    let mut f = Figures::default();
    let mut payers = HashSet::new();
    let mut payees = HashSet::new();
    let mut vol: BTreeMap<String, (Option<String>, i128, i64)> = BTreeMap::new();
    for p in payments {
        let confirmed = p.confidence == "confirmed";
        match (p.protocol.as_str(), confirmed) {
            ("x402", true) => {
                f.x402_payments += 1;
                if p.self_payment {
                    f.x402_self_payments += 1;
                } else {
                    f.x402_organic_payments += 1;
                }
                payers.insert(p.payer.as_str());
                payees.insert(p.payee.as_str());
            }
            ("mpp_channel", true) => f.mpp_channel_payments += 1,
            ("mpp_channel", false) => f.mpp_channel_possible += 1,
            ("mpp_charge", _) => f.mpp_charge_possible += 1,
            _ => continue,
        }
        if confirmed && !p.self_payment {
            let e = vol.entry(p.token.clone()).or_insert((p.asset.clone(), 0, 0));
            e.1 += p.amount.parse::<i128>().unwrap_or(0);
            e.2 += 1;
        }
    }
    f.x402_payers = payers.len() as i64;
    f.x402_payees = payees.len() as i64;
    f.volume = vol
        .into_iter()
        .map(|(token, (asset, amount, payments))| TokenVolume {
            units: asset.as_ref().map(|_| units(amount)),
            token,
            asset,
            amount: amount.to_string(),
            payments,
        })
        .collect();
    f
}

/// The token with the most confirmed organic payments, if any.
pub fn top_token(payments: &[Payment]) -> Option<(String, Option<String>)> {
    let mut n: HashMap<(&str, Option<&str>), i64> = HashMap::new();
    for p in payments.iter().filter(|p| p.confidence == "confirmed" && !p.self_payment) {
        *n.entry((p.token.as_str(), p.asset.as_deref())).or_default() += 1;
    }
    n.into_iter().max_by_key(|(k, v)| (*v, std::cmp::Reverse(k.0))).map(|((t, a), _)| (t.to_string(), a.map(String::from)))
}

/// Confirmed organic volume of one token, in whole units (7 decimals).
pub fn volume_of(payments: &[Payment], token: &str) -> f64 {
    payments
        .iter()
        .filter(|p| p.confidence == "confirmed" && !p.self_payment && p.token == token)
        .map(|p| p.amount.parse::<i128>().unwrap_or(0) as f64 / 1e7)
        .sum()
}

type PaymentRow = (String, i64, i64, String, String, String, String, Option<String>, Option<String>, String, String, String, Option<String>, String, i64);

fn to_payment(r: PaymentRow) -> Payment {
    Payment {
        id: r.0,
        block_number: r.1,
        timestamp: r.2,
        day: r.3,
        tx_hash: r.4,
        protocol: r.5,
        confidence: r.6,
        facilitator: r.7,
        submitter: r.8,
        payer: r.9,
        payee: r.10,
        token: r.11,
        asset: r.12,
        amount: r.13,
        self_payment: r.14 != 0,
    }
}

const COLUMNS: &str = "id, block_number, timestamp, day, tx_hash, protocol, confidence, facilitator, submitter, payer, payee, token, asset, amount, self_payment";

/// All payments stored for days `from..=to` on a network.
pub async fn payments_between(pool: &SqlitePool, network: &str, from: &str, to: &str) -> Result<Vec<Payment>, sqlx::Error> {
    let sql = format!("SELECT {COLUMNS} FROM agent_payments WHERE network = ? AND day >= ? AND day <= ? ORDER BY block_number, id");
    let rows: Vec<PaymentRow> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(network).bind(from).bind(to).fetch_all(pool).await?;
    Ok(rows.into_iter().map(to_payment).collect())
}

#[derive(Debug, Default)]
pub struct PaymentFilter {
    pub protocol: Option<String>,
    pub confidence: Option<String>,
    pub facilitator: Option<String>,
    pub self_payment: Option<bool>,
    pub address: Option<String>,
    pub before_ledger: Option<i64>,
    pub limit: i64,
}

/// Newest payments first, filtered.
pub async fn list_payments(pool: &SqlitePool, network: &str, f: &PaymentFilter) -> Result<Vec<Payment>, sqlx::Error> {
    let sql = format!(
        "SELECT {COLUMNS} FROM agent_payments WHERE network = ?1
           AND (?2 IS NULL OR protocol = ?2) AND (?3 IS NULL OR confidence = ?3) AND (?4 IS NULL OR facilitator = ?4)
           AND (?5 IS NULL OR self_payment = ?5) AND (?6 IS NULL OR payer = ?6 OR payee = ?6)
           AND (?7 IS NULL OR block_number < ?7)
         ORDER BY block_number DESC, id DESC LIMIT ?8"
    );
    let rows: Vec<PaymentRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(network)
        .bind(&f.protocol)
        .bind(&f.confidence)
        .bind(&f.facilitator)
        .bind(f.self_payment.map(|b| b as i64))
        .bind(&f.address)
        .bind(f.before_ledger)
        .bind(f.limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(to_payment).collect())
}

/// Per-day figures with that day's coverage, oldest first, for days the
/// scanner has read.
pub async fn daily(pool: &SqlitePool, network: &str, from: &str, to: &str) -> Result<Vec<(String, Coverage, Vec<Payment>)>, sqlx::Error> {
    let days: Vec<(String,)> =
        sqlx::query_as("SELECT day FROM agent_payment_scan WHERE day >= ? AND day <= ? ORDER BY day").bind(from).bind(to).fetch_all(pool).await?;
    let all = payments_between(pool, network, from, to).await?;
    let mut by_day: BTreeMap<&str, Vec<Payment>> = BTreeMap::new();
    for p in &all {
        by_day.entry(p.day.as_str()).or_default().push(p.clone());
    }
    let mut out = vec![];
    for (day,) in days {
        let cov = coverage(pool, network, Some((&day, &day))).await?;
        let p = by_day.remove(day.as_str()).unwrap_or_default();
        out.push((day, cov, p));
    }
    Ok(out)
}

pub async fn scanned_through(pool: &SqlitePool) -> Result<Option<i64>, sqlx::Error> {
    state(pool, "scanned_through").await
}

/// How often the scanner looks for newly collected ledgers.
const SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Starts the scanner: reads new ledgers every minute, then signs the
/// snapshots of days it has finished.
pub fn spawn(analytics: crate::services::analytics::Analytics) {
    actix_web::rt::spawn(async move {
        let pool = analytics.writer().clone();
        let registry = crate::services::facilitators::registry();
        let network = crate::services::facilitators::collected_network();
        let attestor = crate::services::attestation::Attestor::from_env();
        let rpc = SorobanRpc::new();
        if let Err(e) = ensure_schema(&pool).await.and(crate::services::snapshots::ensure_schema(&pool).await) {
            log::error!("Agent payments: could not create tables: {e}");
            return;
        }
        for problem in registry.problems() {
            log::warn!("Facilitator registry: {problem}");
        }
        log::info!("Agent payment scanner started ({network}, registry v{})", registry.version);
        loop {
            match scan(&pool, registry, network, Some(&rpc)).await {
                Ok(n) if n > 0 => log::info!("Agent payments: {n} new"),
                Ok(_) => {}
                Err(e) => log::warn!("Agent payment scan: {e}"),
            }
            match crate::services::snapshots::create_due(&pool, registry, network, &attestor).await {
                Ok(days) if !days.is_empty() => log::info!("Agent payments: signed snapshots for {}", days.join(", ")),
                Ok(_) => {}
                Err(e) => log::warn!("Agent payment snapshots: {e}"),
            }
            tokio::time::sleep(SCAN_EVERY).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::facilitators::registry;

    const FAC: &str = "GC6CSXBV4C6RL3HEDTW57KXYXSSXKAWKGYDEOSATXM3XNKXSR2VRYN3K"; // x402.org testnet signer
    const ALICE: &str = "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5";
    const SHOP: &str = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
    const USDC: &str = "CBIELTK6YBZJU5UP2WWQEUCYKLPU6AUNZ2BQ4WWFEIE3USCIHMXQDAMA";
    const NET: &str = "stellar:testnet";

    fn transfer(sender: &str, from: &str, to: &str) -> TransferRow {
        TransferRow {
            id: "e1".into(),
            block_number: 100,
            timestamp: 1_766_534_400, // 2025-12-24
            tx_hash: "aa".into(),
            sender: sender.into(),
            from: Some(from.into()),
            to: Some(to.into()),
            token: USDC.into(),
            asset: Some("USDC:GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5".into()),
            amount: "10000".into(),
            user_account: Some(from.into()),
            op_contract: Some(USDC.into()),
            op_function: Some("transfer".into()),
            transfers_in_tx: 1,
        }
    }

    #[test]
    fn x402_payment_is_credited_to_the_authorizing_payer() {
        let signers = registry().signers(NET);
        let p = classify_transfer(&transfer(FAC, ALICE, SHOP), &signers).expect("x402");
        assert_eq!((p.protocol.as_str(), p.confidence.as_str()), ("x402", "confirmed"));
        assert_eq!(p.facilitator.as_deref(), Some("x402-org-testnet"));
        assert_eq!((p.payer.as_str(), p.payee.as_str(), p.self_payment), (ALICE, SHOP, false));
        assert_eq!(p.day, "2025-12-24");
    }

    #[test]
    fn normal_transfer_is_not_a_payment() {
        let signers = registry().signers(NET);
        // Sent by its own owner: nothing to attribute.
        assert!(classify_transfer(&transfer(ALICE, ALICE, SHOP), &signers).is_none());
        // A facilitator signer on another network does not count here.
        assert!(classify_transfer(&transfer(FAC, ALICE, SHOP), &registry().signers("stellar:pubnet"))
            .is_none_or(|p| p.protocol != "x402"));
        // The facilitator moving its own funds between its accounts.
        let other = "GC5OLUZ4WANPN6VT7YGTK2SRMZG762KOVKJXHWIO4K57UBASO2FMNRET";
        assert!(classify_transfer(&transfer(FAC, other, SHOP), &signers).is_none());
        // Relayed, but through a contract call that isn't a plain transfer.
        let mut swap = transfer(SHOP, ALICE, USDC);
        swap.op_function = Some("swap".into());
        swap.op_contract = Some("CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into());
        assert!(classify_transfer(&swap, &signers).is_none());
    }

    #[test]
    fn self_payment_is_flagged_and_kept_apart() {
        let signers = registry().signers(NET);
        let p = classify_transfer(&transfer(FAC, ALICE, ALICE), &signers).unwrap();
        assert!(p.self_payment);
        let organic = classify_transfer(&transfer(FAC, ALICE, SHOP), &signers).unwrap();
        let f = figures(&[p, organic]);
        assert_eq!((f.x402_payments, f.x402_self_payments, f.x402_organic_payments), (2, 1, 1));
        // Volume counts the organic payment only.
        assert_eq!(f.volume[0].amount, "10000");
        assert_eq!(f.volume[0].units.as_deref(), Some("0.0010000"));
    }

    #[test]
    fn mpp_channel_confirmed_only_with_registry_code() {
        let reg = registry();
        let row = WithdrawRow {
            id: "w1".into(),
            block_number: 5,
            timestamp: 1_766_534_400,
            tx_hash: "bb".into(),
            contract: "CB2B347IE6N5C2EDV2SGUQ22KM6WFL6CWFMPFOTUYNUITVXUREOYPLAD".into(),
            data: json!({ "to": SHOP, "amount": "250" }),
            sender: Some(SHOP.into()),
            token: Some(USDC.into()),
            asset: None,
        };
        let hash = &reg.mpp.channel_wasm_hashes[0].hash;
        let confirmed = classify_withdraw(&row, Some(hash), reg).unwrap();
        assert_eq!((confirmed.protocol.as_str(), confirmed.confidence.as_str()), ("mpp_channel", "confirmed"));
        assert_eq!((confirmed.payee.as_str(), confirmed.amount.as_str()), (SHOP, "250"));
        let other = classify_withdraw(&row, Some(&"0".repeat(64)), reg).unwrap();
        assert_eq!(other.confidence, "possible");
        assert_eq!(classify_withdraw(&row, None, reg).unwrap().confidence, "possible");
        // A withdraw event of another shape is not a channel payment.
        let mut vault = row.clone();
        vault.data = json!({ "to": SHOP, "amount": "1", "shares": "1" });
        assert!(classify_withdraw(&vault, Some(hash), reg).is_none());

        // Possible never counts as confirmed.
        let f = figures(&[confirmed, other]);
        assert_eq!((f.mpp_channel_payments, f.mpp_channel_possible), (1, 1));
        assert_eq!(f.volume.len(), 1);
        assert_eq!(f.volume[0].payments, 1);
    }

    #[test]
    fn relayed_plain_transfer_is_only_a_possible_charge() {
        let signers = registry().signers(NET);
        let relayer = "GDSB5RG7NZVRJMS7KWTPUWTXNVX7W4X5HMALNGASBCPWAUKHN3IESI24";
        // On mainnet the testnet facilitator's account is just some relayer.
        let p = classify_transfer(&transfer(relayer, ALICE, SHOP), &registry().signers("stellar:pubnet")).unwrap();
        assert_eq!((p.protocol.as_str(), p.confidence.as_str()), ("mpp_charge", "possible"));
        let f = figures(&[p]);
        assert_eq!((f.x402_payments, f.mpp_charge_possible), (0, 1));
        assert!(f.volume.is_empty());
        // Two transfers in one transaction: not a charge.
        let mut two = transfer(relayer, ALICE, SHOP);
        two.transfers_in_tx = 2;
        assert!(classify_transfer(&two, &registry().signers("stellar:pubnet")).is_none());
        // On testnet the same account is a listed facilitator signer: x402.
        assert_eq!(classify_transfer(&two, &signers).unwrap().protocol, "x402");
    }

    /// End to end over a store: an x402 payment and a plain transfer in
    /// stored ledgers; coverage covers exactly the ledgers read.
    #[tokio::test]
    async fn scan_finds_x402_in_stored_ledgers() {
        let path = std::env::temp_dir().join(format!("ap-scan-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = crate::services::analytics::Analytics::open(&format!("sqlite:{}?mode=rwc", path.display())).await.unwrap();
        let pool = store.writer();
        ensure_schema(pool).await.unwrap();
        let ts = 1_766_534_400;
        for n in 10..=20 {
            sqlx::query("INSERT INTO blocks (chain, block_number, timestamp, events_collected) VALUES ('stellar', ?, ?, 1)")
                .bind(n).bind(ts + n).execute(pool).await.unwrap();
        }
        for (hash, ledger, sender, from, to) in [("t1", 12, FAC, ALICE, SHOP), ("t2", 13, ALICE, ALICE, SHOP)] {
            sqlx::query("INSERT INTO transactions (chain, block_number, timestamp, hash, sender, successful) VALUES ('stellar', ?, ?, ?, ?, 1)")
                .bind(ledger).bind(ts).bind(hash).bind(sender).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO operations (chain, id, block_number, timestamp, tx_hash, type, source, contract, function, user_account)
                         VALUES ('stellar', ?, ?, ?, ?, 'invoke_host_function', ?, ?, 'transfer', ?)")
                .bind(format!("op-{hash}")).bind(ledger).bind(ts).bind(hash).bind(sender).bind(USDC).bind(from)
                .execute(pool).await.unwrap();
            sqlx::query("INSERT INTO token_transfers (chain, id, block_number, timestamp, tx_hash, token, kind, from_address, to_address, amount, amount_raw, asset, user_account)
                         VALUES ('stellar', ?, ?, ?, ?, ?, 'transfer', ?, ?, '5000000', 5000000, 'USDC:X', ?)")
                .bind(format!("ev-{hash}")).bind(ledger).bind(ts).bind(hash).bind(USDC).bind(from).bind(to).bind(from)
                .execute(pool).await.unwrap();
        }
        let n = scan(pool, registry(), NET, None).await.unwrap();
        assert_eq!(n, 1);
        let got = list_payments(pool, NET, &PaymentFilter { limit: 10, ..Default::default() }).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].tx_hash.as_str(), got[0].payer.as_str()), ("t1", ALICE));
        let cov = coverage(pool, NET, None).await.unwrap();
        // Scanning starts at the first ledger with raw transactions and
        // stops LAG ledgers short of the newest.
        assert_eq!((cov.first_ledger, cov.last_ledger, cov.ledgers_scanned), (Some(12), Some(18), 7));
        // Nothing new: a second scan reads nothing and finds nothing.
        assert!(scan_once(pool, registry(), NET, None).await.unwrap().is_none());
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn units_are_exact() {
        assert_eq!(units(12_345_678_901), "1234.5678901");
        assert_eq!(units(-5), "-0.0000005");
    }
}
