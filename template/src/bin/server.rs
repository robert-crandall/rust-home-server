use std::process::ExitCode;
use std::time::Duration;

use app::{APP_MIGRATOR, LEGACY_SKIP_CORE_MIGRATIONS, META, build_router};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;
use rust_home_server::config::{Config, healthcheck_url_from_env};
use rust_home_server::db::connect_and_migrate_with;
use rust_home_server::routes::{AppState, ErrorBody};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Embed)]
#[folder = "web/build"]
struct WebAssets;

#[tokio::main]
async fn main() -> ExitCode {
    if matches!(std::env::args().nth(1).as_deref(), Some("healthcheck")) {
        return run_healthcheck().await;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let listen_addr = cfg.listen_addr;
    let pool = match connect_and_migrate_with(
        &cfg.database_url,
        &APP_MIGRATOR,
        LEGACY_SKIP_CORE_MIGRATIONS,
    )
    .await
    {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("database startup failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let state = match AppState::from_config(pool, cfg, META) {
        Ok(state) => state,
        Err(err) => {
            eprintln!("server initialization failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let app = build_router(state).fallback(serve_spa);

    let listener = match TcpListener::bind(listen_addr).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("failed to bind {listen_addr}: {err}");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(addr = %listen_addr, "home-app server listening");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let signal_tx = shutdown_tx.clone();
    let signal_task = tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutdown signal received");
        let _ = signal_tx.send(true);
    });

    // Clone `shutdown_rx` for any background workers spawned alongside the HTTP server.
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(wait_for_shutdown(shutdown_rx))
        .await;

    let _ = shutdown_tx.send(true);
    signal_task.abort();

    if let Err(err) = serve_result {
        eprintln!("server error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

async fn run_healthcheck() -> ExitCode {
    let url = match healthcheck_url_from_env() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("healthcheck config error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("healthcheck client error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => ExitCode::SUCCESS,
        Ok(resp) => {
            eprintln!("healthcheck returned HTTP {}", resp.status());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("healthcheck failed for {url}: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn serve_spa(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');

    if path == "api" || path.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            [(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
            axum::Json(ErrorBody {
                error: "not found".to_string(),
            }),
        )
            .into_response();
    }

    if !path.is_empty()
        && let Some(asset) = WebAssets::get(path)
    {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        // Keep `no-transform` on HTML so edge proxies (e.g. Cloudflare) do not
        // inject scripts that break the service worker's precache integrity hash,
        // while leaving JS/CSS bundles eligible for edge Brotli/gzip compression.
        let cache = if path.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else if path == "index.html" {
            "no-cache, no-transform"
        } else {
            "no-cache"
        };
        let mut resp = (
            StatusCode::OK,
            [
                (
                    CONTENT_TYPE,
                    HeaderValue::from_str(mime.as_ref())
                        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
                ),
                (CACHE_CONTROL, HeaderValue::from_static(cache)),
            ],
            asset.data.into_owned(),
        )
            .into_response();
        if path == "sw.js" {
            resp.headers_mut()
                .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        }
        return resp;
    }

    // Dotted paths that missed WebAssets are missing static files, not SPA routes.
    if path.rsplit('/').next().is_some_and(|seg| seg.contains('.')) {
        return StatusCode::NOT_FOUND.into_response();
    }

    match WebAssets::get("index.html") {
        Some(index) => (
            StatusCode::OK,
            [
                (
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                ),
                (
                    CACHE_CONTROL,
                    HeaderValue::from_static("no-cache, no-transform"),
                ),
            ],
            index.data.into_owned(),
        )
            .into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "frontend bundle not built (run `cd web && bun run build`)",
        )
            .into_response(),
    }
}

async fn wait_for_shutdown(mut rx: tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|&shutdown| shutdown).await;
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
        if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
            return None;
        }
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        Some((width, height))
    }

    #[test]
    fn embedded_spa_has_valid_pwa_manifest_and_icons() {
        let index = WebAssets::get("index.html").expect("index.html embedded");
        let html = std::str::from_utf8(index.data.as_ref()).expect("index.html UTF-8");
        assert!(
            html.contains(
                r#"rel="manifest" href="/manifest.webmanifest" crossorigin="use-credentials""#
            ),
            "index.html must link /manifest.webmanifest with use-credentials"
        );
        assert!(
            html.contains(r#"rel="apple-touch-icon" href="/icon-192.png""#),
            "index.html must link /icon-192.png as apple-touch-icon"
        );
        assert!(
            html.contains(r#"rel="icon" type="image/png" sizes="192x192" href="/icon-192.png""#),
            "index.html must link /icon-192.png as favicon"
        );
        assert!(
            html.contains(
                "width=device-width, initial-scale=1, maximum-scale=1, user-scalable=no, viewport-fit=cover"
            ),
            "index.html viewport must lock scale and enable viewport-fit=cover for iOS"
        );
        assert!(
            html.contains(r#"name="apple-mobile-web-app-capable" content="yes""#),
            "index.html must declare apple-mobile-web-app-capable"
        );
        assert!(
            !html.contains(r#"name="apple-mobile-web-app-status-bar-style""#),
            "index.html must omit legacy apple-mobile-web-app-status-bar-style so iOS matches the page theme"
        );
        assert!(
            html.contains(r#"name="theme-color""#)
                && html.contains("data-theme-light=")
                && html.contains("data-theme-dark="),
            "index.html must declare a theme-color meta tag with light and dark colors"
        );

        let manifest_asset =
            WebAssets::get("manifest.webmanifest").expect("manifest.webmanifest embedded");
        let manifest: serde_json::Value =
            serde_json::from_slice(manifest_asset.data.as_ref()).expect("valid manifest JSON");
        assert!(
            manifest["name"].as_str().is_some_and(|s| !s.is_empty()),
            "manifest must have a non-empty name"
        );
        assert_eq!(manifest["display"].as_str(), Some("standalone"));

        let icons = manifest["icons"]
            .as_array()
            .expect("manifest must declare icons");
        assert!(icons.len() >= 2, "manifest must declare 192 and 512 icons");
        for icon in icons {
            let src = icon["src"]
                .as_str()
                .expect("icon src")
                .trim_start_matches('/');
            let declared = icon["sizes"].as_str().expect("icon sizes");
            let file = WebAssets::get(src)
                .unwrap_or_else(|| panic!("manifest icon {src} missing from embedded build"));
            let (w, h) = png_dimensions(file.data.as_ref())
                .unwrap_or_else(|| panic!("manifest icon {src} is not a valid PNG"));
            assert_eq!(
                format!("{w}x{h}"),
                declared,
                "icon {src} pixel size mismatch"
            );
        }
    }

    #[tokio::test]
    async fn serve_spa_serves_pwa_manifest_and_icons_with_expected_headers() {
        let manifest = serve_spa(Uri::from_static("/manifest.webmanifest")).await;
        assert_eq!(manifest.status(), StatusCode::OK);
        assert_eq!(
            manifest.headers()[CONTENT_TYPE],
            "application/manifest+json"
        );
        assert_eq!(manifest.headers()[CACHE_CONTROL], "no-cache");

        let icon = serve_spa(Uri::from_static("/icon-192.png")).await;
        assert_eq!(icon.status(), StatusCode::OK);
        assert_eq!(icon.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(icon.headers()[CACHE_CONTROL], "no-cache");

        let index = serve_spa(Uri::from_static("/index.html")).await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()[CACHE_CONTROL], "no-cache, no-transform");

        let spa_root = serve_spa(Uri::from_static("/")).await;
        assert_eq!(spa_root.status(), StatusCode::OK);
        assert_eq!(spa_root.headers()[CACHE_CONTROL], "no-cache, no-transform");

        let asset_path = WebAssets::iter()
            .find(|p| p.starts_with("assets/"))
            .expect("embedded assets/* bundle file");
        let asset_uri: Uri = format!("/{asset_path}").parse().unwrap();
        let asset = serve_spa(asset_uri).await;
        assert_eq!(asset.status(), StatusCode::OK);
        assert_eq!(
            asset.headers()[CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );

        let missing = serve_spa(Uri::from_static("/missing-icon.png")).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let sw = serve_spa(Uri::from_static("/sw.js")).await;
        assert_eq!(sw.status(), StatusCode::OK);
        let sw_ct = sw.headers()[CONTENT_TYPE].to_str().unwrap();
        assert!(
            sw_ct.contains("javascript"),
            "expected javascript content-type for /sw.js, got {sw_ct}"
        );
        assert_eq!(sw.headers()[CACHE_CONTROL], "no-cache");
        assert_eq!(sw.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");

        let api_not_found = serve_spa(Uri::from_static("/api/does-not-exist")).await;
        assert_eq!(api_not_found.status(), StatusCode::NOT_FOUND);
        assert_eq!(api_not_found.headers()[CACHE_CONTROL], "private, no-store");
    }

    #[tokio::test]
    async fn wait_for_shutdown_notifies_all_subscribers_and_handles_early_signal() {
        let (tx, rx1) = tokio::sync::watch::channel(false);
        let rx2 = rx1.clone();

        let t1 = tokio::spawn(wait_for_shutdown(rx1));
        let t2 = tokio::spawn(wait_for_shutdown(rx2));
        tx.send(true).unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            t1.await.unwrap();
            t2.await.unwrap();
        })
        .await
        .expect("both subscribers should observe shutdown");

        // Late subscriber observing an already-signaled channel returns immediately
        let rx_late = tx.subscribe();
        tokio::time::timeout(Duration::from_secs(1), wait_for_shutdown(rx_late))
            .await
            .expect("already-signaled shutdown should resolve immediately");

        // Dropped sender also releases waiters instead of hanging
        let (drop_tx, drop_rx) = tokio::sync::watch::channel(false);
        drop(drop_tx);
        tokio::time::timeout(Duration::from_secs(1), wait_for_shutdown(drop_rx))
            .await
            .expect("dropped sender should release waiters");
    }

    #[test]
    fn embedded_service_worker_is_classic_script_with_complete_precache_list() {
        let sw_asset = WebAssets::get("sw.js").expect("sw.js embedded in web/build");
        let sw = std::str::from_utf8(sw_asset.data.as_ref()).expect("sw.js UTF-8");
        assert!(
            !sw.lines()
                .any(|line| line.trim_start().starts_with("import ")
                    || line.trim_start().starts_with("export ")),
            "sw.js must be a classic script without ESM import/export statements"
        );
        assert!(
            sw.contains("BUILD_HASH"),
            "sw.js must embed a content build hash"
        );
        assert!(
            sw.contains(r#"addEventListener("push""#)
                && sw.contains("event.waitUntil(handlers.handlePush(")
                && sw.contains(r#"addEventListener("notificationclick""#)
                && sw.contains("event.waitUntil(handlers.handleNotificationClick("),
            "sw.js must wire push and notificationclick listeners with waitUntil"
        );
        for expected in [
            "\"/index.html\"",
            "\"/manifest.webmanifest\"",
            "\"/icon-192.png\"",
            "\"/icon-512.png\"",
            "\"/theme.js\"",
            "\"/assets/",
        ] {
            assert!(
                sw.contains(expected),
                "sw.js precache manifest must include {expected}"
            );
        }
    }
}
