-- Per-user Web Push endpoint revocation tombstones.
-- Written atomically alongside unsubscribe/logout deletion so delayed or
-- timed-out subscribe requests cannot resurrect a revoked subscription,
-- including in stateless edge-auth modes (forward_auth, cf_access).
CREATE TABLE push_endpoint_revocations (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL,
    revoked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, endpoint)
);

CREATE INDEX push_endpoint_revocations_revoked_at_idx
    ON push_endpoint_revocations (revoked_at);
