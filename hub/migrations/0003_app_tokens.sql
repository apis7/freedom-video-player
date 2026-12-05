-- Phase 4: sign-ins from the FVP desktop app. The app can't use the
-- browser's session cookie, so it gets a long-lived token instead, sent as
-- `Authorization: Bearer <token>`. Like sessions, only the token's SHA-256
-- is stored; the raw token lives only in the app (Windows Credential Manager).

CREATE TABLE app_tokens (
    id            BIGSERIAL   PRIMARY KEY,
    token_hash    BYTEA       NOT NULL CHECK (octet_length(token_hash) = 32),
    user_id       BIGINT      NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Shown on the account page ("Signed in on: <device>"). Set by the app.
    device_name   TEXT        NOT NULL CHECK (length(device_name) BETWEEN 1 AND 100),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- Sliding: pushed out again (at most once a day) whenever the token is used.
    expires_at    TIMESTAMPTZ NOT NULL,
    CONSTRAINT app_tokens_token_hash_key UNIQUE (token_hash)
);

CREATE INDEX app_tokens_user_idx    ON app_tokens (user_id);
CREATE INDEX app_tokens_expires_idx ON app_tokens (expires_at);
