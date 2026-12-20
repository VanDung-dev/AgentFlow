CREATE TABLE run_contexts (
    run TEXT PRIMARY KEY REFERENCES runs(id),
    task TEXT,
    attempt INTEGER,
    branch TEXT NOT NULL,
    policy_digest TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    directory TEXT NOT NULL UNIQUE
) STRICT;
CREATE TABLE evidence_files (
    run TEXT NOT NULL REFERENCES run_contexts(run),
    kind TEXT NOT NULL,
    relative_path TEXT,
    sha256 TEXT,
    size INTEGER,
    format TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('available','truncated','unavailable','purging','purged')),
    detail TEXT,
    required INTEGER NOT NULL CHECK(required IN (0,1)),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0,1)),
    created_at INTEGER NOT NULL DEFAULT(unixepoch()),
    PRIMARY KEY(run,kind)
) STRICT;
CREATE TABLE project_events (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    schema_version INTEGER NOT NULL DEFAULT 1,
    event_type TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    run TEXT NOT NULL REFERENCES runs(id),
    payload TEXT NOT NULL
) STRICT;
CREATE TABLE session_plans (
    session TEXT PRIMARY KEY REFERENCES orchestration_sessions(id),
    relative_path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    size INTEGER NOT NULL
) STRICT;
PRAGMA user_version=6;
