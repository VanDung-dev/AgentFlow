CREATE TABLE quality_sessions (
    session TEXT PRIMARY KEY,
    manifest TEXT NOT NULL,
    common_dir TEXT NOT NULL,
    base_revision TEXT NOT NULL,
    policy_digest TEXT NOT NULL
) STRICT;
CREATE TABLE quality_assessments (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    session TEXT NOT NULL REFERENCES quality_sessions(session),
    subject TEXT NOT NULL,
    revision TEXT NOT NULL,
    protected_paths TEXT NOT NULL,
    gates TEXT,
    started_at INTEGER NOT NULL DEFAULT(unixepoch()),
    finished_at INTEGER
) STRICT;
CREATE INDEX quality_latest ON quality_assessments(session,subject,seq);
CREATE TABLE quality_attestations (
    assessment TEXT NOT NULL REFERENCES quality_assessments(id),
    kind TEXT NOT NULL CHECK(kind IN ('review','approval')),
    signer TEXT NOT NULL,
    digest TEXT NOT NULL,
    approved INTEGER NOT NULL CHECK(approved IN (0,1)),
    statement TEXT NOT NULL,
    signature BLOB NOT NULL,
    PRIMARY KEY(assessment,kind,signer,digest)
) STRICT;
CREATE TABLE integration_candidates (
    id TEXT PRIMARY KEY,
    session TEXT NOT NULL REFERENCES quality_sessions(session),
    manifest TEXT NOT NULL,
    members TEXT NOT NULL,
    next_member INTEGER NOT NULL DEFAULT 0 CHECK(next_member >= 0),
    revision TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('provisioning','merging','conflicted','merged')),
    updated_at INTEGER NOT NULL DEFAULT(unixepoch())
) STRICT;
PRAGMA user_version=4;
