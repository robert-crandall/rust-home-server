<img src="template/web/public/icon-192.png" width="64" height="64" alt="">

# Rust Home Server

Single-repository Cargo workspace providing both:

1. **A versioned Rust library crate (`crates/rust-home-server`, `rust_home_server`)** that downstream homelab apps depend on via Git tag or commit (`rust-home-server = { git = "https://github.com/robert-crandall/rust-home-server", tag = "v..." }`), so new features (like LLM models, auth hardening, file uploads, or push fixes) flow down with a version bump.
2. **A runnable starter template (`template/`, package `home-app`)** with thin server/OpenAPI/MCP binaries and an **app-owned Svelte 5 frontend** (`template/web/`). Apps own their UI and layout freely while sharing the Rust backend runtime.

See architecture details in [`docs/tech-stack.md`](docs/tech-stack.md).

## Creating a New App from This Template

1. Prepare a new square PNG icon for your app (at least `512x512`; full-bleed artwork works best on iOS/Android home screens).
2. Scaffold a standalone repository from `template/`:

```bash
make scaffold DEST=../my-app MODULE=github.com/you/my-app NAME="My App" ICON=path/to/my-icon.png
```

Optional overrides:
- `SLUG=my-app` - custom slug/binary/cookie prefix (defaults to `basename $MODULE`).
- `CORE_TAG=v0.1.0` or `CORE_REV=<40-char-sha>` - pin the `rust-home-server` Git dependency explicitly (defaults to an exact `v*` tag on `HEAD`, otherwise `rev = "<HEAD SHA>"`).

`scripts/scaffold.sh` copies tracked `template/` files into a staging directory, validates and renders `web/public/icon-192.png` and `web/public/icon-512.png` (rejecting the default template icon), rewrites the workspace path dependency into a pinned Git dependency, substitutes app placeholders in a single non-cascading pass, writes `.template-version`, generates a standalone `Cargo.lock`, and initializes a fresh Git repository at `DEST`.

## Upgrading Downstream Apps

### Routine updates (after adopting the crate)

```bash
# 1. Bump the tag or rev on `rust-home-server` in Cargo.toml
cargo update -p rust-home-server
make spec && make check && make test
```

### Migrating an older vendored app to the crate

1. Add `rust-home-server = { git = "https://github.com/robert-crandall/rust-home-server", tag = "v..." }` to `Cargo.toml`, define `pub const META: AppMeta`, and switch `src/bin/{server,openapi,mcp}.rs` to compose `core_openapi_router(&META, ...)` + `finalize_router(...)`.
2. Delete the vendored core modules (`apiclient`, `auth`, `config`, `db`, `files`, `household`, `idempotency`, `llm`, `notify`, `timezone`) and core route handlers from `src/`.
3. **Database migrations (`migrations/`)** - choose the path matching your existing `_sqlx_migrations` history:
   - **Timestamped core copies (matching versions `20261122024740`..`20261205024407`)**: verify byte-for-byte equality with `crates/rust-home-server/migrations/`, then remove the duplicate copies from your app's `migrations/` directory so `CORE_MIGRATOR` owns them without duplicate-version errors.
   - **Frozen legacy sequential files (`0001_...`..`0003_...`)**: keep those already-applied files untouched in your app's `migrations/` directory (removing them causes SQLx `VersionMissing`) and list the equivalent timestamped core version numbers in `LEGACY_SKIP_CORE_MIGRATIONS` passed to `rust_home_server::db::connect_and_migrate_with`.

## Tech Stack

- **Library Crate (`crates/rust-home-server`)**: Rust 2024 (`1.95+`), Axum `0.8`, SQLx `0.8` (PostgreSQL `18`), `utoipa` OpenAPI `3.1`, Argon2id cookie sessions + `pat_` personal access tokens, trusted proxy `forward_auth` + Cloudflare Access JWTs, shared household profiles, embedded `chrono-tz` IANA timezones, optional file uploads + thumbnails, optional Web Push (VAPID), `Idempotency-Key` deduplication, and opt-in outbound LLM client (`rust_home_server::llm`, OpenAI + OpenRouter).
- **Starter App (`template/`)**: Thin `home-app` (`rust-embed` SPA server), `openapi` (credential-free spec generator), and `home-app-mcp` (`rmcp` over local `stdio`) binaries, plus an app-owned Svelte `5` frontend (`template/web/`: runes mode via `@sveltejs/vite-plugin-svelte` + `svelte-check`, Tailwind CSS `4` + DaisyUI `5`, Vite `8`, Vitest `5`, Bun `1.3+`, `openapi-fetch` + `openapi-typescript`, installable offline-capable PWA).
- **Deployment**: Nonroot distroless container with built-in healthcheck and serialized GHCR `:main` promotion.

## Local Development (Workspace)

Prerequisites: Rust `1.95+`, Bun `1.3+`, Python `3` (stdlib only, for `make icons` / `make scaffold`), and PostgreSQL `18+`.

```bash
# 1. Install template frontend packages, initialize template/.env, and build template/web/build once
make setup

# 2. Point DATABASE_URL in template/.env at a local Postgres database, then start HMR + API
make dev
```

Vite serves on `http://localhost:5173` and proxies `/api` and `/healthz` to the Rust server on `http://127.0.0.1:8080`.

### Useful Make Targets

- `make scaffold DEST=../my-app MODULE=github.com/you/app NAME="My App" ICON=path/to/icon.png` - extract `template/` into a standalone Git-pinned app repository.
- `make icons ICON=path/to/icon.png` - regenerate `template/web/public/icon-192.png` and `icon-512.png`.
- `make migration NAME=add_items` - create a new empty UTC timestamped core SQL migration in `crates/rust-home-server/migrations/`.
- `make spec` - regenerate `template/docs/openapi.json` and `template/web/src/lib/api/schema.d.ts` from Rust route definitions.
- `make check` - run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `svelte-check`.
- `make test` - run workspace Rust tests (`TEST_DATABASE_URL` enables Postgres integration tests) and template frontend Vitest tests.
- `make build` - produce the standalone template release binary at `bin/home-app`.

## Local MCP Server (`home-app-mcp`)

Install the binary into `~/.local/bin` (make sure `~/.local/bin` is on your `PATH`), sign in once to mint a personal access token (saved with `0600` permissions to `~/.config/home-app.json`), and print the MCP client snippet:

```bash
make install-mcp
make mcp-token
make mcp-config
```

## Homelab Deployment (Docker Compose)

```yaml
services:
  rust-home-server:
    image: ghcr.io/robert-crandall/rust-home-server:main
    restart: unless-stopped
    ports:
      - "8080:8080"
    environment:
      DATABASE_URL: postgres://rust_home_server:${POSTGRES_PASSWORD}@db:5432/rust_home_server?sslmode=disable
      ADDR: ":8080"
      # Put HTTPS termination in front when setting APP_ENV=production.
      # Production requires FORWARD_AUTH_SECRET or CF_ACCESS_* unless ALLOW_LOCAL_AUTH=true.
      APP_ENV: production
      FORWARD_AUTH_SECRET: ${FORWARD_AUTH_SECRET:?}
    depends_on:
      db:
        condition: service_healthy

  db:
    image: postgres:18
    restart: unless-stopped
    environment:
      POSTGRES_USER: rust_home_server
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}
      POSTGRES_DB: rust_home_server
    volumes:
      - pgdata:/var/lib/postgresql
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U rust_home_server"]
      interval: 10s
      retries: 5

volumes:
  pgdata:
```

- **Production auth default (`FORWARD_AUTH_SECRET` / `CF_ACCESS_*`)**: `APP_ENV=production` marks cookies `Secure` and requires either `FORWARD_AUTH_SECRET` (LAN `oauth2-proxy`, recommended default) or `CF_ACCESS_*` (Cloudflare Access) at startup. To explicitly opt a production deployment into standalone email/password auth instead, set `ALLOW_LOCAL_AUTH=true`. In `APP_ENV=development` (or unset), local password auth works out of the box without a proxy.
- **Cloudflare Access**: Set both `CF_ACCESS_TEAM_DOMAIN` (e.g. `https://your-team.cloudflareaccess.com`) and `CF_ACCESS_AUD` (your Access application's AUD tag) to accept RS256 Cloudflare Access JWTs (`Cf-Access-Jwt-Assertion` header or `CF_Authorization` cookie). Authenticated users are matched or auto-provisioned by email without a local password, and signing out redirects through `/cdn-cgi/access/logout`. To connect `rust-home-server-mcp` through Cloudflare Access, create a Cloudflare Service Token, add a **Service Auth** policy to the Access application, mint a personal access token in the web UI (**Settings -> AI & API access**, opened by clicking your profile in the header), and configure the client with `rust-home-server-mcp token --url https://app.example.com --pat --cf-client-id <id>` (prompts securely for both secrets without putting them in shell history, validates against `/api/auth/me`, and writes `0600` `~/.config/rust-home-server.json`). When `CF_ACCESS_*` is enabled on the server, use `--pat` / `--token` rather than password login. You can also supply `MCP_CF_ACCESS_CLIENT_ID` and `MCP_CF_ACCESS_CLIENT_SECRET` via environment variables.
- **Trusted Proxy Forward-Auth (LAN OAuth)**: Set `FORWARD_AUTH_SECRET` (>= 32 printable ASCII characters, no spaces; mutually exclusive with `CF_ACCESS_*`) to trust `X-Auth-Request-Email` from a reverse proxy such as Caddy `forward_auth` + `oauth2-proxy`. Users are matched or auto-provisioned via the exact same `lower(email)` path as Cloudflare Access so switching between LAN OAuth and Cloudflare Access preserves `users.id`. Password login/registration and cookie sessions are disabled when `FORWARD_AUTH_SECRET` is set. Proxy requirements: strip client-supplied `X-Forward-Auth-Secret` and `X-Auth-Request-*` at the edge, run `oauth2-proxy` with `--set-xauthrequest`, an explicit email allowlist (not `--email-domain=*`), `--whitelist-domain` covering the app host, and `--skip-provider-button=false` (so `/oauth2/sign_out` pauses on `/oauth2/sign_in`), redirect `401` responses from `/oauth2/auth` with `302` to `/oauth2/start`, inject `X-Forward-Auth-Secret` only after `forward_auth` succeeds, and bypass `forward_auth` for `Authorization: Bearer pat_` API requests so `rust-home-server-mcp --pat` works without browser cookies.
- **Shared household profiles (names, default timezones & avatars)**: Mount a shared read-only directory containing `users.yaml` (for example `./household:/etc/household:ro`, so atomic editor saves still hot-reload) into each app container and set `HOUSEHOLD_USERS_FILE=/etc/household/users.yaml`. Avatars are base64-encoded raster images (`png`, `jpg`, `webp`, `gif`, `avif`), either as a `data:image/...;base64,...` URI or raw base64:

```yaml
users:
  alice@example.com:
    name: Alice
    timezone: America/Los_Angeles
    avatar: data:image/webp;base64,UklGR...
```

Changes to `users.yaml` hot-reload without restarting containers, override each matching user's display name, and serve cached authenticated avatars at `/api/users/{id}/avatar`. Optional per-user `timezone` values seed newly provisioned users without overriding saved preferences later.
- **Per-user IANA timezones (`rust_home_server::timezone`)**: Users have a validated IANA `timezone` stored on `users` (defaulting to `UTC`, seeded on new-user creation from `users.yaml` -> `DEFAULT_TIMEZONE` -> valid IANA `TZ` -> `UTC`) and editable in **Settings -> Account** or via `PATCH /api/auth/me`. `crates/rust-home-server/src/timezone.rs` uses embedded `chrono-tz` rules (no container OS tzdata required) and exposes `parse_timezone`, `validate_timezone`, `today_in_tz`, `date_in_tz`, `start_of_day_in_tz`, and DST-safe `civil_day_bounds`.
- **Optional file uploads & image thumbnails (`rust_home_server::files`)**: Set `UPLOAD_DIR` to an existing writable directory (for the nonroot distroless container, `chown 65532` the mounted volume) and optionally `UPLOAD_MAX_BYTES` (default `26214400` / 25 MiB). If `UPLOAD_DIR` is unset, missing, or unwritable, the server logs a warning (when set), boots cleanly with uploads disabled, exposes `uploadsEnabled: false` on `GET /api/app`, and returns `503 Service Unavailable` on `/api/files` endpoints. When enabled, authenticated users can upload (`POST /api/files`, multipart field `file`), download (`GET /api/files/{id}`), fetch thumbnails (`GET /api/files/{id}/thumbnail`), and delete (`DELETE /api/files/{id}`) their own files with `Cache-Control: private, no-cache`. JPEG, PNG, GIF, and WebP uploads automatically generate 512px max-edge JPEG thumbnails (honoring JPEG EXIF orientation and capping decoded pixels at 50 MP); undecodable or oversized images still store the original with `hasThumbnail: false`. Back up `UPLOAD_DIR` alongside Postgres, since database cascades do not unlink files on disk.
- **Optional Web Push (VAPID) notifications (`rust_home_server::notify`)**: Set `VAPID_PUBLIC_KEY` (base64url 65-byte uncompressed P-256 public key), `VAPID_PRIVATE_KEY` (base64url 32-byte private scalar), and `VAPID_SUBJECT` (`mailto:` or `https://` URI) to enable Web Push. Leaving all three unset cleanly disables push; partial, malformed, or mismatched keypairs fail startup loudly. Browser-session endpoints (`SessionUser` only, rejecting bearer PATs) live at `/api/push/vapid-public-key`, `GET /api/push/subscriptions`, `POST /api/push/subscribe`, `POST /api/push/unsubscribe` (remains active even if VAPID is later disabled so devices can clean up stale rows), and `POST /api/push/test`. Outbound delivery (`rust_home_server::notify::PushService::send_to_user`) encrypts payloads with RFC 8291 `aes128gcm`, signs RFC 8292 VAPID ES256 JWTs, enforces an atomic 20-subscription cap per user, validates endpoints/keys at save and send time with a dial-time SSRF IP blocklist and redirects disabled, and prunes expired `404`/`410` endpoints. The starter Service Worker (`/sw.js`) handles `push` (dropping late pushes past `expiresAt` and omitting empty `body` for iOS) and `notificationclick`, while `template/web/src/lib/push.ts` and `template/web/src/lib/auth.svelte.ts` manage browser subscriptions and clean them up on logout and `401`. Note that iOS Safari requires the PWA to be installed to the Home Screen over HTTPS before push permission can be granted.

## Outbound LLM Client (`rust_home_server::llm`)

Downstream apps can call OpenAI and OpenRouter Chat Completions through `rust_home_server::llm::LlmClient` without coupling base server startup or OpenAPI generation to LLM credentials:

```rust
use rust_home_server::llm::{CompletionRequest, LlmClient, Message};

if let Some(llm) = LlmClient::from_env()? {
    let req = CompletionRequest::new(vec![
        Message::system("Summarize the entry concisely."),
        Message::user(entry_text),
    ])
    .max_output_tokens(32_768)
    .context_window(200_000);

    // Inspect resolved limits (e.g. effective.available_input_tokens()) before sending.
    let effective = llm.resolve(&req)?;
    let completion = llm.complete(&req).await?;
}
```

- **Override precedence**: `CompletionRequest` -> per-provider (`OPENAI_*` / `OPENROUTER_*`) -> global (`LLM_*`) -> built-in defaults (`max_output_tokens = 16_384`, `context_window = 128_000`, `timeout = 120s`, `temperature` and `reasoning_effort` omitted, `gpt-4.1-mini` / `openai/gpt-4.1-mini`).
- **Clearing inherited defaults**: pass `.without_temperature()` / `.without_reasoning_effort()` per request, or set `OPENAI_TEMPERATURE=unset` / `OPENAI_REASONING_EFFORT=unset` in the environment (useful when switching between reasoning and non-reasoning models).
- **Provider wire mapping**: OpenAI receives `max_completion_tokens` and `reasoning_effort`; OpenRouter receives `max_tokens`, `reasoning.effort` (merged with compatible `extra_body.reasoning` fields such as `exclude`), and optional `HTTP-Referer` / `X-Title` headers (`OPENROUTER_APP_URL`, `OPENROUTER_APP_NAME`). `context_window` is caller-side budget metadata and is never sent on the wire.
- **Forward-compatible parameters**: use `CompletionRequest::extra_param(key, value)` to pass additional provider parameters without waiting for a crate update.
- **Structured JSON output & SSE streaming**: set `.response_schema(JsonSchema::new(name, schema))` on `CompletionRequest` or call `llm.complete_json::<T>(&req, &schema)` for `json_schema` responses (automatically merging OpenRouter `provider.require_parameters = true` while preserving caller routing fields and requiring `finish_reason == Stop`), or call `llm.stream(&req)` for a pull-based `CompletionStream` yielding `StreamEvent::Delta(String)` and a terminal `StreamEvent::Completed { finish_reason, usage, .. }` (enforcing the same total request deadline and failing on premature EOF before `[DONE]`).
- **Decorators & stubs (`Completer`)**: accept `Arc<dyn Completer>` in domain services instead of a concrete `LlmClient` to wrap calls with logging/metrics decorators or swap in a deterministic stub without API keys. Use `CompletionRequest::response_schema` with `Completer::complete` (then `serde_json::from_str::<T>(&completion.text)`) so structured calls also flow through decorators (`LlmClient::complete_json` and `LlmClient::stream` remain inherent methods on `LlmClient`):

```rust
use std::sync::Arc;
use rust_home_server::llm::{Completer, CompletionRequest, JsonSchema, Message};

async fn analyze(llm: &Arc<dyn Completer>, text: &str, schema: JsonSchema) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let req = CompletionRequest::new(vec![Message::user(text)]).response_schema(schema);
    let completion = llm.complete(&req).await?;
    Ok(serde_json::from_str(&completion.text)?)
}
```


