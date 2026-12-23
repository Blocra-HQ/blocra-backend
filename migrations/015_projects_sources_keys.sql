-- Step 4: projects, their data sources, API keys, app events, uploaded
-- rows and metric recipes. All times are unix seconds.

-- A project groups a contract or asset with the team's own data.
CREATE TABLE IF NOT EXISTS projects (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    description  TEXT,
    logo_url     TEXT,
    github_repo  TEXT,               -- "owner/name", optional
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projects_owner ON projects(owner_id);

-- One row per connected source.
--   kind: stellar_contract | stellar_asset | rest | postgres | events | file | github
--   config: JSON with the non-secret settings (contract id, URL, host, ...)
--   secret_enc: AES-256-GCM sealed JSON with the secret settings (API key,
--               bearer token, database password), base64(nonce || ciphertext).
--               Never returned by the API, never logged.
--   verified_*: owner verification (contracts/assets: a signature from the
--               admin/issuer/deployer account; github: the signed-in user's
--               GitHub identity has access to the repo).
CREATE TABLE IF NOT EXISTS project_sources (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id    INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    kind          TEXT NOT NULL,
    name          TEXT NOT NULL,
    config        TEXT NOT NULL DEFAULT '{}',
    secret_enc    TEXT,
    status        TEXT NOT NULL DEFAULT 'new',   -- new | ok | error
    last_error    TEXT,
    last_checked_at INTEGER,
    verified_at   INTEGER,
    verified_by   TEXT,                          -- the account or identity that proved ownership
    verify_method TEXT,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sources_project ON project_sources(project_id);

-- One-time challenges for contract/asset owner verification.
CREATE TABLE IF NOT EXISTS source_challenges (
    id          TEXT PRIMARY KEY,                -- random nonce, part of the signed message
    source_id   INTEGER NOT NULL REFERENCES project_sources(id) ON DELETE CASCADE,
    account     TEXT NOT NULL,                   -- G... expected to sign
    message     TEXT NOT NULL,
    expires_at  INTEGER NOT NULL
);

-- API keys. Only sha256(pepper || key) is stored; the key is shown once.
--   kind: secret (server side, blc_sk_...) | publishable (browser embeds, blc_pk_..., read scopes only)
--   scopes: space separated, from events:write metrics:read reports:read reports:write
CREATE TABLE IF NOT EXISTS api_keys (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id   INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    kind         TEXT NOT NULL,
    prefix       TEXT NOT NULL,                  -- first 12 characters, shown in the list
    key_hash     TEXT NOT NULL UNIQUE,
    scopes       TEXT NOT NULL,
    created_by   INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER,
    revoked_at   INTEGER,
    last_used_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_api_keys_project ON api_keys(project_id);

-- Off-chain events sent by a team's backend (SDK track() or POST /api/v1/events).
CREATE TABLE IF NOT EXISTS app_events (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id      INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    source_id       INTEGER REFERENCES project_sources(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    occurred_at     INTEGER NOT NULL,
    received_at     INTEGER NOT NULL,
    account         TEXT,                        -- Stellar account, for matching on-chain
    tx_hash         TEXT,                        -- Stellar transaction hash, for matching on-chain
    amount          TEXT,                        -- decimal string
    asset           TEXT,                        -- XLM, USDC, CODE:ISSUER
    properties      TEXT NOT NULL DEFAULT '{}',  -- JSON object
    UNIQUE (project_id, idempotency_key)
);
CREATE INDEX IF NOT EXISTS idx_app_events_project_time ON app_events(project_id, occurred_at);
CREATE INDEX IF NOT EXISTS idx_app_events_tx ON app_events(tx_hash);

-- Rows from an uploaded CSV or JSON file (capped per source).
CREATE TABLE IF NOT EXISTS source_rows (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    source_id  INTEGER NOT NULL REFERENCES project_sources(id) ON DELETE CASCADE,
    row_index  INTEGER NOT NULL,
    data       TEXT NOT NULL                     -- JSON object, one row
);
CREATE INDEX IF NOT EXISTS idx_source_rows_source ON source_rows(source_id, row_index);

-- Saved metrics: reproducible recipes the AI proposes and the user edits.
--   kind: sql (read-only SQL against a postgres source, or SQLite over
--         app_events/source_rows) | jsonpath (a JSON path into a REST
--         response or uploaded rows, plus an aggregation)
--   definition: JSON, see STEP4 contract
CREATE TABLE IF NOT EXISTS metric_recipes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id  INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    source_id   INTEGER REFERENCES project_sources(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    category    TEXT,                            -- users | payments | revenue | retention | failures | funnel | matching | other
    kind        TEXT NOT NULL,
    definition  TEXT NOT NULL,
    origin      TEXT NOT NULL DEFAULT 'user',    -- ai | user
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_recipes_project ON metric_recipes(project_id);
