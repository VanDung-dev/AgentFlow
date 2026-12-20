BEGIN IMMEDIATE;
CREATE TABLE projects (
    id TEXT PRIMARY KEY, git_common_dir TEXT NOT NULL UNIQUE
) STRICT;
CREATE TABLE sessions (
    id TEXT PRIMARY KEY, project TEXT NOT NULL REFERENCES projects(id),
    repo TEXT NOT NULL, base TEXT NOT NULL
) STRICT;
CREATE TABLE workers (
    session TEXT NOT NULL REFERENCES sessions(id), id TEXT NOT NULL,
    workspace TEXT NOT NULL, branch TEXT NOT NULL, PRIMARY KEY(session,id)
) STRICT;
CREATE TABLE runs (
    id TEXT PRIMARY KEY, engine TEXT NOT NULL, project TEXT NOT NULL REFERENCES projects(id),
    session TEXT NOT NULL, worker TEXT NOT NULL, revision TEXT NOT NULL, snapshot TEXT NOT NULL,
    base_image TEXT NOT NULL, limits TEXT NOT NULL, build_script TEXT NOT NULL, test_script TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('running','finished','interrupted')),
    started_at INTEGER NOT NULL DEFAULT(unixepoch()), finished_at INTEGER,
    FOREIGN KEY(session,worker) REFERENCES workers(session,id)
) STRICT;
CREATE TABLE resources (
    run TEXT NOT NULL REFERENCES runs(id), role TEXT NOT NULL, kind TEXT NOT NULL,
    name TEXT NOT NULL, docker_id TEXT,
    state TEXT NOT NULL CHECK(state IN ('planned','created','removed')),
    PRIMARY KEY(run,role)
) STRICT;
CREATE TABLE evidence (
    run TEXT NOT NULL REFERENCES runs(id), phase TEXT NOT NULL, result TEXT NOT NULL,
    PRIMARY KEY(run,phase)
) STRICT;
CREATE TABLE cleanup (
    run TEXT NOT NULL, role TEXT NOT NULL, action TEXT NOT NULL,
    timestamp INTEGER NOT NULL DEFAULT(unixepoch()),
    FOREIGN KEY(run,role) REFERENCES resources(run,role)
) STRICT;
PRAGMA user_version=1;
COMMIT;
