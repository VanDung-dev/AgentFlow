CREATE TABLE orchestration_tasks_next (
    session TEXT NOT NULL REFERENCES orchestration_sessions(id),
    id TEXT NOT NULL,
    worker TEXT NOT NULL,
    priority INTEGER NOT NULL CHECK(priority BETWEEN 0 AND 100),
    state TEXT NOT NULL CHECK(state IN
      ('created','queued','running','applying','waiting','building','testing','awaiting_repair','passed',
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
INSERT INTO orchestration_tasks_next SELECT * FROM orchestration_tasks;
CREATE TABLE orchestration_events_next (
    sequence INTEGER PRIMARY KEY,
    session TEXT NOT NULL,
    task TEXT NOT NULL,
    old_state TEXT NOT NULL,
    new_state TEXT NOT NULL,
    recorded_at INTEGER NOT NULL DEFAULT(unixepoch()),
    FOREIGN KEY(session,task) REFERENCES orchestration_tasks_next(session,id)
) STRICT;
INSERT INTO orchestration_events_next SELECT * FROM orchestration_events;
DROP TABLE orchestration_events;
DROP TABLE orchestration_tasks;
ALTER TABLE orchestration_tasks_next RENAME TO orchestration_tasks;
ALTER TABLE orchestration_events_next RENAME TO orchestration_events;
CREATE INDEX orchestration_active ON orchestration_tasks(state);

CREATE TABLE repair_requests (
    session TEXT NOT NULL,
    task TEXT NOT NULL,
    validation_run TEXT PRIMARY KEY REFERENCES runs(id),
    validation_attempt INTEGER NOT NULL,
    provider_attempt INTEGER NOT NULL CHECK(provider_attempt > 0),
    revision TEXT NOT NULL,
    phase TEXT NOT NULL CHECK(phase IN ('build','test')),
    exit_code INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    recorded_at INTEGER NOT NULL DEFAULT(unixepoch()),
    FOREIGN KEY(session,task) REFERENCES orchestration_tasks(session,id),
    UNIQUE(session,task,validation_attempt)
) STRICT;
CREATE TABLE orchestration_attempts (
    session TEXT NOT NULL,
    task TEXT NOT NULL,
    attempt INTEGER NOT NULL CHECK(attempt > 0),
    source_commit TEXT NOT NULL,
    repair_run TEXT REFERENCES repair_requests(validation_run),
    provider_thread TEXT,
    intended_commit TEXT,
    result_commit TEXT,
    status TEXT NOT NULL CHECK(status IN ('started','proposal','committed','interrupted','failed','cancelled')),
    PRIMARY KEY(session,task,attempt),
    FOREIGN KEY(session,task) REFERENCES orchestration_tasks(session,id)
) STRICT;
ALTER TABLE run_contexts ADD COLUMN provider_attempt INTEGER;
PRAGMA user_version=9;
