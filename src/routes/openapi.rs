//! The OpenAPI description of BlocRA's public API, served at
//! `GET /api/openapi.json` and committed as `openapi.json` (the frontend
//! generates its types from that file).
//!
//! Most handlers build their JSON with `json!`, so the response shapes are
//! described here as schema-only types. Keep them in step with the handlers;
//! `openapi_json_is_up_to_date` fails when the committed file drifts from
//! this module. Regenerate with:
//!
//! ```sh
//! UPDATE_OPENAPI=1 cargo test openapi
//! ```
// Schema-only types: never constructed, only described.
#![allow(dead_code)]

use std::sync::OnceLock;

use actix_web::HttpResponse;
use serde_json::Value;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, SecurityScheme};
use utoipa::{Modify, OpenApi, ToSchema};

use super::{admin, auth, contract_data, dashboard, health, reports, sql};
use crate::handlers::admin::{SignupSources, SourceCount};
use crate::handlers::auth::{Identity, Me};
use crate::models::user::UserResponse;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "BlocRA API",
        description = "On-chain analytics you can verify: stored ledgers, SQL, contract activity and signed traction reports.\n\nRead endpoints are public. Signed-in endpoints use the session cookie set by Google or GitHub sign-in; every POST, PUT, PATCH or DELETE made with a session must also send the `blocra_csrf` cookie's value in the `X-CSRF-Token` header.",
        license(name = "MIT")
    ),
    paths(
        health::health_check,
        auth::providers,
        auth::me,
        sql::schema,
        sql::run,
        reports::subjects,
        reports::traction,
        reports::signing_key,
        contract_data::interface,
        contract_data::calls,
        contract_data::events,
        contract_data::activity,
        dashboard::get_history,
        admin::get_signups,
    ),
    components(schemas(UserResponse, Identity, Me, SourceCount, SignupSources)),
    modifiers(&SessionSecurity),
    tags(
        (name = "health", description = "Liveness"),
        (name = "auth", description = "Sign-in state"),
        (name = "query", description = "Read-only SQL over stored on-chain data"),
        (name = "reports", description = "Traction reports and their signatures"),
        (name = "contracts", description = "Smart contract interfaces, calls, events and activity"),
        (name = "network", description = "Stored ledgers"),
        (name = "admin", description = "Admins only"),
    )
)]
pub struct ApiDoc;

/// The cookie session and the CSRF header that goes with it.
struct SessionSecurity;

impl Modify for SessionSecurity {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "session",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                "__Host-blocra_session",
                "HttpOnly session cookie set after Google or GitHub sign-in (`blocra_session` on plain-HTTP development servers).",
            ))),
        );
        components.add_security_scheme(
            "csrf",
            SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::with_description(
                "X-CSRF-Token",
                "Required on POST, PUT, PATCH and DELETE when a session cookie is sent: the value of the readable `blocra_csrf` cookie.",
            ))),
        );
    }
}

/// GET /api/openapi.json
pub(crate) async fn serve() -> HttpResponse {
    static JSON: OnceLock<String> = OnceLock::new();
    let body = JSON.get_or_init(|| ApiDoc::openapi().to_pretty_json().unwrap_or_default());
    HttpResponse::Ok().content_type("application/json").body(body.as_str())
}

/* ---------- Response shapes ---------- */

#[derive(ToSchema)]
pub struct Failure {
    /// Always false.
    success: bool,
    message: String,
}

#[derive(ToSchema)]
pub struct Health {
    #[schema(example = "OK")]
    status: String,
    /// Seconds since the server started.
    uptime: u64,
    /// RFC 3339.
    timestamp: String,
}

#[derive(ToSchema)]
pub struct Providers {
    success: bool,
    google: bool,
    github: bool,
}

#[derive(ToSchema)]
pub struct MeEnvelope {
    success: bool,
    /// null when signed out.
    data: Option<Me>,
}

#[derive(ToSchema)]
pub struct Column {
    name: String,
    #[schema(rename = "type")]
    kind: String,
    description: String,
}

#[derive(ToSchema)]
pub struct Table {
    name: String,
    description: String,
    columns: Vec<Column>,
}

#[derive(ToSchema)]
pub struct Coverage {
    chain: String,
    /// Stored blocks (ledgers on Stellar).
    blocks: i64,
    first_block: i64,
    last_block: i64,
    /// Unix seconds.
    first_time: i64,
    /// Unix seconds.
    last_time: i64,
}

#[derive(ToSchema)]
pub struct QuerySchema {
    success: bool,
    tables: Vec<Table>,
    coverage: Vec<Coverage>,
}

#[derive(ToSchema)]
pub struct QueryRun {
    success: bool,
    columns: Vec<String>,
    /// One object per row, keyed by column name.
    rows: Vec<serde_json::Map<String, Value>>,
    row_count: u64,
    /// True when the 1000-row limit cut the result.
    truncated: bool,
    elapsed_ms: u64,
}

#[derive(ToSchema)]
pub struct Subjects {
    success: bool,
    /// `contract` or `asset`.
    kind: String,
    /// Most active first.
    subjects: Vec<Value>,
}

#[derive(ToSchema)]
pub struct Attestation {
    #[schema(example = "ed25519")]
    algorithm: String,
    /// Stellar public key (`G...`) of the signer.
    signer: String,
    /// Hex Ed25519 signature over `report_json` exactly as sent.
    signature: String,
    /// Hex SHA-256 of `report_json`.
    payload_sha256: String,
    #[schema(example = "traction/1")]
    method_version: String,
    /// RFC 3339.
    signed_at: String,
}

#[derive(ToSchema)]
pub struct SignedReport {
    /// The report, serialized: verify the signature over these exact bytes.
    report_json: String,
    attestation: Attestation,
}

#[derive(ToSchema)]
pub struct Traction {
    success: bool,
    /// Present unless `signed=true`.
    report: Option<Value>,
    /// Present with `signed=true`.
    signed: Option<SignedReport>,
}

#[derive(ToSchema)]
pub struct SigningKey {
    success: bool,
    #[schema(example = "ed25519")]
    algorithm: String,
    /// Stellar public key (`G...`).
    signer: String,
    #[schema(example = "traction/1")]
    method_version: String,
    chains: Vec<String>,
}

#[derive(ToSchema)]
pub struct ContractInterface {
    success: bool,
    /// Functions and events from the contract's spec.
    interface: Value,
}

#[derive(ToSchema)]
pub struct ContractCalls {
    success: bool,
    contract: String,
    calls: Vec<Value>,
}

#[derive(ToSchema)]
pub struct ContractEvents {
    success: bool,
    contract: String,
    events: Vec<Value>,
}

#[derive(ToSchema)]
pub struct Frame {
    /// e.g. `24h`, `7d`, `all`.
    label: String,
    all_time: bool,
    /// Unix seconds.
    from: i64,
    /// Unix seconds.
    to: i64,
    from_iso: String,
    to_iso: String,
}

/// Activity over a time frame. Also carries the per-bucket series of calls,
/// events and accounts (hourly or daily, per `interval`).
#[derive(ToSchema)]
pub struct ContractActivity {
    success: bool,
    contract: String,
    frame: Frame,
    /// `hour` or `day`.
    interval: String,
    /// Accounts that called the contract or were reached by its events.
    users_reached: i64,
    /// Accounts that called the contract themselves.
    users_direct: i64,
    users_indirect_only: i64,
}

#[derive(ToSchema)]
pub struct History {
    success: bool,
    chain: String,
    /// Stored blocks, oldest first.
    points: Vec<Value>,
}

#[derive(ToSchema)]
pub struct Signups {
    success: bool,
    data: SignupSources,
}

#[cfg(test)]
mod tests {
    use super::ApiDoc;
    use utoipa::OpenApi;

    /// The committed openapi.json matches the code.
    /// Regenerate with `UPDATE_OPENAPI=1 cargo test openapi`.
    #[test]
    fn openapi_json_is_up_to_date() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json");
        let fresh = ApiDoc::openapi().to_pretty_json().expect("serializes") + "\n";
        if std::env::var_os("UPDATE_OPENAPI").is_some() {
            std::fs::write(path, &fresh).expect("writes openapi.json");
            return;
        }
        let committed = std::fs::read_to_string(path).unwrap_or_default();
        assert!(
            committed == fresh,
            "openapi.json is out of date: run `UPDATE_OPENAPI=1 cargo test openapi` and commit it"
        );
    }

    #[test]
    fn documents_the_public_endpoints() {
        let doc = ApiDoc::openapi();
        for p in [
            "/api/health",
            "/api/auth/me",
            "/api/query/run",
            "/api/reports/traction",
            "/api/contracts/{id}/events",
            "/api/admin/signups",
        ] {
            assert!(doc.paths.paths.contains_key(p), "missing {p}");
        }
    }
}
