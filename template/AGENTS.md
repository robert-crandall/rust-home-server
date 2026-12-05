# AGENTS.md

Guidance for AI coding agents working in `owner/home-app`.

## Architecture

- **Shared backend (`rust_home_server` crate)**: Auth (Argon2id cookies, `pat_` bearer tokens, `FORWARD_AUTH_SECRET`, `CF_ACCESS_*`), PostgreSQL core migrations (`rust_home_server::db::CORE_MIGRATOR`), household profiles, IANA timezones, file uploads, Web Push, `Idempotency-Key` middleware, and opt-in outbound LLM client (`rust_home_server::llm`). Upgrade by bumping the `rust-home-server` git tag/rev in `Cargo.toml` and running `cargo update -p rust-home-server`.
- **App backend (`src/`)**:
  - `src/lib.rs` defines `META` (`AppMeta`), `APP_MIGRATOR`, `build_openapi_router`, `openapi_spec`, and `build_router`.
  - `src/routes.rs` registers app-specific API routes merged into `core_openapi_router(&META, ...)` before `finalize_router` so app routes inherit OpenAPI generation, CSRF/origin defense, and `Idempotency-Key` deduplication.
  - `src/bin/server.rs` owns `#[derive(Embed)] #[folder = "web/build"]` so `src/bin/openapi.rs` stays independent of `web/build` and `DATABASE_URL`.
  - `src/bin/mcp.rs` exposes local `stdio` MCP tools using `rust_home_server::apiclient::{ApiClient, ClientConfig}`.
- **App-owned frontend (`web/`)**: Solid `2.0`, Tailwind CSS `4` + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3+`, `openapi-fetch` + `openapi-typescript`. Layout and chrome (`AppShell`, navigation, domain views) are 100% app-owned; replace or reshape `AppShell.tsx` freely to fit this app.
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
- **Sticky desktop sidebars**: Pin persistent desktop navigation sidebars (`md:sticky md:top-0 md:self-start md:h-dvh md:overflow-y-auto`), and when a fixed mobile drawer shares the selector, reset `align-self: auto; height: auto` alongside `position: fixed; inset: 0 auto 0 0; overscroll-behavior: contain`.
- **DaisyUI 5 + semantic theme tokens**: Configure DaisyUI 5 themes (`light` and `dark`, with `themes: false`) and semantic `@theme` tokens in `web/src/themes.css`, keeping only minimal `@layer base` / `@layer utilities` recipes in `web/src/app.css`. Never hardcode hex palettes or `dark:` color patches inside components.
- **Zero-FOUC theme switching**: `web/public/theme.js` owns `window.appTheme` (`system`, `light`, `dark`); UI controls call `window.appTheme` instead of duplicating `localStorage` logic.
- **Sanitized GitHub-Flavored Markdown (`<Markdown>`)**: Use `web/src/components/Markdown.tsx` for user-authored prose or notes; customize colors via `--md-*` CSS custom properties in `web/src/themes.css`.

## Commit-First Mutations & Compensating Undo

- **Commit first, never delay submission**: Send every mutation to the HTTP API immediately and call `useToast().showToast(message, undo)` only after a confirmed `2xx` response. Never hold writes in client-side `setTimeout` timers.
- **Soft-delete + restore**: Model user-recoverable deletes with a nullable `deleted_at TIMESTAMPTZ` column and a compensating `POST /api/<resource>/{id}/restore` endpoint.
- **Optimistic concurrency on undo**: Capture the confirmed response's `updatedAt` string verbatim (never re-format through `new Date(...).toISOString()`) and send it as `expectedUpdatedAt` on compensating undo requests so Undo returns `409 Conflict` instead of overwriting concurrent edits.
- **Compensating callback contract**: `openapi-fetch` resolves rather than throws on non-`2xx` responses, so inspect `error` inside the `undo` callback and return `false` or throw `new Error(error.error)` on failure.
- **Irreversible security actions**: Keep credential revocations and sign-out immediate and non-undoable.

## Offline Capabilities & Sync Architecture

- **Build-time Service Worker (`web/vite.config.ts` -> `web/build/sw.js`)**: `web/src/lib/offline/sw-core.ts` is import-free, unit-tested in Vitest, and emitted as a classic script IIFE with a SHA-256 `BUILD_HASH`. `/api/*`, `/healthz`, `/sw.js`, `/cdn-cgi/*`, and `/oauth2/*` bypass the Service Worker.
- **Offline-aware Auth (`web/src/lib/auth.tsx`)**: Hydrates synchronously from `localStorage` (`home-app:auth:v1`), keeps cached identity on network errors/`5xx`, clears auth + `read_cache` (preserving `outbox`) on `401` or user switch, and deletes the IndexedDB database on explicit sign-out.
- **IndexedDB Read Cache & Ordered Lane Outbox (`web/src/lib/offline/`)**: Use `useOffline().cache()` for user-scoped SWR reads and `useOffline().enqueue(...)` for offline-capable mutations (replayed FIFO per `lane` with UUIDv4 `Idempotency-Key` headers backed by `rust_home_server::idempotency`).

## Commands

- `make setup` - install frontend deps, initialize `.env`, build `web/build`.
- `make dev` - start Rust API server (`:8080`) and Vite HMR (`:5173`).
- `make spec` - regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
- `make check` - run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `tsc --noEmit`.
- `make test` - run Rust tests and Vitest suite.
- `make migration NAME=<snake_case>` - create a UTC-timestamped SQL migration.
- `make icons ICON=path/to/icon.png` - regenerate `web/public/icon-192.png` and `web/public/icon-512.png`.
