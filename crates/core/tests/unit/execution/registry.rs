use super::*;
use crate::{
    resources::{State, now_ms, tests::healthy},
    worktree::Session,
};

#[tokio::test]
async fn separate_registries_cannot_hold_the_host_admission_domain_together() {
    let fixture = tempfile::tempdir().unwrap();
    let first = fixture.path().join("first");
    let second = fixture.path().join("second");
    let coordination = fixture.path().join("coordination");
    let registry = Registry::open(Some(&first), true).unwrap();
    let peer = Registry::open(Some(&first), false).unwrap();
    let other = Registry::open(Some(&second), true).unwrap();
    let held = registry.host_domain_in(&coordination).await.unwrap();
    let shared = peer.host_domain_in(&coordination).await.unwrap();
    let error = other.host_domain_in(&coordination).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceDeferred);
    assert_eq!(
        fs::read_to_string(coordination.join("domain.lock"))
            .unwrap()
            .len(),
        64
    );
    drop(held);
    assert_eq!(
        other.host_domain_in(&coordination).await.unwrap_err().code,
        ErrorCode::ResourceDeferred
    );
    drop(shared);
    assert!(other.host_domain_in(&coordination).await.is_ok());
}

fn source() -> Source {
    Source {
        session: Session {
            project: None,
            schema_version: 1,
            session_id: Uuid::new_v4(),
            repository: "/fixture".into(),
            git_common_dir: "/fixture/.git".into(),
            base_commit: "fixture-base".into(),
            provenance: None,
            dirty_policy: Default::default(),
            parent_had_changes: false,
            external_checkout_filters_enabled: false,
            submodules_initialized: false,
            manifest: "/fixture-session/session.json".into(),
            worktrees: Vec::new(),
        },
        workspace: "/fixture-session/worker-01".into(),
        branch: "fixture/worker-01".into(),
        revision: "fixture-revision".into(),
    }
}

fn identity(source: &Source, worker: usize) -> RunIdentity {
    RunIdentity {
        run: Uuid::new_v4().to_string(),
        engine: "test-engine".into(),
        project: String::new(),
        session: source.session.session_id.to_string(),
        worker: format!("worker-{worker}"),
        revision: source.revision.clone(),
        base_image: "test-image".into(),
        build_script: "build.sh".into(),
        test_script: "test.sh".into(),
    }
}

#[test]
fn pressure_journal_coalesces_samples_and_records_recovery_ramp() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let mut registry = Registry::open(Some(&directory), true).unwrap();
    let config = Config::default();
    let session = Uuid::new_v4();
    registry
        .observe("fixture", healthy(1_000), &config)
        .unwrap();
    let mut critical = healthy(4_000);
    critical.host_cpu_used_percent = Some(99.0);
    registry
        .observe("fixture", critical.clone(), &config)
        .unwrap();
    critical.measured_at_ms = 7_000;
    critical.engine_load_sampled_at_ms = Some(7_000);
    registry.observe("fixture", critical, &config).unwrap();
    let events = registry.events_after(session, 0, 100).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].payload["state"], "critical");
    assert_eq!(events[1].payload["effective_docker_workloads"], 0);
    for at in [
        10_000, 13_000, 16_000, 19_000, 22_000, 25_000, 28_000, 31_000, 34_000,
    ] {
        registry.observe("fixture", healthy(at), &config).unwrap();
    }
    let events = registry
        .events_after(session, events[1].sequence, 100)
        .unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.payload["state"] == "recovery"
                && event.payload["effective_docker_workloads"] == 1)
    );
    assert!(
        events
            .iter()
            .any(|event| event.payload["state"] == "recovery"
                && event.payload["effective_docker_workloads"] == 2)
    );
    assert_eq!(events.last().unwrap().payload["state"], "normal");
}

#[test]
fn phase_nine_registry_upgrade_preserves_event_cursors_and_old_session_identity() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let mut registry = Registry::open(Some(&directory), true).unwrap();
    let project = Uuid::new_v4();
    let session = Uuid::new_v4();
    let db = registry.connection();
    db.execute(
        "INSERT INTO projects VALUES(?1,'/fixture/.git')",
        [project.to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,'manifest','old-plan','codex')",[session.to_string()]).unwrap();
    db.execute("INSERT INTO project_events(sequence,event_type,recorded_at_ms,project_id,session,payload) VALUES(42,'session.started',1000,?1,?2,'{}')",params![project.to_string(),session.to_string()]).unwrap();
    db.execute_batch("DROP TABLE inference_turns; ALTER TABLE goals DROP COLUMN inference_budget; ALTER TABLE orchestration_sessions DROP COLUMN inference_budget; ALTER TABLE orchestration_tasks DROP COLUMN inference_budget; DROP TABLE session_concurrency; ALTER TABLE resource_status DROP COLUMN policy; DROP TABLE orchestration_attempts; DROP TABLE repair_requests; ALTER TABLE run_contexts DROP COLUMN provider_attempt; DROP TABLE goal_sessions; DROP TABLE goals; ALTER TABLE integration_candidates DROP COLUMN provenance; ALTER TABLE orchestration_sessions DROP COLUMN provider_config_digest; ALTER TABLE project_events DROP COLUMN goal_id; PRAGMA user_version=7;").unwrap();
    drop(registry);
    let mut upgraded = Registry::open(Some(&directory), false).unwrap();
    let events = upgraded.events_after(session, 0, 100).unwrap();
    assert_eq!(events[0].sequence, 42);
    assert!(events[0].goal_id.is_none());
    let goal = upgraded
        .goals()
        .create(
            project,
            crate::orchestration::goals::Definition {
                external_id: Some("external"),
                objective: "fixture",
                acceptance: &["pass".into()],
                deadline_unix_seconds: None,
                inference_budget: None,
            },
        )
        .unwrap();
    let db = upgraded.connection();
    let tx = db.transaction().unwrap();
    crate::orchestration::goal_store::bind(
        &tx,
        project,
        session,
        crate::orchestration::goals::BindingRequest {
            goal: &goal.id.to_string(),
            supersedes: None,
        },
    )
    .unwrap();
    tx.commit().unwrap();
    let replay = upgraded.events_after(session, 42, 100).unwrap();
    assert_eq!(replay[0].event_type, "goal.created");
    assert_eq!(replay[1].event_type, "goal.session_bound");
    assert!(
        replay
            .iter()
            .all(|event| event.goal_id.as_deref() == Some(goal.id.to_string().as_str()))
    );
    let bound = upgraded.goals().sessions(goal.id).unwrap();
    assert_eq!(bound[0].plan_digest, "old-plan");
    assert!(bound[0].provider_config_digest.is_none());
    // Upgrade a Phase 10 registry with a pre-existing Goal binding and replayed cursor.
    upgraded.connection().execute_batch("DROP TABLE inference_turns; ALTER TABLE goals DROP COLUMN inference_budget; ALTER TABLE orchestration_sessions DROP COLUMN inference_budget; ALTER TABLE orchestration_tasks DROP COLUMN inference_budget; DROP TABLE session_concurrency; ALTER TABLE resource_status DROP COLUMN policy; DROP TABLE orchestration_attempts; DROP TABLE repair_requests; ALTER TABLE run_contexts DROP COLUMN provider_attempt; PRAGMA user_version=8;").unwrap();
    drop(upgraded);
    let mut restored = Registry::open(Some(&directory), false).unwrap();
    assert_eq!(
        serde_json::to_value(restored.events_after(session, 42, 100).unwrap()).unwrap(),
        serde_json::to_value(replay).unwrap()
    );
    assert_eq!(restored.goals().sessions(goal.id).unwrap(), bound);
}

#[test]
fn journal_upgrade_preserves_phase_eight_cursor_and_backfills_terminal_session() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let mut registry = Registry::open(Some(&directory), true).unwrap();
    let session = Uuid::new_v4();
    let run = Uuid::new_v4();
    let project = Uuid::new_v4();
    let db = registry.connection();
    db.execute(
        "INSERT INTO projects VALUES(?1,'/fixture/.git')",
        [project.to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO sessions(id,project,repo,base,manifest) VALUES(?1,?2,'/fixture','base','manifest')",params![session.to_string(),project.to_string()]).unwrap();
    db.execute(
        "INSERT INTO workers VALUES(?1,'worker-01','workspace','branch')",
        [session.to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state) VALUES(?1,'engine',?2,?3,'worker-01','revision','snapshot','image','{}','build.sh','test.sh','finished')",params![run.to_string(),project.to_string(),session.to_string()]).unwrap();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,'manifest','digest','codex')",[session.to_string()]).unwrap();
    db.execute("INSERT INTO orchestration_tasks(session,id,worker,priority,state) VALUES(?1,'task','worker-01',50,'passed')",[session.to_string()]).unwrap();
    db.execute("INSERT INTO orchestration_events(session,task,old_state,new_state) VALUES(?1,'task','testing','passed')",[session.to_string()]).unwrap();
    db.execute_batch("DROP TABLE inference_turns; ALTER TABLE goals DROP COLUMN inference_budget; ALTER TABLE orchestration_sessions DROP COLUMN inference_budget; ALTER TABLE orchestration_tasks DROP COLUMN inference_budget; DROP TABLE session_concurrency; ALTER TABLE resource_status DROP COLUMN policy; DROP TABLE orchestration_attempts; DROP TABLE repair_requests; ALTER TABLE run_contexts DROP COLUMN provider_attempt; DROP TABLE goal_sessions; DROP TABLE goals; ALTER TABLE integration_candidates DROP COLUMN provenance; ALTER TABLE orchestration_sessions DROP COLUMN provider_config_digest; DROP TABLE project_events; CREATE TABLE project_events(sequence INTEGER PRIMARY KEY AUTOINCREMENT,schema_version INTEGER NOT NULL DEFAULT 1,event_type TEXT NOT NULL,recorded_at_ms INTEGER NOT NULL,run TEXT NOT NULL REFERENCES runs(id),payload TEXT NOT NULL) STRICT; PRAGMA user_version=6;").unwrap();
    db.execute("INSERT INTO project_events(sequence,event_type,recorded_at_ms,run,payload) VALUES(7,'evidence.availability',1000,?1,'{\"status\":\"available\"}')",[run.to_string()]).unwrap();
    drop(registry);
    let mut registry = Registry::open(Some(&directory), false).unwrap();
    let events = registry.events_after(session, 0, 100).unwrap();
    assert_eq!(events[0].sequence, 7);
    assert_eq!(events[0].run_id.as_deref(), Some(run.to_string().as_str()));
    assert_eq!(events[1].event_type, "task.completed");
    assert_eq!(events[2].event_type, "session.completed");
    assert!(
        events
            .iter()
            .all(|event| event.project_id.as_deref() == Some(project.to_string().as_str()))
    );
    registry
        .connection()
        .execute(
            "INSERT INTO projects VALUES(?1,'/foreign/.git')",
            [Uuid::new_v4().to_string()],
        )
        .unwrap();
    let replay = registry.events_after(session, 0, 100).unwrap();
    assert_eq!(
        serde_json::to_value(&replay).unwrap(),
        serde_json::to_value(&events).unwrap()
    );
    assert!(
        events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
    let cursor = events.last().unwrap().sequence;
    drop(registry);
    let reopened = Registry::open(Some(&directory), false).unwrap();
    assert!(
        reopened
            .events_after(session, cursor, 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn concurrent_admission_respects_budget_and_critical_pressure_targets_low_priority() {
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let source = source();
    let config = Config::parse("[resources]\nmax_workloads=8\ncpu_budget_millis=2000\n").unwrap();
    let mut registry = Registry::open(Some(&state), true).unwrap();
    let report = registry
        .observe("test-engine", healthy(now_ms()), &config)
        .unwrap();
    let barrier = std::sync::Barrier::new(5);
    let requests = std::thread::scope(|scope| {
        (0..5)
            .map(|index| {
                let (state, source, config, report, barrier) =
                    (&state, &source, &config, &report, &barrier);
                scope.spawn(move || {
                    let mut registry = Registry::open(Some(state), false).unwrap();
                    let priority = (index * 10) as u8;
                    let request = Reservation::new(config, priority);
                    barrier.wait();
                    registry
                        .register(source, identity(source, index), config, request, report)
                        .map(|run| (priority, run))
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut admitted = Vec::new();
    for request in requests {
        match request {
            Ok(run) => admitted.push(run),
            Err(error) => assert_eq!(error.code, ErrorCode::ResourceDeferred, "{error}"),
        }
    }
    assert_eq!(admitted.len(), 2);
    assert_eq!(registry.status().unwrap().reserved.workloads, 2);
    assert_eq!(registry.status().unwrap().reserved.cpu_millis, 2000);
    admitted.sort_by_key(|(priority, _)| *priority);
    let [(_, lower), (_, higher)] = admitted.as_slice() else {
        unreachable!()
    };
    let mut sample = healthy(now_ms());
    sample.kernel_memory_pressure = Some(Level::Critical);
    let view = registry
        .observe("test-engine", sample.clone(), &config)
        .unwrap();
    assert_eq!(view.state, State::Critical);
    assert_eq!(
        registry.cancel_axis(lower).unwrap().as_deref(),
        Some("memory")
    );
    assert_eq!(registry.cancel_axis(higher).unwrap(), None);
    let events = registry
        .events_after(source.session.session_id, 0, 100)
        .unwrap();
    let cancellation = events
        .iter()
        .find(|event| {
            event
                .reason
                .as_ref()
                .is_some_and(|reason| reason.code == "critical_pressure_cancellation")
        })
        .unwrap();
    assert_eq!(cancellation.run_id.as_deref(), Some(lower.run.as_str()));
    assert_eq!(cancellation.payload["resource"], "memory");
    assert!(matches!(cancellation.severity, Severity::Critical));
    registry
        .observe("test-engine", sample.clone(), &config)
        .unwrap();
    assert_eq!(registry.cancel_axis(higher).unwrap(), None);
    registry.finish(lower, "interrupted").unwrap();
    registry.release(lower).unwrap();
    registry.observe("test-engine", sample, &config).unwrap();
    assert_eq!(
        registry.cancel_axis(higher).unwrap().as_deref(),
        Some("memory")
    );
}

#[tokio::test]
async fn contention_preserves_reservations_and_applies_each_pressure_limit() {
    const WRITERS: usize = 24;
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let source = source();
    let config = Config::parse(
        "[resources]\nmax_workloads=8\ncpu_budget_millis=2000\nmonitor_interval_seconds=10\n",
    )
    .unwrap();
    let mut registry = Registry::open(Some(&state), true).unwrap();
    for axis in ["healthy", "cpu", "memory", "storage"] {
        let mut sample = healthy(now_ms());
        match axis {
            "cpu" => sample.host_cpu_used_percent = Some(99.0),
            "memory" => sample.kernel_memory_pressure = Some(Level::Critical),
            "storage" => sample.state_filesystem.as_mut().unwrap().available_bytes = 1024,
            _ => {}
        }
        let report = registry.observe(axis, sample, &config).unwrap();
        if axis != "healthy" {
            assert_eq!(report.state, State::Critical);
            assert_eq!(report.pressure.critical_axis(), axis);
        }
        let barrier = std::sync::Barrier::new(WRITERS);
        let admitted = std::thread::scope(|scope| {
            let threads = (0..WRITERS)
                .map(|index| {
                    let (state, source, config, report, barrier) =
                        (&state, &source, &config, &report, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        let mut registry = Registry::open(Some(state), false).unwrap();
                        let mut run = identity(source, index);
                        run.engine = axis.to_owned();
                        registry.register(source, run, config, Reservation::new(config, 50), report)
                    })
                })
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .filter_map(|thread| match thread.join().unwrap() {
                    Ok(run) => Some(run),
                    Err(error) => {
                        assert_eq!(error.code, ErrorCode::ResourceDeferred, "{error}");
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        if axis != "healthy" {
            assert!(admitted.is_empty());
            assert_eq!(registry.status().unwrap().reserved.workloads, 0);
            continue;
        }
        let [healthy, crashed] = admitted.as_slice() else {
            panic!("expected two admitted requests")
        };
        let healthy_id = Uuid::parse_str(&healthy.run).unwrap();
        let crashed_id = Uuid::parse_str(&crashed.run).unwrap();
        let lease = registry.lease(healthy_id).unwrap();
        let pending = registry.plan(crashed, "build", "container").unwrap();
        let view =
            crate::execution::recovery::reconcile_runs(&mut registry, None, true, true, false)
                .await
                .unwrap();
        assert!(
            view.iter()
                .any(|run| run.id == healthy_id && run.state == "active")
        );
        assert_eq!(registry.lookup(healthy_id).unwrap().1, "running");
        assert_eq!(registry.lookup(crashed_id).unwrap().1, "interrupted");
        assert_eq!(registry.status().unwrap().reserved.workloads, 2);
        drop(lease);
        registry
            .cleanup(crashed, &pending, "fixture_confirmed_removal", true)
            .unwrap();
        crate::execution::recovery::reconcile_runs(&mut registry, None, true, true, false)
            .await
            .unwrap();
        assert_eq!(registry.status().unwrap().reserved.workloads, 0);
    }
}

#[test]
fn failed_cleanup_audit_rolls_back_resource_state_and_holds_reservation() {
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let source = source();
    let config = Config::default();
    let mut registry = Registry::open(Some(&state), true).unwrap();
    let report = registry
        .observe("test-engine", healthy(now_ms()), &config)
        .unwrap();
    let run = registry
        .register(
            &source,
            identity(&source, 0),
            &config,
            Reservation::new(&config, 50),
            &report,
        )
        .unwrap();
    let mut resource = registry.plan(&run, "build", "container").unwrap();
    registry
        .capture(&run, &mut resource, "a".repeat(64))
        .unwrap();
    registry.finish(&run, "interrupted").unwrap();
    registry
        .connection()
        .execute_batch(
            "CREATE TRIGGER reject_audit BEFORE INSERT ON cleanup
             BEGIN SELECT RAISE(ABORT, 'fixture audit failure'); END;",
        )
        .unwrap();

    let failure = registry
        .cleanup(&run, &resource, "removed", true)
        .unwrap_err();
    assert_eq!(failure.code, ErrorCode::Registry);
    drop(registry);

    let mut registry = Registry::open(Some(&state), false).unwrap();
    let pending = registry.resources(&run).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, resource.id);
    registry.release(&run).unwrap();
    assert_eq!(registry.status().unwrap().reserved.workloads, 1);
    registry
        .connection()
        .execute_batch("DROP TRIGGER reject_audit")
        .unwrap();

    registry.cleanup(&run, &resource, "absent", true).unwrap();
    registry.release(&run).unwrap();
    assert!(registry.resources(&run).unwrap().is_empty());
    assert_eq!(registry.status().unwrap().reserved.workloads, 0);
    let audit: String = registry
        .connection()
        .query_row(
            "SELECT action FROM cleanup WHERE run=?1 AND role='build'",
            [&run.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audit, "absent");
}

#[test]
fn live_run_lease_excludes_cleanup_and_migrates_legacy_registry() {
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    private_directory(&state, true).unwrap();
    let path = state.join("registry.sqlite3");
    private_file(&path).unwrap();
    let legacy = Connection::open(&path).unwrap();
    legacy.execute_batch(SCHEMA).unwrap();
    drop(legacy);
    let first = Registry::open(Some(&state), true).unwrap();
    let second = Registry::open(Some(&state), false).unwrap();
    let id = Uuid::new_v4();
    let lease = first.lease(id).unwrap();
    assert_eq!(second.lease(id).unwrap_err().code, ErrorCode::Busy);
    lease.unlock().unwrap();
    assert!(second.lease(id).is_ok());
    assert_eq!(second.status().unwrap().reserved.workloads, 0);
}
