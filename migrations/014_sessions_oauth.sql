-- Sign-in with Google and GitHub only (OAuth code flow with PKCE), server
-- sessions in HttpOnly cookies, linked identities, the sign-up question,
-- and removal of the bounty platform's unused tables.

-- One row per signed-in browser. `id` is sha256(pepper || token); the
-- token itself only lives in the browser's HttpOnly cookie.
CREATE TABLE IF NOT EXISTS sessions (
    id           TEXT PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    csrf         TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    revoked_at   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

-- Each way a person can sign in or prove ownership: google, github, wallet.
CREATE TABLE IF NOT EXISTS user_identities (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id        INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider       TEXT NOT NULL,
    subject        TEXT NOT NULL,
    email          TEXT,
    email_verified INTEGER NOT NULL DEFAULT 0,
    display_name   TEXT,
    created_at     INTEGER NOT NULL,
    UNIQUE (provider, subject)
);
CREATE INDEX IF NOT EXISTS idx_identities_user ON user_identities(user_id);

-- One-time OAuth `state` values: PKCE verifier, where to go back to, and
-- attribution captured before sign-in. Expire after 10 minutes.
CREATE TABLE IF NOT EXISTS oauth_states (
    state         TEXT PRIMARY KEY,
    provider      TEXT NOT NULL,
    code_verifier TEXT NOT NULL,
    next_path     TEXT NOT NULL,
    link_user_id  INTEGER,
    attribution   TEXT,
    expires_at    INTEGER NOT NULL
);

-- Email ownership is only known from a verified provider.
ALTER TABLE users ADD COLUMN email_verified INTEGER NOT NULL DEFAULT 0;
-- "How did you hear about BlocRA?" and where the visit came from.
ALTER TABLE users ADD COLUMN heard_about TEXT;
ALTER TABLE users ADD COLUMN referrer TEXT;
ALTER TABLE users ADD COLUMN utm_source TEXT;
ALTER TABLE users ADD COLUMN utm_medium TEXT;
ALTER TABLE users ADD COLUMN utm_campaign TEXT;
ALTER TABLE users ADD COLUMN landing_path TEXT;

-- Google accounts made before this migration keep signing in.
INSERT OR IGNORE INTO user_identities (user_id, provider, subject, email, email_verified, created_at)
SELECT id, 'google', google_id, email, 1, CAST(strftime('%s', 'now') AS INTEGER)
FROM users WHERE google_id IS NOT NULL;
UPDATE users SET email_verified = 1 WHERE google_id IS NOT NULL;

-- Wallets linked before this migration.
INSERT OR IGNORE INTO user_identities (user_id, provider, subject, created_at)
SELECT id, 'wallet', wallet_address, CAST(strftime('%s', 'now') AS INTEGER)
FROM users WHERE wallet_address IS NOT NULL;

-- Bounty platform leftovers (migrations 002–005): never read or written.
DROP TABLE IF EXISTS rewards;
DROP TABLE IF EXISTS submissions;
DROP TABLE IF EXISTS bounty_participants;
DROP TABLE IF EXISTS bounties;
