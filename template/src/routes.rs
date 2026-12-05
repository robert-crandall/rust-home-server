use rust_home_server::routes::AppState;
use utoipa_axum::router::OpenApiRouter;

/// Register application-specific API routes here.
///
/// Routes merged here automatically inherit OpenAPI generation, CSRF/origin
/// checks, and `Idempotency-Key` deduplication.
pub fn app_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
}
