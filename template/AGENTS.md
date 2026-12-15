# AGENTS.md

Guidance for AI coding agents working in `owner/home-app`.

## Architecture

- **Shared backend (`rust_home_server` crate)**: Auth (Argon2id cookies, `pat_` bearer tokens, `FORWARD_AUTH_SECRET`, `CF_ACCESS_*`), PostgreSQL core migrations (`rust_home_server::db::CORE_MIGRATOR`), household profiles, IANA timezones, file uploads, Web Push, `Idempotency-Key` middleware, and opt-in outbound LLM client (`rust_home_server::llm`). Upgrade by bumping the `rust-home-server` git tag/rev in `Cargo.toml` and running `cargo update -p rust-home-server`.
- **App backend (`src/`)**:
  - `src/lib.rs` defines `META` (`AppMeta`), `APP_MIGRATOR`, `build_openapi_router`, `openapi_spec`, and `build_router`.
  - `src/routes.rs` registers app-specific API routes merged into `core_openapi_router(&META, ...)` before `finalize_router` so app routes inherit OpenAPI generation, CSRF/origin defense, and `Idempotency-Key` deduplication.
  - `src/bin/server.rs` owns `#[derive(Embed)] #[folder = "web/build"]` so `src/bin/openapi.rs` stays independent of `web/build` and `DATABASE_URL`.
  - `src/bin/mcp.rs` exposes local `stdio` MCP tools using `rust_home_server::apiclient::{ApiClient, ClientConfig}`.
- **App-owned frontend (`web/`)**: Svelte `5` (runes mode via `@sveltejs/vite-plugin-svelte` + `svelte-check`), Tailwind CSS `4` + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3+`, `openapi-fetch` + `openapi-typescript`. Layout and chrome (`AppShell`, navigation, domain views) are 100% app-owned; replace or reshape `AppShell.svelte` / `AppShellContent.svelte` freely to fit this app.
- **Dependency cooldown**: `web/bunfig.toml` sets `minimumReleaseAge = 604800` (7 days) for newly resolved Bun packages, and `.github/dependabot.yml` sets `cooldown.default-days: 7`. Keep `axum`, `sqlx`, `utoipa`, and `utoipa-axum` minor/major bumps aligned with `rust-home-server`.

## Authentication & Security Model

- Production (`APP_ENV=production`) fails closed unless edge auth is configured (`FORWARD_AUTH_SECRET` for LAN `oauth2-proxy` or `CF_ACCESS_*` for Cloudflare Access), or `ALLOW_LOCAL_AUTH=true` is explicitly set. Local development allows local password auth out of the box.
- Browser mutations (`/api/...` unsafe methods) are protected by `HttpOnly; SameSite=Lax` cookies (`home_app_session`) plus `Sec-Fetch-Site` / `Origin` CSRF checks.
- Bearer token callers (`Authorization: Bearer pat_<uuid>_<secret>`) bypass cookie and edge-auth fallback completely.

## Single-Source-of-Truth API Contract

1. Add or update Axum handlers and `#[derive(ToSchema)]` structs in `src/routes.rs` (or domain modules merged in `src/routes.rs`).
2. Run `make spec` to regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
3. Never hand-edit `docs/openapi.json` or `web/src/lib/api/schema.d.ts`. CI runs `make spec` before `web/build` exists and without `DATABASE_URL` and fails on any diff.

## Database Migrations (`migrations/`)

- Create new app migrations with `make migration NAME=<snake_case>` (`YYYYMMDDHHMMSS_<snake_case>.sql`). Never use sequential `000N_` prefixes.
- Never rename or edit a migration that has already run (`sqlx::migrate!` verifies version and SHA-384 checksum).
- `rust_home_server::db::connect_and_migrate_with` merges `CORE_MIGRATOR` and `APP_MIGRATOR` into one strict sorted migrator and rejects duplicate versions before touching Postgres.

## Svelte 5 Rules (Runes Mode)

`web/svelte.config.js` enables runes mode for all app `.svelte` and `.svelte.ts` files. Keep `web/` idiomatic Svelte 5:

1. **Runes & Plain Vite SPA**:
   - This app is a plain Vite SPA (`web/index.html` + `web/src/main.ts` -> `web/build/` embedded via `rust-embed`), not SvelteKit. Keep `offlineServiceWorkerPlugin()` in `web/vite.config.ts`.
   - Use `$props()`, `$state()`, `$state.raw()`, `$derived()` / `$derived.by()`, and `$effect()` instead of Svelte 4 `export let` / `$:` / stores.
   - Use `$state.raw` (and `createSignal` in `web/src/lib/reactive.svelte.ts`) for offline cache payloads, outbox snapshots, auth user objects, and any data passed to IndexedDB or `BroadcastChannel` so unproxied values serialize cleanly via `structuredClone` without `DataCloneError`.
2. **Effects & Lifecycle**:
   - `$effect` tracks every reactive read synchronously in its body. Read only the intended trigger values at the top of `$effect`, then wrap imperative calls (`store.startForUser`, `store.setAuthState`, etc.) in `untrack(...)` from `"svelte"`.
   - Use `onMount(() => { ...; return () => cleanup(); })` for DOM listeners, timers, and subscription teardown.
3. **Context, Props, and Events**:
   - Provide stores via `setContext`/`getContext` wrappers (`web/src/lib/auth.svelte.ts`, `web/src/lib/offline/store.svelte.ts`, `web/src/lib/toast.svelte.ts`) mounted by thin provider components (`AuthProvider.svelte`, `OfflineProvider.svelte`, `ToastProvider.svelte`).
   - Use lowercase HTML event attributes (`onclick`, `oninput`, `onchange`, `onsubmit`), not `on:click`.
   - Conditional classes use `class={["base", { active: isSelected }]}`.
4. **Testing Reactivity**:
   - `web/vite.config.ts` sets `resolve.conditions: ["browser"]` when `process.env.VITEST` is truthy so Svelte 5 resolves its browser runtime under `jsdom`.
   - Mount components with `mount` / `unmount` and call `flushSync()` from `"svelte"` after dispatching DOM events or mutating reactive state before inspecting the DOM.

## ADHD-Friendly UI & Theme Rules

- **One job per view**: Keep primary screens calm and scannable. Put secondary details, long configuration, and setup controls inside progressive disclosures (`<details>` or drawers) rather than showing everything at once.
- **Sticky desktop sidebars**: Pin persistent desktop navigation sidebars (`md:sticky md:top-0 md:self-start md:h-dvh md:overflow-y-auto`), and when a fixed mobile drawer shares the selector, reset `align-self: auto; height: auto` alongside `position: fixed; inset: 0 auto 0 0; overscroll-behavior: contain`.
- **DaisyUI 5 + semantic theme tokens**: Configure DaisyUI 5 themes (`light` and `dark`, with `themes: false`) and semantic `@theme` tokens in `web/src/themes.css`, keeping only minimal `@layer base` / `@layer utilities` recipes in `web/src/app.css`. Never hardcode hex palettes or `dark:` color patches inside components.
- **Zero-FOUC theme switching**: `web/public/theme.js` owns `window.appTheme` (`system`, `light`, `dark`); UI controls call `window.appTheme` instead of duplicating `localStorage` logic.
- **Sanitized GitHub-Flavored Markdown (`<Markdown>`)**: Use `web/src/components/Markdown.svelte` for user-authored prose or notes; customize colors via `--md-*` CSS custom properties in `web/src/themes.css`.

## Commit-First Mutations & Compensating Undo

- **Commit first, never delay submission**: Send every mutation to the HTTP API immediately and call `useToast().showToast(message, undo)` only after a confirmed `2xx` response. Never hold writes in client-side `setTimeout` timers.
- **Soft-delete + restore**: Model user-recoverable deletes with a nullable `deleted_at TIMESTAMPTZ` column and a compensating `POST /api/<resource>/{id}/restore` endpoint.
- **Optimistic concurrency on undo**: Capture the confirmed response's `updatedAt` string verbatim (never re-format through `new Date(...).toISOString()`) and send it as `expectedUpdatedAt` on compensating undo requests so Undo returns `409 Conflict` instead of overwriting concurrent edits.
- **Compensating callback contract**: `openapi-fetch` resolves rather than throws on non-`2xx` responses, so inspect `error` inside the `undo` callback and return `false` or throw `new Error(error.error)` on failure.
- **Irreversible security actions**: Keep credential revocations and sign-out immediate and non-undoable.

## Offline Capabilities & Sync Architecture

- **Build-time Service Worker (`web/vite.config.ts` -> `web/build/sw.js`)**: `web/src/lib/offline/sw-core.ts` is import-free, unit-tested in Vitest, and emitted as a classic script IIFE with a SHA-256 `BUILD_HASH`. `/api/*`, `/healthz`, `/sw.js`, `/cdn-cgi/*`, and `/oauth2/*` bypass the Service Worker. New deploys stage in `waiting`, surface a discreet indicator dot on the profile avatar + a manual **Reload** row in `SettingsView` (never an `OfflineStatusBar` alert), and auto-apply on cold boot or after resuming from >= 5 minutes hidden when safe (guarded by `home-app:sw-auto-reload` cooldown, zero in-memory outbox items, no active input/modal, and `registerSwAutoReloadVeto` hooks for active sync or dirty forms).
- **Offline-aware Auth (`web/src/lib/auth.svelte.ts` + `web/src/components/AuthProvider.svelte`)**: Hydrates synchronously from `localStorage` (`home-app:auth:v1`), keeps cached identity on network errors/`5xx`, clears auth + `read_cache` (preserving `outbox`) on `401` or user switch, and deletes the IndexedDB database on explicit sign-out.
- **IndexedDB Read Cache & Ordered Lane Outbox (`web/src/lib/offline/`)**: Use `useOffline().cache()` for user-scoped SWR reads and `useOffline().enqueue(...)` for offline-capable mutations (replayed FIFO per `lane` with UUIDv4 `Idempotency-Key` headers backed by `rust_home_server::idempotency`).

## Commands

- `make setup` - install frontend deps, initialize `.env`, build `web/build`.
- `make dev` - start Rust API server (`:8080`) and Vite HMR (`:5173`).
- `make spec` - regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
- `make check` - run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `svelte-check`.
- `make test` - run Rust tests and Vitest suite.
- `make migration NAME=<snake_case>` - create a UTC-timestamped SQL migration.
- `make icons ICON=path/to/icon.png` - regenerate `web/public/icon-192.png` and `web/public/icon-512.png`.
- `make install-mcp` / `make mcp-token` / `make mcp-config` - install `home-app-mcp` into `~/.local/bin` (ensure `~/.local/bin` is on `PATH`) and configure it for local `stdio` MCP clients.
