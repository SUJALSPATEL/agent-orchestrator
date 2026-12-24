CREATE TABLE runs (
    id               TEXT PRIMARY KEY,
    state            TEXT NOT NULL,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    data             TEXT NOT NULL,
    -- Lease: the process currently driving the run, if any.
    owner            TEXT,
    heartbeat_at     INTEGER,
    cancel_requested INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX runs_created ON runs (created_at DESC);

-- AUTOINCREMENT guarantees ids are never reused, so they are safe cursors.
CREATE TABLE events (
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    at     INTEGER NOT NULL,
    data   TEXT NOT NULL
);
CREATE INDEX events_run ON events (run_id, id);

CREATE TABLE steps (
    id            TEXT PRIMARY KEY,
    run_id        TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    role          TEXT NOT NULL,
    agent         TEXT NOT NULL,
    provider      TEXT,
    model         TEXT,
    status        TEXT NOT NULL,
    started_at    INTEGER NOT NULL,
    duration_ms   INTEGER,
    input_tokens  INTEGER,
    output_tokens INTEGER,
    cached_tokens INTEGER,
    cost_kind     TEXT NOT NULL DEFAULT 'unknown',
    cost_usd      REAL,
    tool_calls    INTEGER NOT NULL DEFAULT 0,
    session_id    TEXT,
    output        TEXT,
    error         TEXT
);
CREATE INDEX steps_run ON steps (run_id, started_at);
CREATE INDEX steps_agent ON steps (agent, role);

CREATE TABLE test_results (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id      TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    attempt     INTEGER NOT NULL,
    command     TEXT NOT NULL,
    passed      INTEGER NOT NULL,
    exit_code   INTEGER,
    timed_out   INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    stdout      TEXT NOT NULL,
    stderr      TEXT NOT NULL,
    at          INTEGER NOT NULL
);
CREATE INDEX test_results_run ON test_results (run_id, attempt);

CREATE TABLE reviews (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id      TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    verdict     TEXT NOT NULL,
    findings    INTEGER NOT NULL,
    data        TEXT NOT NULL,
    at          INTEGER NOT NULL
);

CREATE TABLE decisions (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id   TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    gate     TEXT NOT NULL,
    approved INTEGER NOT NULL,
    comment  TEXT,
    at       INTEGER NOT NULL
);

-- Project configuration files the user has agreed to honour, by content.
CREATE TABLE trusted_configs (
    path   TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL
);
