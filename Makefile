.PHONY: help scaffold icons migration setup build install-mcp mcp-token mcp-config run dev test check spec clean

.DELETE_ON_ERROR:

help: ## Show this help
	@grep -hE '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-12s\033[0m %s\n", $$1, $$2}'

export DEST MODULE NAME SLUG ICON CORE_TAG CORE_REV CORE_GIT TEMPLATE_SHA

scaffold: ## Scaffold a standalone app from template/ (DEST=../my-app MODULE=github.com/you/app NAME="My App" ICON=path/to/icon.png)
	@scripts/scaffold.sh "$${DEST}" "$${MODULE}" "$${NAME}" "$${ICON}" "$${SLUG}"

icons: ## Regenerate template PWA icons from a square PNG >= 512x512 (ICON=path/to/icon.png)
	@test -n "$${ICON}" || { echo "Usage: make icons ICON=path/to/icon.png" >&2; exit 1; }
	@icon_abs="$$(python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$${ICON}")"; \
	  $(MAKE) -C template icons ICON="$${icon_abs}"

migration: ## Create a new UTC timestamped core SQL migration in crates/rust-home-server/migrations/ (NAME=add_items)
	@test -n "$${NAME}" || { echo "Usage: make migration NAME=add_items" >&2; exit 1; }
	@case "$${NAME}" in ''|[!a-z]*|*[!a-z0-9_]*) echo "Error: NAME must start with a lowercase letter and contain only [a-z0-9_]." >&2; exit 1;; esac
	@mkdir -p crates/rust-home-server/migrations
	@ts="$$(date -u +%Y%m%d%H%M%S)"; \
	  lock="crates/rust-home-server/migrations/.$${ts}.lock"; \
	  mkdir "$$lock" 2>/dev/null || { echo "Error: a migration for timestamp $${ts} is already in progress; retry in 1s" >&2; exit 1; }; \
	  trap 'rmdir "$$lock" 2>/dev/null || true' EXIT; \
	  trap 'exit 130' INT; \
	  trap 'exit 143' TERM; \
	  set -- crates/rust-home-server/migrations/"$${ts}"_*.sql; \
	  if [ -e "$$1" ]; then echo "Error: a migration for timestamp $${ts} already exists ($$1); retry in 1s" >&2; exit 1; fi; \
	  file="crates/rust-home-server/migrations/$${ts}_$${NAME}.sql"; \
	  (set -C; : > "$$file") || { echo "Error: $$file already exists" >&2; exit 1; }; \
	  echo "created $$file"

setup: ## First run after cloning: template frontend deps, .env, and an initial frontend build
	$(MAKE) -C template setup

build: ## Build the template Svelte 5 SPA, then compile the release binary into bin/
	cd template/web && bun run build
	mkdir -p bin
	cargo build --locked --release -p home-app --bin home-app
	cp target/release/home-app bin/home-app

install-mcp: ## Build and install home-app-mcp into ~/.local/bin
	mkdir -p "$(HOME)/.local/bin"
	cargo build --locked --release -p home-app --bin home-app-mcp
	cp target/release/home-app-mcp "$(HOME)/.local/bin/home-app-mcp"
	@echo "installed $(HOME)/.local/bin/home-app-mcp"

mcp-token: ## Sign in and mint an MCP token into ~/.config/home-app.json
	cargo run --locked -p home-app --bin home-app-mcp -- token

mcp-config: ## Print the local stdio MCP client configuration
	@$(MAKE) --no-print-directory -C template mcp-config

run: ## Run the release binary built by `make build`
	cd template && ../bin/home-app

dev: ## Run template Vite on :5173 with the Rust API server on :8080
	@template/scripts/dev.sh

WEB_SOURCES := template/web/index.html template/web/vite.config.ts template/web/svelte.config.js template/web/package.json $(wildcard template/web/public/*) $(shell find template/web/src -type f)

template/web/build/index.html: $(WEB_SOURCES)
	cd template/web && bun run build

test: template/web/build/index.html ## Run workspace Rust tests and template frontend Vitest suite
	cargo test --workspace --locked
	cd template/web && bun run test

check: template/web/build/index.html ## Run rustfmt check, workspace clippy (-D warnings), and frontend svelte-check
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cd template/web && bun run check

spec: ## Regenerate template/docs/openapi.json and template/web/src/lib/api/schema.d.ts from Rust routes
	cargo run --locked -p home-app --bin openapi template/docs/openapi.json
	cd template/web && bun run gen:api

clean: ## Remove build artifacts
	rm -rf target bin .bin template/bin template/.bin template/web/build
