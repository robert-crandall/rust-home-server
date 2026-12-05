pub mod routes;

use axum::Router;
use rust_home_server::AppMeta;
use rust_home_server::files::default_upload_body_limit;
use rust_home_server::routes::{AppState, core_openapi_router, finalize_router};
use sqlx::migrate::Migrator;
use utoipa_axum::router::OpenApiRouter;

pub const META: AppMeta = AppMeta::new(
    "Home App",
    "home-app",
    "home_app_session",
    env!("CARGO_PKG_VERSION"),
    "Self-hosted homelab web portal and MCP backend.",
);

/// App-specific SQL migrations (combined with `rust_home_server::db::CORE_MIGRATOR` at startup).
pub static APP_MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// Core migration versions already applied under frozen legacy sequential filenames (`000N_...`).
/// Leave empty for apps created with timestamped migrations.
pub const LEGACY_SKIP_CORE_MIGRATIONS: &[i64] = &[];

pub fn build_openapi_router(upload_body_limit: usize) -> OpenApiRouter<AppState> {
    core_openapi_router(&META, upload_body_limit).merge(routes::app_routes())
}

pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    let (_, spec) = build_openapi_router(default_upload_body_limit()).split_for_parts();
    spec
}

pub fn build_router(state: AppState) -> Router {
    let router = build_openapi_router(state.upload_body_limit());
    finalize_router(router, state)
}
