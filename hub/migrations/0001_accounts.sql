-- Phase 2: accounts. Later phases (profiles, downloads, membership / banked
-- days) add their own tables in new migration files and reference users(id).

CREATE TABLE users (
    id              BIGSERIAL PRIMARY KEY,
    username        TEXT        NOT NULL,
    -- Case-insensitive uniqueness: usernames are ASCII-only, so lower() here
    -- and to_ascii_lowercase() in the API agree.
    username_lower  TEXT        NOT NULL,
    password_hash   TEXT        NOT NULL,          -- argon2id PHC string; never the password
    email           TEXT,                          -- optional
    email_verified  BOOLEAN     NOT NULL DEFAULT FALSE,
    is_admin        BOOLEAN     NOT NULL DEFAULT FALSE,
    status          TEXT        NOT NULL DEFAULT 'active',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT users_username_lower_key   UNIQUE (username_lower),
    CONSTRAINT users_username_lower_check CHECK (username_lower = lower(username)),
    CONSTRAINT users_status_check         CHECK (status IN ('active', 'suspended'))
);

-- Unique when present, case-insensitively.
CREATE UNIQUE INDEX users_email_lower_key ON users (lower(email)) WHERE email IS NOT NULL;

CREATE TABLE sessions (
    -- SHA-256 of the random session token. The raw token only lives in the cookie.
    id_hash       BYTEA       PRIMARY KEY CHECK (octet_length(id_hash) = 32),
    user_id       BIGINT      NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at    TIMESTAMPTZ NOT NULL,
    last_seen_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    user_agent    TEXT
);

CREATE INDEX sessions_user_id_idx    ON sessions (user_id);
CREATE INDEX sessions_expires_at_idx ON sessions (expires_at);
