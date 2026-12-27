-- One row per agent session: who exactly did it, and how it ended.
ALTER TABLE steps ADD COLUMN agent_version TEXT;
ALTER TABLE steps ADD COLUMN ended_at INTEGER;
-- What went wrong, as a word: only some of it says anything about the work.
ALTER TABLE steps ADD COLUMN error_kind TEXT;
ALTER TABLE steps ADD COLUMN retries INTEGER;
-- What became of the work, each known separately and NULL until then.
ALTER TABLE steps ADD COLUMN checks TEXT;
ALTER TABLE steps ADD COLUMN review TEXT;
ALTER TABLE steps ADD COLUMN findings INTEGER;
ALTER TABLE steps ADD COLUMN accepted INTEGER;
ALTER TABLE steps ADD COLUMN integrated INTEGER;
-- Use of a whole subscription, which cannot be attributed to a session.
CREATE TABLE quota_observations (
    id INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    window TEXT NOT NULL,
    used_percent REAL,
    limited INTEGER NOT NULL,
    resets_at INTEGER,
    observed_at INTEGER NOT NULL,
    source TEXT NOT NULL
);
CREATE INDEX quota_by_window ON quota_observations (account, window, id);
PRAGMA user_version = 6;
