-- Phase 3: the profile Hub. Movies, uploaded profiles (summaries + where the
-- stored file is), and unique downloads.
--
-- pg_trgm is a "trusted" extension (PostgreSQL 13+), so the database owner can
-- create it without superuser rights. It powers the tolerant title search.
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE movies (
    id          BIGSERIAL PRIMARY KEY,
    imdb_id     TEXT,
    title       TEXT        NOT NULL,
    -- Lower-cased, punctuation folded to spaces, whitespace collapsed
    -- (profiles::normalize_title in the API). Used for search and matching.
    title_norm  TEXT        NOT NULL,
    year        INT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT movies_imdb_id_key   UNIQUE (imdb_id),
    CONSTRAINT movies_imdb_id_check CHECK (imdb_id IS NULL OR imdb_id ~ '^tt[0-9]{7,9}$'),
    CONSTRAINT movies_year_check    CHECK (year IS NULL OR year BETWEEN 1870 AND 2100),
    CONSTRAINT movies_title_check   CHECK (length(title) BETWEEN 1 AND 300)
);

CREATE INDEX movies_title_norm_trgm_idx ON movies USING gin (title_norm gin_trgm_ops);
CREATE INDEX movies_title_norm_year_idx ON movies (title_norm, year);

CREATE TABLE profiles (
    -- Public id (the URL uses this number).
    id                    BIGSERIAL PRIMARY KEY,
    -- All versions of one profile share a lineage: the id of its version 1.
    lineage_id            BIGINT      NOT NULL,
    version               INT         NOT NULL CHECK (version >= 1),
    previous_version_id   BIGINT      REFERENCES profiles (id) ON DELETE SET NULL,
    movie_id              BIGINT      NOT NULL REFERENCES movies (id) ON DELETE RESTRICT,
    -- Deleting an account deletes its profiles (and, through them, their download records).
    uploader_id           BIGINT      NOT NULL REFERENCES users (id) ON DELETE CASCADE,

    name                  TEXT        NOT NULL,   -- metadata.name
    name_lower            TEXT        NOT NULL,   -- for "same name = new version"

    -- The stored file: <PROFILE_DIR>/<file_sha256>.free
    file_sha256           TEXT        NOT NULL CHECK (file_sha256 ~ '^[0-9a-f]{64}$'),
    file_size             INT         NOT NULL CHECK (file_size > 0),

    -- Summary (computed from the file at upload; never the snip times).
    snip_count            INT         NOT NULL,
    total_cut_ms          BIGINT      NOT NULL,   -- time skipped (union of skip snips)
    total_affected_ms     BIGINT      NOT NULL,   -- time touched by any snip (union)
    categories            JSONB       NOT NULL DEFAULT '[]',  -- [{name, count, ms}], biggest first
    maps_filtered_tier      TEXT,
    maps_filtered_summary   TEXT,
    maps_unfiltered_tier    TEXT,
    maps_unfiltered_summary TEXT,
    has_agenda_notice     BOOLEAN     NOT NULL DEFAULT FALSE,
    agenda_notice         TEXT,
    agenda_author         TEXT,

    -- Fingerprint essentials kept for phase 4 ("profiles for my file").
    duration_ms           BIGINT      NOT NULL,
    container             TEXT        NOT NULL,
    codec                 TEXT        NOT NULL,
    phash_samples         JSONB       NOT NULL DEFAULT '[]',

    -- Signature check result at upload. The stored copy itself is unsigned
    -- (stripping the fingerprint changes the signed payload).
    signed                BOOLEAN     NOT NULL DEFAULT FALSE,
    signer_pubkey         TEXT,

    status                TEXT        NOT NULL DEFAULT 'active',
    removed_at            TIMESTAMPTZ,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),

    CONSTRAINT profiles_status_check CHECK (status IN ('active', 'removed')),
    CONSTRAINT profiles_lineage_version_key UNIQUE (lineage_id, version)
);

-- The same stored file can be live on the Hub only once.
CREATE UNIQUE INDEX profiles_active_sha_key ON profiles (file_sha256) WHERE status = 'active';
CREATE INDEX profiles_movie_idx       ON profiles (movie_id);
CREATE INDEX profiles_uploader_idx    ON profiles (uploader_id, movie_id, name_lower);
CREATE INDEX profiles_created_idx     ON profiles (created_at DESC);
CREATE INDEX profiles_lineage_idx     ON profiles (lineage_id, version DESC);
CREATE INDEX profiles_duration_idx    ON profiles (duration_ms) WHERE status = 'active';

-- The newest active version of each profile. Listings use this.
CREATE VIEW latest_profiles AS
    SELECT DISTINCT ON (lineage_id) *
    FROM profiles
    WHERE status = 'active'
    ORDER BY lineage_id, version DESC;

-- One row per (profile, account): unique downloaders. The uploader's own
-- downloads are never recorded. Kept from day one so uploader rewards can be
-- computed later (not built yet).
CREATE TABLE downloads (
    profile_id  BIGINT      NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    user_id     BIGINT      NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (profile_id, user_id)
);

CREATE INDEX downloads_user_idx ON downloads (user_id);
