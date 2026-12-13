<img src="web/public/icon-192.png" width="64" height="64" alt="">

# Home App

Self-hosted homelab web portal and local `stdio` MCP server built on the versioned [`rust-home-server`](https://github.com/robert-crandall/rust-home-server) Rust library crate and an app-owned **Svelte 5** frontend.

## Tech Stack

- **Backend**: Rust 2024 (`1.95+`), [`rust-home-server`](https://github.com/robert-crandall/rust-home-server) (Axum `0.8`, SQLx `0.8` + PostgreSQL `18`, `utoipa` OpenAPI `3.1`, Argon2id sessions + `pat_` bearer tokens, Cloudflare Access / reverse-proxy `forward_auth`, shared household profiles, per-user IANA timezones, optional file uploads, optional Web Push, opt-in LLM client), and `rust-embed` single-binary SPA serving.
- **Frontend**: App-owned Svelte `5` (`web/`, runes mode via `@sveltejs/vite-plugin-svelte` + `svelte-check`), Tailwind CSS `4` + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3+`, `openapi-fetch` + `openapi-typescript`, and installable offline-capable PWA.
- **MCP Server**: `home-app-mcp` (`rmcp` over local `stdio`), reading credentials from `~/.config/home-app.json` or `MCP_APP_URL` / `MCP_APP_TOKEN`.
- **Deployment**: Nonroot distroless container (`ghcr.io/owner/home-app:main`) with built-in healthcheck.

## Local Development

Prerequisites: Rust `1.95+`, Bun `1.3+`, Python `3` (stdlib only, for `make icons`), and PostgreSQL `18+`.

```bash
make setup
# Point DATABASE_URL in .env at a local Postgres database, then:
make dev
```

Vite serves on `http://localhost:5173` and proxies `/api` and `/healthz` to the Rust server on `http://127.0.0.1:8080`.

### Useful Make Targets

- `make icons ICON=path/to/icon.png` - regenerate `web/public/icon-192.png` and `web/public/icon-512.png` from a square PNG (`>= 512x512`).
- `make migration NAME=add_items` - create a new empty UTC timestamped SQL migration (`migrations/YYYYMMDDHHMMSS_add_items.sql`).
- `make spec` - regenerate `docs/openapi.json` and `web/src/lib/api/schema.d.ts` from Rust route definitions.
- `make check` - run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `svelte-check`.
- `make test` - run Rust tests (`TEST_DATABASE_URL` enables Postgres integration tests) and frontend Vitest tests.
- `make build` - produce the standalone release binary at `bin/home-app`.
- `make install-mcp` / `make mcp-token` / `make mcp-config` - install `home-app-mcp` into `~/.local/bin` (ensure `~/.local/bin` is on `PATH`) and configure it for local `stdio` MCP clients.

## Upgrading `rust-home-server`

To pull in new backend capabilities (such as new LLM models, auth fixes, or push updates):

1. Bump the `tag` (or `rev`) on `rust-home-server` in `Cargo.toml`.
2. Run `cargo update -p rust-home-server`.
3. Run `make spec && make check && make test`.
