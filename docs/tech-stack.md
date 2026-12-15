# Tech Stack & Architecture Decisions

`rust-home-server` is a single-repository Cargo workspace pairing a **versioned Rust library crate** (`crates/rust-home-server`) with a **runnable starter template** (`template/`, featuring an app-owned **Svelte 5** frontend). Downstream homelab apps depend on the Rust crate by Git tag/rev so backend upgrades flow via `cargo update`, while owning their frontend layout and UI freely.

## Stack Summary

| Layer | Choice | Why |
| --- | --- | --- |
| Workspace & versioning | Cargo workspace (`crates/rust-home-server` + `template`) | Single-repo atomic PRs and CI covering library + starter together; Cargo resolves `crates/rust-home-server` directly from Git tags without splitting into two repositories. |
| HTTP & API contract | Rust 2024 (`1.95`), `axum 0.8`, `utoipa 6` + `utoipa-axum 0.3` | Core handlers (`core_openapi_router<S>`) and app handlers merge before `finalize_router<S>` so OpenAPI 3.1 docs, CSRF defense, and idempotency cover everything uniformly. |
| Database | PostgreSQL `18`, `sqlx 0.8` (`runtime-tokio-rustls`) | Embedded UTC-timestamped core migrations (`CORE_MIGRATOR`) merge with each app's `APP_MIGRATOR` into a single strict sorted `Migrator`, rejecting duplicate versions and validating SHA-384 checksums. |
| Authentication | Argon2id (`m=19 MiB, t=2, p=1`), 30-day sliding cookie sessions (`AppMeta.session_cookie`), `pat_` bearer tokens, `forward_auth` / Cloudflare Access | Per-app session cookies and MCP config slugs are parameterized through `AppMeta` rather than compile-time string replacement. |
| MCP server | `<slug>-mcp` (`rmcp 3.11` over `stdio`) | Thin app binary backed by `rust_home_server::apiclient::{ApiClient, ClientConfig}`; mints and stores `~/.config/<slug>.json` (`0600`). |
| Frontend | App-owned Svelte `5` (runes mode), Tailwind CSS `4` + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3+`, `openapi-fetch`, `marked` + `dompurify` | Starter UI copied once from `template/web/` and owned by each app so layouts, navigation, and chrome evolve independently without frontend package lock-in. |
| Container & CD | Multi-stage `Dockerfile` (`cargo-chef` dependency layer) -> `gcr.io/distroless/cc-debian12:nonroot`, GHCR | Single binary with embedded `web/build`, cached third-party crate builds, built-in `["/app", "healthcheck"]` probe, immutable `:sha-<40hex>` tags, and serialized `:main` promotion. |

## Key Invariants

### 1. Decoupled OpenAPI Generation (`template/src/bin/openapi.rs`)

`template/src/bin/server.rs` owns `#[derive(Embed)] #[folder = "web/build"]` (zero `rust-embed` dependency in `crates/rust-home-server`), while `template/src/lib.rs` composes `core_openapi_router(&META, ...)` + `routes::app_routes()`. Because `openapi` calls `split_for_parts()` without touching `rust-embed` or `PgPool`, `make spec` runs cleanly with neither `web/build` nor `DATABASE_URL`. CI's `test` job runs `make spec` before building `template/web/build` and without `DATABASE_URL` to enforce zero contract drift on every PR.

### 2. Edge Auth by Default & Optional Local Auth

In `APP_ENV=production`, the server requires either `FORWARD_AUTH_SECRET` (trusted reverse-proxy `forward_auth`, e.g. Caddy + `oauth2-proxy`) or `CF_ACCESS_*` (Cloudflare Access JWTs), unless `ALLOW_LOCAL_AUTH=true` is explicitly set. In `APP_ENV=development` (or with `ALLOW_LOCAL_AUTH=true`), users can register and sign in with email and password (`users`), sessions (`sessions`), and personal access tokens (`api_tokens`).

### 3. Cookie vs. Bearer Separation & CSRF Defense

- Browser requests authenticate via the app's configured `AppMeta.session_cookie` (`HttpOnly`, `SameSite=Lax`, `Secure` in `APP_ENV=production`) with a 30-day TTL renewed when fewer than 15 days remain.
- Unsafe cookie-authenticated methods must pass `security_middleware`: `Sec-Fetch-Site: cross-site` is rejected immediately, and any present `Origin` header must match the request `Host`.
- Personal access tokens (`Authorization: Bearer pat_<uuid>_<secret>`) hash secrets with SHA-256 and compare digests in constant time (`subtle::ConstantTimeEq`). When an `Authorization` header is present, session cookies are ignored so a malformed or revoked bearer token never silently succeeds via ambient browser state.
- `/api/tokens` management endpoints require `SessionUser` (cookie session only), preventing a leaked bearer token from minting replacement tokens.

### 4. Commit-First Mutations & Compensating Undo

`AppShell` mounts `ToastProvider` (`template/web/src/components/ToastProvider.svelte`) so feature views can offer undo without delaying writes behind client timers. Mutations commit to the server first and display the 6.5-second undo toast only after `2xx` confirmation, so closing a tab or installed PWA never drops an action. Clicking **Undo** issues a compensating API call (such as `POST /api/<resource>/{id}/restore` against a `deleted_at` soft-delete or a `PATCH` guarded by `expectedUpdatedAt`), while keeping credential revocations (`DELETE /api/tokens/{id}`) immediate and non-undoable.

### 5. Offline Shell, Cached Reads & Idempotent Mutation Outbox

- **Atomic Service Worker shell**: Vite's `generateBundle` plugin hashes `sw-core.ts`, `index.html`, emitted `assets/*`, and `template/web/public/*` into `BUILD_HASH` and emits a classic-script `web/build/sw.js` (zero external dependencies; `template/src/bin/openapi.rs` stays independent of `web/build`). `/api/*`, `/healthz`, `/sw.js`, `/cdn-cgi/*`, and `/oauth2/*` always bypass the Service Worker so API traffic and edge auth flows never poison the shell cache. Waiting updates show a discreet avatar dot and Settings reload row rather than an alert banner, and auto-apply on boot or >= 5-minute background resume when safe (guarded by `sessionStorage` cooldown, zero temporary in-memory outbox items, no focused editor or open modal, and `registerSwAutoReloadVeto`).
- **Offline-aware identity & per-user IndexedDB**: `AuthProvider` hydrates from `localStorage` on cold offline launch and revalidates online (`redirect: "manual"` separates edge auth redirects from network errors and real `401` rejections). Per-user IndexedDB (`<slug>-offline-<userId>`) stores `read_cache` and `outbox` separately; `401` and user switches clear `read_cache` while keeping `outbox` intact, and explicit `logout()` deletes the entire database after confirming if unsynced changes remain.
- **Replay-safe backend deduplication**: `crates/rust-home-server/src/idempotency.rs` (layered inside `security_middleware`) deduplicates authenticated unsafe `/api/*` writes carrying `Idempotency-Key` in PostgreSQL (`idempotency_keys`, 7-day retention) so flaky-network retries never duplicate created records, while releasing claims on retryable `429`/`5xx`/`401`/`403` responses and letting user-triggered retries mint a fresh key.

### 6. Opt-In Outbound LLM Client (`crates/rust-home-server/src/llm/`)

`rust_home_server::llm` stays decoupled from `config::Config` and `routes::AppState` so apps without LLM features incur zero startup requirements and `openapi` remains credential-free. `LlmConfig::from_env()` returns `Ok(None)` when no LLM variables are set, redacts `ApiKey` in `Debug` and bounded 4 KiB HTTP error snippets, disables HTTP redirects (`redirect::Policy::none()`), enforces a single total request deadline across headers and body, and resolves `max_output_tokens`, `context_window`, `temperature`, `reasoning_effort`, `model`, and `timeout` across four overridable tiers (`CompletionRequest` -> per-provider env/config -> global `LLM_*` -> built-in defaults).

