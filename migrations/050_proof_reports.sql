-- Proof Reports: a project's period report, stored exactly as signed.
--   report_json: the report as compact JSON (the signed bytes)
--   attestation: the attestation JSON, or NULL when the server has no signing key
--   publication: where the owner published the report hash on-chain
--                ({tx_hash, registry_id, author, network}), as they reported it
CREATE TABLE IF NOT EXISTS proof_reports (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id   INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    period       TEXT NOT NULL,
    report_json  TEXT NOT NULL,
    attestation  TEXT,
    publication  TEXT,
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_proof_reports_project ON proof_reports(project_id, created_at);
CREATE INDEX IF NOT EXISTS idx_proof_reports_owner ON proof_reports(owner_id);

-- Share links. Only the sha256 of the token is stored; the token itself is
-- shown once, inside the link.
CREATE TABLE IF NOT EXISTS proof_report_shares (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    report_id    INTEGER NOT NULL REFERENCES proof_reports(id) ON DELETE CASCADE,
    token_hash   TEXT NOT NULL UNIQUE,
    expires_at   INTEGER NOT NULL,
    revoked_at   INTEGER,
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_proof_report_shares_report ON proof_report_shares(report_id);
