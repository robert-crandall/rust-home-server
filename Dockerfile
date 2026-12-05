# Homelab production image: one Rust binary with embedded Solid 2.0 SPA,
# running on nonroot distroless with no shell or package manager.

# --- 1. Build the Solid 2.0 SPA ---
# Use Debian slim (glibc) rather than Alpine (musl) because @solidjs/compiler
# ships native Linux prebuilds for gnu targets only.
FROM --platform=$BUILDPLATFORM oven/bun:1.4-slim AS web-build
WORKDIR /src/web

COPY template/web/package.json template/web/bun.lock template/web/bunfig.toml ./
RUN bun install --frozen-lockfile

COPY template/web/ ./
RUN bun run build

# --- 2. Rust toolchain + cargo-chef ---
# Install the prebuilt cargo-chef binary onto the official rust image so
# Dependabot's docker updater keeps bumping Rust minor versions cleanly and
# cold builds avoid compiling cargo-chef from source.
# Note: cargo-chef is pinned manually (Cargo Dependabot does not scan Dockerfiles).
FROM rust:1.99-bookworm AS chef
ARG CARGO_CHEF_VERSION=0.1.78
RUN case "$(uname -m)" in \
      x86_64) target="x86_64-unknown-linux-musl"; sha256="aca691abfbfbbe00d482e0ed2249eec3091b65e96a0ce92947fb5b254d48b16d" ;; \
      aarch64|arm64) target="aarch64-unknown-linux-musl"; sha256="cd59b90fce5fa84c4189648fec33404ec5491791eebdb812df5e7fca8336408d" ;; \
      *) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;; \
    esac \
    && url="https://github.com/LukeMathWalker/cargo-chef/releases/download/v${CARGO_CHEF_VERSION}/cargo-chef-${target}.tar.xz" \
    && curl -fsSL "$url" -o /tmp/cargo-chef.tar.xz \
    && echo "${sha256}  /tmp/cargo-chef.tar.xz" | sha256sum -c - \
    && tar -xJf /tmp/cargo-chef.tar.xz --strip-components=1 -C /usr/local/cargo/bin "cargo-chef-${target}/cargo-chef" \
    && rm -f /tmp/cargo-chef.tar.xz \
    && cargo chef --version
WORKDIR /src

# --- 3. Compute the dependency recipe ---
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# --- 4. Cook third-party dependencies, then build the template server binary ---
# Keep /usr/local/cargo/registry and target in image layers (not --mount=type=cache)
# because BuildKit's type=gha exporter does not persist cache mounts across runners.
FROM chef AS rust-build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --locked --release -p home-app --bin home-app --recipe-path recipe.json

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY template/Cargo.toml template/build.rs ./template/
COPY template/migrations ./template/migrations
COPY template/src ./template/src

# .dockerignore excludes template/web/build so the embedded SPA always comes from stage 1.
COPY --from=web-build /src/web/build ./template/web/build

# Remove target after copying /out/app so this layer exports only ~15 MB instead
# of a ~450 MB target/ delta on every commit (cooked deps stay in the cook layer).
RUN mkdir -p /out \
    && cargo build --locked --release -p home-app --bin home-app \
    && strip target/release/home-app \
    && cp target/release/home-app /out/app \
    && rm -rf target

# --- 5. Distroless nonroot runtime ---
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=rust-build /out/app /app

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/app", "healthcheck"]

ENTRYPOINT ["/app"]
