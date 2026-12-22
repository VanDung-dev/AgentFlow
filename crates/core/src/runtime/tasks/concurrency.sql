CREATE TABLE session_concurrency (
    session TEXT PRIMARY KEY REFERENCES orchestration_sessions(id),
    configured_workers INTEGER NOT NULL CHECK(configured_workers BETWEEN 1 AND 16),
    requested_workers INTEGER CHECK(requested_workers BETWEEN 0 AND configured_workers),
    adaptive INTEGER NOT NULL CHECK(adaptive IN (0,1)),
    configured_workloads INTEGER NOT NULL CHECK(configured_workloads BETWEEN 1 AND 32),
    sample_max_age_ms INTEGER NOT NULL CHECK(sample_max_age_ms > 0),
    cooldown_ms INTEGER NOT NULL CHECK(cooldown_ms > 0),
    resource_policy TEXT NOT NULL,
    observation_unavailable INTEGER NOT NULL DEFAULT 0 CHECK(observation_unavailable IN (0,1)),
    last_event TEXT
) STRICT;
ALTER TABLE resource_status ADD COLUMN policy TEXT NOT NULL DEFAULT '';
PRAGMA user_version=10;
