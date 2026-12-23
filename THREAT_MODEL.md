# Threat model

This covers the BlocRA site (`blocra-frontend`), the API (`blocra-backend`) and what is planned for Steps 4–5. It uses STRIDE per boundary, checked against the OWASP Top 10 (2025), the OWASP Top 10 for LLM Applications (2026) and RFC 9700 (OAuth security BCP).

## What we protect

| Asset | Why it matters |
|-------|----------------|
| Accounts and sessions | Taking over an account exposes a project's private sources and lets the attacker publish reports in its name. |
| Data-source credentials (Step 4) | Database passwords and API tokens for the user's own systems. |
| API keys (Step 4) | Programmatic access to a project. |
| The report-signing key | A forged signature would make false figures look verified. This is the most valuable secret. |
| Report integrity | Reports are only worth something if their figures match the ledger and the user's own data. |
| Availability of the shared query engine | One user's runaway query must not stall everyone else. |

## Trust boundaries

```
Browser ──(HTTPS, same origin /api)──► Vercel rewrite ──► API (Actix) ──► SQLite (read-write pool)
   │                                                     │            └─► SQLite (read-only pool: user + AI SQL)
   │                                                     ├─► Google / GitHub OAuth
   │                                                     ├─► Stellar RPC / Horizon (public)
   │                                                     ├─► AI provider (prompt + read-only schema)
   │                                                     └─► (Step 4) user REST APIs / Postgres
   └─► Stellar RPC / Horizon (public, read)   └─► Varial wallet (signs challenges only)
```

## Threats and responses

| # | Boundary | Threat (STRIDE) | Response | Status |
|---|----------|-----------------|----------|--------|
| T1 | Browser → API | **Spoofing:** stolen session token via XSS | HttpOnly cookie; CSP `script-src 'self'`; no inline scripts; React escaping | Done |
| T2 | Browser → API | **Tampering:** cross-site request forgery | `SameSite=Lax` cookie; double-submit CSRF token; foreign `Origin` refused on unsafe methods | Done |
| T3 | OAuth | **Spoofing:** authorization code interception or injection | PKCE S256; one-time `state` tied to provider and verifier; exact redirect URIs (RFC 9700 §2.1) | Done |
| T4 | OAuth | **Spoofing:** open redirect through `next` | `next` must be a same-site path; anything else becomes `/app` | Done |
| T5 | OAuth | **Elevation:** pre-account takeover through an unverified email | Joining by email only when both sides are verified; an unverified holder is released | Done |
| T6 | Accounts | **Elevation:** a user reaching admin | Role from `ADMIN_EMAILS` and a verified email only; 403 on every admin route; no shared password | Done |
| T7 | Sessions | **Repudiation / theft:** a session living on after sign-out | Revoked on the server; stored only as a peppered hash | Done |
| T8 | Query engine | **Tampering:** SQL that writes or attaches databases | Separate read-only connection with `query_only`; code-built SQL reviewed and marked | Done |
| T9 | Query engine | **Denial of service:** runaway query | `sqlite3_interrupt` on timeout; 1,000-row cap; per-IP rate limits | Done |
| T10 | AI (LLM01 prompt injection, LLM06 excessive agency) | Injected text in on-chain data or user input steering the model | The model has no write tools; its SQL runs only on the read-only, time-limited path; sign-in and rate limits | Done |
| T11 | AI (LLM02 sensitive information disclosure) | The model leaking secrets | The prompt holds only the public schema, the user's messages and the data already shown on their page (capped in size); never credentials, keys or other users' data | Done |
| T12 | Sources (Step 4) | **SSRF** through a user-supplied URL or database host | https only; private, loopback, link-local and metadata ranges refused after DNS resolution; redirects re-checked; timeouts | Planned |
| T13 | Sources (Step 4) | **Information disclosure:** stored credentials leaked from a database dump | AES-256-GCM with a key from the environment and a random nonce; never returned by the API | Planned |
| T14 | API keys (Step 4) | **Spoofing:** a leaked or guessed key | 256-bit random keys stored as hashes, shown once, scoped to a project, revocable | Planned |
| T15 | Reports (Step 5) | **Tampering:** forged or edited report | Ed25519 signature over the canonical report JSON; the fingerprint recorded in the on-chain registry (testnet); public verify page | Partly done (signing exists) |
| T16 | Signing key | **Information disclosure** | Environment only; never logged; public key published at `/api/attestation/key` | Done |
| T17 | Supply chain (OWASP A03:2025) | Malicious or vulnerable dependency, or a leaked secret in the repo | `--ignore-scripts`; `cargo audit` and `npm audit`; checksum-verified gitleaks; SHA-pinned Actions | Done |
| T18 | Rate limits | **Spoofing** the client IP through `X-Forwarded-For` | Trusted only with `TRUST_PROXY`, rightmost hop only | Done |
| T19 | Errors (A10:2025 mishandling of exceptional conditions) | Internal details leaking in error messages | Generic client messages; details logged on the server; fail closed when auth state is unknown | Done |
| T20 | Wallet linking | **Spoofing** someone else's wallet | Signed, single-use, expiring challenge, verified against the Stellar public key; available only when signed in | Done |
| T21 | Audit trail | **Repudiation** of security-relevant actions | Audit log of sign-ins, linking, keys, sources and publishing | Planned (Step 4) |

## Accepted risks

See SECURITY.md, "Known and accepted":
- the Alchemy key, which the owner should revoke;
- the old admin password in git history, which should be changed if it's reused;
- the `chrono` unmaintained notice;
- `connect-src https:` in the site CSP.

## Out of scope

- Mainnet writes and payments: BlocRA does not make them.
- Grant payouts, x402 paywalls and marketplaces.
- Compromise of Google, GitHub, Vercel or the hosting provider.
