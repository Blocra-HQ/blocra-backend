//! Proving that a project owns the contract, asset or repo it connects.
//!
//! - **Contract:** the account stored as the contract's admin signs a one-time
//!   message. BlocRA reads the admin from the contract's own storage: an
//!   instance or persistent entry keyed `Admin`/`admin`/`ADMIN` (as a symbol
//!   or a one-symbol enum variant, the Soroban SDK's usual `DataKey::Admin`)
//!   that holds an account address. Stellar Asset Contracts keep their issuer
//!   there too. Contracts with no readable admin can't be verified this way,
//!   and the error says so; BlocRA does not guess.
//! - **Asset:** the issuing account signs (classic assets `CODE:ISSUER`).
//! - **GitHub repo:** the signed-in person's linked GitHub account (matched by
//!   its numeric id) must be the repo's owner, or a public member of the
//!   organisation that owns it, checked with GitHub's public REST API
//!   (`GET /repos/{repo}`, `GET /user/{id}`, `GET /orgs/{org}/public_members/{login}`).
//!   Private membership and collaborator lists need a token BlocRA does not
//!   hold, so they don't count.
//!
//! Signatures are Ed25519 over the exact message bytes, raw or as a SEP-53
//! signed message (what Freighter's `signMessage` produces); see
//! `auth::stellar_wallet::verify_account_signature`.
use serde_json::Value;
use stellar_xdr::{
    AccountId, ContractDataDurability, ContractId, Hash, LedgerEntryData, LedgerKey, LedgerKeyContractData, Limits,
    PublicKey, ReadXdr, ScAddress, ScVal, ScVec, Uint256, WriteXdr,
};

use crate::db::DbPool;
use crate::errors::AppError;
use crate::services::soroban_rpc::SorobanRpc;

/// Challenges are valid for 10 minutes and used once.
pub const CHALLENGE_SECS: i64 = 600;
const ADMIN_NAMES: [&str; 3] = ["Admin", "admin", "ADMIN"];

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn account_strkey(addr: &ScAddress) -> Option<String> {
    match addr {
        ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(b)))) => {
            Some(stellar_strkey::ed25519::PublicKey(*b).to_string().to_string())
        }
        _ => None,
    }
}

fn is_admin_key(key: &ScVal) -> bool {
    match key {
        ScVal::Symbol(s) => ADMIN_NAMES.contains(&s.to_utf8_string_lossy().as_str()),
        ScVal::String(s) => ADMIN_NAMES.contains(&s.to_utf8_string_lossy().as_str()),
        ScVal::Vec(Some(v)) if v.len() == 1 => is_admin_key(&v[0]),
        _ => false,
    }
}

fn contract_bytes(id: &str) -> Result<[u8; 32], AppError> {
    stellar_strkey::Contract::from_string(id)
        .map(|c| c.0)
        .map_err(|_| AppError::BadRequest(format!("Not a contract id: {id}")))
}

/// The admin account stored in an instance storage map, if any.
pub fn admin_in_storage(entries: &[(ScVal, ScVal)]) -> Option<String> {
    entries.iter().find(|(k, _)| is_admin_key(k)).and_then(|(_, v)| match v {
        ScVal::Address(a) => account_strkey(a),
        _ => None,
    })
}

/// Reads the contract's admin account from the chain.
pub async fn contract_admin(rpc: &SorobanRpc, contract: &str) -> Result<String, AppError> {
    let addr = ScAddress::Contract(ContractId(Hash(contract_bytes(contract)?)));
    let mut keys = vec![LedgerKey::ContractData(LedgerKeyContractData {
        contract: addr.clone(),
        key: ScVal::LedgerKeyContractInstance,
        durability: ContractDataDurability::Persistent,
    })];
    // Admins kept in persistent storage under the usual keys.
    for name in ADMIN_NAMES {
        let sym = ScVal::Symbol(name.try_into().map_err(|_| AppError::Internal("symbol".into()))?);
        let vec = ScVal::Vec(Some(ScVec(vec![sym.clone()].try_into().map_err(|_| AppError::Internal("vec".into()))?)));
        for key in [sym, vec] {
            keys.push(LedgerKey::ContractData(LedgerKeyContractData {
                contract: addr.clone(),
                key,
                durability: ContractDataDurability::Persistent,
            }));
        }
    }
    let encoded: Vec<String> = keys.iter().map(|k| k.to_xdr_base64(Limits::none()).unwrap_or_default()).collect();
    let entries = rpc.ledger_entries(&encoded).await?;
    let mut found_contract = false;
    for entry in entries.into_iter().flatten() {
        let Ok(LedgerEntryData::ContractData(data)) = LedgerEntryData::from_xdr_base64(&entry, Limits::depth(64)) else {
            continue;
        };
        match &data.val {
            ScVal::ContractInstance(instance) => {
                found_contract = true;
                if let Some(storage) = &instance.storage {
                    let pairs: Vec<(ScVal, ScVal)> = storage.0.iter().map(|e| (e.key.clone(), e.val.clone())).collect();
                    if let Some(a) = admin_in_storage(&pairs) {
                        return Ok(a);
                    }
                }
            }
            ScVal::Address(a) if is_admin_key(&data.key) => {
                if let Some(a) = account_strkey(a) {
                    return Ok(a);
                }
            }
            _ => {}
        }
    }
    if !found_contract {
        return Err(AppError::BadRequest(format!("No contract {contract} on Stellar mainnet (the network BlocRA reads)")));
    }
    Err(AppError::BadRequest(
        "This contract keeps no admin account under an \"Admin\" key that BlocRA can read, so ownership can't be proven by signature. \
         The project still works; the source stays unverified."
            .into(),
    ))
}

/// The issuer of a classic asset given as `CODE:ISSUER`.
pub fn asset_issuer(code: &str, issuer: Option<&str>) -> Result<String, AppError> {
    if code.eq_ignore_ascii_case("XLM") || code.eq_ignore_ascii_case("native") {
        return Err(AppError::BadRequest("XLM has no issuer, so nobody can prove they own it".into()));
    }
    let issuer = issuer.filter(|i| !i.is_empty()).ok_or_else(|| AppError::BadRequest("The asset needs its issuer account (G…)".into()))?;
    if !crate::auth::stellar_wallet::is_valid_account(issuer) {
        return Err(AppError::BadRequest("The issuer is not a valid account (G…)".into()));
    }
    Ok(issuer.to_string())
}

/// The message the owner signs. Names the project, source and account so a
/// signature can't be replayed elsewhere.
pub fn challenge_message(project_id: i64, source_id: i64, subject: &str, account: &str, nonce: &str, expires_at: i64) -> String {
    format!(
        "BlocRA ownership check\nProject: {project_id}\nSource: {source_id}\nSubject: {subject}\nAccount: {account}\nNonce: {nonce}\nExpires At: {expires_at}"
    )
}

/// Stores a one-time challenge and returns (id, message, expires_at).
pub async fn create_challenge(
    pool: &DbPool,
    project_id: i64,
    source_id: i64,
    subject: &str,
    account: &str,
) -> Result<(String, String, i64), AppError> {
    let nonce = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let expires_at = now() + CHALLENGE_SECS;
    let message = challenge_message(project_id, source_id, subject, account, &nonce, expires_at);
    let _ = sqlx::query("DELETE FROM source_challenges WHERE expires_at < ?").bind(now()).execute(pool).await;
    sqlx::query("INSERT INTO source_challenges (id, source_id, account, message, expires_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&nonce)
        .bind(source_id)
        .bind(account)
        .bind(&message)
        .bind(expires_at)
        .execute(pool)
        .await?;
    Ok((nonce, message, expires_at))
}

/// Uses up the challenge and checks the signature. Returns the account.
pub async fn verify_challenge(pool: &DbPool, source_id: i64, challenge_id: &str, signature: &str) -> Result<String, AppError> {
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "DELETE FROM source_challenges WHERE id = ? AND source_id = ? RETURNING account, message, expires_at",
    )
    .bind(challenge_id)
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    let (account, message, expires_at) =
        row.ok_or_else(|| AppError::BadRequest("Unknown or already used challenge; ask for a new one".into()))?;
    if expires_at < now() {
        return Err(AppError::BadRequest("The challenge expired; ask for a new one".into()));
    }
    crate::auth::stellar_wallet::verify_account_signature(&account, message.as_bytes(), Some(signature))
        .map_err(|e| AppError::BadRequest(e.to_string().replace("Challenge signature", "The signature")))?;
    Ok(account)
}

/// `owner/name` from a repo given as a path or a github.com URL.
pub fn parse_repo(input: &str) -> Option<String> {
    let s = input.trim().trim_end_matches('/').trim_end_matches(".git");
    let s = s.strip_prefix("https://github.com/").or_else(|| s.strip_prefix("http://github.com/")).or_else(|| s.strip_prefix("github.com/")).unwrap_or(s);
    let mut parts = s.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let ok = |p: &str| !p.is_empty() && p.len() <= 100 && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    (parts.next().is_none() && ok(owner) && ok(name) && owner != "." && name != "..").then(|| format!("{owner}/{name}"))
}

/// Checks the linked GitHub account (by its numeric id, the OAuth subject)
/// against the repo with the public API. Ok(method) when that account owns
/// the repo or is a public member of the organisation that owns it.
/// Checks a public GitHub repository can be read; returns its basic facts.
pub async fn github_repo_info(repo: &str) -> Result<Value, AppError> {
    let base = std::env::var("GITHUB_API_URL").unwrap_or_else(|_| "https://api.github.com".into());
    github_repo_info_at(&base, repo).await
}

async fn github_repo_info_at(base: &str, repo: &str) -> Result<Value, AppError> {
    let client = reqwest::Client::builder()
        .user_agent("blocra-backend")
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let r = client
        .get(format!("{base}/repos/{repo}"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if r.status().as_u16() == 404 {
        return Err(AppError::BadRequest(format!("{repo} is not a public GitHub repository")));
    }
    if !r.status().is_success() {
        return Err(AppError::Internal(format!("GitHub answered {} for {repo}", r.status())));
    }
    let info: Value = r.json().await.map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(serde_json::json!({
        "repo": info["full_name"],
        "stars": info["stargazers_count"],
        "pushed_at": info["pushed_at"],
        "detail": format!("Public repository {}, last push {}", info["full_name"].as_str().unwrap_or(repo), info["pushed_at"].as_str().unwrap_or("unknown")),
    }))
}

pub async fn github_access(repo: &str, github_user_id: &str) -> Result<String, AppError> {
    let client = reqwest::Client::builder()
        .user_agent("blocra-backend")
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let base = std::env::var("GITHUB_API_URL").unwrap_or_else(|_| "https://api.github.com".into());
    let get = |url: String| {
        let client = client.clone();
        async move { client.get(url).header("Accept", "application/vnd.github+json").send().await.map_err(|e| AppError::Internal(e.to_string())) }
    };
    let r = get(format!("{base}/repos/{repo}")).await?;
    if r.status().as_u16() == 404 {
        return Err(AppError::BadRequest(format!("{repo} is not a public GitHub repository")));
    }
    if !r.status().is_success() {
        return Err(AppError::Internal(format!("GitHub answered {} for {repo}", r.status())));
    }
    let info: Value = r.json().await.map_err(|e| AppError::Internal(e.to_string()))?;
    let owner = info["owner"]["login"].as_str().unwrap_or_default().to_string();
    if info["owner"]["id"].as_i64().map(|i| i.to_string()).as_deref() == Some(github_user_id) {
        return Ok("github: repo owner".into());
    }
    let user: Value = get(format!("{base}/user/{github_user_id}")).await?.json().await.unwrap_or(Value::Null);
    let login = user["login"].as_str().unwrap_or_default().to_string();
    if !login.is_empty() && info["owner"]["type"] == "Organization" {
        let m = get(format!("{base}/orgs/{owner}/public_members/{login}")).await?;
        if m.status().as_u16() == 204 {
            return Ok(format!("github: public member of {owner}"));
        }
    }
    let who = if login.is_empty() { "Your linked GitHub account".to_string() } else { format!("Your GitHub account {login}") };
    Err(AppError::Forbidden(format!(
        "{who} does not own {repo} and is not a public member of {owner}. \
         If you belong to {owner}, make your membership public on GitHub, then try again."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(seed: u8) -> (ScAddress, String) {
        let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let b = key.verifying_key().to_bytes();
        (
            ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(b)))),
            stellar_strkey::ed25519::PublicKey(b).to_string().to_string(),
        )
    }

    #[test]
    fn finds_admin_as_symbol_or_enum_variant() {
        let (addr, g) = acct(3);
        let sym = ScVal::Symbol("Admin".try_into().unwrap());
        assert_eq!(admin_in_storage(&[(sym.clone(), ScVal::Address(addr.clone()))]), Some(g.clone()));
        let variant = ScVal::Vec(Some(ScVec(vec![sym].try_into().unwrap())));
        assert_eq!(admin_in_storage(&[(variant, ScVal::Address(addr.clone()))]), Some(g));
        let other = ScVal::Symbol("Owner2".try_into().unwrap());
        assert_eq!(admin_in_storage(&[(other, ScVal::Address(addr))]), None);
        let contract_admin = ScVal::Address(ScAddress::Contract(ContractId(Hash([1; 32]))));
        assert_eq!(admin_in_storage(&[(ScVal::Symbol("admin".try_into().unwrap()), contract_admin)]), None);
    }

    #[test]
    fn asset_issuer_rules() {
        let (_, g) = acct(4);
        assert!(asset_issuer("XLM", None).is_err());
        assert!(asset_issuer("USDC", None).is_err());
        assert!(asset_issuer("USDC", Some("GBAD")).is_err());
        assert_eq!(asset_issuer("USDC", Some(&g)).unwrap(), g);
    }

    #[test]
    fn repo_parsing() {
        assert_eq!(parse_repo("Blocra-HQ/blocra-backend").as_deref(), Some("Blocra-HQ/blocra-backend"));
        assert_eq!(parse_repo("https://github.com/a/b.git").as_deref(), Some("a/b"));
        assert_eq!(parse_repo("a/b/c"), None);
        assert_eq!(parse_repo("a"), None);
        assert_eq!(parse_repo("a/../b"), None);
        assert_eq!(parse_repo("a b/c"), None);
    }


    /// One-shot HTTP server that answers every request with `status` and `body`.
    fn mock_github(status: u16, body: &'static str) -> String {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let reason = if status == 200 { "OK" } else { "Not Found" };
            let _ = write!(s, "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        });
        url
    }

    #[actix_rt::test]
    async fn github_repo_info_reads_public_repo_and_rejects_missing() {
        let ok = mock_github(200, r#"{"full_name":"a/b","stargazers_count":3,"pushed_at":"2026-12-25T10:00:00Z"}"#);
        let v = github_repo_info_at(&ok, "a/b").await.unwrap();
        assert_eq!(v["repo"], "a/b");
        assert_eq!(v["detail"], "Public repository a/b, last push 2026-12-25T10:00:00Z");
        let missing = mock_github(404, r#"{"message":"Not Found"}"#);
        match github_repo_info_at(&missing, "a/c").await {
            Err(AppError::BadRequest(m)) => assert!(m.contains("not a public GitHub repository")),
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[actix_rt::test]
    async fn challenge_is_single_use_and_bound_to_the_account() {
        use base64::Engine;
        use ed25519_dalek::Signer;
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        sqlx::query("INSERT INTO users (email, username) VALUES ('a@x', 'A')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO projects (owner_id, name, created_at, updated_at) VALUES (1, 'p', 0, 0)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO project_sources (project_id, kind, name, created_at, updated_at) VALUES (1, 'stellar_asset', 's', 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let g = stellar_strkey::ed25519::PublicKey(key.verifying_key().to_bytes()).to_string().to_string();
        let other = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);

        let (id, msg, _) = create_challenge(&pool, 1, 1, "USDC:G…", &g).await.unwrap();
        let bad = base64::engine::general_purpose::STANDARD.encode(other.sign(msg.as_bytes()).to_bytes());
        assert!(verify_challenge(&pool, 1, &id, &bad).await.is_err(), "wrong signer");

        let (id, msg, _) = create_challenge(&pool, 1, 1, "USDC:G…", &g).await.unwrap();
        let good = base64::engine::general_purpose::STANDARD.encode(key.sign(msg.as_bytes()).to_bytes());
        assert_eq!(verify_challenge(&pool, 1, &id, &good).await.unwrap(), g);
        assert!(verify_challenge(&pool, 1, &id, &good).await.is_err(), "single use");
    }
}
