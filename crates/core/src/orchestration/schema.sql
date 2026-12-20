CREATE TABLE orchestration_sessions (
    id TEXT PRIMARY KEY,
    manifest TEXT NOT NULL,
    plan_digest TEXT NOT NULL,
    provider TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT(unixepoch())
) STRICT;
CREATE TABLE orchestration_tasks (
    session TEXT NOT NULL REFERENCES orchestration_sessions(id),
    id TEXT NOT NULL,
    worker TEXT NOT NULL,
    priority INTEGER NOT NULL CHECK(priority BETWEEN 0 AND 100),
    state TEXT NOT NULL CHECK(state IN
      ('created','queued','running','applying','waiting','building','testing','passed',
       'failed','cancelled','crashed','recovering','blocked')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    validation_attempts INTEGER NOT NULL DEFAULT 0 CHECK(validation_attempts >= 0),
    agent_limit INTEGER,
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK(cancel_requested IN (0,1)),
    source_commit TEXT,
    result_commit TEXT,
    provider_thread TEXT,
    validation_run TEXT,
    detail TEXT,
    updated_at INTEGER NOT NULL DEFAULT(unixepoch()),
    PRIMARY KEY(session,id),
    UNIQUE(session,worker)
) STRICT;
CREATE TABLE orchestration_events (
    sequence INTEGER PRIMARY KEY,
    session TEXT NOT NULL,
    task TEXT NOT NULL,
    old_state TEXT NOT NULL,
    new_state TEXT NOT NULL,
    recorded_at INTEGER NOT NULL DEFAULT(unixepoch()),
    FOREIGN KEY(session,task) REFERENCES orchestration_tasks(session,id)
) STRICT;
CREATE INDEX orchestration_active ON orchestration_tasks(state);
PRAGMA user_version=3;
