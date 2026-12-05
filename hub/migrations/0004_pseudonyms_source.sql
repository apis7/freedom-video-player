-- Phase 4 additions: author pseudonyms, the "finished" date and the source
-- file details of uploaded profiles.

-- A pseudonym (the name a profile is published under, `metadata.author`)
-- belongs to the first account that uploads with it. One account may own
-- several. Deleting the account frees them.
CREATE TABLE pseudonyms (
    id          BIGSERIAL   PRIMARY KEY,
    name_lower  TEXT        NOT NULL,
    display     TEXT        NOT NULL CHECK (length(display) BETWEEN 1 AND 64),
    user_id     BIGINT      NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT pseudonyms_name_lower_key   UNIQUE (name_lower),
    CONSTRAINT pseudonyms_name_lower_check CHECK (name_lower = lower(display))
);

CREATE INDEX pseudonyms_user_idx ON pseudonyms (user_id);

ALTER TABLE profiles
    -- The pseudonym shown as "by …" (NULL only for rows from before this
    -- migration, which are back-filled below).
    ADD COLUMN author        TEXT,
    -- payload.completed_at: when the author marked the profile finished.
    ADD COLUMN completed_at  TIMESTAMPTZ,
    -- payload.source: the video file it was made from (resolution, length,
    -- bitrate, format, codecs, fps). Never a file name or size.
    ADD COLUMN source        JSONB;

-- Existing uploads were shown under the account's username: keep showing
-- that, and reserve it as that account's pseudonym so nobody else can take it.
UPDATE profiles p SET author = u.username FROM users u WHERE u.id = p.uploader_id AND p.author IS NULL;
INSERT INTO pseudonyms (name_lower, display, user_id)
    SELECT DISTINCT u.username_lower, u.username, u.id
    FROM users u JOIN profiles p ON p.uploader_id = u.id
ON CONFLICT (name_lower) DO NOTHING;

-- The view's column list was fixed when it was created: recreate it so it
-- includes the new columns (they come last, so OR REPLACE is allowed).
CREATE OR REPLACE VIEW latest_profiles AS
    SELECT DISTINCT ON (lineage_id) *
    FROM profiles
    WHERE status = 'active'
    ORDER BY lineage_id, version DESC;
