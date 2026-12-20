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
        let view = super::super::recovery::reconcile_runs(&mut registry, None, true, true, false)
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
        super::super::recovery::reconcile_runs(&mut registry, None, true, true, false)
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
    drop(lease);
    assert!(second.lease(id).is_ok());
    assert_eq!(second.status().unwrap().reserved.workloads, 0);
}
