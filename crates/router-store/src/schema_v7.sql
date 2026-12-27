-- Runs whose results from before the change hold for others as well: `key`
-- covers everything known to influence them. Goes when the run goes.
CREATE TABLE baselines (
    key TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    tree TEXT NOT NULL,
    at INTEGER NOT NULL
);
PRAGMA user_version = 7;
