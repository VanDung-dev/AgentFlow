ALTER TABLE goals ADD COLUMN inference_budget TEXT;
ALTER TABLE orchestration_sessions ADD COLUMN inference_budget TEXT;
ALTER TABLE orchestration_tasks ADD COLUMN inference_budget TEXT;

CREATE TABLE inference_turns (
    session TEXT NOT NULL,
    task TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('reserved','dispatched','settled','not_dispatched')),
    reserved_total_tokens INTEGER CHECK(reserved_total_tokens > 0),
    reserved_output_tokens INTEGER CHECK(reserved_output_tokens > 0),
    output_token_limit INTEGER CHECK(output_token_limit > 0),
    usage TEXT,
    outcome TEXT,
    bound_violation INTEGER NOT NULL DEFAULT 0 CHECK(bound_violation IN (0,1)),
    PRIMARY KEY(session,task,attempt),
    FOREIGN KEY(session,task,attempt) REFERENCES orchestration_attempts(session,task,attempt),
    CHECK ((state IN ('settled','not_dispatched')) = (outcome IS NOT NULL)),
    CHECK ((state='settled') = (usage IS NOT NULL))
) STRICT;
PRAGMA user_version=11;
