CREATE TABLE goals (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL REFERENCES projects(id),
    external_id TEXT,
    objective TEXT NOT NULL,
    acceptance TEXT NOT NULL,
    deadline_unix_seconds INTEGER,
    created_at INTEGER NOT NULL DEFAULT(unixepoch()),
    completed_at INTEGER,
    completion TEXT,
    UNIQUE(project, external_id),
    CHECK ((completed_at IS NULL) = (completion IS NULL))
) STRICT;
CREATE TABLE goal_sessions (
    session TEXT PRIMARY KEY REFERENCES orchestration_sessions(id),
    goal TEXT NOT NULL REFERENCES goals(id),
    supersedes TEXT UNIQUE REFERENCES goal_sessions(session),
    bound_at INTEGER NOT NULL DEFAULT(unixepoch())
) STRICT;
CREATE INDEX goal_sessions_goal ON goal_sessions(goal);
ALTER TABLE integration_candidates ADD COLUMN provenance TEXT;
ALTER TABLE orchestration_sessions ADD COLUMN provider_config_digest TEXT;
ALTER TABLE project_events ADD COLUMN goal_id TEXT;
PRAGMA user_version=8;
