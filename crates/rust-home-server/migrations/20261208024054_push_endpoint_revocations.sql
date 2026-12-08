-- Per-user Web Push endpoint revocation tombstones and session-bound ownership.
-- Written atomically alongside unsubscribe/logout deletion so delayed or
-- timed-out subscribe requests cannot resurrect a revoked subscription,
-- including in stateless edge-auth modes (forward_auth, cf_access), and so
-- local-auth logout revokes any subscription created under that session even
-- when the client could not capture its endpoint before sign-out.
ALTER TABLE push_subscriptions
    ADD COLUMN IF NOT EXISTS session_token_hash BYTEA;

CREATE INDEX IF NOT EXISTS push_subscriptions_user_session_idx
    ON push_subscriptions (user_id, session_token_hash)
    WHERE session_token_hash IS NOT NULL;

CREATE TABLE push_endpoint_revocations (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL,
    revoked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, endpoint)
);

CREATE INDEX push_endpoint_revocations_revoked_at_idx
    ON push_endpoint_revocations (revoked_at);

CREATE INDEX push_endpoint_revocations_user_revoked_at_idx
    ON push_endpoint_revocations (user_id, revoked_at DESC, endpoint DESC);
