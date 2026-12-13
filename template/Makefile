.PHONY: help icons migration setup build install-mcp mcp-token mcp-config run dev test check spec clean

.DELETE_ON_ERROR:

help: ## Show this help
	@grep -hE '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-12s\033[0m %s\n", $$1, $$2}'

export NAME ICON

icons: ## Regenerate PWA icons from a square PNG >= 512x512 (ICON=path/to/icon.png)
	@test -n "$${ICON}" || { echo "Usage: make icons ICON=path/to/icon.png" >&2; exit 1; }
	@python3 -B scripts/render-icons.py -- "$${ICON}"

migration: ## Create a new UTC timestamped SQL migration (NAME=add_items)
	@test -n "$${NAME}" || { echo "Usage: make migration NAME=add_items" >&2; exit 1; }
	@case "$${NAME}" in ''|[!a-z]*|*[!a-z0-9_]*) echo "Error: NAME must start with a lowercase letter and contain only [a-z0-9_]." >&2; exit 1;; esac
	@mkdir -p migrations
	@ts="$$(date -u +%Y%m%d%H%M%S)"; \
	  lock="migrations/.$${ts}.lock"; \
	  mkdir "$$lock" 2>/dev/null || { echo "Error: a migration for timestamp $${ts} is already in progress; retry in 1s" >&2; exit 1; }; \
	  trap 'rmdir "$$lock" 2>/dev/null || true' EXIT; \
	  trap 'exit 130' INT; \
	  trap 'exit 143' TERM; \
	  set -- migrations/"$${ts}"_*.sql; \
	  if [ -e "$$1" ]; then echo "Error: a migration for timestamp $${ts} already exists ($$1); retry in 1s" >&2; exit 1; fi; \
	  file="migrations/$${ts}_$${NAME}.sql"; \
	  (set -C; : > "$$file") || { echo "Error: $$file already exists" >&2; exit 1; }; \
	  echo "created $$file"

setup: ## First run after cloning: frontend deps, .env, and an initial frontend build
	cd web && bun install --frozen-lockfile
	@test -f .env || { cp .env.example .env && echo "wrote .env from .env.example"; }
	cd web && bun run build

build: ## Build the Svelte 5 SPA, then compile the release binary into bin/
	cd web && bun run build
	mkdir -p bin
	cargo build --locked --release --bin home-app
	@target_dir="$$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"; \
	  cp "$${target_dir}/release/home-app" bin/home-app

install-mcp: ## Build and install home-app-mcp into ~/.local/bin
	mkdir -p "$(HOME)/.local/bin"
	cargo build --locked --release --bin home-app-mcp
	@target_dir="$$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"; \
	  cp "$${target_dir}/release/home-app-mcp" "$(HOME)/.local/bin/home-app-mcp"
	@echo "installed $(HOME)/.local/bin/home-app-mcp"

mcp-token: ## Sign in and mint an MCP token into ~/.config/home-app.json
	cargo run --locked --bin home-app-mcp -- token

mcp-config: ## Print the local stdio MCP client configuration
	@printf '{\n  "mcpServers": {\n    "home-app": { "command": "home-app-mcp", "args": ["serve"] }\n  }\n}\n'

run: ## Run the release binary built by `make build`
	./bin/home-app

dev: ## Run Vite on :5173 with the Rust API server on :8080
	@scripts/dev.sh

WEB_SOURCES := web/index.html web/vite.config.ts web/svelte.config.js web/package.json $(wildcard web/public/*) $(shell find web/src -type f)

web/build/index.html: $(WEB_SOURCES)
	cd web && bun run build

test: web/build/index.html ## Run Rust unit/integration tests and frontend Vitest suite
	cargo test --locked
	cd web && bun run test

check: web/build/index.html ## Run rustfmt check, clippy (-D warnings), and frontend svelte-check
	cargo fmt --all -- --check
	cargo clippy --all-targets --locked -- -D warnings
	cd web && bun run check

spec: ## Regenerate docs/openapi.json and web/src/lib/api/schema.d.ts from Rust routes
	cargo run --locked --bin openapi
	cd web && bun run gen:api

clean: ## Remove build artifacts
	rm -rf target bin .bin web/build
