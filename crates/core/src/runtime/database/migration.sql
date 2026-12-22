INSERT INTO sessions(id,project,repo,base,manifest)
SELECT s.id,s.project,s.repo,s.base,m.manifest FROM legacy.sessions s JOIN migration_sessions m ON m.id=s.id;
INSERT INTO workers
SELECT w.session,w.id,m.workspace,w.branch FROM legacy.workers w JOIN migration_workers m ON m.session=w.session AND m.id=w.id;
INSERT INTO runs SELECT r.* FROM legacy.runs r JOIN migration_sessions m ON m.id=r.session;
INSERT INTO resources SELECT o.* FROM legacy.resources o JOIN runs r ON r.id=o.run;
INSERT INTO evidence SELECT e.* FROM legacy.evidence e JOIN runs r ON r.id=e.run;
INSERT INTO cleanup SELECT c.* FROM legacy.cleanup c JOIN runs r ON r.id=c.run;
INSERT INTO reservations SELECT a.* FROM legacy.reservations a JOIN runs r ON r.id=a.run;
INSERT INTO control_events SELECT c.* FROM legacy.control_events c JOIN runs r ON r.id=c.run;
INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider,created_at,provider_config_digest,inference_budget)
SELECT s.id,m.manifest,s.plan_digest,s.provider,s.created_at,s.provider_config_digest,s.inference_budget FROM legacy.orchestration_sessions s JOIN migration_sessions m ON m.id=s.id;
INSERT INTO session_concurrency(session,configured_workers,requested_workers,adaptive,configured_workloads,sample_max_age_ms,cooldown_ms,resource_policy)
SELECT c.session,c.configured_workers,c.requested_workers,c.adaptive,c.configured_workloads,c.sample_max_age_ms,c.cooldown_ms,c.resource_policy FROM legacy.session_concurrency c JOIN orchestration_sessions s ON s.id=c.session;
INSERT INTO orchestration_tasks SELECT t.* FROM legacy.orchestration_tasks t JOIN orchestration_sessions s ON s.id=t.session;
INSERT INTO repair_requests SELECT r.* FROM legacy.repair_requests r JOIN orchestration_sessions s ON s.id=r.session;
INSERT INTO orchestration_attempts SELECT a.* FROM legacy.orchestration_attempts a JOIN orchestration_sessions s ON s.id=a.session;
INSERT INTO inference_turns SELECT i.* FROM legacy.inference_turns i JOIN orchestration_sessions s ON s.id=i.session;
INSERT INTO orchestration_events SELECT e.* FROM legacy.orchestration_events e JOIN orchestration_sessions s ON s.id=e.session;
INSERT INTO quality_sessions(session,manifest,common_dir,base_revision,policy_digest)
SELECT s.session,m.manifest,s.common_dir,s.base_revision,s.policy_digest FROM legacy.quality_sessions s JOIN migration_sessions m ON m.id=s.session;
INSERT INTO quality_assessments SELECT a.* FROM legacy.quality_assessments a JOIN quality_sessions s ON s.session=a.session;
INSERT INTO quality_attestations SELECT a.* FROM legacy.quality_attestations a JOIN quality_assessments q ON q.id=a.assessment;
INSERT INTO integration_candidates(id,session,manifest,members,next_member,revision,state,updated_at,provenance)
SELECT c.id,c.session,m.manifest,c.members,c.next_member,c.revision,c.state,c.updated_at,c.provenance FROM legacy.integration_candidates c JOIN migration_sessions m ON m.id=c.id;
INSERT INTO project_events(sequence,schema_version,event_type,recorded_at_ms,severity,project_id,session,task,attempt,run,revision,reason,payload)
SELECT e.sequence,e.schema_version,e.event_type,e.recorded_at_ms,e.severity,e.project_id,e.session,e.task,e.attempt,e.run,e.revision,e.reason,e.payload
FROM legacy.project_events e WHERE e.session IN (SELECT id FROM migration_sessions) OR e.run IN (SELECT id FROM runs)
ORDER BY e.sequence;
