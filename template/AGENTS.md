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

## Single-Source-of-Truth API Contract

1. Add or update Axum handlers and `#[derive(ToSchema)]` structs in `src/routes.rs` (or domain modules merged in `src/routes.rs`).
2. Run `make spec` to regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
3. Never hand-edit `docs/openapi.json` or `web/src/lib/api/schema.d.ts`. CI runs `make spec` before `web/build` exists and without `DATABASE_URL` and fails on any diff.

## Database Migrations (`migrations/`)

- Create new app migrations with `make migration NAME=<snake_case>` (`YYYYMMDDHHMMSS_<snake_case>.sql`). Never use sequential `000N_` prefixes.
- Never rename or edit a migration that has already run (`sqlx::migrate!` verifies version and SHA-384 checksum).
- `rust_home_server::db::connect_and_migrate_with` merges `CORE_MIGRATOR` and `APP_MIGRATOR` into one strict sorted migrator and rejects duplicate versions before touching Postgres.

## Solid 2.0 Rules (Do Not Write Solid 1.x or React)

Read `web/node_modules/solid-js/CHEATSHEET.md` whenever touching `web/`.

1. Import `render` and `type JSX` from `"@solidjs/web"`; import reactive primitives and control flow from `"solid-js"` (subpaths `"solid-js/web"` and `"solid-js/store"` do not exist in Solid 2.0).
2. `createEffect` takes two arguments: `createEffect(() => compute(), (value) => apply(value))`. Use `onSettled` for DOM mount/cleanup.
3. Render context directly as `<AuthContext value={store}>`. Never destructure `props` in component parameters. Use `class={[...]}` (no `classList`) and standard lowercase HTML attributes.
4. Call `flush()` from `"solid-js"` in synchronous Vitest tests after signal/store writes before asserting on the DOM.

## Commands

- `make setup` - install frontend deps, initialize `.env`, build `web/build`.
- `make dev` - start Rust API server (`:8080`) and Vite HMR (`:5173`).
- `make spec` - regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts`.
- `make check` - run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `tsc --noEmit`.
- `make test` - run Rust tests and Vitest suite.
- `make migration NAME=<snake_case>` - create a UTC-timestamped SQL migration.
- `make icons ICON=path/to/icon.png` - regenerate `web/public/icon-192.png` and `web/public/icon-512.png`.
