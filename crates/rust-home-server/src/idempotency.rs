use axum::body::{Body, Bytes, HttpBody as _, to_bytes};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderName, RETRY_AFTER};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::AuthenticatedUser;
use crate::routes::{ApiError, AppState};

pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
pub const IDEMPOTENCY_REPLAYED_HEADER: &str = "idempotency-replayed";
pub const IDEMPOTENCY_COMMITTED_UNCACHED_HEADER: &str = "idempotency-committed-uncached";
pub const IDEMPOTENCY_OUTCOME_HEADER: &str = "idempotency-outcome";
pub const EXPECTED_USER_ID_HEADER: &str = "x-expected-user-id";
pub const USER_MISMATCH_HEADER: &str = "x-user-mismatch";
const MAX_KEY_LEN: usize = 128;
const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const UNCACHED_CONTENT_TYPE_MARKER: &str = "application/x-idempotency-uncached";
const INDETERMINATE_CONTENT_TYPE_MARKER: &str = "application/x-idempotency-indeterminate";
const HANDLER_EXECUTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(240);

#[derive(sqlx::FromRow)]
struct IdempotencyRow {
    method: String,
    path: String,
    request_hash: Vec<u8>,
    status_code: Option<i16>,
    content_type: Option<String>,
    response_body: Option<Vec<u8>>,
    is_stale_in_flight: bool,
}

pub fn should_apply_idempotency(method: &Method, path: &str) -> bool {
    let is_unsafe = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if !is_unsafe {
        return false;
    }
    if !path.starts_with("/api/") {
        return false;
    }
    if path == "/api/auth"
        || path.starts_with("/api/auth/")
        || path == "/api/tokens"
        || path.starts_with("/api/tokens/")
        || path == "/api/push"
        || path.starts_with("/api/push/")
        || (*method == Method::POST && path == "/api/files")
    {
        return false;
    }
    true
}

pub fn validate_idempotency_key(raw: &str) -> Result<&str, ApiError> {
    if raw.is_empty() || raw.len() > MAX_KEY_LEN || !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::bad_request(
            "Idempotency-Key must be 1-128 printable ASCII characters",
        ));
    }
    Ok(raw)
}

pub fn should_cache_status(status: StatusCode) -> bool {
    if status.is_server_error() || status.is_informational() || status.is_redirection() {
        return false;
    }
    !matches!(
        status,
        StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_EARLY
            | StatusCode::TOO_MANY_REQUESTS
    )
}

fn compute_request_hash(method: &Method, path_and_query: &str, body: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(method.as_str().as_bytes());
    hasher.update(b"\n");
    hasher.update(path_and_query.as_bytes());
    hasher.update(b"\n");
    hasher.update(body);
    hasher.finalize().to_vec()
}

fn in_progress_response() -> Response {
    let mut resp = (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(crate::routes::ErrorBody {
            error: "request with this Idempotency-Key is already in progress".to_string(),
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

const INDETERMINATE_OUTCOME_ERROR: &str = "previous request with this Idempotency-Key had an indeterminate outcome; refresh and verify state before retrying";

fn indeterminate_response(replayed: bool) -> Response {
    let mut resp = (
        StatusCode::CONFLICT,
        axum::Json(crate::routes::ErrorBody {
            error: INDETERMINATE_OUTCOME_ERROR.to_string(),
        }),
    )
        .into_response();
    resp.headers_mut().insert(
        HeaderName::from_static(IDEMPOTENCY_OUTCOME_HEADER),
        HeaderValue::from_static("indeterminate"),
    );
    if replayed {
        resp.headers_mut().insert(
            HeaderName::from_static(IDEMPOTENCY_REPLAYED_HEADER),
            HeaderValue::from_static("true"),
        );
    }
    resp
}

async fn store_indeterminate_fenced(pool: &PgPool, user_id: Uuid, key: &str, claim_token: Uuid) {
    let _ = store_response_fenced(
        pool,
        user_id,
        key,
        claim_token,
        StatusCode::CONFLICT.as_u16() as i16,
        Some(INDETERMINATE_CONTENT_TYPE_MARKER),
        &[],
    )
    .await;
}

async fn release_claim(pool: &PgPool, user_id: Uuid, key: &str, claim_token: Uuid) {
    if let Err(err) = sqlx::query(
        "DELETE FROM idempotency_keys WHERE user_id = $1 AND key = $2 AND claim_token = $3 AND status_code IS NULL",
    )
    .bind(user_id)
    .bind(key)
    .bind(claim_token)
    .execute(pool)
    .await
    {
        tracing::warn!(?err, "failed to release in-flight idempotency claim");
    }
}

async fn store_response_fenced(
    pool: &PgPool,
    user_id: Uuid,
    key: &str,
    claim_token: Uuid,
    status_code: i16,
    content_type: Option<&str>,
    response_body: &[u8],
) -> bool {
    let res = sqlx::query(
        r#"
        UPDATE idempotency_keys
        SET status_code = $4, content_type = $5, response_body = $6
        WHERE user_id = $1 AND key = $2 AND claim_token = $3 AND status_code IS NULL
        "#,
    )
    .bind(user_id)
    .bind(key)
    .bind(claim_token)
    .bind(status_code)
    .bind(content_type)
    .bind(response_body)
    .execute(pool)
    .await;

    match res {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(?err, "failed to store idempotency response");
            false
        }
    }
}

async fn prune_expired(pool: &PgPool) {
    let _ = sqlx::query(
        r#"
        DELETE FROM idempotency_keys
        WHERE ctid IN (
            SELECT ctid FROM idempotency_keys
            WHERE created_at < now() - interval '7 days'
            LIMIT 100
        )
        "#,
    )
    .execute(pool)
    .await;
}

/// Deduplicates authenticated unsafe `/api/*` mutations that supply an `Idempotency-Key` header.
///
/// Must be layered *inside* `security_middleware` so CSRF checks run first and renewed session
/// cookies attach to both fresh and replayed responses.
pub async fn idempotency_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    if !should_apply_idempotency(&method, &path) {
        return next.run(req).await;
    }

    // Skip buffering multipart uploads (which can exceed the JSON body limit).
    if req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("multipart/"))
    {
        return next.run(req).await;
    }

    let raw_key = match req.headers().get(IDEMPOTENCY_KEY_HEADER) {
        Some(value) => match value.to_str() {
            Ok(s) => s.to_string(),
            Err(_) => {
                return ApiError::bad_request(
                    "Idempotency-Key must be 1-128 printable ASCII characters",
                )
                .into_response();
            }
        },
        None => return next.run(req).await,
    };

    let key = match validate_idempotency_key(&raw_key) {
        Ok(k) => k.to_string(),
        Err(err) => return err.into_response(),
    };

    let expected_user_id = match req.headers().get(EXPECTED_USER_ID_HEADER) {
        Some(value) => match value.to_str().ok().and_then(|s| Uuid::parse_str(s).ok()) {
            Some(id) => Some(id),
            None => {
                return ApiError::bad_request("invalid X-Expected-User-Id header").into_response();
            }
        },
        None => None,
    };

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| path.clone());

    let (mut parts, body) = req.into_parts();
    let AuthenticatedUser(user) =
        match AuthenticatedUser::from_request_parts(&mut parts, &state).await {
            Ok(auth) => auth,
            Err(err) => return err.into_response(),
        };

    if let Some(expected) = expected_user_id
        && expected != user.id
    {
        let mut resp =
            ApiError::conflict("active session does not match queued user").into_response();
        resp.headers_mut().insert(
            HeaderName::from_static(USER_MISMATCH_HEADER),
            HeaderValue::from_static("1"),
        );
        return resp;
    }

    let body_bytes: Bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                axum::Json(crate::routes::ErrorBody {
                    error: "request body too large".to_string(),
                }),
            )
                .into_response();
        }
    };

    let request_hash = compute_request_hash(&method, &path_and_query, &body_bytes);
    let claim_token = Uuid::new_v4();

    let claimed: Option<bool> = match sqlx::query_scalar(
        r#"
        INSERT INTO idempotency_keys (user_id, key, claim_token, method, path, request_hash)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (user_id, key) DO UPDATE
            SET claim_token = EXCLUDED.claim_token,
                method = EXCLUDED.method,
                path = EXCLUDED.path,
                request_hash = EXCLUDED.request_hash,
                status_code = NULL,
                content_type = NULL,
                response_body = NULL,
                created_at = now()
            WHERE idempotency_keys.created_at < now() - interval '7 days'
        RETURNING TRUE
        "#,
    )
    .bind(user.id)
    .bind(&key)
    .bind(claim_token)
    .bind(method.as_str())
    .bind(&path_and_query)
    .bind(&request_hash)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(?err, "failed to claim idempotency key");
            return ApiError::internal("failed to process idempotency key").into_response();
        }
    };

    if claimed.is_none() {
        let existing = match sqlx::query_as::<_, IdempotencyRow>(
            r#"
            SELECT method, path, request_hash, status_code, content_type, response_body,
                   (status_code IS NULL AND created_at < now() - interval '5 minutes') AS is_stale_in_flight
            FROM idempotency_keys
            WHERE user_id = $1 AND key = $2
            "#,
        )
        .bind(user.id)
        .bind(&key)
        .fetch_optional(&state.pool)
        .await
        {
            Ok(row) => row,
            Err(err) => {
                tracing::error!(?err, "failed to read existing idempotency key");
                return ApiError::internal("failed to process idempotency key").into_response();
            }
        };

        let Some(row) = existing else {
            return in_progress_response();
        };

        if row.method != method.as_str()
            || row.path != path_and_query
            || row.request_hash != request_hash
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(crate::routes::ErrorBody {
                    error: "Idempotency-Key was already used with a different request".to_string(),
                }),
            )
                .into_response();
        }

        let Some(code_raw) = row.status_code else {
            if row.is_stale_in_flight {
                return indeterminate_response(false);
            }
            return in_progress_response();
        };
        if row.content_type.as_deref() == Some(INDETERMINATE_CONTENT_TYPE_MARKER) {
            return indeterminate_response(true);
        }
        let status = StatusCode::from_u16(code_raw as u16).unwrap_or(StatusCode::OK);
        if row.content_type.as_deref() == Some(UNCACHED_CONTENT_TYPE_MARKER) {
            let mut resp = (status, Body::empty()).into_response();
            resp.headers_mut().insert(
                HeaderName::from_static(IDEMPOTENCY_REPLAYED_HEADER),
                HeaderValue::from_static("true"),
            );
            resp.headers_mut().insert(
                HeaderName::from_static(IDEMPOTENCY_COMMITTED_UNCACHED_HEADER),
                HeaderValue::from_static("true"),
            );
            return resp;
        }
        let mut resp = (status, row.response_body.unwrap_or_default()).into_response();
        if let Some(ct) = row.content_type
            && let Ok(val) = HeaderValue::from_str(&ct)
        {
            resp.headers_mut().insert(CONTENT_TYPE, val);
        }
        resp.headers_mut().insert(
            HeaderName::from_static(IDEMPOTENCY_REPLAYED_HEADER),
            HeaderValue::from_static("true"),
        );
        return resp;
    }

    let rebuilt_req = Request::from_parts(parts, Body::from(body_bytes));
    let pool = state.pool.clone();
    let user_id = user.id;
    let task_key = key.clone();

    // Detach execution after claiming the key so a client disconnect mid-flight cannot
    // cancel the handler before storing the receipt or releasing the claim. Timed-out or
    // panicked handlers persist an indeterminate 409 receipt instead of deleting the claim
    // so retries never re-execute a mutation that may have committed.
    let task = tokio::spawn(async move {
        let Ok(response) =
            tokio::time::timeout(HANDLER_EXECUTION_TIMEOUT, next.run(rebuilt_req)).await
        else {
            store_indeterminate_fenced(&pool, user_id, &task_key, claim_token).await;
            return (
                StatusCode::GATEWAY_TIMEOUT,
                axum::Json(crate::routes::ErrorBody {
                    error: "request timed out".to_string(),
                }),
            )
                .into_response();
        };
        let status = response.status();

        if !should_cache_status(status) {
            release_claim(&pool, user_id, &task_key, claim_token).await;
            return response;
        }

        let (resp_parts, resp_body) = response.into_parts();
        let header_len = resp_parts
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok());
        let hint = resp_body.size_hint();
        let too_large_or_unbounded = header_len.is_some_and(|n| n > MAX_RESPONSE_BODY_BYTES)
            || hint.lower() > MAX_RESPONSE_BODY_BYTES as u64
            || hint
                .upper()
                .is_none_or(|u| u > MAX_RESPONSE_BODY_BYTES as u64);

        if too_large_or_unbounded {
            let _ = store_response_fenced(
                &pool,
                user_id,
                &task_key,
                claim_token,
                status.as_u16() as i16,
                Some(UNCACHED_CONTENT_TYPE_MARKER),
                &[],
            )
            .await;
            return Response::from_parts(resp_parts, resp_body);
        }

        let content_type = resp_parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        let resp_bytes = match to_bytes(resp_body, MAX_RESPONSE_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "idempotency response exceeded cache limit; recording uncached receipt"
                );
                let _ = store_response_fenced(
                    &pool,
                    user_id,
                    &task_key,
                    claim_token,
                    status.as_u16() as i16,
                    Some(UNCACHED_CONTENT_TYPE_MARKER),
                    &[],
                )
                .await;
                let mut resp = (status, Body::empty()).into_response();
                resp.headers_mut().insert(
                    HeaderName::from_static(IDEMPOTENCY_COMMITTED_UNCACHED_HEADER),
                    HeaderValue::from_static("true"),
                );
                return resp;
            }
        };

        if store_response_fenced(
            &pool,
            user_id,
            &task_key,
            claim_token,
            status.as_u16() as i16,
            content_type.as_deref(),
            resp_bytes.as_ref(),
        )
        .await
        {
            prune_expired(&pool).await;
        }

        Response::from_parts(resp_parts, Body::from(resp_bytes))
    });

    match task.await {
        Ok(resp) => resp,
        Err(err) => {
            tracing::error!(?err, "idempotent request handler task panicked");
            store_indeterminate_fenced(&state.pool, user.id, &key, claim_token).await;
            ApiError::internal("request handler failed").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_filters_methods_and_paths() {
        assert!(should_apply_idempotency(&Method::POST, "/api/tasks"));
        assert!(should_apply_idempotency(&Method::PATCH, "/api/tasks/123"));
        assert!(should_apply_idempotency(&Method::PUT, "/api/today/order"));
        assert!(should_apply_idempotency(&Method::DELETE, "/api/tasks/123"));

        assert!(!should_apply_idempotency(&Method::GET, "/api/tasks"));
        assert!(!should_apply_idempotency(&Method::HEAD, "/api/tasks"));
        assert!(!should_apply_idempotency(&Method::POST, "/healthz"));
        assert!(!should_apply_idempotency(&Method::POST, "/api/auth/login"));
        assert!(!should_apply_idempotency(&Method::POST, "/api/auth/logout"));
        assert!(!should_apply_idempotency(&Method::POST, "/api/tokens"));
        assert!(!should_apply_idempotency(
            &Method::DELETE,
            "/api/tokens/abc"
        ));
        assert!(!should_apply_idempotency(&Method::POST, "/api/push"));
        assert!(!should_apply_idempotency(
            &Method::POST,
            "/api/push/subscribe"
        ));
        assert!(!should_apply_idempotency(&Method::POST, "/api/files"));
        assert!(should_apply_idempotency(
            &Method::DELETE,
            "/api/files/550e8400-e29b-41d4-a716-446655440000"
        ));
    }

    #[test]
    fn key_validation_enforces_length_and_ascii_graphic() {
        assert!(validate_idempotency_key("550e8400-e29b-41d4-a716-446655440000").is_ok());
        assert!(validate_idempotency_key("").is_err());
        assert!(validate_idempotency_key("has space").is_err());
        assert!(validate_idempotency_key("has\nnewline").is_err());
        assert!(validate_idempotency_key(&"a".repeat(129)).is_err());
        assert!(validate_idempotency_key(&"a".repeat(128)).is_ok());
    }

    #[test]
    fn cacheable_status_excludes_retryable_and_auth_codes() {
        assert!(should_cache_status(StatusCode::OK));
        assert!(should_cache_status(StatusCode::CREATED));
        assert!(should_cache_status(StatusCode::NO_CONTENT));
        assert!(should_cache_status(StatusCode::BAD_REQUEST));
        assert!(should_cache_status(StatusCode::NOT_FOUND));
        assert!(should_cache_status(StatusCode::CONFLICT));
        assert!(should_cache_status(StatusCode::UNPROCESSABLE_ENTITY));

        assert!(!should_cache_status(StatusCode::UNAUTHORIZED));
        assert!(!should_cache_status(StatusCode::FORBIDDEN));
        assert!(!should_cache_status(StatusCode::REQUEST_TIMEOUT));
        assert!(!should_cache_status(StatusCode::TOO_EARLY));
        assert!(!should_cache_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(!should_cache_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!should_cache_status(StatusCode::SERVICE_UNAVAILABLE));
    }

    #[test]
    fn request_hash_differs_on_method_path_query_or_body() {
        let a = compute_request_hash(&Method::POST, "/api/items", br#"{"x":1}"#);
        let b = compute_request_hash(&Method::POST, "/api/items", br#"{"x":2}"#);
        let c = compute_request_hash(&Method::PATCH, "/api/items", br#"{"x":1}"#);
        let d = compute_request_hash(&Method::POST, "/api/items?v=2", br#"{"x":1}"#);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }
}
