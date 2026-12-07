# AGENTS.md

Guidance for AI coding agents working in `robert-crandall/rust-home-server`.

## Overview

`rust-home-server` is a single-repository Cargo workspace containing two members:

- **`crates/rust-home-server/` (`rust_home_server` library crate)**: Versioned backend foundation depended on by downstream homelab apps via Git tag/rev (`axum 0.8`, `sqlx 0.8` + PostgreSQL 18, `utoipa` + `utoipa-axum`, `chrono-tz`, Argon2id sessions + `pat_` bearer tokens, `FORWARD_AUTH_SECRET`, `CF_ACCESS_*`, household profiles, optional file uploads, optional Web Push, `Idempotency-Key` middleware, and opt-in `llm` client). Parameterized via `AppMeta` and composable `core_openapi_router<S>` / `finalize_router<S>` (`AppState: FromRef<S>`).
- **`template/` (`home-app` starter app)**: Runnable starter app depending on `rust-home-server` (`src/bin/{server,openapi,mcp}.rs`) plus an **app-owned Svelte 5 frontend** (`template/web/`: runes mode via `@sveltejs/vite-plugin-svelte` + `svelte-check`, Tailwind CSS `4` + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3+`, `openapi-fetch` + `openapi-typescript`). Extracted into standalone repos via `scripts/scaffold.sh` (`make scaffold`).
- **Dependency cooldown**: `template/web/bunfig.toml` sets `minimumReleaseAge = 604800` (7 days) for newly resolved Bun packages (already-locked entries in `template/web/bun.lock` are not rechecked), and `.github/dependabot.yml` sets `cooldown.default-days: 7` across Cargo, Bun, GitHub Actions, and Docker updates. Cargo has no stable install-time equivalent yet, so avoid manually adding crate or package versions published within the last 7 days; for a confirmed security fix in Bun, temporarily add the package to `minimumReleaseAgeExcludes` under `[install]` in `template/web/bunfig.toml` and remove it once 7 days have passed.

## Authentication & Security Model

- Production (`APP_ENV=production`) fails closed unless edge auth is configured (`FORWARD_AUTH_SECRET` for LAN `oauth2-proxy` or `CF_ACCESS_*` for Cloudflare Access), or `ALLOW_LOCAL_AUTH=true` is explicitly set to opt into local email/password auth. Local development (`APP_ENV=development` or unset) allows local password auth out of the box without a proxy.
- Browser mutations (`/api/...` unsafe methods) are protected by `HttpOnly; SameSite=Lax` cookies (named from `AppMeta.session_cookie`) plus `Sec-Fetch-Site` / `Origin` CSRF checks in `crates/rust-home-server/src/auth.rs`.
- Bearer token callers (`Authorization: Bearer pat_<uuid>_<secret>`) bypass cookie and edge-auth fallback completely: if an `Authorization` header is present, cookies and proxy/CF headers are never consulted.
- Trusted reverse-proxy `forward_auth` (`FORWARD_AUTH_SECRET`, >= 32 printable ASCII chars, mutually exclusive with `CF_ACCESS_*`) authenticates browser requests via `X-Forward-Auth-Secret` + `X-Auth-Request-Email` using the same `lower(email)` user provisioning path as Cloudflare Access so `users.id` is portable across both modes. When enabled, local password auth is disabled and browser sessions fail closed without valid proxy headers.

## Single-Source-of-Truth API Contract

1. Add or update core Axum handlers and `#[derive(ToSchema)]` structs in `crates/rust-home-server/src/routes.rs` (or app routes in `template/src/routes.rs`).
2. Run `make spec` to regenerate both `template/docs/openapi.json` and `template/web/src/lib/api/schema.d.ts`.
3. Never hand-edit `template/docs/openapi.json` or `template/web/src/lib/api/schema.d.ts`. CI's `test` job runs `make spec` before `template/web/build` exists and without `DATABASE_URL`, failing on any diff.
4. Keep `#[derive(Embed)]` isolated to `template/src/bin/server.rs` (zero `rust-embed` dependency in `crates/rust-home-server`) so `openapi` never depends on `web/build`.
5. Keep `[profile.release.build-override] debug = 1` in root `Cargo.toml` (and appended by `scripts/scaffold.sh` into scaffolded repos) so macOS `ld`/`dyld` links `sqlx-macros` cleanly during `--release` builds.

## Svelte 5, UI, Undo & Offline Rules (`template/web/`)

See [`template/AGENTS.md`](template/AGENTS.md) for the full Svelte 5 (runes mode), ADHD-friendly UI/theme, commit-first undo, and offline sync rules for the starter frontend under `template/web/`.

## Core Backend Features (`crates/rust-home-server/`)

- **Backend `Idempotency-Key` Middleware (`crates/rust-home-server/src/idempotency.rs`, `crates/rust-home-server/migrations/20261201074209_idempotency_keys.sql`)**: Layered inside `security_middleware` on authenticated unsafe `/api/*` routes (excluding `/api/auth/*`, `/api/tokens*`, `/api/push*`, and `POST /api/files`). Caches `2xx` and permanent `4xx` responses for 7 days per `(user_id, key)`; never caches `401`, `403`, `408`, `425`, `429`, or `5xx`; returns `422` on payload mismatch and `503` (`Retry-After: 1`) on concurrent in-flight duplicates.
- **Optional Web Push Notifications (`crates/rust-home-server/src/notify/`, `crates/rust-home-server/migrations/20261205024407_push_subscriptions.sql`, `template/web/src/lib/push.ts`, `template/web/src/components/SettingsView.svelte`)**: Enabled when `VAPID_PUBLIC_KEY`, `VAPID_PRIVATE_KEY`, and `VAPID_SUBJECT` are all set (validated for P-256 keypair derivation and subject at startup; all three unset cleanly disables push). Routes are `SessionUser`-only (rejecting PATs): `GET /api/push/vapid-public-key`, `GET /api/push/subscriptions`, `POST /api/push/subscribe` (atomic 20-subscription per-user cap with oldest eviction and deadlock retry, validating `https://` public endpoints and on-curve P-256/16-byte `auth` keys), `POST /api/push/unsubscribe` (always active even when VAPID is disabled), and `POST /api/push/test`. `rust_home_server::notify::PushService::send_to_user` delivers RFC 8291 `aes128gcm` + RFC 8292 VAPID payloads through a hardened `reqwest` client (dial-time SSRF DNS IP blocklist, `.no_proxy()`, `redirect::Policy::none()`) and key-fenced deletes expired `404`/`410` rows. `template/web/src/lib/offline/sw-core.ts` and `template/web/vite.config.ts` share `/sw.js` for offline precaching plus `push` (dropping `Date.now() / 1000 >= expiresAt`, omitting empty `body`) and `notificationclick`; `template/src/bin/server.rs` sends `Cache-Control: no-cache, no-transform` on HTML responses so edge proxies like Cloudflare do not break the service worker's `PRECACHE_INTEGRITY` check (while keeping `/assets/*` eligible for edge compression). `SettingsView.svelte` pre-warms the VAPID public key and active service worker registration so enabling notifications runs in a single tap on iOS/WebKit PWAs; `template/web/src/lib/auth.svelte.ts` removes the server row before logout and locally calls `unsubscribe()` on logout, `401`, and user switch.
- **Optional File Uploads & Image Thumbnails (`crates/rust-home-server/src/files.rs`, `crates/rust-home-server/migrations/20261205014918_files.sql`)**: Enabled only when `UPLOAD_DIR` points to an existing writable directory (probed at startup via exclusive create/write/rename/delete without `create_dir_all`; unset, missing, or unwritable paths warn when set and keep booting with `uploadsEnabled: false` on `/api/app` and `503` on `/api/files*`). `POST /api/files` bypasses idempotency buffering, applies a route-level `DefaultBodyLimit` matching `UPLOAD_MAX_BYTES` (default 25 MiB + 64 KiB multipart framing headroom, with exact byte enforcement while streaming to `0600` temp files), sniffs content type from magic bytes, and generates bounded 512px JPEG thumbnails (50 MP pixel cap, 256 MiB decoder alloc cap, JPEG EXIF orientation 1..=8) for JPEG/PNG/GIF/WebP without failing uploads on undecodable images. Downloads and thumbnails are owner-scoped (`404` for non-owners) with `Cache-Control: private, no-cache`, `X-Content-Type-Options: nosniff`, and safe `Content-Disposition`.
- **`scripts/scaffold.sh` placeholder invariant**: `template/` uses disjoint placeholders (`owner/home-app`, `Home App`, `home-app`, `home_app`) so single-pass rendering never touches `rust-home-server` / `rust_home_server` library dependency references. Keep any new template storage/cache prefixes in lowercase `home-app` and avoid unmapped placeholder casing variants. `scripts/scaffold.sh` also writes `.template-version` (40-char template commit SHA) and seeds a standalone `Cargo.lock`.

## Outbound LLM Client (`crates/rust-home-server/src/llm/`)

- `rust_home_server::llm` (`mod.rs`, `config.rs`, `wire.rs`, `schema.rs`, `sse.rs`) is an opt-in Chat Completions client supporting OpenAI and OpenRouter (blocking `complete`, structured `CompletionRequest::response_schema` / `complete_json`, pull-based SSE `stream`, and an object-safe `Completer` trait for `Arc<dyn Completer>` decorators and stubs) without coupling base server `Config` or `AppState` to LLM credentials.
- Resolution order is strictly `CompletionRequest` -> per-provider (`OPENAI_*` / `OPENROUTER_*`) -> global (`LLM_*`) -> built-in defaults (`max_output_tokens = 16_384`, `context_window = 128_000`, `timeout = 120s`, `temperature` and `reasoning_effort` omitted). Use `ParamOverride::Unset` (or `=unset` in env) to clear inherited optional defaults.
- `timeout` is always a total request deadline across headers and body consumption, redirects are disabled (`redirect::Policy::none()`), and error bodies are capped at 4 KiB before API key redaction and trailing partial-key trimming.

## Database Migrations (`crates/rust-home-server/migrations/`)

- Always prefix new SQL migrations with a 14-digit UTC timestamp (`YYYYMMDDHHMMSS_<snake_case>.sql`, created via `make migration NAME=<snake_case>`). Never use sequential `0001_`/`0004_` prefixes.
- Never rename or edit a migration that has already run against a database (`sqlx::migrate!` verifies both version and SHA-384 checksum).
- `rust_home_server::db::CORE_MIGRATOR` embeds core migrations inside the library crate. `db::connect_and_migrate_with` merges `CORE_MIGRATOR` and a downstream app's `APP_MIGRATOR` into one strict sorted SQLx `Migrator`, rejecting duplicate versions before touching Postgres. Legacy downstream apps that still have frozen sequential `000N_` files retain them in `APP_MIGRATOR` and pass the equivalent timestamped core version numbers in `skip_core_versions`.

## Commands

- `make scaffold DEST=../my-app MODULE=github.com/you/app NAME="My App" ICON=path/to/icon.png` - extract `template/` into a standalone repo pinned to a `rust-home-server` Git tag/rev.
- `make icons ICON=path/to/icon.png` - regenerate `template/web/public/icon-192.png` and `icon-512.png`.
- `make migration NAME=add_items` - create a new empty UTC timestamped core migration (`crates/rust-home-server/migrations/YYYYMMDDHHMMSS_add_items.sql`).
- `make setup` - install template frontend dependencies, copy `template/.env` if absent, and build `template/web/build`.
- `make dev` - start the template Rust API server on `:8080` and Vite HMR on `:5173`.
- `make spec` - regenerate `template/docs/openapi.json` and `template/web/src/lib/api/schema.d.ts`.
- `make check` - run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and template `svelte-check`.
- `make test` - run workspace Rust unit + integration tests (`TEST_DATABASE_URL` enables Postgres tests) and template frontend Vitest tests.
- `make install-mcp` / `make mcp-token` / `make mcp-config` - install and configure `home-app-mcp` for local `stdio` MCP clients.
