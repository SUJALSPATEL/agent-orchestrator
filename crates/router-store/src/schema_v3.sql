-- Places in line for something that only so many runs may use at once. The
-- first ones, by id, have it; the others wait. Entries of runs whose driver is
-- gone do not count.
CREATE TABLE slots (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id   TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    owner    TEXT NOT NULL,
    resource TEXT NOT NULL
);
CREATE INDEX slots_resource ON slots (resource, id);
CREATE INDEX steps_started ON steps (agent, started_at);
PRAGMA user_version = 3;
