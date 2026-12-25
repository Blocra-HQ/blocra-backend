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

use super::proof_reports::Docs as ProofReportDocs;
use super::{admin, agent_payments, auth, connectors, contract_data, dashboard, health, projects, reports, sql, v1};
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
        reports::email_pdf,
        contract_data::interface,
        contract_data::calls,
        contract_data::events,
        contract_data::activity,
        dashboard::get_history,
        admin::get_signups,
        projects::list_projects,
        projects::create_project,
        projects::get_project,
        projects::update_project,
        projects::delete_project,
        projects::list_sources,
        projects::create_source,
        projects::get_source,
        projects::delete_source,
        projects::verify_challenge,
        projects::verify_source,
        projects::list_keys,
        projects::create_key,
        projects::revoke_key,
        v1::post_events,
        v1::metrics,
        v1::project,
        connectors::test_source,
        connectors::upload,
        connectors::schema,
        connectors::profile,
        connectors::list_recipes,
        connectors::create_recipe,
        connectors::update_recipe,
        connectors::delete_recipe,
        connectors::run_recipe,
        agent_payments::summary, agent_payments::daily, agent_payments::facilitators_list, agent_payments::payments, agent_payments::snapshots_list, agent_payments::publication,
    ),
    components(schemas(UserResponse, Identity, Me, SourceCount, SignupSources)),
    modifiers(&SessionSecurity, &ProofReportDocs),
    tags(
        (name = "health", description = "Liveness"),
        (name = "auth", description = "Sign-in state"),
        (name = "query", description = "Read-only SQL over stored on-chain data"),
        (name = "reports", description = "Traction reports and their signatures"),
        (name = "contracts", description = "Smart contract interfaces, calls, events and activity"),
        (name = "network", description = "Stored ledgers"),
        (name = "agent-payments", description = "x402 and MPP agent payments, the facilitator registry and signed daily snapshots"),
        (name = "admin", description = "Admins only"),
        (name = "projects", description = "Your projects, their data sources and API keys"),
        (name = "public api", description = "For your servers and embeds: authenticate with a project API key"),
        (name = "sources", description = "Testing, uploading to, describing and profiling a project's data sources"),
        (name = "recipes", description = "Metric recipes over a project's sources"),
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
            "api_key",
            SecurityScheme::Http(
                utoipa::openapi::security::HttpBuilder::new()
                    .scheme(utoipa::openapi::security::HttpAuthScheme::Bearer)
                    .bearer_format("blc_sk_… (secret, servers) or blc_pk_… (publishable, read-only, browsers)")
                    .description(Some("A project API key. Only /api/v1 accepts it; it never uses cookies, so no CSRF token."))
                    .build(),
            ),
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

/* ---------- Projects ---------- */

#[derive(ToSchema)]
pub struct Project {
    id: i64,
    name: String,
    description: Option<String>,
    logo_url: Option<String>,
    /// `owner/name`.
    github_repo: Option<String>,
    /// Unix seconds.
    created_at: i64,
    updated_at: i64,
    /// In lists only.
    source_count: Option<i64>,
}

#[derive(ToSchema)]
pub struct ProjectList {
    success: bool,
    projects: Vec<Project>,
}

#[derive(ToSchema)]
pub struct ProjectEnvelope {
    success: bool,
    project: Project,
}

#[derive(ToSchema)]
pub struct Done {
    success: bool,
    deleted: bool,
}

#[derive(ToSchema)]
pub struct Source {
    id: i64,
    project_id: i64,
    /// stellar_contract | stellar_asset | rest | postgres | events | file | github
    kind: String,
    name: String,
    /// The non-secret settings for the kind.
    config: Value,
    /// Whether a token or password is stored. Secrets are never returned.
    has_secret: bool,
    /// new | ok | error
    status: String,
    last_error: Option<String>,
    last_checked_at: Option<i64>,
    /// When ownership was proven (unix seconds), if it was.
    verified_at: Option<i64>,
    /// The account or GitHub identity that proved it.
    verified_by: Option<String>,
    verify_method: Option<String>,
    created_at: i64,
    updated_at: i64,
}

#[derive(ToSchema)]
pub struct SourceList {
    success: bool,
    sources: Vec<Source>,
}

#[derive(ToSchema)]
pub struct SourceEnvelope {
    success: bool,
    source: Source,
}

#[derive(ToSchema)]
pub struct VerifyChallenge {
    success: bool,
    /// The account (`G...`) that must sign.
    account: String,
    /// Sign these exact UTF-8 bytes.
    message: String,
    challenge_id: String,
    /// Unix seconds.
    expires_at: i64,
}

#[derive(ToSchema)]
pub struct ProjectApiKey {
    id: i64,
    name: String,
    /// secret | publishable
    kind: String,
    /// The first 12 characters, to recognise the key.
    prefix: String,
    scopes: Vec<String>,
    created_at: i64,
    expires_at: Option<i64>,
    revoked_at: Option<i64>,
    last_used_at: Option<i64>,
    /// active | revoked | expired
    status: String,
}

#[derive(ToSchema)]
pub struct KeyList {
    success: bool,
    keys: Vec<ProjectApiKey>,
}

#[derive(ToSchema)]
pub struct KeyEnvelope {
    success: bool,
    key: ProjectApiKey,
}

#[derive(ToSchema)]
pub struct NewKeyEnvelope {
    success: bool,
    key: ProjectApiKey,
    /// The key itself. Shown once; only a hash is kept.
    #[schema(example = "blc_sk_…")]
    token: String,
}

/* ---------- Public API ---------- */

#[derive(ToSchema)]
pub struct Rejected {
    /// Position in the batch.
    index: u32,
    message: String,
}

#[derive(ToSchema)]
pub struct EventsResult {
    success: bool,
    /// Newly stored.
    accepted: u64,
    /// Already stored under the same idempotency_key; not counted again.
    duplicates: u64,
    rejected: Vec<Rejected>,
}

#[derive(ToSchema)]
pub struct NameCount {
    name: String,
    count: i64,
}

#[derive(ToSchema)]
pub struct DayCount {
    /// YYYY-MM-DD (UTC).
    day: String,
    name: String,
    count: i64,
}

#[derive(ToSchema)]
pub struct AssetSum {
    asset: String,
    sum: f64,
    /// Events with an amount in this asset.
    count: i64,
}

#[derive(ToSchema)]
pub struct RecipeRef {
    id: i64,
    name: String,
    category: Option<String>,
    kind: String,
}

#[derive(ToSchema)]
pub struct Metrics {
    success: bool,
    project_id: i64,
    /// Unix seconds, inclusive.
    from: i64,
    /// Unix seconds, exclusive.
    to: i64,
    name: Option<String>,
    total: i64,
    by_name: Vec<NameCount>,
    by_day: Vec<DayCount>,
    amounts: Vec<AssetSum>,
    recipes: Vec<RecipeRef>,
}

#[derive(ToSchema)]
pub struct PublicSource {
    id: i64,
    kind: String,
    name: String,
    /// Contract, asset and GitHub settings only; null for private systems.
    config: Value,
    verified: bool,
    verified_at: Option<i64>,
}

#[derive(ToSchema)]
pub struct KeyInfo {
    id: i64,
    kind: String,
    scopes: Vec<String>,
}

#[derive(ToSchema)]
pub struct PublicProject {
    success: bool,
    project: Project,
    sources: Vec<PublicSource>,
    key: KeyInfo,
}

/* ---------- Sources and recipes (Step 4) ---------- */

#[derive(ToSchema)]
pub struct Ok {
    /// Always true.
    success: bool,
}

#[derive(ToSchema)]
pub struct SourceTest {
    success: bool,
    /// Whether the source answered and (for databases) the role is read-only.
    ok: bool,
    /// What happened, in a sentence.
    detail: String,
    /// Kind-specific details: response shape (keys and types only), readable tables, row counts.
    info: Option<Value>,
}

#[derive(ToSchema)]
pub struct SourceUpload {
    success: bool,
    rows: i64,
    columns: i64,
    filename: String,
}

#[derive(ToSchema)]
pub struct ColumnSummary {
    /// Column name (`table.column` when the source has several tables).
    name: String,
    /// number | integer | text | boolean | timestamp | json | mixed | empty
    r#type: String,
    /// count, nulls, distinct, min, max, sum, mean, top_values.
    stats: Value,
}

#[derive(ToSchema)]
pub struct SourceSchemaResponse {
    success: bool,
    /// Every column with its type and statistics. No raw rows.
    columns: Vec<ColumnSummary>,
    /// The same, per table, with row counts and what was sampled.
    schema: crate::services::connectors::SourceSchema,
}

#[derive(ToSchema)]
pub struct ProfileResponse {
    success: bool,
    source_id: i64,
    /// Proposed recipes; save the ones you want with POST /recipes.
    recipes: Vec<crate::services::profiling::Recipe>,
    /// "ai" or "rules" (deterministic, used when AI isn't configured or failed).
    proposer: String,
    model: Option<String>,
    notes: Vec<String>,
}

#[derive(ToSchema)]
pub struct StoredRecipe {
    id: i64,
    project_id: i64,
    source_id: Option<i64>,
    name: String,
    category: String,
    /// sql | jsonpath
    kind: String,
    definition: Value,
    /// ai | user
    origin: String,
    created_at: i64,
    updated_at: i64,
}

#[derive(ToSchema)]
pub struct RecipeList {
    success: bool,
    recipes: Vec<StoredRecipe>,
}

#[derive(ToSchema)]
pub struct RecipeOne {
    success: bool,
    recipe: StoredRecipe,
}

#[derive(ToSchema)]
pub struct RecipeRun {
    success: bool,
    /// The metric (number, or null when there is no data).
    value: Value,
    /// Per-day points `{x, y}` when the recipe groups by day.
    series: Option<Vec<Value>>,
    /// The SQL or JSON path definition that produced the value.
    sql_or_path: String,
    detail: Option<String>,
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
