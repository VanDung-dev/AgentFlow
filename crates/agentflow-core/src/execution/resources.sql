CREATE TABLE reservations (
    run TEXT PRIMARY KEY REFERENCES runs(id),
    priority INTEGER NOT NULL CHECK(priority BETWEEN 0 AND 100),
    cpu_millis INTEGER NOT NULL CHECK(cpu_millis >= 0),
    memory_bytes INTEGER NOT NULL CHECK(memory_bytes >= 0),
    storage_bytes INTEGER NOT NULL CHECK(storage_bytes >= 0),
    unknown INTEGER NOT NULL DEFAULT 0 CHECK(unknown IN (0,1)),
    policy TEXT NOT NULL DEFAULT '',
    cancel_axis TEXT,
    released_at INTEGER
) STRICT;
CREATE TABLE resource_status (
    engine TEXT PRIMARY KEY,
    current_json TEXT NOT NULL,
    published_json TEXT NOT NULL,
    published_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX reservations_active ON reservations(released_at);
CREATE TABLE control_events (
    run TEXT NOT NULL REFERENCES runs(id),
    role TEXT NOT NULL,
    action TEXT NOT NULL,
    value INTEGER NOT NULL,
    timestamp INTEGER NOT NULL DEFAULT(unixepoch()),
    FOREIGN KEY(run,role) REFERENCES resources(run,role)
) STRICT;
UPDATE runs SET state='interrupted',finished_at=unixepoch()
WHERE state='running' AND NOT EXISTS(SELECT 1 FROM resources WHERE run=runs.id AND state!='removed');
-- Unknown legacy allocations occupy their registry until explicitly reconciled.
INSERT INTO reservations(run,priority,cpu_millis,memory_bytes,storage_bytes,unknown)
SELECT id,50,0,0,0,1 FROM runs
WHERE state='running' OR EXISTS(SELECT 1 FROM resources WHERE run=runs.id AND state!='removed');
PRAGMA user_version=2;
