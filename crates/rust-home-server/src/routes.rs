use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRef, Path, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, COOKIE, HeaderName, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::auth::{
    ApiToken, AuthenticatedUser, CfAccessAuth, CreatedApiToken, EdgeLogoutIdentity, ForwardAuth,
    SessionUser, User, build_clear_session_cookie, build_session_cookie, create_session,
    extract_cf_access_jwt, extract_session_cookie, hash_password, normalize_and_validate_email,
    normalize_display_name, random_hex_secret, register_user_with_session,
    resolve_edge_logout_identity, security_middleware, sha256_bytes, validate_password,
    validate_updated_display_name, verify_password,
};
use crate::config::Config;
use crate::files::{UploadStore, default_upload_body_limit};
use crate::household::HouseholdProfiles;
use crate::idempotency::{EXPECTED_USER_ID_HEADER, USER_MISMATCH_HEADER};
use crate::meta::AppMeta;
use crate::notify::{
    PushService, normalize_cleanup_endpoint, prune_expired_revocations,
    revoke_user_push_endpoints_tx,
};
use crate::timezone::{DEFAULT_TIMEZONE, Tz, validate_timezone};

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub meta: AppMeta,
    pub secure_cookies: bool,
    pub allow_local_auth: bool,
    pub cf_access: Option<CfAccessAuth>,
    pub forward_auth: Option<ForwardAuth>,
    pub household: Option<HouseholdProfiles>,
    pub default_timezone: Tz,
    pub uploads: Option<UploadStore>,
    pub push: Option<Arc<PushService>>,
}

impl AppState {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            meta: AppMeta::DEFAULT,
            secure_cookies: false,
            allow_local_auth: false,
            cf_access: None,
            forward_auth: None,
            household: None,
            default_timezone: DEFAULT_TIMEZONE,
            uploads: None,
            push: None,
        }
    }

    pub fn with_meta(mut self, meta: AppMeta) -> Self {
        self.meta = meta;
        self
    }

    /// Construct core `AppState` from parsed `Config` and validated `AppMeta`.
    pub fn from_config(pool: PgPool, cfg: Config, meta: AppMeta) -> Result<Self, String> {
        meta.validate()?;
        let uploads = UploadStore::open_optional(cfg.upload_dir.as_deref(), cfg.upload_max_bytes);
        let push = match cfg.vapid {
            Some(vapid) => Some(Arc::new(PushService::new(pool.clone(), vapid)?)),
            None => None,
        };
        Ok(Self {
            pool,
            meta,
            secure_cookies: cfg.secure_cookies,
            allow_local_auth: cfg.allow_local_auth,
            cf_access: cfg.cf_access.map(CfAccessAuth::new),
            forward_auth: cfg.forward_auth.map(ForwardAuth::new),
            household: cfg.household_users_file.map(HouseholdProfiles::new),
            default_timezone: cfg.default_timezone,
            uploads,
            push,
        })
    }

    pub fn upload_body_limit(&self) -> usize {
        self.uploads
            .as_ref()
            .map_or_else(default_upload_body_limit, UploadStore::body_limit)
    }

    pub fn local_auth_enabled(&self) -> bool {
        self.forward_auth.is_none() && (!self.secure_cookies || self.allow_local_auth)
    }

    pub async fn hydrate_user(&self, user: User) -> User {
        match &self.household {
            Some(household) => household.apply_to_user_async(user).await,
            None => user,
        }
    }

    pub async fn resolve_provisioning_defaults(
        &self,
        email: &str,
        requested_name: Option<&str>,
    ) -> Result<(String, &'static str), ApiError> {
        let profile = match &self.household {
            Some(household) => household.profile_for_async(email.to_string()).await,
            None => None,
        };
        let household_name = profile.as_ref().and_then(|p| p.name.as_deref());
        let name = normalize_display_name(requested_name.or(household_name), email)?;
        let timezone = profile
            .and_then(|p| p.timezone)
            .unwrap_or(self.default_timezone)
            .name();
        Ok((name, timezone))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct ErrorBody {
    pub error: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: msg.into(),
        }
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: msg.into(),
        }
    }

    pub fn gone(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::GONE,
            message: msg.into(),
        }
    }

    pub fn too_many_requests(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: msg.into(),
        }
    }

    pub fn payload_too_large(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: msg.into(),
        }
    }

    pub fn unprocessable_entity(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: msg.into(),
        }
    }

    pub fn bad_gateway(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            message: msg.into(),
        }
    }

    pub fn service_unavailable(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HealthStatus {
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub registration_open: bool,
    pub cloudflare_access_enabled: bool,
    #[serde(default)]
    pub forward_auth_enabled: bool,
    #[serde(default)]
    pub uploads_enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LogoutRequest {
    #[serde(default)]
    pub push_endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LogoutResponse {
    pub logout_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMeRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    /// Optional optimistic-concurrency precondition for compensating undo:
    /// when supplied, the update succeeds only if the user's current `updatedAt`
    /// timestamp matches verbatim (returning `409 Conflict` otherwise).
    #[serde(default)]
    pub expected_updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateTokenRequest {
    pub name: String,
}

#[derive(OpenApi)]
#[openapi(
    tags(
        (name = "system", description = "Health and bootstrap metadata"),
        (name = "auth", description = "Email + password authentication"),
        (name = "tokens", description = "Personal access tokens for local MCP clients"),
        (name = "files", description = "Optional user-scoped file uploads and image thumbnails"),
        (name = "push", description = "Optional Web Push (VAPID) notification subscriptions")
    )
)]
pub struct ApiDoc;

pub fn core_openapi(meta: &AppMeta) -> utoipa::openapi::OpenApi {
    let mut doc = ApiDoc::openapi();
    doc.info.title = meta.api_title();
    doc.info.version = meta.version.to_string();
    doc.info.description = Some(meta.description.to_string());
    let components = doc.components.get_or_insert_with(Default::default);
    components.add_security_scheme(
        "sessionCookie",
        SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(
            meta.session_cookie.as_ref(),
        ))),
    );
    components.add_security_scheme(
        "bearerToken",
        SecurityScheme::Http(
            HttpBuilder::new()
                .scheme(HttpAuthScheme::Bearer)
                .bearer_format("pat_<uuid>_<secret>")
                .build(),
        ),
    );
    doc
}

/// Build the core `OpenApiRouter<S>` with app metadata and upload body limit.
///
/// Downstream apps merge their own domain routes into the returned router
/// before calling [`finalize_router`] (at runtime) or `.split_for_parts()`
/// (for credential-free OpenAPI generation).
pub fn core_openapi_router<S>(meta: &AppMeta, upload_body_limit: usize) -> OpenApiRouter<S>
where
    AppState: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let upload_router = OpenApiRouter::new()
        .routes(routes!(crate::files::upload_file))
        .layer(DefaultBodyLimit::max(upload_body_limit));

    OpenApiRouter::with_openapi(core_openapi(meta))
        .routes(routes!(healthz))
        .routes(routes!(get_app_info))
        .routes(routes!(register))
        .routes(routes!(login))
        .routes(routes!(logout))
        .routes(routes!(reauth))
        .routes(routes!(me, update_me))
        .routes(routes!(get_user_avatar))
        .routes(routes!(list_tokens, create_token))
        .routes(routes!(delete_token))
        .merge(upload_router)
        .routes(routes!(
            crate::files::download_file,
            crate::files::delete_file
        ))
        .routes(routes!(crate::files::download_thumbnail))
        .routes(routes!(crate::notify::get_vapid_public_key))
        .routes(routes!(crate::notify::list_push_subscriptions))
        .routes(routes!(crate::notify::subscribe_push))
        .routes(routes!(crate::notify::unsubscribe_push))
        .routes(routes!(crate::notify::send_test_push))
}

/// Apply core security (outer) and idempotency (inner) middleware layers and
/// bind `state` to a composed `OpenApiRouter<S>`.
///
/// Merge all app API routes before calling `finalize_router`; routes attached
/// afterward (such as an SPA fallback) bypass the API security/idempotency layers.
pub fn finalize_router<S>(openapi_router: OpenApiRouter<S>, state: S) -> Router
where
    AppState: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let core_state = AppState::from_ref(&state);
    let (router, _) = openapi_router.split_for_parts();
    router
        .layer(middleware::from_fn_with_state(
            core_state.clone(),
            crate::idempotency::idempotency_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            core_state,
            security_middleware,
        ))
        .with_state(state)
}

pub fn build_openapi_router() -> OpenApiRouter<AppState> {
    core_openapi_router(&AppMeta::DEFAULT, default_upload_body_limit())
}

pub fn build_openapi_router_with(upload_body_limit: usize) -> OpenApiRouter<AppState> {
    core_openapi_router(&AppMeta::DEFAULT, upload_body_limit)
}

pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    let (_, spec) = build_openapi_router().split_for_parts();
    spec
}

pub fn build_router(state: AppState) -> Router {
    let router = core_openapi_router(&state.meta, state.upload_body_limit());
    finalize_router(router, state)
}

#[utoipa::path(
    get,
    path = "/healthz",
    tag = "system",
    responses(
        (status = 200, description = "Server and database are healthy", body = HealthStatus),
        (status = 503, description = "Database is unreachable", body = HealthStatus)
    )
)]
async fn healthz(State(state): State<AppState>) -> Response {
    let check = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.pool),
    )
    .await;

    match check {
        Ok(Ok(1)) => (
            StatusCode::OK,
            Json(HealthStatus {
                status: "ok".to_string(),
            }),
        )
            .into_response(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(HealthStatus {
                status: "unavailable".to_string(),
            }),
        )
            .into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/api/app",
    tag = "system",
    responses(
        (status = 200, description = "Application bootstrap settings", body = AppInfo),
        (status = 500, description = "Internal error", body = ErrorBody)
    )
)]
async fn get_app_info(State(state): State<AppState>) -> Result<Json<AppInfo>, ApiError> {
    Ok(Json(AppInfo {
        registration_open: state.local_auth_enabled(),
        cloudflare_access_enabled: state.cf_access.is_some(),
        forward_auth_enabled: state.forward_auth.is_some(),
        uploads_enabled: state.uploads.is_some(),
    }))
}

#[utoipa::path(
    post,
    path = "/api/auth/register",
    tag = "auth",
    request_body = RegisterRequest,
    responses(
        (status = 201, description = "Account created and signed in", body = User),
        (status = 400, description = "Invalid email, password, or name", body = ErrorBody),
        (status = 409, description = "Email already registered or conflicting external auth session", body = ErrorBody),
        (status = 429, description = "Authentication queue busy", body = ErrorBody)
    )
)]
async fn register(
    State(state): State<AppState>,
    req_headers: HeaderMap,
    Json(payload): Json<RegisterRequest>,
) -> Result<Response, ApiError> {
    if state.forward_auth.is_some() {
        return Err(ApiError::conflict(
            "local authentication is disabled while trusted proxy authentication is enabled",
        ));
    }
    if !state.local_auth_enabled() {
        return Err(ApiError::conflict(
            "local authentication is disabled while edge authentication is enforced in production",
        ));
    }
    if state.cf_access.is_some() && extract_cf_access_jwt(&req_headers).is_some() {
        return Err(ApiError::conflict(
            "local authentication is disabled while Cloudflare Access credentials are present",
        ));
    }
    let email = normalize_and_validate_email(&payload.email)?;
    validate_password(&payload.password)?;
    let requested_name = payload
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    let (name, timezone) = state
        .resolve_provisioning_defaults(&email, requested_name)
        .await?;

    let password_hash = hash_password(payload.password).await?;
    let (user, raw_session) =
        register_user_with_session(&state.pool, &email, &password_hash, &name, timezone).await?;
    let user = state.hydrate_user(user).await;

    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        build_session_cookie(
            state.meta.session_cookie.as_ref(),
            &raw_session,
            state.secure_cookies,
        ),
    );
    Ok((StatusCode::CREATED, headers, Json(user)).into_response())
}

#[derive(sqlx::FromRow)]
struct LoginUserRow {
    id: Uuid,
    email: String,
    name: String,
    timezone: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    password_hash: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/auth/login",
    tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Signed in", body = User),
        (status = 400, description = "Malformed credentials", body = ErrorBody),
        (status = 401, description = "Invalid email or password", body = ErrorBody),
        (status = 409, description = "Conflicting Cloudflare Access session", body = ErrorBody),
        (status = 429, description = "Authentication queue busy", body = ErrorBody)
    )
)]
async fn login(
    State(state): State<AppState>,
    req_headers: HeaderMap,
    Json(payload): Json<LoginRequest>,
) -> Result<Response, ApiError> {
    if state.forward_auth.is_some() {
        return Err(ApiError::conflict(
            "local authentication is disabled while trusted proxy authentication is enabled",
        ));
    }
    if !state.local_auth_enabled() {
        return Err(ApiError::conflict(
            "local authentication is disabled while edge authentication is enforced in production",
        ));
    }
    if state.cf_access.is_some() && extract_cf_access_jwt(&req_headers).is_some() {
        return Err(ApiError::conflict(
            "local authentication is disabled while Cloudflare Access credentials are present",
        ));
    }
    let email = normalize_and_validate_email(&payload.email)?;
    if payload.password.is_empty() || payload.password.len() > 128 {
        // Still run constant-time dummy hash verification so password length
        // boundaries don't leak account existence.
        let _ = verify_password("invalid-length-probe".to_string(), None).await;
        return Err(ApiError::unauthorized("invalid email or password"));
    }

    let row = sqlx::query_as::<_, LoginUserRow>(
        "SELECT id, email, name, timezone, created_at, updated_at, password_hash
         FROM users
         WHERE lower(email) = $1",
    )
    .bind(&email)
    .fetch_optional(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to query user during login");
        ApiError::internal("failed to verify credentials")
    })?;

    let stored_hash = row.as_ref().and_then(|r| r.password_hash.clone());
    let valid = verify_password(payload.password, stored_hash).await?;
    let Some(row) = row.filter(|_| valid) else {
        return Err(ApiError::unauthorized("invalid email or password"));
    };

    let raw_session = create_session(&state.pool, row.id).await?;
    let user = User {
        id: row.id,
        email: row.email,
        name: row.name,
        timezone: row.timezone,
        avatar_url: None,
        created_at: row.created_at,
        updated_at: row.updated_at,
    };
    let user = state.hydrate_user(user).await;

    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        build_session_cookie(
            state.meta.session_cookie.as_ref(),
            &raw_session,
            state.secure_cookies,
        ),
    );
    Ok((StatusCode::OK, headers, Json(user)).into_response())
}

#[derive(sqlx::FromRow)]
struct LogoutSessionRow {
    user_id: Uuid,
    active: bool,
}

enum LogoutSessionOutcome {
    Absent,
    Mismatch,
    Deleted(LogoutSessionRow),
}

async fn lock_and_delete_logout_session_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    token_hash: &[u8],
    expected_user_id: Option<Uuid>,
) -> Result<LogoutSessionOutcome, ApiError> {
    let session_row = sqlx::query_as::<_, LogoutSessionRow>(
        "SELECT user_id, expires_at > now() AS active
         FROM sessions
         WHERE token_hash = $1
         FOR UPDATE",
    )
    .bind(token_hash)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to lock session on logout");
        ApiError::internal("failed to sign out")
    })?;

    let Some(row) = session_row else {
        return Ok(LogoutSessionOutcome::Absent);
    };

    if row.active && expected_user_id.is_some_and(|expected| expected != row.user_id) {
        return Ok(LogoutSessionOutcome::Mismatch);
    }

    sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
        .bind(token_hash)
        .execute(&mut **tx)
        .await
        .map_err(|err| {
            tracing::error!(?err, "failed to delete session on logout");
            ApiError::internal("failed to sign out")
        })?;

    Ok(LogoutSessionOutcome::Deleted(row))
}

async fn load_session_push_endpoints_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    token_hash: &[u8],
) -> Result<Vec<(String, String)>, ApiError> {
    let eps: Vec<String> = sqlx::query_scalar(
        "SELECT endpoint
         FROM push_subscriptions
         WHERE user_id = $1 AND session_token_hash = $2",
    )
    .bind(user_id)
    .bind(token_hash)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to load session push subscriptions on logout");
        ApiError::internal("failed to sign out")
    })?;
    Ok(eps
        .into_iter()
        .map(|ep| normalize_cleanup_endpoint(&ep).unwrap_or_else(|_| (ep.clone(), ep)))
        .collect())
}

#[utoipa::path(
    post,
    path = "/api/auth/logout",
    tag = "auth",
    request_body(content = Option<LogoutRequest>, content_type = "application/json"),
    responses(
        (status = 200, description = "Signed out", body = LogoutResponse),
        (status = 400, description = "Malformed logout body, invalid pushEndpoint, or invalid X-Expected-User-Id header", body = ErrorBody),
        (status = 403, description = "Cross-origin or non-browser request rejected", body = ErrorBody),
        (status = 409, description = "Active session user mismatch (session and cookie preserved)", body = ErrorBody),
        (status = 500, description = "Internal error", body = ErrorBody)
    )
)]
async fn logout(
    State(state): State<AppState>,
    req_headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    if req_headers.contains_key(AUTHORIZATION) {
        return Err(ApiError::forbidden(
            "this endpoint requires a browser session",
        ));
    }

    let expected_user_id = parse_expected_user_id(&req_headers)?;
    let payload: LogoutRequest = if body.iter().all(u8::is_ascii_whitespace) {
        LogoutRequest::default()
    } else {
        serde_json::from_slice::<Option<LogoutRequest>>(&body)
            .map_err(|_| ApiError::bad_request("invalid logout request payload"))?
            .unwrap_or_default()
    };

    let normalized_endpoint = match payload.push_endpoint.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(normalize_cleanup_endpoint(raw)?),
        _ => None,
    };

    // Resolve edge-auth identity before starting the DB transaction so any
    // JWKS verification runs outside Postgres locks and strictly preserves
    // `authenticate_browser_user` precedence without falling back to cookies.
    let edge_identity = resolve_edge_logout_identity(&state, &req_headers).await?;
    if let EdgeLogoutIdentity::Resolved(edge_user_id) = edge_identity
        && expected_user_id.is_some_and(|expected| expected != edge_user_id)
    {
        return Ok(user_mismatch_response());
    }

    let token_hash = if req_headers.contains_key(COOKIE) {
        extract_session_cookie(&req_headers, state.meta.session_cookie.as_ref())
            .map(|raw_token| sha256_bytes(&raw_token))
    } else {
        None
    };

    let needs_db = token_hash.is_some()
        || matches!(
            (&edge_identity, &normalized_endpoint),
            (EdgeLogoutIdentity::Resolved(_), Some(_))
        );

    let mut wrote_tombstone = false;
    let mut clear_session_cookie = true;

    if needs_db {
        let mut tx = state.pool.begin().await.map_err(|err| {
            tracing::error!(?err, "failed to begin logout transaction");
            ApiError::internal("failed to sign out")
        })?;

        let mut explicit_endpoints: Vec<(String, String)> =
            normalized_endpoint.into_iter().collect();
        let mut session_endpoints: Vec<(String, String)> = Vec::new();

        let revoke_user_id = match edge_identity {
            EdgeLogoutIdentity::Resolved(uid) => {
                if let Some(ref hash) = token_hash {
                    let deleted =
                        sqlx::query("DELETE FROM sessions WHERE token_hash = $1 AND user_id = $2")
                            .bind(hash)
                            .bind(uid)
                            .execute(&mut *tx)
                            .await
                            .map_err(|err| {
                                tracing::error!(?err, "failed to delete session on edge logout");
                                ApiError::internal("failed to sign out")
                            })?;
                    if deleted.rows_affected() > 0 {
                        // Revoke any push subscriptions bound to this deleted local session
                        // (e.g. cookie-enrolled subscriptions when CF Access + local auth coexist).
                        session_endpoints =
                            load_session_push_endpoints_tx(&mut tx, uid, hash).await?;
                    } else {
                        let foreign_active: bool = sqlx::query_scalar(
                            "SELECT EXISTS(
                                SELECT 1 FROM sessions
                                WHERE token_hash = $1 AND expires_at > now()
                             )",
                        )
                        .bind(hash)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(|err| {
                            tracing::error!(
                                ?err,
                                "failed to check session cookie owner on edge logout"
                            );
                            ApiError::internal("failed to sign out")
                        })?;
                        if foreign_active {
                            clear_session_cookie = false;
                        }
                    }
                }
                Some(uid)
            }
            EdgeLogoutIdentity::Unresolved => {
                // Unresolved edge logout never trusts explicit pushEndpoint hints, and only
                // revokes token-bound push rows of a deleted local session when local auth is
                // enabled (never falling back to local cookies on forward-auth-only servers).
                explicit_endpoints.clear();
                if let Some(ref hash) = token_hash {
                    match lock_and_delete_logout_session_tx(&mut tx, hash, expected_user_id).await?
                    {
                        LogoutSessionOutcome::Mismatch => return Ok(user_mismatch_response()),
                        LogoutSessionOutcome::Deleted(row) if state.local_auth_enabled() => {
                            session_endpoints =
                                load_session_push_endpoints_tx(&mut tx, row.user_id, hash).await?;
                            Some(row.user_id)
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            EdgeLogoutIdentity::NotEdgeMode => {
                if let Some(ref hash) = token_hash {
                    match lock_and_delete_logout_session_tx(&mut tx, hash, expected_user_id).await?
                    {
                        LogoutSessionOutcome::Mismatch => return Ok(user_mismatch_response()),
                        LogoutSessionOutcome::Deleted(row) if state.local_auth_enabled() => {
                            // For expired local sessions, only revoke rows bound to that
                            // deleted session's token_hash (never arbitrary explicit endpoints).
                            if !row.active {
                                explicit_endpoints.clear();
                            }
                            session_endpoints =
                                load_session_push_endpoints_tx(&mut tx, row.user_id, hash).await?;
                            Some(row.user_id)
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
        };

        if let Some(uid) = revoke_user_id
            && (!explicit_endpoints.is_empty() || !session_endpoints.is_empty())
        {
            let sess_arg = token_hash
                .as_deref()
                .filter(|_| !session_endpoints.is_empty())
                .map(|h| (h, session_endpoints.as_slice()));
            wrote_tombstone =
                revoke_user_push_endpoints_tx(&mut tx, uid, &explicit_endpoints, sess_arg)
                    .await
                    .map_err(|err| {
                        tracing::error!(?err, "failed to revoke push subscription on logout");
                        ApiError::internal("failed to sign out")
                    })?;
        }

        tx.commit().await.map_err(|err| {
            tracing::error!(?err, "failed to commit logout transaction");
            ApiError::internal("failed to sign out")
        })?;
    }

    if wrote_tombstone {
        prune_expired_revocations(&state.pool).await;
    }

    let logout_url = if state.forward_auth.is_some() {
        Some("/oauth2/sign_out".to_string())
    } else if state.cf_access.is_some() && extract_cf_access_jwt(&req_headers).is_some() {
        Some("/cdn-cgi/access/logout".to_string())
    } else {
        None
    };

    let mut headers = HeaderMap::new();
    if clear_session_cookie {
        headers.insert(
            SET_COOKIE,
            build_clear_session_cookie(state.meta.session_cookie.as_ref(), state.secure_cookies),
        );
    }
    Ok((StatusCode::OK, headers, Json(LogoutResponse { logout_url })).into_response())
}

#[utoipa::path(
    get,
    path = "/api/auth/reauth",
    tag = "auth",
    responses(
        (status = 303, description = "Redirect to app root after edge/SSO re-authentication")
    )
)]
async fn reauth() -> Response {
    axum::response::Redirect::to("/").into_response()
}

#[utoipa::path(
    get,
    path = "/api/auth/me",
    tag = "auth",
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    responses(
        (status = 200, description = "Current authenticated user", body = User),
        (status = 401, description = "Not signed in", body = ErrorBody)
    )
)]
async fn me(AuthenticatedUser(user): AuthenticatedUser) -> Json<User> {
    Json(user)
}

pub(crate) fn parse_expected_user_id(req_headers: &HeaderMap) -> Result<Option<Uuid>, ApiError> {
    let Some(expected_header) = req_headers.get(EXPECTED_USER_ID_HEADER) else {
        return Ok(None);
    };
    let expected_id = expected_header
        .to_str()
        .ok()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| ApiError::bad_request("invalid X-Expected-User-Id header"))?;
    Ok(Some(expected_id))
}

pub(crate) fn user_mismatch_response() -> Response {
    let mut resp =
        ApiError::conflict("active session does not match expected user").into_response();
    resp.headers_mut().insert(
        HeaderName::from_static(USER_MISMATCH_HEADER),
        HeaderValue::from_static("1"),
    );
    resp
}

pub(crate) fn check_expected_user_id(
    req_headers: &HeaderMap,
    actual_user_id: Uuid,
) -> Result<Option<Response>, ApiError> {
    let Some(expected_id) = parse_expected_user_id(req_headers)? else {
        return Ok(None);
    };
    if expected_id != actual_user_id {
        return Ok(Some(user_mismatch_response()));
    }
    Ok(None)
}

#[utoipa::path(
    patch,
    path = "/api/auth/me",
    tag = "auth",
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    request_body = UpdateMeRequest,
    responses(
        (status = 200, description = "Updated authenticated user", body = User),
        (status = 400, description = "Invalid profile update payload", body = ErrorBody),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Cross-origin browser request rejected", body = ErrorBody),
        (status = 409, description = "Display name is managed by household profile, active session user mismatch, or profile changed concurrently", body = ErrorBody)
    )
)]
async fn update_me(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    req_headers: HeaderMap,
    Json(payload): Json<UpdateMeRequest>,
) -> Result<Response, ApiError> {
    if let Some(mismatch_resp) = check_expected_user_id(&req_headers, user.id)? {
        return Ok(mismatch_resp);
    }

    if payload.name.is_none() && payload.timezone.is_none() {
        return Err(ApiError::bad_request(
            "at least one field to update is required",
        ));
    }

    let next_name = match payload.name.as_deref() {
        Some(raw) => Some(validate_updated_display_name(raw)?),
        None => None,
    };
    let next_timezone = match payload.timezone.as_deref() {
        Some(raw) => Some(validate_timezone(raw).map_err(ApiError::bad_request)?),
        None => None,
    };

    if next_name.is_some()
        && let Some(household) = &state.household
        && household
            .display_name_for_async(user.email.clone())
            .await
            .is_some()
    {
        return Err(ApiError::conflict(
            "display name is managed by household profile",
        ));
    }

    let updated = sqlx::query_as::<_, User>(
        "UPDATE users
         SET name = COALESCE($2, name),
             timezone = COALESCE($3, timezone),
             updated_at = GREATEST(clock_timestamp(), updated_at + interval '1 microsecond')
         WHERE id = $1
           AND ($4::timestamptz IS NULL OR updated_at = $4)
         RETURNING id, email, name, timezone, created_at, updated_at",
    )
    .bind(user.id)
    .bind(next_name.as_deref())
    .bind(next_timezone)
    .bind(payload.expected_updated_at)
    .fetch_optional(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to update user profile");
        ApiError::internal("failed to update profile")
    })?;

    let Some(updated) = updated else {
        if payload.expected_updated_at.is_some() {
            return Err(ApiError::conflict(
                "profile was updated elsewhere; refresh and try again",
            ));
        }
        return Err(ApiError::unauthorized("authentication required"));
    };

    Ok(Json(state.hydrate_user(updated).await).into_response())
}

#[utoipa::path(
    get,
    path = "/api/users/{id}/avatar",
    tag = "auth",
    params(
        ("id" = Uuid, Path, description = "User ID")
    ),
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    responses(
        (status = 200, description = "User avatar image", content_type = "image/*"),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 404, description = "User or avatar not found", body = ErrorBody)
    )
)]
async fn get_user_avatar(
    State(state): State<AppState>,
    AuthenticatedUser(_viewer): AuthenticatedUser,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let Some(household) = state.household.clone() else {
        return Err(ApiError::not_found("avatar not found"));
    };

    let Some(email) = sqlx::query_scalar::<_, String>("SELECT email FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|err| {
            tracing::error!(?err, "failed to look up user for avatar");
            ApiError::internal("failed to load avatar")
        })?
    else {
        return Err(ApiError::not_found("avatar not found"));
    };

    let asset = household
        .load_avatar_async(email)
        .await
        .ok_or_else(|| ApiError::not_found("avatar not found"))?;

    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, HeaderValue::from_static(asset.content_type)),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            ),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        asset.bytes.clone(),
    )
        .into_response())
}

#[utoipa::path(
    get,
    path = "/api/tokens",
    tag = "tokens",
    security(("sessionCookie" = [])),
    responses(
        (status = 200, description = "Personal access tokens for the current user", body = [ApiToken]),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required", body = ErrorBody)
    )
)]
async fn list_tokens(
    State(state): State<AppState>,
    SessionUser(user): SessionUser,
) -> Result<Json<Vec<ApiToken>>, ApiError> {
    let tokens = sqlx::query_as::<_, ApiToken>(
        "SELECT id, name, last4, last_used_at, created_at
         FROM api_tokens
         WHERE user_id = $1
         ORDER BY created_at DESC",
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to list API tokens");
        ApiError::internal("failed to load API tokens")
    })?;

    Ok(Json(tokens))
}

#[utoipa::path(
    post,
    path = "/api/tokens",
    tag = "tokens",
    security(("sessionCookie" = [])),
    request_body = CreateTokenRequest,
    responses(
        (status = 201, description = "Personal access token minted (plaintext returned once)", body = CreatedApiToken),
        (status = 400, description = "Invalid token name", body = ErrorBody),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required", body = ErrorBody)
    )
)]
async fn create_token(
    State(state): State<AppState>,
    SessionUser(user): SessionUser,
    Json(payload): Json<CreateTokenRequest>,
) -> Result<(StatusCode, Json<CreatedApiToken>), ApiError> {
    let name = payload.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(ApiError::bad_request(
            "token name must be between 1 and 80 characters",
        ));
    }

    let id = Uuid::new_v4();
    let secret = random_hex_secret();
    let secret_hash = sha256_bytes(&secret);
    let last4 = secret[secret.len() - 4..].to_string();
    let plaintext = format!("pat_{id}_{secret}");

    let created_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "INSERT INTO api_tokens (id, user_id, name, secret_hash, last4)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING created_at",
    )
    .bind(id)
    .bind(user.id)
    .bind(name)
    .bind(secret_hash)
    .bind(&last4)
    .fetch_one(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to insert API token");
        ApiError::internal("failed to create API token")
    })?;

    Ok((
        StatusCode::CREATED,
        Json(CreatedApiToken {
            id,
            name: name.to_string(),
            token: plaintext,
            last4,
            created_at,
        }),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/tokens/{id}",
    tag = "tokens",
    params(
        ("id" = Uuid, Path, description = "Personal access token ID")
    ),
    security(("sessionCookie" = [])),
    responses(
        (status = 204, description = "Token revoked"),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required", body = ErrorBody),
        (status = 404, description = "Token not found", body = ErrorBody)
    )
)]
async fn delete_token(
    State(state): State<AppState>,
    SessionUser(user): SessionUser,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let result = sqlx::query("DELETE FROM api_tokens WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user.id)
        .execute(&state.pool)
        .await
        .map_err(|err| {
            tracing::error!(?err, "failed to delete API token");
            ApiError::internal("failed to revoke API token")
        })?;

    if result.rows_affected() == 0 {
        return Err(ApiError::not_found("token not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}
