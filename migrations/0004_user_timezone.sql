-- Per-user IANA timezone preference and optimistic-concurrency timestamp.
ALTER TABLE users
    ADD COLUMN timezone TEXT NOT NULL DEFAULT 'UTC'
    CONSTRAINT users_timezone_valid CHECK (
        btrim(timezone) <> ''
        AND lower(btrim(timezone)) <> 'local'
        AND char_length(timezone) <= 64
    ),
    ADD COLUMN updated_at TIMESTAMPTZ NOT NULL DEFAULT now();
