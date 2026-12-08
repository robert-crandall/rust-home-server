pub mod crypto;
pub mod ssrf;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::header::HeaderName;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use ring::signature::EcdsaKeyPair;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{SessionUser, SessionUserWithToken};
use crate::notify::crypto::{
    MAX_PUSH_PLAINTEXT_BYTES, VapidConfig, build_vapid_authorization, encrypt_aes128gcm,
    validate_subscription_keys,
};
use crate::notify::ssrf::{MAX_ENDPOINT_LEN, build_hardened_client, validate_endpoint};
use crate::routes::{ApiError, AppState, ErrorBody, check_expected_user_id};

pub const MAX_SUBSCRIPTIONS_PER_USER: i64 = 20;
pub const MAX_REVOCATIONS_PER_USER: i64 = 100;
pub const DEFAULT_PUSH_TTL_SECS: u32 = 86_400;
pub const PUSH_ENDPOINT_FOREIGN_HEADER: &str = "x-push-endpoint-foreign";
pub const PUSH_ENDPOINT_REVOKED_HEADER: &str = "x-push-endpoint-revoked";
const MAX_CONCURRENT_SENDS: usize = 4;
const MAX_DEADLOCK_RETRIES: usize = 3;
const MAX_TOPIC_LEN: usize = 32;
const REVOCATION_RETENTION_DAYS: i32 = 90;
const REVOCATION_PRUNE_BATCH: i64 = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PushPayload {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushUrgency {
    VeryLow,
    Low,
    Normal,
    High,
}

impl PushUrgency {
    pub const fn as_header_value(self) -> &'static str {
        match self {
            Self::VeryLow => "very-low",
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushOptions {
    /// RFC 8030 `TTL` header in seconds (defaults to `DEFAULT_PUSH_TTL_SECS`;
    /// clamped to `expires_at - now` when `payload.expires_at` is set).
    pub ttl: Option<u32>,
    /// Optional RFC 8030 `Topic` header (1..=32 URL-safe base64 characters).
    pub topic: Option<String>,
    /// Optional RFC 8030 `Urgency` header.
    pub urgency: Option<PushUrgency>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushSendReport {
    pub attempted: u32,
    pub sent: u32,
    pub failed: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VapidPublicKeyResponse {
    pub enabled: bool,
    pub public_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PushSubscriptionItem {
    pub endpoint: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PushSubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubscribePushRequest {
    pub endpoint: String,
    pub keys: PushSubscriptionKeys,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UnsubscribePushRequest {
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PushTestResponse {
    pub sent: u32,
    pub failed: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, FromRow)]
struct StoredSubscription {
    id: Uuid,
    user_id: Uuid,
    endpoint: String,
    p256dh: String,
    auth: String,
}

pub struct PushService {
    pool: PgPool,
    vapid: VapidConfig,
    key_pair: Arc<EcdsaKeyPair>,
    client: reqwest::Client,
    #[cfg(test)]
    allow_insecure_endpoints: bool,
}

impl PushService {
    pub fn new(pool: PgPool, vapid: VapidConfig) -> Result<Self, String> {
        let key_pair = Arc::new(vapid.build_key_pair()?);
        let client = build_hardened_client()
            .map_err(|err| format!("failed to build Web Push HTTP client: {err}"))?;
        Ok(Self {
            pool,
            vapid,
            key_pair,
            client,
            #[cfg(test)]
            allow_insecure_endpoints: false,
        })
    }

    pub fn public_key(&self) -> &str {
        &self.vapid.public_key
    }

    /// Sends an encrypted Web Push notification to all subscriptions owned by
    /// `user_id`, pruning any endpoints that return `404` or `410`.
    pub async fn send_to_user(
        &self,
        user_id: Uuid,
        payload: &PushPayload,
        options: &PushOptions,
    ) -> Result<PushSendReport, String> {
        if let Some(topic) = options.topic.as_deref() {
            validate_topic(topic)?;
        }

        let payload_bytes = serde_json::to_vec(payload)
            .map_err(|err| format!("failed to serialize push payload: {err}"))?;
        if payload_bytes.len() > MAX_PUSH_PLAINTEXT_BYTES {
            return Err(format!(
                "push payload exceeds maximum encrypted size ({MAX_PUSH_PLAINTEXT_BYTES} bytes)"
            ));
        }

        if compute_effective_ttl(options.ttl, payload.expires_at, Utc::now().timestamp()).is_none()
        {
            return Ok(PushSendReport::default());
        }

        let subs = sqlx::query_as::<_, StoredSubscription>(
            "SELECT id, user_id, endpoint, p256dh, auth
             FROM push_subscriptions
             WHERE user_id = $1
             ORDER BY created_at DESC, id DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| format!("failed to load push subscriptions: {err}"))?;

        self.send_to_subscriptions(subs, Arc::new(payload_bytes), payload.expires_at, options)
            .await
    }

    async fn send_to_subscriptions(
        &self,
        subs: Vec<StoredSubscription>,
        payload_bytes: Arc<Vec<u8>>,
        expires_at: Option<i64>,
        options: &PushOptions,
    ) -> Result<PushSendReport, String> {
        let mut report = PushSendReport {
            attempted: subs.len() as u32,
            ..PushSendReport::default()
        };
        if subs.is_empty() {
            return Ok(report);
        }

        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_SENDS));
        let mut join_set = JoinSet::new();

        for sub in subs {
            let permit = Arc::clone(&sem)
                .acquire_owned()
                .await
                .map_err(|_| "push concurrency limiter closed".to_string())?;
            let client = self.client.clone();
            let pool = self.pool.clone();
            let key_pair = Arc::clone(&self.key_pair);
            let public_key = self.vapid.public_key.clone();
            let subject = self.vapid.subject.clone();
            let payload_bytes = Arc::clone(&payload_bytes);
            let requested_ttl = options.ttl;
            let topic = options.topic.clone();
            let urgency = options.urgency;
            #[cfg(test)]
            let allow_insecure = self.allow_insecure_endpoints;

            join_set.spawn(async move {
                let _permit = permit;
                send_single_subscription(
                    &client,
                    &pool,
                    &key_pair,
                    &public_key,
                    &subject,
                    &sub,
                    &payload_bytes,
                    requested_ttl,
                    expires_at,
                    topic.as_deref(),
                    urgency,
                    #[cfg(test)]
                    allow_insecure,
                )
                .await
            });
        }

        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(DeliveryOutcome::Sent) => report.sent += 1,
                Ok(DeliveryOutcome::Removed) => report.removed += 1,
                Ok(DeliveryOutcome::Failed) => report.failed += 1,
                Ok(DeliveryOutcome::Expired) => {
                    report.attempted = report.attempted.saturating_sub(1);
                }
                Err(err) => {
                    tracing::warn!(?err, "push delivery task panicked");
                    report.failed += 1;
                }
            }
        }

        Ok(report)
    }
}

enum DeliveryOutcome {
    Sent,
    Removed,
    Failed,
    Expired,
}

#[allow(clippy::too_many_arguments)]
async fn send_single_subscription(
    client: &reqwest::Client,
    pool: &PgPool,
    key_pair: &EcdsaKeyPair,
    public_key: &str,
    subject: &str,
    sub: &StoredSubscription,
    payload_bytes: &[u8],
    requested_ttl: Option<u32>,
    expires_at: Option<i64>,
    topic: Option<&str>,
    urgency: Option<PushUrgency>,
    #[cfg(test)] allow_insecure: bool,
) -> DeliveryOutcome {
    let Some(ttl) = compute_effective_ttl(requested_ttl, expires_at, Utc::now().timestamp()) else {
        return DeliveryOutcome::Expired;
    };
    // Re-verify ownership right before encrypting/sending so a slow queued
    // batch cannot deliver the previous owner's payload after a shared-device
    // re-ownership transfer.
    #[cfg(test)]
    let skip_ownership_recheck = allow_insecure;
    #[cfg(not(test))]
    let skip_ownership_recheck = false;

    if !skip_ownership_recheck {
        let still_owned = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(
                 SELECT 1 FROM push_subscriptions
                 WHERE id = $1 AND user_id = $2 AND p256dh = $3 AND auth = $4
             )",
        )
        .bind(sub.id)
        .bind(sub.user_id)
        .bind(&sub.p256dh)
        .bind(&sub.auth)
        .fetch_one(pool)
        .await;
        match still_owned {
            Ok(true) => {}
            Ok(false) => return DeliveryOutcome::Failed,
            Err(err) => {
                tracing::warn!(subscription_id = %sub.id, ?err, "failed to verify push subscription ownership before send");
                return DeliveryOutcome::Failed;
            }
        }
    }

    let endpoint_url = {
        #[cfg(test)]
        let parsed = if allow_insecure {
            url::Url::parse(&sub.endpoint).map_err(|e| e.to_string())
        } else {
            validate_endpoint(&sub.endpoint)
        };
        #[cfg(not(test))]
        let parsed = validate_endpoint(&sub.endpoint);

        match parsed {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(subscription_id = %sub.id, %err, "skipping push subscription with invalid endpoint");
                return DeliveryOutcome::Failed;
            }
        }
    };

    let endpoint_host = endpoint_url.host_str().unwrap_or("unknown");

    let decoded_keys = match validate_subscription_keys(&sub.p256dh, &sub.auth) {
        Ok(keys) => keys,
        Err(err) => {
            tracing::warn!(subscription_id = %sub.id, endpoint_host, %err, "skipping push subscription with invalid keys");
            return DeliveryOutcome::Failed;
        }
    };

    let encrypted = match encrypt_aes128gcm(&decoded_keys, payload_bytes) {
        Ok(body) => body,
        Err(err) => {
            tracing::warn!(subscription_id = %sub.id, endpoint_host, %err, "failed to encrypt push payload");
            return DeliveryOutcome::Failed;
        }
    };

    let auth_header = match build_vapid_authorization(
        key_pair,
        public_key,
        subject,
        &endpoint_url,
        Utc::now().timestamp(),
    ) {
        Ok(header) => header,
        Err(err) => {
            tracing::warn!(subscription_id = %sub.id, endpoint_host, %err, "failed to sign VAPID authorization header");
            return DeliveryOutcome::Failed;
        }
    };

    let mut req = client
        .post(endpoint_url.clone())
        .header("Content-Type", "application/octet-stream")
        .header("Content-Encoding", "aes128gcm")
        .header("Authorization", auth_header)
        .header("TTL", ttl.to_string())
        .body(encrypted);

    if let Some(topic) = topic {
        req = req.header("Topic", topic);
    }
    if let Some(urgency) = urgency {
        req = req.header("Urgency", urgency.as_header_value());
    }

    let response = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            tracing::warn!(subscription_id = %sub.id, endpoint_host, err = %err.without_url(), "push delivery request failed");
            return DeliveryOutcome::Failed;
        }
    };

    let status = response.status();
    if status.is_success() {
        return DeliveryOutcome::Sent;
    }

    if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
        // Key-fenced delete ensures a stale 404/410 response cannot remove a
        // subscription that was refreshed or re-owned concurrently.
        match sqlx::query(
            "DELETE FROM push_subscriptions
             WHERE id = $1 AND user_id = $2 AND p256dh = $3 AND auth = $4",
        )
        .bind(sub.id)
        .bind(sub.user_id)
        .bind(&sub.p256dh)
        .bind(&sub.auth)
        .execute(pool)
        .await
        {
            Ok(done) if done.rows_affected() > 0 => {
                tracing::info!(
                    subscription_id = %sub.id,
                    endpoint_host,
                    status = status.as_u16(),
                    "removed expired push subscription"
                );
                return DeliveryOutcome::Removed;
            }
            Ok(_) => {
                tracing::info!(
                    subscription_id = %sub.id,
                    endpoint_host,
                    status = status.as_u16(),
                    "skipped pruning push subscription modified concurrently"
                );
                return DeliveryOutcome::Failed;
            }
            Err(err) => {
                tracing::warn!(subscription_id = %sub.id, endpoint_host, ?err, "failed to delete expired push subscription");
                return DeliveryOutcome::Failed;
            }
        }
    }

    tracing::warn!(
        subscription_id = %sub.id,
        endpoint_host,
        status = status.as_u16(),
        "push service rejected notification"
    );
    DeliveryOutcome::Failed
}

pub fn validate_topic(topic: &str) -> Result<(), String> {
    if topic.is_empty()
        || topic.len() > MAX_TOPIC_LEN
        || !topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "push topic must be 1-{MAX_TOPIC_LEN} URL-safe base64 characters"
        ));
    }
    Ok(())
}

/// Computes the outbound RFC 8030 `TTL` header value, or `None` if `expires_at`
/// is already in the past (meaning delivery should be skipped).
pub fn compute_effective_ttl(
    requested_ttl: Option<u32>,
    expires_at: Option<i64>,
    now_unix_secs: i64,
) -> Option<u32> {
    let base = requested_ttl.unwrap_or(DEFAULT_PUSH_TTL_SECS);
    match expires_at {
        Some(exp) => {
            let remaining = exp.saturating_sub(now_unix_secs);
            if remaining <= 0 {
                return None;
            }
            let capped = u32::try_from(remaining).unwrap_or(u32::MAX);
            Some(base.min(capped))
        }
        None => Some(base),
    }
}

fn is_deadlock_error(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(|db_err| db_err.code())
        .as_deref()
        == Some("40P01")
}

pub(crate) fn normalize_cleanup_endpoint(raw: &str) -> Result<(String, String), ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ENDPOINT_LEN
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(ApiError::bad_request(
            "endpoint must be a non-empty string (max 2048 chars, no control characters)",
        ));
    }
    let canonical = url::Url::parse(trimmed)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| trimmed.to_string());
    if canonical.len() > MAX_ENDPOINT_LEN {
        return Err(ApiError::bad_request(
            "endpoint must be a non-empty string (max 2048 chars, no control characters)",
        ));
    }
    Ok((trimmed.to_string(), canonical))
}

/// Endpoints discovered from a specific session row, paired with that session's
/// token hash so revocation only deletes rows still owned by that session.
pub(crate) type SessionPushEndpoints<'a> = (&'a [u8], &'a [(String, String)]);

/// Atomically deletes any matching push subscriptions owned by `user_id` and
/// records bounded per-user revocation tombstones for valid endpoints.
///
/// Endpoints in `explicit_endpoints` are always deleted and tombstoned for
/// `user_id`. Endpoints in `session_endpoints` (discovered by session lookup
/// before acquiring locks) are only deleted and tombstoned if their row still
/// matches `session_token_hash` under the lock, preventing a logout from
/// revoking an endpoint that another session of the same user just refreshed.
///
/// Acquires per-endpoint advisory locks in strictly ascending canonical order
/// followed by `users FOR NO KEY UPDATE`, preserving the global lock order
/// (`sessions` -> advisory endpoint locks -> `users` -> push tables) across
/// subscribe, unsubscribe, and logout transactions.
pub(crate) async fn revoke_user_push_endpoints_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    explicit_endpoints: &[(String, String)],
    session_endpoints: Option<SessionPushEndpoints<'_>>,
) -> Result<bool, sqlx::Error> {
    let mut by_canonical: BTreeMap<String, (Vec<String>, bool)> = BTreeMap::new();
    for (raw, canonical) in explicit_endpoints {
        let entry = by_canonical
            .entry(canonical.clone())
            .or_insert_with(|| (Vec::new(), true));
        entry.1 = true;
        if !entry.0.iter().any(|existing| existing == raw) {
            entry.0.push(raw.clone());
        }
    }
    if let Some((_, sess_eps)) = session_endpoints {
        for (raw, canonical) in sess_eps {
            let entry = by_canonical
                .entry(canonical.clone())
                .or_insert_with(|| (Vec::new(), false));
            if !entry.0.iter().any(|existing| existing == raw) {
                entry.0.push(raw.clone());
            }
        }
    }

    if by_canonical.is_empty() {
        return Ok(false);
    }

    for canonical in by_canonical.keys() {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(canonical)
            .execute(&mut **tx)
            .await?;
    }

    let user_locked: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
    if user_locked.is_none() {
        return Ok(false);
    }

    let session_hash = session_endpoints.map(|(h, _)| h);
    let mut wrote_tombstone = false;
    for (canonical, (raw_variants, is_explicit)) in &by_canonical {
        let should_tombstone = if *is_explicit {
            sqlx::query(
                "DELETE FROM push_subscriptions
                 WHERE user_id = $1 AND (endpoint = $2 OR endpoint = ANY($3))",
            )
            .bind(user_id)
            .bind(canonical)
            .bind(raw_variants)
            .execute(&mut **tx)
            .await?;
            true
        } else if let Some(hash) = session_hash {
            let res = sqlx::query(
                "DELETE FROM push_subscriptions
                 WHERE user_id = $1
                   AND session_token_hash = $2
                   AND (endpoint = $3 OR endpoint = ANY($4))",
            )
            .bind(user_id)
            .bind(hash)
            .bind(canonical)
            .bind(raw_variants)
            .execute(&mut **tx)
            .await?;
            res.rows_affected() > 0
        } else {
            false
        };

        if should_tombstone && validate_endpoint(canonical).is_ok() {
            sqlx::query(
                "INSERT INTO push_endpoint_revocations (user_id, endpoint, revoked_at)
                 VALUES ($1, $2, now())
                 ON CONFLICT (user_id, endpoint) DO UPDATE
                 SET revoked_at = now()",
            )
            .bind(user_id)
            .bind(canonical)
            .execute(&mut **tx)
            .await?;
            wrote_tombstone = true;
        }
    }

    if wrote_tombstone {
        sqlx::query(
            "DELETE FROM push_endpoint_revocations
             WHERE user_id = $1
               AND endpoint IN (
                 SELECT endpoint
                 FROM push_endpoint_revocations
                 WHERE user_id = $1
                 ORDER BY revoked_at DESC, endpoint DESC
                 OFFSET $2
               )",
        )
        .bind(user_id)
        .bind(MAX_REVOCATIONS_PER_USER)
        .execute(&mut **tx)
        .await?;
    }

    Ok(wrote_tombstone)
}

pub(crate) async fn revoke_user_push_endpoint_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    raw_endpoint: &str,
    canonical_endpoint: &str,
) -> Result<bool, sqlx::Error> {
    revoke_user_push_endpoints_tx(
        tx,
        user_id,
        &[(raw_endpoint.to_string(), canonical_endpoint.to_string())],
        None,
    )
    .await
}

/// Best-effort bounded cleanup of expired revocation tombstones outside the
/// critical subscribe/logout transactions so lock contention never spills over.
pub(crate) async fn prune_expired_revocations(pool: &PgPool) {
    if let Err(err) = sqlx::query(
        "DELETE FROM push_endpoint_revocations
         WHERE (user_id, endpoint) IN (
             SELECT user_id, endpoint
             FROM push_endpoint_revocations
             WHERE revoked_at < now() - make_interval(days => $1)
             LIMIT $2
             FOR UPDATE SKIP LOCKED
         )",
    )
    .bind(REVOCATION_RETENTION_DAYS)
    .bind(REVOCATION_PRUNE_BATCH)
    .execute(pool)
    .await
    {
        tracing::warn!(?err, "failed to prune expired push endpoint revocations");
    }
}

fn push_rejection_response(err: ApiError, header_name: &'static str) -> Response {
    let mut resp = err.into_response();
    resp.headers_mut().insert(
        HeaderName::from_static(header_name),
        HeaderValue::from_static("1"),
    );
    resp
}

enum UpsertSubscriptionError {
    Api(ApiError),
    EndpointForeign,
    EndpointRevoked,
}

/// Upserts a validated push subscription for `user_id` while enforcing strict
/// endpoint ownership, per-user revocation tombstones, and an atomic per-user
/// cap (`MAX_SUBSCRIPTIONS_PER_USER`), evicting the user's oldest subscription
/// if necessary.
pub async fn upsert_subscription(
    pool: &PgPool,
    user_id: Uuid,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
) -> Result<Uuid, ApiError> {
    match upsert_subscription_for_session(pool, user_id, None, endpoint, p256dh, auth).await {
        Ok(id) => Ok(id),
        Err(UpsertSubscriptionError::EndpointForeign) => Err(ApiError::conflict(
            "push endpoint is registered to another account",
        )),
        Err(UpsertSubscriptionError::EndpointRevoked) => Err(ApiError::gone(
            "push endpoint was revoked; create a fresh subscription",
        )),
        Err(UpsertSubscriptionError::Api(err)) => Err(err),
    }
}

async fn upsert_subscription_for_session(
    pool: &PgPool,
    user_id: Uuid,
    session_token_hash: Option<&[u8]>,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
) -> Result<Uuid, UpsertSubscriptionError> {
    let canonical_endpoint = validate_endpoint(endpoint)
        .map_err(|msg| UpsertSubscriptionError::Api(ApiError::unprocessable_entity(msg)))?
        .to_string();
    validate_subscription_keys(p256dh, auth)
        .map_err(|msg| UpsertSubscriptionError::Api(ApiError::unprocessable_entity(msg)))?;

    for attempt in 0..MAX_DEADLOCK_RETRIES {
        match upsert_subscription_once(
            pool,
            user_id,
            session_token_hash,
            &canonical_endpoint,
            p256dh,
            auth,
        )
        .await
        {
            Ok(id) => return Ok(id),
            Err(UpsertTxError::Deadlock) if attempt + 1 < MAX_DEADLOCK_RETRIES => continue,
            Err(UpsertTxError::Deadlock) => {
                tracing::error!(user_id = %user_id, "push subscription upsert deadlocked after retries");
                return Err(UpsertSubscriptionError::Api(ApiError::conflict(
                    "push subscription update conflicted; please retry",
                )));
            }
            Err(UpsertTxError::SessionInvalid | UpsertTxError::UserNotFound) => {
                return Err(UpsertSubscriptionError::Api(ApiError::unauthorized(
                    "authentication required",
                )));
            }
            Err(UpsertTxError::EndpointForeign) => {
                return Err(UpsertSubscriptionError::EndpointForeign);
            }
            Err(UpsertTxError::EndpointRevoked) => {
                return Err(UpsertSubscriptionError::EndpointRevoked);
            }
            Err(UpsertTxError::Db(err)) => {
                tracing::error!(?err, "failed to save push subscription");
                return Err(UpsertSubscriptionError::Api(ApiError::internal(
                    "failed to save push subscription",
                )));
            }
        }
    }

    Err(UpsertSubscriptionError::Api(ApiError::internal(
        "failed to save push subscription",
    )))
}

enum UpsertTxError {
    Deadlock,
    SessionInvalid,
    UserNotFound,
    EndpointForeign,
    EndpointRevoked,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for UpsertTxError {
    fn from(err: sqlx::Error) -> Self {
        if is_deadlock_error(&err) {
            Self::Deadlock
        } else {
            Self::Db(err)
        }
    }
}

async fn upsert_subscription_once(
    pool: &PgPool,
    user_id: Uuid,
    session_token_hash: Option<&[u8]>,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
) -> Result<Uuid, UpsertTxError> {
    let mut tx = pool.begin().await.map_err(UpsertTxError::Db)?;

    // Lock order across push/logout transactions:
    // 1. `sessions` (`FOR SHARE` here; `FOR UPDATE` / `DELETE` in logout)
    // 2. `pg_advisory_xact_lock(hashtextextended(endpoint, 0))`
    // 3. `users` (`FOR NO KEY UPDATE` so FK checks don't contend)
    // 4. `push_endpoint_revocations` / `push_subscriptions`
    if let Some(token_hash) = session_token_hash {
        let session_active: Option<i32> = sqlx::query_scalar(
            "SELECT 1
             FROM sessions
             WHERE token_hash = $1 AND user_id = $2 AND expires_at > now()
             FOR SHARE",
        )
        .bind(token_hash)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;

        if session_active.is_none() {
            return Err(UpsertTxError::SessionInvalid);
        }
    }

    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(endpoint)
        .execute(&mut *tx)
        .await?;

    let revoked: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM push_endpoint_revocations WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_id)
    .bind(endpoint)
    .fetch_optional(&mut *tx)
    .await?;

    if revoked.is_some() {
        return Err(UpsertTxError::EndpointRevoked);
    }

    let user_locked: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;

    if user_locked.is_none() {
        return Err(UpsertTxError::UserNotFound);
    }

    // Strict ownership: never steal an endpoint currently registered to another
    // account. Only refresh keys and originating session hash when owned by `user_id`.
    let sub_id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth, session_token_hash)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (endpoint) DO UPDATE
         SET p256dh = EXCLUDED.p256dh,
             auth = EXCLUDED.auth,
             session_token_hash = EXCLUDED.session_token_hash,
             updated_at = now()
         WHERE push_subscriptions.user_id = EXCLUDED.user_id
         RETURNING id",
    )
    .bind(user_id)
    .bind(endpoint)
    .bind(p256dh)
    .bind(auth)
    .bind(session_token_hash)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(sub_id) = sub_id else {
        return Err(UpsertTxError::EndpointForeign);
    };

    // Evict excess oldest subscriptions while keeping the newly upserted row.
    sqlx::query(
        "DELETE FROM push_subscriptions
         WHERE user_id = $1
           AND id IN (
             SELECT id
             FROM push_subscriptions
             WHERE user_id = $1 AND id <> $2
             ORDER BY created_at DESC, id DESC
             OFFSET $3
         )",
    )
    .bind(user_id)
    .bind(sub_id)
    .bind(MAX_SUBSCRIPTIONS_PER_USER - 1)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(sub_id)
}

#[utoipa::path(
    get,
    path = "/api/push/vapid-public-key",
    tag = "push",
    security(("sessionCookie" = [])),
    responses(
        (status = 200, description = "Web Push availability and VAPID public key", body = VapidPublicKeyResponse),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required", body = ErrorBody)
    )
)]
pub async fn get_vapid_public_key(
    State(state): State<AppState>,
    SessionUser(_user): SessionUser,
) -> Json<VapidPublicKeyResponse> {
    match &state.push {
        Some(push) => Json(VapidPublicKeyResponse {
            enabled: true,
            public_key: Some(push.public_key().to_string()),
        }),
        None => Json(VapidPublicKeyResponse {
            enabled: false,
            public_key: None,
        }),
    }
}

#[utoipa::path(
    get,
    path = "/api/push/subscriptions",
    tag = "push",
    security(("sessionCookie" = [])),
    responses(
        (status = 200, description = "Registered push subscription endpoints for the current user", body = [PushSubscriptionItem]),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required", body = ErrorBody),
        (status = 500, description = "Internal error", body = ErrorBody)
    )
)]
pub async fn list_push_subscriptions(
    State(state): State<AppState>,
    SessionUser(user): SessionUser,
) -> Result<Json<Vec<PushSubscriptionItem>>, ApiError> {
    let items = sqlx::query_as::<_, PushSubscriptionItem>(
        "SELECT endpoint, created_at
         FROM push_subscriptions
         WHERE user_id = $1
         ORDER BY created_at DESC, id DESC",
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed to list push subscriptions");
        ApiError::internal("failed to load push subscriptions")
    })?;

    Ok(Json(items))
}

#[utoipa::path(
    post,
    path = "/api/push/subscribe",
    tag = "push",
    security(("sessionCookie" = [])),
    request_body = SubscribePushRequest,
    responses(
        (status = 204, description = "Push subscription saved"),
        (status = 400, description = "Malformed request or invalid X-Expected-User-Id header", body = ErrorBody),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required or cross-origin request rejected", body = ErrorBody),
        (status = 409, description = "Active session user mismatch, endpoint owned by another account, or concurrent conflict", body = ErrorBody),
        (status = 410, description = "Push endpoint was previously revoked for this user", body = ErrorBody),
        (status = 422, description = "Invalid push endpoint or key material", body = ErrorBody),
        (status = 503, description = "Web Push notifications are disabled", body = ErrorBody)
    )
)]
pub async fn subscribe_push(
    State(state): State<AppState>,
    SessionUserWithToken {
        user,
        session_token_hash,
    }: SessionUserWithToken,
    req_headers: HeaderMap,
    Json(payload): Json<SubscribePushRequest>,
) -> Result<Response, ApiError> {
    if let Some(mismatch_resp) = check_expected_user_id(&req_headers, user.id)? {
        return Ok(mismatch_resp);
    }

    if state.push.is_none() {
        return Err(ApiError::service_unavailable(
            "push notifications are not enabled",
        ));
    }

    match upsert_subscription_for_session(
        &state.pool,
        user.id,
        session_token_hash.as_deref(),
        &payload.endpoint,
        &payload.keys.p256dh,
        &payload.keys.auth,
    )
    .await
    {
        Ok(_) => {
            prune_expired_revocations(&state.pool).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(UpsertSubscriptionError::EndpointForeign) => Ok(push_rejection_response(
            ApiError::conflict("push endpoint is registered to another account"),
            PUSH_ENDPOINT_FOREIGN_HEADER,
        )),
        Err(UpsertSubscriptionError::EndpointRevoked) => Ok(push_rejection_response(
            ApiError::gone("push endpoint was revoked; create a fresh subscription"),
            PUSH_ENDPOINT_REVOKED_HEADER,
        )),
        Err(UpsertSubscriptionError::Api(err)) => Err(err),
    }
}

#[utoipa::path(
    post,
    path = "/api/push/unsubscribe",
    tag = "push",
    security(("sessionCookie" = [])),
    request_body = UnsubscribePushRequest,
    responses(
        (status = 204, description = "Push subscription removed and endpoint revoked for this user"),
        (status = 400, description = "Missing or invalid endpoint, or invalid X-Expected-User-Id header", body = ErrorBody),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required or cross-origin request rejected", body = ErrorBody),
        (status = 409, description = "Active session user mismatch", body = ErrorBody),
        (status = 500, description = "Internal error", body = ErrorBody)
    )
)]
pub async fn unsubscribe_push(
    State(state): State<AppState>,
    SessionUser(user): SessionUser,
    req_headers: HeaderMap,
    Json(payload): Json<UnsubscribePushRequest>,
) -> Result<Response, ApiError> {
    if let Some(mismatch_resp) = check_expected_user_id(&req_headers, user.id)? {
        return Ok(mismatch_resp);
    }

    let (raw_endpoint, canonical_endpoint) = normalize_cleanup_endpoint(&payload.endpoint)?;

    // Intentionally allowed even when VAPID is disabled so devices can still
    // clean up stale server rows and record revocation tombstones.
    let mut tx = state.pool.begin().await.map_err(|err| {
        tracing::error!(?err, "failed to begin push unsubscribe transaction");
        ApiError::internal("failed to remove push subscription")
    })?;
    let wrote_tombstone =
        revoke_user_push_endpoint_tx(&mut tx, user.id, &raw_endpoint, &canonical_endpoint)
            .await
            .map_err(|err| {
                tracing::error!(?err, "failed to revoke push subscription");
                ApiError::internal("failed to remove push subscription")
            })?;
    tx.commit().await.map_err(|err| {
        tracing::error!(?err, "failed to commit push unsubscribe transaction");
        ApiError::internal("failed to remove push subscription")
    })?;

    if wrote_tombstone {
        prune_expired_revocations(&state.pool).await;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    post,
    path = "/api/push/test",
    tag = "push",
    security(("sessionCookie" = [])),
    responses(
        (status = 200, description = "Test notification accepted by at least one push service", body = PushTestResponse),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Browser session required or cross-origin request rejected", body = ErrorBody),
        (status = 409, description = "No push subscriptions registered for this user", body = ErrorBody),
        (status = 502, description = "Push service rejected delivery for all registered subscriptions", body = ErrorBody),
        (status = 503, description = "Web Push notifications are disabled", body = ErrorBody)
    )
)]
pub async fn send_test_push(
    State(state): State<AppState>,
    SessionUser(user): SessionUser,
) -> Result<Json<PushTestResponse>, ApiError> {
    let Some(push) = state.push.as_ref() else {
        return Err(ApiError::service_unavailable(
            "push notifications are not enabled",
        ));
    };

    let payload = PushPayload {
        title: state.meta.name.to_string(),
        body: Some("Push notifications are working on this device.".to_string()),
        url: Some("/".to_string()),
        tag: Some("push-test".to_string()),
        expires_at: None,
    };
    let options = PushOptions {
        ttl: Some(300),
        topic: None,
        urgency: Some(PushUrgency::High),
    };

    let report = push
        .send_to_user(user.id, &payload, &options)
        .await
        .map_err(|err| {
            tracing::error!(%err, "failed to send test push notification");
            ApiError::internal("failed to send test notification")
        })?;

    if report.attempted == 0 {
        return Err(ApiError::conflict(
            "no push subscriptions registered for this account",
        ));
    }
    if report.sent == 0 {
        return Err(ApiError::bad_gateway(
            "failed to deliver test notification to any registered device",
        ));
    }

    Ok(Json(PushTestResponse {
        sent: report.sent,
        failed: report.failed,
        removed: report.removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::routing::post;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ring::agreement::{self, ECDH_P256, EphemeralPrivateKey};
    use ring::rand::SystemRandom;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    #[test]
    fn validates_push_topic_and_ttl_clamping() {
        assert!(validate_topic("daily-reminder_1").is_ok());
        assert!(validate_topic("").is_err());
        assert!(validate_topic(&"a".repeat(33)).is_err());
        assert!(validate_topic("bad topic").is_err());
        assert!(validate_topic("bad/topic").is_err());

        // Default TTL emitted when neither requested nor expires_at set.
        assert_eq!(
            compute_effective_ttl(None, None, 1_000),
            Some(DEFAULT_PUSH_TTL_SECS)
        );
        // Explicit TTL: 0 is preserved.
        assert_eq!(compute_effective_ttl(Some(0), Some(2_000), 1_000), Some(0));
        // Clamped to remaining lifetime before expires_at.
        assert_eq!(
            compute_effective_ttl(Some(3600), Some(1_120), 1_000),
            Some(120)
        );
        // Already expired skips delivery.
        assert_eq!(compute_effective_ttl(Some(3600), Some(1_000), 1_000), None);
        assert_eq!(compute_effective_ttl(None, Some(999), 1_000), None);
    }

    #[tokio::test]
    async fn delivers_encrypted_push_with_required_headers_and_rejects_redirects() {
        #[derive(Clone, Default)]
        struct Captured {
            content_encoding: Option<String>,
            ttl: Option<String>,
            topic: Option<String>,
            urgency: Option<String>,
            authorization: Option<String>,
            body: Vec<u8>,
        }

        let captured = Arc::new(Mutex::new(Captured::default()));
        let captured_ok = Arc::clone(&captured);
        let app = Router::new()
            .route(
                "/ok",
                post(move |headers: HeaderMap, body: Bytes| {
                    let captured = Arc::clone(&captured_ok);
                    async move {
                        let mut guard = captured.lock().await;
                        guard.content_encoding = headers
                            .get("content-encoding")
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string);
                        guard.ttl = headers
                            .get("ttl")
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string);
                        guard.topic = headers
                            .get("topic")
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string);
                        guard.urgency = headers
                            .get("urgency")
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string);
                        guard.authorization = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(ToString::to_string);
                        guard.body = body.to_vec();
                        StatusCode::CREATED
                    }
                }),
            )
            .route(
                "/redirect",
                post(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/ok")]) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (pub_b64, priv_b64) = crypto::tests::generate_test_vapid_pair();
        let vapid =
            VapidConfig::from_raw(&pub_b64, &priv_b64, "mailto:alerts@example.com").unwrap();
        let key_pair = Arc::new(vapid.build_key_pair().unwrap());
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let pool =
            PgPool::connect_lazy("postgres://postgres:postgres@127.0.0.1:5432/unused").unwrap();

        let rng = SystemRandom::new();
        let ua_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let ua_pub = URL_SAFE_NO_PAD.encode(ua_priv.compute_public_key().unwrap().as_ref());
        let auth = URL_SAFE_NO_PAD.encode([3u8; 16]);

        let service = PushService {
            pool,
            vapid,
            key_pair,
            client,
            allow_insecure_endpoints: true,
        };

        let payload = PushPayload {
            title: "Reminder".to_string(),
            body: Some("Check status".to_string()),
            url: Some("/settings".to_string()),
            tag: Some("test-tag".to_string()),
            expires_at: None,
        };
        let payload_bytes = Arc::new(serde_json::to_vec(&payload).unwrap());
        let options = PushOptions {
            ttl: Some(600),
            topic: Some("sync-topic".to_string()),
            urgency: Some(PushUrgency::Normal),
        };

        let subs = vec![
            StoredSubscription {
                id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                endpoint: format!("http://{addr}/ok"),
                p256dh: ua_pub.clone(),
                auth: auth.clone(),
            },
            StoredSubscription {
                id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                endpoint: format!("http://{addr}/redirect"),
                p256dh: ua_pub,
                auth,
            },
        ];

        let report = service
            .send_to_subscriptions(subs.clone(), payload_bytes.clone(), None, &options)
            .await
            .unwrap();
        assert_eq!(report.attempted, 2);
        assert_eq!(report.sent, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.removed, 0);

        // Delivery with an already-passed expires_at is skipped per-subscription and excluded from attempted.
        let expired_report = service
            .send_to_subscriptions(subs, payload_bytes, Some(1), &options)
            .await
            .unwrap();
        assert_eq!(expired_report.attempted, 0);
        assert_eq!(expired_report.sent, 0);
        assert_eq!(expired_report.failed, 0);

        let got = captured.lock().await;
        assert_eq!(got.content_encoding.as_deref(), Some("aes128gcm"));
        assert_eq!(got.ttl.as_deref(), Some("600"));
        assert_eq!(got.topic.as_deref(), Some("sync-topic"));
        assert_eq!(got.urgency.as_deref(), Some("normal"));
        assert!(
            got.authorization
                .as_deref()
                .is_some_and(|v| v.starts_with("vapid t=") && v.contains(&format!(", k={pub_b64}")))
        );
        assert!(got.body.len() > 86);

        // Verify the receiver can actually decrypt the wire payload.
        let as_pub = &got.body[21..86];
        let _ecdh = agreement::agree_ephemeral(
            ua_priv,
            &agreement::UnparsedPublicKey::new(&ECDH_P256, as_pub),
            |s| s.to_vec(),
        )
        .unwrap();

        server.abort();
    }

    #[tokio::test]
    async fn prunes_expired_410_and_fences_against_concurrent_key_refresh() {
        let base_url = match std::env::var("TEST_DATABASE_URL") {
            Ok(val) if !val.trim().is_empty() => val,
            _ => {
                if std::env::var("REQUIRE_TEST_DB").as_deref() == Ok("1") {
                    panic!("REQUIRE_TEST_DB=1 is set, but TEST_DATABASE_URL is missing");
                }
                return;
            }
        };

        use sqlx::{Connection as _, Executor as _, PgConnection};
        let mut parsed = url::Url::parse(&base_url).unwrap();
        let db_name = format!("rust_home_server_push_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(parsed.as_str()).await.unwrap();
        admin
            .execute(format!("CREATE DATABASE \"{db_name}\"").as_str())
            .await
            .unwrap();
        drop(admin);

        parsed.set_path(&format!("/{db_name}"));
        let pool = crate::db::connect_and_migrate(parsed.as_str())
            .await
            .unwrap();

        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (email, name) VALUES ('push-prune@example.com', 'Push Prune') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let app = Router::new()
            .route("/gone", post(|| async { StatusCode::GONE }))
            .route("/not-found", post(|| async { StatusCode::NOT_FOUND }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (pub_b64, priv_b64) = crypto::tests::generate_test_vapid_pair();
        let vapid =
            VapidConfig::from_raw(&pub_b64, &priv_b64, "mailto:alerts@example.com").unwrap();
        let key_pair = Arc::new(vapid.build_key_pair().unwrap());
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let service = PushService {
            pool: pool.clone(),
            vapid,
            key_pair,
            client,
            allow_insecure_endpoints: true,
        };

        let (sub_pub_1, _) = crypto::tests::generate_test_vapid_pair();
        let (sub_pub_2, _) = crypto::tests::generate_test_vapid_pair();
        let auth_1 = URL_SAFE_NO_PAD.encode([1u8; 16]);
        let auth_2 = URL_SAFE_NO_PAD.encode([2u8; 16]);

        let gone_endpoint = format!("http://{addr}/gone");
        let refreshed_endpoint = format!("http://{addr}/not-found");

        let gone_id: Uuid = sqlx::query_scalar(
            "INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(user_id)
        .bind(&gone_endpoint)
        .bind(&sub_pub_1)
        .bind(&auth_1)
        .fetch_one(&pool)
        .await
        .unwrap();

        // Insert `refreshed_endpoint` with NEW keys (`sub_pub_2`/`auth_2`), then
        // simulate an in-flight delivery snapshot that still held OLD keys (`sub_pub_1`/`auth_1`).
        let refreshed_id: Uuid = sqlx::query_scalar(
            "INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(user_id)
        .bind(&refreshed_endpoint)
        .bind(&sub_pub_2)
        .bind(&auth_2)
        .fetch_one(&pool)
        .await
        .unwrap();

        let payload = PushPayload {
            title: "Test".to_string(),
            body: None,
            url: None,
            tag: None,
            expires_at: None,
        };
        let payload_bytes = Arc::new(serde_json::to_vec(&payload).unwrap());
        let report = service
            .send_to_subscriptions(
                vec![
                    StoredSubscription {
                        id: gone_id,
                        user_id,
                        endpoint: gone_endpoint,
                        p256dh: sub_pub_1.clone(),
                        auth: auth_1.clone(),
                    },
                    StoredSubscription {
                        id: refreshed_id,
                        user_id,
                        endpoint: refreshed_endpoint,
                        p256dh: sub_pub_1,
                        auth: auth_1,
                    },
                ],
                payload_bytes,
                None,
                &PushOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(report.removed, 1);
        assert_eq!(report.failed, 1);

        // Matching row was deleted; concurrently refreshed row survived key fencing.
        let remaining: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM push_subscriptions WHERE user_id = $1")
                .bind(user_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, vec![refreshed_id]);

        server.abort();
        pool.close().await;
        if let Ok(mut admin) = PgConnection::connect(&base_url).await {
            let _ = admin
                .execute(format!("DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE)").as_str())
                .await;
        }
    }
}
