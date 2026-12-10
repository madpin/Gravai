-- Saved voices, used to suggest a name for a remote in a later recording.
-- A profile is the sum of the samples the user confirmed. Each sample is one
-- speaker in one session, so a sample can be withdrawn when that speaker is
-- renamed. Samples have no foreign key to sessions, so a profile outlives the
-- meeting it was learned from.

CREATE TABLE IF NOT EXISTS voice_profiles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS voice_profile_samples (
    profile_id INTEGER NOT NULL REFERENCES voice_profiles(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    -- The speaker's name in that session when the sample was taken.
    speaker TEXT NOT NULL,
    -- Sum of unit-length voice vectors, little-endian f32.
    embedding_sum BLOB NOT NULL,
    line_count INTEGER NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (profile_id, session_id)
);

CREATE INDEX IF NOT EXISTS idx_voice_profile_samples_session
    ON voice_profile_samples(session_id, speaker);

-- "No, that's not them." Keeps a dismissed suggestion from coming back.
CREATE TABLE IF NOT EXISTS voice_suggestion_dismissals (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    speaker TEXT NOT NULL,
    profile_id INTEGER NOT NULL REFERENCES voice_profiles(id) ON DELETE CASCADE,
    PRIMARY KEY (session_id, speaker, profile_id)
);
