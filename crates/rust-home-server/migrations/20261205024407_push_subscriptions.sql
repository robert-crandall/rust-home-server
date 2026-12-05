-- User-owned Web Push (VAPID) subscriptions.
-- Each browser endpoint is globally unique so re-signing in on a shared device
-- atomically transfers ownership instead of leaving duplicate rows behind.
CREATE TABLE push_subscriptions (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL UNIQUE,
    p256dh TEXT NOT NULL,
    auth TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX push_subscriptions_user_created_idx
    ON push_subscriptions (user_id, created_at ASC, id ASC);
