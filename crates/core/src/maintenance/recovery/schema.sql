ALTER TABLE sessions ADD COLUMN manifest TEXT;
ALTER TABLE quality_assessments ADD COLUMN interrupted_at INTEGER;
CREATE INDEX resources_engine_lookup ON resources(docker_id,kind);
PRAGMA user_version=5;
