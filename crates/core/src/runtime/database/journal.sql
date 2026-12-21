CREATE TABLE project_events_next (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    schema_version INTEGER NOT NULL DEFAULT 1,
    event_type TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    severity TEXT NOT NULL DEFAULT 'info' CHECK(severity IN ('info','warning','error','critical')),
    project_id TEXT,
    session TEXT,
    task TEXT,
    attempt INTEGER,
    run TEXT REFERENCES runs(id),
    revision TEXT,
    reason TEXT,
    payload TEXT NOT NULL
) STRICT;

INSERT INTO project_events_next(sequence,schema_version,event_type,recorded_at_ms,severity,project_id,session,task,attempt,run,revision,reason,payload)
SELECT e.sequence,e.schema_version,e.event_type,e.recorded_at_ms,
       CASE WHEN json_extract(e.payload,'$.status')='unavailable' THEN 'warning' ELSE 'info' END,
       r.project,r.session,c.task,c.attempt,e.run,r.revision,NULL,e.payload
FROM project_events e JOIN runs r ON r.id=e.run LEFT JOIN run_contexts c ON c.run=e.run
ORDER BY e.sequence;
DROP TABLE project_events;
ALTER TABLE project_events_next RENAME TO project_events;
CREATE INDEX project_events_session ON project_events(session,sequence);
CREATE UNIQUE INDEX project_terminal_event ON project_events(session) WHERE event_type='session.completed';

-- Retain the earlier audit trail and append its historical transitions to the
-- project stream; existing evidence cursors keep their original sequence.
INSERT INTO project_events(event_type,recorded_at_ms,severity,project_id,session,task,payload)
SELECT CASE WHEN new_state IN ('passed','failed','cancelled','blocked') THEN 'task.completed' ELSE 'task.transition' END,
       recorded_at*1000,
       CASE WHEN new_state IN ('failed','blocked') THEN 'error' WHEN new_state IN ('cancelled','crashed') THEN 'warning' ELSE 'info' END,
       coalesce((SELECT project FROM sessions WHERE id=orchestration_events.session),(SELECT CASE WHEN count(*)=1 THEN min(id) END FROM projects)),
       session,task,json_object('previous',old_state,'state',new_state,'historical',json('true'))
FROM orchestration_events ORDER BY sequence;

INSERT INTO project_events(event_type,recorded_at_ms,severity,project_id,session,payload)
SELECT 'session.completed',max(t.updated_at)*1000,
       CASE WHEN sum(t.state IN ('failed','blocked'))>0 THEN 'error' WHEN sum(t.state='cancelled')>0 THEN 'warning' ELSE 'info' END,
       coalesce((SELECT project FROM sessions WHERE id=s.id),(SELECT CASE WHEN count(*)=1 THEN min(id) END FROM projects)),
       s.id,json_object('exit_code',CASE WHEN sum(t.state='cancelled')>0 THEN 130 WHEN sum(t.state IN ('failed','blocked'))>0 THEN 1 ELSE 0 END,'historical',json('true'))
FROM orchestration_sessions s JOIN orchestration_tasks t ON t.session=s.id
GROUP BY s.id HAVING count(*)>0 AND sum(t.state NOT IN ('passed','failed','cancelled','blocked'))=0;

INSERT INTO project_events(event_type,recorded_at_ms,severity,project_id,session,revision,reason,payload)
SELECT 'session.action_required',updated_at*1000,'warning',coalesce((SELECT project FROM sessions WHERE id=integration_candidates.session),(SELECT CASE WHEN count(*)=1 THEN min(id) END FROM projects)),session,revision,'integration_conflict',
       json_object('candidate_id',id,'state',state,'detail','The integration workspace requires conflict resolution.','historical',json('true'))
FROM integration_candidates WHERE state='conflicted';

PRAGMA user_version=7;
