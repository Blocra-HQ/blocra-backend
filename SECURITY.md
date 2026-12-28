# Security

BlocRA is in beta. It runs on Stellar testnet for anything that writes or pays, and it only reads mainnet.

## Reporting a problem

Report it privately through GitHub's **Report a vulnerability** button on the Security tab of the affected repository in the `Blocra-HQ` organisation. If that button is missing, open an issue asking for a private contact, and leave the details out of it.

Please include:
- what you found;
- how to reproduce it;
- what an attacker could do with it.

We aim to reply within 3 working days.

## What is in place

| Area | Control |
|------|---------|
| Sign-in | Google or GitHub only, via the OAuth authorization code flow with **PKCE (S256)** and a one-time `state` (10-minute life, deleted when used), following RFC 9700. No passwords are stored. |
| Account linking | Each Google/GitHub identity belongs to exactly one account. A verified email joins only an account whose email is also verified. An unverified holder of the same email is released, which blocks pre-account hijacking. Linking another provider needs an active session. The last sign-in method can't be unlinked. |
| Sessions | Random token (two v4 UUIDs, 244 random bits) in an **HttpOnly** cookie (`__Host-` prefix and `Secure` over HTTPS, `SameSite=Lax`, 30 days). The server keeps only a peppered SHA-256 hash of the token. Sign-out revokes the session on the server. |
| CSRF | Double-submit token: a readable `SameSite=Strict` cookie must match the `X-CSRF-Token` header on every unsafe request that carries a session. Unsafe requests from origins other than the site's own are refused (403). |
| CORS | Only the site's own origins (`PUBLIC_URL`, `CORS_ORIGIN`). Never `*` with credentials. |
| Headers | API: `default-src 'none'` CSP, `frame-ancestors 'none'`, nosniff, `X-Frame-Options: DENY`, Referrer-Policy, Permissions-Policy, COOP, HSTS over HTTPS. Site: CSP with `script-src 'self'`, no inline scripts, `object-src 'none'`, `frame-ancestors 'none'`, plus HSTS. |
| Roles | Admins come only from the server's `ADMIN_EMAILS` and must have a verified email. Admin endpoints answer 403 to everyone else. The shared admin password was removed. |
| SQL | User and AI queries run on a separate SQLite connection opened **read-only** with `query_only`. They have a time limit (the query is interrupted with `sqlite3_interrupt`) and a 1,000-row cap. Every dynamically built SQL string in the code is marked and was reviewed by hand. |
| AI | Requires sign-in and has its own rate limit. It has no tools that write. Any SQL it suggests runs only through the read-only, time-limited path. |
| Rate limits | Per client IP and route group, every 15 minutes: sign-in 30, AI 60, queries 300, everything else 1,000. Behind a proxy, `X-Forwarded-For` is trusted only when `TRUST_PROXY` is set, and only its rightmost hop. |
| Errors | Database, internal and AI-provider errors are logged on the server. Clients get a generic message with the correct status (403, 404, 500, 502). |
| Uploads | Profile pictures get random file names, have size and type checked, and replace the previous picture. |
| Supply chain | Backend `cargo audit` with warnings denied. Frontend `npm ci --ignore-scripts` and `npm audit`. gitleaks on every push, pinned to a checksum-verified release. All GitHub Actions pinned to commit SHAs with read-only permissions. 33 unused npm packages and 7 unused crates removed. Backend advisories went from 29 to 0. |
| Secrets | Only `.env.example` files with empty values are committed. Signing keys come from `stellar keys` identities or environment variables and are never logged. |

| Data-source credentials | Encrypted with **AES-256-GCM**, using a key from the environment and a fresh 96-bit nonce per secret. Never returned by the API. |
| API keys | 256-bit random keys, shown once. The server stores only a peppered SHA-256 hash. Scoped to one project; they can expire and be revoked. |
| SSRF | REST sources: https only. REST and Postgres sources: private, loopback, link-local and metadata addresses refused after DNS resolution, the request pinned to the checked address, redirects not followed, 10 s timeout. |
| Reports | Ed25519 signature over the canonical report JSON; its sha256 is recorded in the report registry contract (testnet). Anyone can check a report on the Verify page, with the CLI or with the SDK. |

## Planned

- **Audit log** of sign-ins, linking, key creation, source changes and report publishing.

## Quality gate results

Re-run with `scripts/e2e_security.py` (CI runs it on every push, see `.github/workflows/ci.yml`), `cargo audit` and gitleaks.

**24 December 2026**

| Check | Result |
|------|--------|
| `scripts/e2e_security.py` (local, on main with W1 and W2 merged; AI replaced by a prompt-injected mock model) | 81 passed, 2 pending (proof reports and share links, not merged yet) |
| Cross-user isolation: dashboards, widgets, saved queries, contract queries, admin user activity | Pass. Another user's id answers 404 on GET, PUT, POST and DELETE. **Fixed in this run:** deleting another user's widget answered 200 (nothing was deleted, but the status was wrong). It now answers 404. |
| CSRF: missing token, wrong token, foreign `Origin` with a valid token | All refused (403) |
| SQL endpoint: INSERT, UPDATE, DELETE, DROP, CREATE, ATTACH, PRAGMA writable_schema, stacked statements, CTE + DELETE, VACUUM | All refused (400) |
| AI told to drop tables, sign and email (mock model returns the injection) | The answer is returned as text only. Nothing runs. The tables are intact, and the injected SQL is refused when run. |
| Security headers | nosniff, `X-Frame-Options: DENY`, CSP `frame-ancestors 'none'`, Referrer-Policy present |
| Projects, sources and API keys | Pass. Another user gets 404 on the project, its sources, keys, source deletion and key revocation. The key list never shows the token or its hash. Events are idempotent. An unknown key is 401. A publishable key can't hold or use a write scope (400/403). A revoked key stops working at once (401). |
| SSRF | Pass. REST sources pointing at loopback, `localhost`, 10/8, 192.168/16, 172.16/12, the 169.254.169.254 metadata address, `[::1]`, 100.64/10 (CGNAT), 0.0.0.0, `[fd00::1]`, `[::ffff:127.0.0.1]` and plain `http://` are all refused when tested or fetched. They can still be saved, but they never connect. |
| Recipes | Pass. Another user gets 404 on PATCH, run, DELETE and the recipe list. |
| Proof reports, share links | Pending at the time of this run. The checks are written and run automatically once the routes exist. They are reported as PENDING, never as a pass. |
| `cargo audit --deny warnings` | 0 advisories (354 crates). RUSTSEC-2026-0543 ignored, as listed below. |
| gitleaks 8.30.1, working tree | No leaks |
| gitleaks, full history (172 commits) | 16 findings, all reviewed. 14 are not secrets: test-only `JWT_SECRET` values in `#[cfg(test)]` code, a public Stellar contract id in a test, and short placeholder tokens in curl examples in deleted 2025 docs (`QUICK_REFERENCE.md`, `PAYMENT_SYSTEM.md`). 2 are the **same Alchemy key** as accepted risk 1 below, in the deleted `ALCHEMY_BACKEND_INTEGRATION.md` (commit `85e03f30`, 1 Jan 2026), so it is in this repository's history too. Revoking it in Alchemy covers both. |

## Known and accepted

These are written down here on purpose so nobody discovers them by surprise.

1. **Alchemy API key in the frontend.**
   - Where: `src/services/AlchemyTransactionFetcher.ts`.
   - It is a hard-coded key for the optional EVM chains. The owner decided to keep the file unchanged during Full Orbit.
   - Mitigation: it is only loaded when other chains are switched on (`VITE_ENABLED_CHAINS`), so a Stellar-only build never downloads it.
   - It is in git history and in older live bundles. **The owner should revoke it in the Alchemy dashboard.** gitleaks ignores exactly this one finding.
2. **Old admin password in git history.** The deleted `AdminRoute.tsx` held a hard-coded admin email and password, and they remain in the repository's history. They no longer grant anything, because admin access now depends on `ADMIN_EMAILS` plus a verified sign-in. **If that password is used anywhere else, change it.**
3. **`chrono` (RUSTSEC-2026-0543, unmaintained).** This is an "unmaintained" notice, not a vulnerability. sqlx needs chrono and there is no drop-in replacement yet. Only this ID is ignored in `cargo audit`.
4. **Five moderate npm advisories.** Four are in build tooling only (`glob`, `minimatch`, `sucrase`), and one is `semver` under the Freighter/Varial API package. None of them reaches the code users run. CI fails on high or critical (`npm audit --omit=dev --audit-level=high`). There are now 0 high or critical, down from 2 critical and 14 high: jspdf moved to 4.x, react-router to 7.x, and axios is forced to a fixed version through `overrides`.
5. **`connect-src https:` in the site CSP.** The browser reads public Stellar RPC and Horizon endpoints directly, and the user can choose which ones. Scripts are still limited to the site's own origin, so a third-party script can't be loaded.

## Disclosure

Fixes go on `full-orbit` and are recorded here under "What is in place".
