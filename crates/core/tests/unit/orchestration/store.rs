use super::*;
#[test]
fn lifecycle_rejects_bypassing_validation_and_reopening_terminal_tasks() {
    assert!(State::Created.permits(State::Queued));
    assert!(!State::Queued.permits(State::Passed));
    assert!(State::Testing.permits(State::Passed));
    assert!(!State::Passed.permits(State::Running));
    assert!(State::Running.permits(State::Crashed));
    assert!(State::Recovering.permits(State::Waiting));
}

#[test]
fn task_events_commit_with_state_and_replay_across_registry_reopen() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let registry = Registry::open(Some(&directory), true).unwrap();
    let mut store = Store::new(registry, session);
    let plan:Plan=toml::from_str("[validation]\nbase_image='image'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='task'\nworker='worker-01'\ndescription='fixture'\nacceptance=['pass']\nscope=['file']\n").unwrap();
    store
        .initialize(
            Path::new("/fixture/session.json"),
            &plan,
            "digest",
            "codex",
            None,
            None,
        )
        .unwrap();
    store.db().execute_batch("CREATE TRIGGER reject_transition BEFORE INSERT ON project_events WHEN NEW.event_type='task.transition' BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(
        store
            .transition("task", State::Queued, Update::default())
            .is_err()
    );
    assert_eq!(store.load("task").unwrap().state, State::Created);
    assert_eq!(
        store
            .db()
            .query_row("SELECT count(*) FROM orchestration_events", [], |row| row
                .get::<_, u32>(
                0
            ))
            .unwrap(),
        0
    );
    store
        .db()
        .execute_batch("DROP TRIGGER reject_transition;")
        .unwrap();
    store
        .transition("task", State::Queued, Update::default())
        .unwrap();
    store.defer("task", "resource limit", None).unwrap();
    store.defer("task", "resource limit", None).unwrap();
    store
        .action_required("task", "source_prerequisite_missing", "missing commit")
        .unwrap();
    assert!(
        store
            .claim(&plan.tasks[0], &Config::default(), "source")
            .unwrap()
    );
    for state in [
        State::Applying,
        State::Waiting,
        State::Building,
        State::Testing,
        State::Passed,
    ] {
        store.transition("task", state, Update::default()).unwrap();
    }
    let first = store.registry.events_after(session, 0, 100).unwrap();
    assert_eq!(
        first
            .iter()
            .filter(|event| event.event_type == "task.deferred")
            .count(),
        1
    );
    assert_eq!(
        first
            .iter()
            .filter(|event| event.event_type == "session.completed")
            .count(),
        1
    );
    assert_eq!(
        first
            .iter()
            .find(|event| event.event_type == "session.action_required")
            .unwrap()
            .reason
            .as_ref()
            .unwrap()
            .code,
        "source_prerequisite_missing"
    );
    let running = first
        .iter()
        .find(|event| event.payload["state"] == "running")
        .unwrap();
    assert_eq!(running.attempt, Some(1));
    let terminal = first.last().unwrap();
    assert!(terminal.terminal());
    assert_eq!(terminal.payload["exit_code"], 0);
    assert!(
        first
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
    let cursor = first[3].sequence;
    let replayed: Vec<_> = first
        .iter()
        .filter(|event| event.sequence > cursor)
        .map(|event| event.sequence)
        .collect();
    drop(store);
    let registry = Registry::open(Some(&directory), false).unwrap();
    let mut reopened = Store::new(registry, session);
    assert_eq!(
        reopened
            .registry
            .events_after(session, cursor, 100)
            .unwrap()
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        replayed
    );
    reopened
        .initialize(
            Path::new("/fixture/session.json"),
            &plan,
            "digest",
            "codex",
            None,
            None,
        )
        .unwrap();
    reopened.reconcile_interrupted(true).unwrap();
    assert!(
        reopened
            .registry
            .events_after(session, terminal.sequence, 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn interrupted_coordinator_state_and_recovery_event_share_transaction() {
    let fixture = tempfile::tempdir().unwrap();
    let session = Uuid::new_v4();
    let registry = Registry::open(Some(&fixture.path().join("state")), true).unwrap();
    let mut store = Store::new(registry, session);
    let plan:Plan=toml::from_str("[validation]\nbase_image='image'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='task'\nworker='worker-01'\ndescription='fixture'\nacceptance=['pass']\nscope=['file']\n").unwrap();
    store
        .initialize(
            Path::new("/fixture/session.json"),
            &plan,
            "digest",
            "codex",
            None,
            None,
        )
        .unwrap();
    store
        .transition("task", State::Queued, Update::default())
        .unwrap();
    assert!(
        store
            .claim(&plan.tasks[0], &Config::default(), "source")
            .unwrap()
    );
    store.db().execute_batch("CREATE TRIGGER reject_recovery BEFORE INSERT ON project_events WHEN NEW.event_type='session.recovered' BEGIN SELECT RAISE(ABORT,'fixture crash'); END;").unwrap();
    assert!(store.reconcile_interrupted(true).is_err());
    assert_eq!(store.load("task").unwrap().state, State::Running);
    store
        .db()
        .execute_batch("DROP TRIGGER reject_recovery;")
        .unwrap();
    assert_eq!(store.reconcile_interrupted(true).unwrap(), vec!["task"]);
    assert_eq!(store.load("task").unwrap().state, State::Crashed);
    assert_eq!(
        store
            .registry
            .events_after(session, 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.event_type == "session.recovered")
            .count(),
        1
    );
    assert!(store.reconcile_interrupted(true).unwrap().is_empty());
    assert_eq!(
        store
            .registry
            .events_after(session, 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.event_type == "session.recovered")
            .count(),
        1
    );
}
