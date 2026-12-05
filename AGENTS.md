# AGENTS.md

Guidance for AI coding agents working in `robert-crandall/rust-home-server`.

## Overview

`rust-home-server` is a self-hosted homelab web application and local `stdio` MCP server starter built on **Rust + Solid 2.0**.

- **Backend**: Rust 2024 (`1.95+`), Axum `0.8`, SQLx `0.8` (PostgreSQL 18), `utoipa` + `utoipa-axum` (OpenAPI 3.1), `chrono-tz` embedded IANA timezone + civil-date helpers (`src/timezone.rs`), Argon2id sessions + `pat_` personal access tokens, `rust-embed` SPA serving.
- **MCP server**: `rust-home-server-mcp` (`rmcp` over local `stdio`), talking to the HTTP API using `~/.config/rust-home-server.json` (`MCP_APP_URL` / `MCP_APP_TOKEN` overrides).
- **Frontend**: Solid `2.0` (`solid-js@2.0.0-rc.*`, `@solidjs/web`, `@solidjs/vite-plugin`), Tailwind CSS `4` (`@tailwindcss/vite`) + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3.x`, and `openapi-fetch` + `openapi-typescript`.
- **Dependency cooldown**: `web/bunfig.toml` sets `minimumReleaseAge = 604800` (7 days) for newly resolved Bun packages (already-locked entries in `web/bun.lock` are not rechecked), and `.github/dependabot.yml` sets `cooldown.default-days: 7` across Cargo, Bun, GitHub Actions, and Docker updates. Cargo has no stable install-time equivalent yet, so avoid manually adding crate or package versions published within the last 7 days; for a confirmed security fix in Bun, temporarily add the package to `minimumReleaseAgeExcludes` under `[install]` in `web/bunfig.toml` and remove it once 7 days have passed.

## Authentication & Security Model

- Production (`APP_ENV=production`) fails closed unless edge auth is configured (`FORWARD_AUTH_SECRET` for LAN `oauth2-proxy` or `CF_ACCESS_*` for Cloudflare Access), or `ALLOW_LOCAL_AUTH=true` is explicitly set to opt into local email/password auth. Local development (`APP_ENV=development` or unset) allows local password auth out of the box without a proxy.
- Browser mutations (`/api/...` unsafe methods) are protected by `HttpOnly; SameSite=Lax` cookies plus `Sec-Fetch-Site` / `Origin` CSRF checks in `src/auth.rs`.
- Bearer token callers (`Authorization: Bearer pat_<uuid>_<secret>`) bypass cookie and edge-auth fallback completely: if an `Authorization` header is present, cookies and proxy/CF headers are never consulted.
- Trusted reverse-proxy `forward_auth` (`FORWARD_AUTH_SECRET`, >= 32 printable ASCII chars, mutually exclusive with `CF_ACCESS_*`) authenticates browser requests via `X-Forward-Auth-Secret` + `X-Auth-Request-Email` using the same `lower(email)` user provisioning path as Cloudflare Access so `users.id` is portable across both modes. When enabled, local password auth is disabled and browser sessions fail closed without valid proxy headers.

## Single-Source-of-Truth API Contract

1. Add or update Axum handlers and request/response `#[derive(ToSchema)]` structs in `src/routes.rs` (or domain route modules wired into `routes::build_openapi_router`).
2. Run `make spec` to regenerate both `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
3. Never hand-edit `docs/openapi.json` or `web/src/lib/api/schema.d.ts`. CI's `test` job runs `make spec` before `web/build` exists and without `DATABASE_URL`, failing on any diff.
4. Keep `#[derive(Embed)]` isolated to `src/bin/server.rs` so `cargo run --bin openapi` never depends on `web/build`.
5. Keep `[profile.release.build-override] debug = 1` in `Cargo.toml` so macOS `ld`/`dyld` links `sqlx-macros` cleanly during `--release` builds without changing the stripped release binaries.

## Solid 2.0 Rules (Do Not Write Solid 1.x or React)

Read `web/node_modules/solid-js/CHEATSHEET.md` whenever touching `web/`. Solid 2.0 differs from Solid 1.x and React in ways that compiler and runtime diagnostics enforce:

1. **Imports & JSX**:
   - `tsconfig.json` must keep `"jsx": "preserve"` and `"jsxImportSource": "@solidjs/web"`.
   - Import `render` and `type JSX` from `"@solidjs/web"`.
   - Import `createSignal`, `createMemo`, `createEffect`, `createStore`, `reconcile`, `createContext`, `useContext`, `Show`, `For`, `Switch`, `Match`, `Loading`, `Errored`, `onSettled`, `flush`, `refresh`, and `isPending` from `"solid-js"`. Subpaths `"solid-js/web"` and `"solid-js/store"` do not exist in Solid 2.0.
2. **Effects & Lifecycle**:
   - `createEffect` always takes **two** arguments: `createEffect(() => compute(), (value) => apply(value))`. Never read reactive signals inside the effect callback (`[STRICT_READ_UNTRACKED]`). Prefer derived functions or `createMemo` over syncing signals in an effect.
   - Use `onSettled(() => { ...; return () => cleanup(); })` for DOM mount and cleanup (`onMount` and `onCleanup` are removed).
3. **Context, Props, and HTML Attributes**:
   - Render context directly as `<AuthContext value={store}>` (`<AuthContext.Provider>` is removed).
   - Never destructure `props` in component parameters (`function Card(props: Props)` -> `props.title`). Pass values, not signal accessors (`<Card title={title()} />`).
   - Conditional classes use `class={["base", { active: isSelected() }]}` (`classList` is removed).
   - Use standard lowercase HTML attribute names (`for`, `class`, `minlength`, `maxlength`, `autocomplete`), not React camelCase (`htmlFor`, `className`, `minLength`, `maxLength`).
4. **Testing Reactivity**:
   - Signal and store writes flush on a microtask. In synchronous Vitest assertions, call `flush()` from `"solid-js"` after dispatching events or updating signals before inspecting the DOM.

## ADHD-Friendly UI & Theme Rules

- **One job per view**: Keep primary screens calm and scannable. Put secondary details, long configuration, and setup controls inside progressive disclosures (`<details>` or drawers) rather than showing everything at once.
- **Sticky desktop sidebars**: When an app uses a persistent desktop navigation sidebar, pin it to the viewport so it does not scroll with main page content (`position: sticky; top: 0; align-self: start; height: 100dvh; overflow-y: auto` - or Tailwind `md:sticky md:top-0 md:self-start md:h-dvh md:overflow-y-auto`), and when a fixed mobile drawer shares the same selector, reset `align-self: auto; height: auto` alongside `position: fixed; inset: 0 auto 0 0; overscroll-behavior: contain`.
- **DaisyUI 5 + semantic theme tokens**: Configure DaisyUI 5 themes (`light` and `dark`, with `themes: false` so stock themes do not shadow custom tokens) and semantic `@theme` tokens in `web/src/themes.css`, and keep only minimal `@layer base` / `@layer utilities` recipes in `web/src/app.css` (override DaisyUI component default variables inside `@layer utilities { @layer daisyui.l1.l2.l3 { ... } }` so modifiers and utilities still win). Use DaisyUI component classes and semantic Tailwind utilities (`bg-base-100`, `text-muted`, etc.); never hardcode hex palettes or `dark:` color patches inside components.
- **Zero-FOUC theme switching**: `web/public/theme.js` owns `window.appTheme` (`system`, `light`, `dark`); UI controls call `window.appTheme` instead of duplicating `localStorage` logic.
- **Sanitized GitHub-Flavored Markdown (`<Markdown>`)**: Use `web/src/components/Markdown.tsx` (`<Markdown source={...} inline? class? />`, backed by `web/src/lib/markdown.ts` using `marked` + `dompurify` and styled via `web/src/styles/markdown.css`) for any user-authored prose or notes. Raw HTML is escaped as literal text, links are allowlisted (`https:`, `http:`, `mailto:`, `tel:`, `t3code://threads/<env>/<thread>`, same-origin relative paths), and `t3-thread://v2/<env>/<thread>` links are rewritten to native `t3code://threads/<env>/<thread>` deep links. Downstream themes can customize colors via `--md-*` CSS custom properties in `web/src/themes.css`.

## Commit-First Mutations & Compensating Undo

- **Commit first, never delay submission**: Send every mutation to the HTTP API immediately and call `useToast().showToast(message, undo)` (from `web/src/components/UndoToast.tsx`, already wired into `AppShell`) only after a confirmed `2xx` response. Never hold a write in a client-side `setTimeout` behind an undo toast - closing a browser tab or installed PWA must never drop a user action. Toast expiry, dismissal, or replacement removes the UI undo affordance only; it never commits or rolls back state.
- **Soft-delete + restore for destructive actions**: Model user-recoverable deletes with a nullable `deleted_at TIMESTAMPTZ` column (excluded with `WHERE deleted_at IS NULL` in active queries) and a compensating `POST /api/<resource>/{id}/restore` endpoint.
- **Optimistic concurrency on undo**: Capture the confirmed mutation response's `updatedAt` string verbatim (never re-format through `new Date(...).toISOString()`, which truncates PostgreSQL microseconds) and send it as `expectedUpdatedAt` on compensating undo requests so Undo returns `409 Conflict` instead of overwriting concurrent edits from another tab or MCP.
- **Compensating callback contract**: `openapi-fetch` resolves rather than throws on non-`2xx` responses, so inspect `error` inside the `undo` callback and return `false` or throw `new Error(error.error)` on failure; on `2xx`, reconcile or reload local UI state before returning.
- **Irreversible security actions**: Keep credential and session revocations (such as personal access token revocation in `SettingsView` and sign-out) immediate and non-undoable.

## Offline Capabilities & Sync Architecture

- **Build-time Service Worker (`web/vite.config.ts` -> `web/build/sw.js`)**: `web/src/lib/offline/sw-core.ts` is import-free, unit-tested in Vitest, and emitted as a classic script IIFE at `web/build/sw.js` with a content SHA-256 `BUILD_HASH` covering `index.html`, emitted `assets/*`, and every static file in `web/public/`. Navigations and precached assets serve atomically from the active versioned cache; `/api/*`, `/healthz`, `/sw.js`, and `/cdn-cgi/*` always bypass the Service Worker. New deploys stage in `waiting` and surface a calm **Reload** button via `OfflineStatusBar`.
- **Offline-aware Auth (`web/src/lib/auth.tsx`)**: Hydrates synchronously from `localStorage` (`rust-home-server:auth:v1`) so cold-launching an installed PWA offline stays inside `AppShell`. Background revalidation keeps cached identity on `TypeError` or `5xx`, surfaces Cloudflare Access `opaqueredirect` without wiping unsynced changes, clears auth + `read_cache` (preserving `outbox`) on real `401` or user switch, and deletes the user's IndexedDB database on explicit sign-out (prompting for confirmation when unsynced changes exist).
- **IndexedDB Read Cache & Ordered Lane Outbox (`web/src/lib/offline/`)**:
  - Use `useOffline().cache()` (`buildCacheKey` + `swr`) for user-scoped stale-while-revalidate reads. When a lane has pending outbox items, re-apply optimistic local state on top of cached or fresh reads.
  - Use `useOffline().enqueue(...)` for offline-capable mutations. Every item persists to IndexedDB before network send with a UUIDv4 `Idempotency-Key` header and replays FIFO per `lane` (`resourceKey`). `409` or permanent `4xx` pauses only that lane and surfaces Retry (minting a fresh `Idempotency-Key`) and Discard inside `OfflineStatusBar`.
  - Commit-first mutations still apply online: only show an undo toast after confirmed `2xx` (never pretend an offline-queued write is server-confirmed).
- **Backend `Idempotency-Key` Middleware (`src/idempotency.rs`, `migrations/20261201074209_idempotency_keys.sql`)**: Layered inside `security_middleware` on authenticated unsafe `/api/*` routes (excluding `/api/auth/*`, `/api/tokens*`, `/api/push*`, and `POST /api/files`). Caches `2xx` and permanent `4xx` responses for 7 days per `(user_id, key)`; never caches `401`, `403`, `408`, `425`, `429`, or `5xx`; returns `422` on payload mismatch and `503` (`Retry-After: 1`) on concurrent in-flight duplicates.
- **Optional Web Push Notifications (`src/notify/`, `migrations/20261205024407_push_subscriptions.sql`, `web/src/lib/push.ts`)**: Enabled when `VAPID_PUBLIC_KEY`, `VAPID_PRIVATE_KEY`, and `VAPID_SUBJECT` are all set (validated for P-256 keypair derivation and subject at startup; all three unset cleanly disables push). Routes are `SessionUser`-only (rejecting PATs): `GET /api/push/vapid-public-key`, `GET /api/push/subscriptions`, `POST /api/push/subscribe` (atomic 20-subscription per-user cap with oldest eviction and deadlock retry, validating `https://` public endpoints and on-curve P-256/16-byte `auth` keys), `POST /api/push/unsubscribe` (always active even when VAPID is disabled), and `POST /api/push/test`. `app::notify::PushService::send_to_user` delivers RFC 8291 `aes128gcm` + RFC 8292 VAPID payloads through a hardened `reqwest` client (dial-time SSRF DNS IP blocklist, `.no_proxy()`, `redirect::Policy::none()`) and key-fenced deletes expired `404`/`410` rows. `web/src/lib/offline/sw-core.ts` and `web/vite.config.ts` share `/sw.js` for offline precaching plus `push` (dropping `Date.now() / 1000 >= expiresAt`, omitting empty `body`) and `notificationclick`; `web/src/lib/auth.tsx` removes the server row before logout and locally calls `unsubscribe()` on logout, `401`, and user switch.
- **Optional File Uploads & Image Thumbnails (`src/files.rs`, `migrations/20261205014918_files.sql`)**: Enabled only when `UPLOAD_DIR` points to an existing writable directory (probed at startup via exclusive create/write/rename/delete without `create_dir_all`; unset, missing, or unwritable paths warn when set and keep booting with `uploadsEnabled: false` on `/api/app` and `503` on `/api/files*`). `POST /api/files` bypasses idempotency buffering, applies a route-level `DefaultBodyLimit` matching `UPLOAD_MAX_BYTES` (default 25 MiB + 64 KiB multipart framing headroom, with exact byte enforcement while streaming to `0600` temp files), sniffs content type from magic bytes, and generates bounded 512px JPEG thumbnails (50 MP pixel cap, 256 MiB decoder alloc cap, JPEG EXIF orientation 1..=8) for JPEG/PNG/GIF/WebP without failing uploads on undecodable images. Downloads and thumbnails are owner-scoped (`404` for non-owners) with `Cache-Control: private, no-cache`, `X-Content-Type-Options: nosniff`, and safe `Content-Disposition`.
- **`scripts/init.sh` naming invariant**: Keep any new template storage/cache prefixes in lowercase `rust-home-server` so `make init` renames them cleanly with zero leftover hits. `make init` also writes `.template-version` (40-char template commit SHA) in initialized downstream repos so automated sync tasks can diff template updates from that baseline.

## Outbound LLM Client (`src/llm/`)

- `app::llm` (`src/llm/mod.rs`, `src/llm/config.rs`, `src/llm/wire.rs`, `src/llm/schema.rs`, `src/llm/sse.rs`) is an opt-in Chat Completions client supporting OpenAI and OpenRouter (blocking `complete`, structured `CompletionRequest::response_schema` / `complete_json`, pull-based SSE `stream`, and an object-safe `Completer` trait for `Arc<dyn Completer>` decorators and stubs) without coupling base server `Config` or `AppState` to LLM credentials.
- Resolution order is strictly `CompletionRequest` -> per-provider (`OPENAI_*` / `OPENROUTER_*`) -> global (`LLM_*`) -> built-in defaults (`max_output_tokens = 16_384`, `context_window = 128_000`, `timeout = 120s`, `temperature` and `reasoning_effort` omitted). Use `ParamOverride::Unset` (or `=unset` in env) to clear inherited optional defaults.
- `timeout` is always a total request deadline across headers and body consumption, redirects are disabled (`redirect::Policy::none()`), and error bodies are capped at 4 KiB before API key redaction and trailing partial-key trimming.


## Database Migrations (`migrations/`)

- Always prefix new SQL migrations with a 14-digit UTC timestamp (`YYYYMMDDHHMMSS_<snake_case>.sql`, created via `make migration NAME=<snake_case>`). Never use sequential `0001_`/`0004_` prefixes, which collide in `_sqlx_migrations` when syncing template migrations into downstream apps.
- Never rename or edit a migration that has already run against a database (`sqlx::migrate!` verifies both version and SHA-384 checksum). When syncing template updates into an older downstream app that still has sequential `000N_` files, compare template migrations by schema/content: keep already-applied files untouched (listing them in `LEGACY_SEQUENTIAL_MIGRATIONS` in `tests/integration.rs`), skip any timestamped template migration whose SQL was already applied under an earlier filename, and pull only template migrations the app does not have yet.

## Commands

- `make init MODULE=github.com/you/app NAME="My App" ICON=path/to/icon.png` - rename all template references and generate new PWA icons (`web/public/icon-192.png`, `web/public/icon-512.png`) from a square PNG (`>= 512x512`, distinct from the default template icon).
- `make icons ICON=path/to/icon.png` - regenerate `web/public/icon-192.png` and `web/public/icon-512.png` from a square PNG (`>= 512x512`).
- `make migration NAME=add_items` - create a new empty UTC timestamped migration (`migrations/YYYYMMDDHHMMSS_add_items.sql`).
- `make setup` - install frontend dependencies, copy `.env` if absent, and build `web/build`.
- `make dev` - start the Rust API server on `:8080` and Vite HMR on `:5173`.
- `make spec` - regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
- `make check` - run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and frontend `tsc --noEmit`.
- `make test` - run Rust unit + integration tests (`TEST_DATABASE_URL` enables Postgres tests) and frontend Vitest tests.
- `make install-mcp` / `make mcp-token` / `make mcp-config` - install and configure `rust-home-server-mcp` for local `stdio` MCP clients.
