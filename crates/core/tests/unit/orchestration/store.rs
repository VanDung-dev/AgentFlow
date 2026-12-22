use super::*;
use crate::runtime::database::Registry;
fn configure_claim(store: &mut Store, config: &Config) {
    let now = crate::resources::now_ms();
    let report =
        crate::resources::Report::evaluate(crate::resources::tests::healthy(now), None, config);
    let raw = serde_json::to_string(&report).unwrap();
    store.db().execute(
        "INSERT INTO resource_status(engine,current_json,published_json,published_at_ms,policy) VALUES('fixture',?1,?1,?2,?3)",
        params![raw, now as i64, concurrency::resource_policy(config).unwrap()],
    ).unwrap();
    store.configure_concurrency(config).unwrap();
}

#[test]
fn lifecycle_rejects_bypassing_validation_and_reopening_terminal_tasks() {
    assert!(State::Created.permits(State::Queued));
    assert!(!State::Queued.permits(State::Passed));
    assert!(State::Testing.permits(State::Passed));
    assert!(!State::Passed.permits(State::Running));
    assert!(State::Running.permits(State::Crashed));
    assert!(State::Recovering.permits(State::Waiting));
    assert!(!State::Queued.permits(State::AwaitingRepair));
    assert!(State::Testing.permits(State::AwaitingRepair));
    assert!(State::AwaitingRepair.permits(State::Running));
}

#[test]
fn repair_request_and_commit_intent_have_atomic_history() {
    let fixture = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.agents.repair_enabled = true;
    config.agents.max_attempts = 3;
    config.agents.max_repair_attempts = 2;
    let session = Uuid::new_v4();
    let mut store = Registry::open(Some(&fixture.path().join("state")), true)
        .unwrap()
        .into_tasks(session);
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
    configure_claim(&mut store, &config);
    assert!(
        store
            .claim(&plan.tasks[0], &config, "base")
            .map(|decision| matches!(decision, Decision::Granted(_)))
            .unwrap()
    );
    store
        .transition(
            "task",
            State::Applying,
            Update {
                thread: Some("initial-thread"),
                ..Default::default()
            },
        )
        .unwrap();
    store.record_intent("task", "failed-commit").unwrap();
    store
        .transition(
            "task",
            State::Waiting,
            Update {
                revision: Some("failed-commit"),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .transition("task", State::Building, Update::default())
        .unwrap();
    store
        .transition("task", State::Testing, Update::default())
        .unwrap();
    let project = Uuid::new_v4().to_string();
    let run = Uuid::new_v4().to_string();
    let id = session.to_string();
    let db = store.db();
    db.execute(
        "INSERT INTO projects VALUES(?1,'/fixture/.git')",
        [&project],
    )
    .unwrap();
    db.execute("INSERT INTO sessions(id,project,repo,base,manifest) VALUES(?1,?2,'/fixture','base','manifest')",params![id,project]).unwrap();
    db.execute(
        "INSERT INTO workers VALUES(?1,'worker-01','workspace','branch')",
        [&id],
    )
    .unwrap();
    db.execute("INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state) VALUES(?1,'engine',?2,?3,'worker-01','failed-commit','snapshot','image','{}','build.sh','test.sh','finished')",params![run,project,id]).unwrap();
    let request = Request {
        validation_run: run.clone(),
        validation_attempt: 1,
        provider_attempt: 1,
        revision: "failed-commit".into(),
        phase: "test".into(),
        exit_code: 41,
        fingerprint: "diagnostic".into(),
    };
    config.agents.repair_enabled = false;
    assert_eq!(
        store.queue_repair("task", &request, &config).unwrap(),
        Some("repair_disabled")
    );
    config.agents.repair_enabled = true;
    store.db().execute_batch("CREATE TRIGGER reject_repair BEFORE INSERT ON project_events WHEN NEW.event_type='task.repair_requested' BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(store.queue_repair("task", &request, &config).is_err());
    let unchanged = store.load("task").unwrap();
    assert_eq!(unchanged.state, State::Testing);
    assert!(unchanged.repair_request.is_none());
    store
        .db()
        .execute_batch("DROP TRIGGER reject_repair")
        .unwrap();
    assert_eq!(store.queue_repair("task", &request, &config).unwrap(), None);
    assert_eq!(store.load("task").unwrap().state, State::AwaitingRepair);
    assert!(
        store
            .claim(&plan.tasks[0], &config, "failed-commit")
            .map(|decision| matches!(decision, Decision::Granted(_)))
            .unwrap()
    );
    let claimed = store.load("task").unwrap();
    assert_eq!(claimed.attempts, 2);
    assert_eq!(claimed.validation_attempts, 1);
    assert_eq!(
        claimed.provider_attempts[0].result_commit.as_deref(),
        Some("failed-commit")
    );
    assert_eq!(
        claimed.provider_attempts[1].repair_run.as_deref(),
        Some(run.as_str())
    );
    store
        .transition("task", State::Applying, Update::default())
        .unwrap();
    store.db().execute_batch("CREATE TRIGGER reject_intent BEFORE INSERT ON project_events WHEN NEW.event_type='task.commit_intent' BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(store.record_intent("task", "repaired-commit").is_err());
    assert!(
        store.load("task").unwrap().provider_attempts[1]
            .intended_commit
            .is_none()
    );
    store
        .db()
        .execute_batch("DROP TRIGGER reject_intent")
        .unwrap();
    store.record_intent("task", "repaired-commit").unwrap();
    store.reconcile_interrupted(true).unwrap();
    let interrupted = store.load("task").unwrap();
    assert_eq!(interrupted.state, State::Crashed);
    assert_eq!(
        interrupted.provider_attempts[1].intended_commit.as_deref(),
        Some("repaired-commit")
    );
    assert_eq!(interrupted.provider_attempts[1].status, "interrupted");
    store
        .transition("task", State::Recovering, Update::default())
        .unwrap();
    store
        .transition(
            "task",
            State::Waiting,
            Update {
                revision: Some("repaired-commit"),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .defer("task", "Resource capacity after repair", None)
        .unwrap();
    let waiting = store.load("task").unwrap();
    assert_eq!(waiting.attempts, 2);
    assert_eq!(waiting.validation_attempts, 1);
    assert_eq!(waiting.provider_attempts[1].status, "committed");
    store
        .transition("task", State::Building, Update::default())
        .unwrap();
    store
        .transition("task", State::Testing, Update::default())
        .unwrap();
    let repeated_run = Uuid::new_v4().to_string();
    store.db().execute("INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state) VALUES(?1,'engine',?2,?3,'worker-01','repaired-commit','snapshot','image','{}','build.sh','test.sh','finished')",params![repeated_run,project,id]).unwrap();
    let repeated = Request {
        validation_run: repeated_run,
        validation_attempt: 2,
        provider_attempt: 2,
        revision: "repaired-commit".into(),
        ..request
    };
    assert_eq!(
        store.queue_repair("task", &repeated, &config).unwrap(),
        Some("repair_repeated_failure")
    );
    assert_eq!(store.load("task").unwrap().attempts, 2);
}

#[test]
fn task_events_commit_with_state_and_replay_across_registry_reopen() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let registry = Registry::open(Some(&directory), true).unwrap();
    let mut store = registry.into_tasks(session);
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
    configure_claim(&mut store, &Config::default());
    assert!(
        store
            .claim(&plan.tasks[0], &Config::default(), "source")
            .map(|decision| matches!(decision, Decision::Granted(_)))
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
    let first = journal::read(store.db(), session, 0, 100).unwrap();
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
    let mut reopened = registry.into_tasks(session);
    assert_eq!(
        journal::read(reopened.db(), session, cursor, 100)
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
        journal::read(reopened.db(), session, terminal.sequence, 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn interrupted_coordinator_state_and_recovery_event_share_transaction() {
    let fixture = tempfile::tempdir().unwrap();
    let session = Uuid::new_v4();
    let registry = Registry::open(Some(&fixture.path().join("state")), true).unwrap();
    let mut store = registry.into_tasks(session);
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
    configure_claim(&mut store, &Config::default());
    assert!(
        store
            .claim(&plan.tasks[0], &Config::default(), "source")
            .map(|decision| matches!(decision, Decision::Granted(_)))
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
        journal::read(store.db(), session, 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.event_type == "session.recovered")
            .count(),
        1
    );
    assert!(store.reconcile_interrupted(true).unwrap().is_empty());
    assert_eq!(
        journal::read(store.db(), session, 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.event_type == "session.recovered")
            .count(),
        1
    );
}

#[test]
fn provider_ceiling_is_transactional_and_released_at_proposal() {
    use std::sync::{Arc, Barrier};
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let mut config = Config::default();
    config.agents.max_workers = 1;
    let plan: Plan = toml::from_str("[validation]\nbase_image='image'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='first'\nworker='worker-01'\ndescription='fixture'\nacceptance=['pass']\nscope=['first']\n[[tasks]]\nid='second'\nworker='worker-02'\ndescription='fixture'\nacceptance=['pass']\nscope=['second']\n").unwrap();
    let mut store = Registry::open(Some(&directory), true)
        .unwrap()
        .into_tasks(session);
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
    for task in &plan.tasks {
        store
            .transition(&task.id, State::Queued, Update::default())
            .unwrap();
    }
    configure_claim(&mut store, &config);
    let barrier = Arc::new(Barrier::new(2));
    let admitted = std::thread::scope(|scope| {
        let claims: Vec<_> = plan
            .tasks
            .iter()
            .map(|task| {
                let directory = &directory;
                let config = &config;
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    let mut peer = Registry::open(Some(directory), false)
                        .unwrap()
                        .into_tasks(session);
                    barrier.wait();
                    peer.claim(task, config, "source")
                        .map(|decision| matches!(decision, Decision::Granted(_)))
                        .unwrap()
                })
            })
            .collect();
        claims
            .into_iter()
            .map(|claim| claim.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(admitted.iter().filter(|claimed| **claimed).count(), 1);
    let winner = &plan.tasks[usize::from(!admitted[0])];
    let loser = &plan.tasks[usize::from(admitted[0])];
    let paused = store.request_concurrency(&config, 0).unwrap();
    assert_eq!(paused.active_provider_turns, 1);
    assert_eq!(paused.effective_max_workers, 0);
    assert!(
        !store
            .claim(loser, &config, "source")
            .map(|decision| matches!(decision, Decision::Granted(_)))
            .unwrap()
    );
    assert!(!store.load(&winner.id).unwrap().cancel_requested);
    assert_eq!(store.load(&loser.id).unwrap().attempts, 0);
    store
        .transition(&winner.id, State::Applying, Update::default())
        .unwrap();
    store
        .transition(&winner.id, State::Waiting, Update::default())
        .unwrap();
    assert_eq!(
        store
            .report()
            .unwrap()
            .concurrency
            .unwrap()
            .active_provider_turns,
        0
    );
    assert_eq!(
        store.request_concurrency(&config, 2).unwrap_err().code,
        ErrorCode::InvalidArguments
    );
    assert_eq!(
        store
            .request_concurrency(&config, 1)
            .unwrap()
            .effective_max_workers,
        1
    );
    let now = crate::resources::now_ms();
    let mut sample = crate::resources::tests::healthy(now);
    sample.host_cpu_used_percent = Some(99.0);
    let pressured = crate::resources::Report::evaluate(sample, None, &config);
    store
        .db()
        .execute(
            "UPDATE resource_status SET current_json=?1 WHERE engine='fixture'",
            [serde_json::to_string(&pressured).unwrap()],
        )
        .unwrap();
    assert!(
        !store
            .claim(loser, &config, "source")
            .map(|decision| matches!(decision, Decision::Granted(_)))
            .unwrap()
    );
    let limited = store.report().unwrap().concurrency.unwrap();
    assert_eq!(limited.effective_max_workers, 0);
    assert_eq!(limited.reason, "resource_critical");
    assert_eq!(store.load(&loser.id).unwrap().attempts, 0);
    let recovered =
        crate::resources::Report::evaluate(crate::resources::tests::healthy(now), None, &config);
    store
        .db()
        .execute(
            "UPDATE resource_status SET current_json=?1 WHERE engine='fixture'",
            [serde_json::to_string(&recovered).unwrap()],
        )
        .unwrap();
    assert!(
        store
            .claim(loser, &config, "source")
            .map(|decision| matches!(decision, Decision::Granted(_)))
            .unwrap()
    );
    assert_eq!(store.load(&winner.id).unwrap().state, State::Waiting);
    assert_eq!(
        store
            .report()
            .unwrap()
            .concurrency
            .unwrap()
            .active_provider_turns,
        1
    );
}

#[test]
fn concurrency_decisions_coalesce_and_requested_ceiling_survives_reopen() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let mut config = Config::default();
    config.agents.max_workers = 4;
    let plan: Plan = toml::from_str("[validation]\nbase_image='image'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='task'\nworker='worker-01'\ndescription='fixture'\nacceptance=['pass']\nscope=['file']\n").unwrap();
    let mut store = Registry::open(Some(&directory), true)
        .unwrap()
        .into_tasks(session);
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
    let id = session.to_string();
    let now = 10_000;
    concurrency::configure(store.db(), &id, &config, now).unwrap();
    let missing = concurrency::status(store.db(), &id, now).unwrap().unwrap();
    assert_eq!(missing.effective_max_workers, 0);
    assert_eq!(missing.reason, "resource_sample_unavailable");
    let report =
        crate::resources::Report::evaluate(crate::resources::tests::healthy(now), None, &config);
    let raw = serde_json::to_string(&report).unwrap();
    store.db().execute("INSERT INTO resource_status(engine,current_json,published_json,published_at_ms,policy) VALUES('fixture',?1,?1,?2,?3)", params![raw, now as i64, concurrency::resource_policy(&config).unwrap()]).unwrap();
    let healthy = concurrency::publish(store.db(), &id, now).unwrap();
    assert_eq!(healthy.effective_max_workers, 4);
    concurrency::publish(store.db(), &id, now + 500).unwrap();
    let events = journal::read(store.db(), session, 0, 100).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type == "session.concurrency_changed")
            .count(),
        2
    );
    let paused = concurrency::request(store.db(), &id, &config, 0, now + 500).unwrap();
    assert_eq!(paused.reason, "operator_paused");
    drop(store);
    let mut store = Registry::open(Some(&directory), false)
        .unwrap()
        .into_tasks(session);
    assert_eq!(
        store
            .report()
            .unwrap()
            .concurrency
            .unwrap()
            .requested_max_workers,
        0
    );
    let resumed = concurrency::request(store.db(), &id, &config, 3, now + 500).unwrap();
    assert_eq!(resumed.effective_max_workers, 3);
    store.db().execute_batch("CREATE TRIGGER reject_concurrency BEFORE INSERT ON project_events WHEN NEW.event_type='session.concurrency_changed' BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(store.request_concurrency(&config, 0).is_err());
    assert_eq!(
        store
            .report()
            .unwrap()
            .concurrency
            .unwrap()
            .requested_max_workers,
        3
    );
    store
        .db()
        .execute_batch("DROP TRIGGER reject_concurrency")
        .unwrap();
    concurrency::observation_failed(store.db(), &id, now + 500).unwrap();
    let unavailable = concurrency::status(store.db(), &id, now + 500)
        .unwrap()
        .unwrap();
    assert_eq!(unavailable.reason, "resource_observation_unavailable");
    assert_eq!(unavailable.effective_max_workers, 0);
    concurrency::observed(
        store.db(),
        &concurrency::resource_policy(&config).unwrap(),
        now + 500,
    )
    .unwrap();
    assert_eq!(
        concurrency::status(store.db(), &id, now + 500)
            .unwrap()
            .unwrap()
            .effective_max_workers,
        3
    );
    let stale = concurrency::publish(store.db(), &id, now + 10_000).unwrap();
    assert_eq!(stale.effective_max_workers, 0);
    assert_eq!(stale.reason, "resource_sample_stale");
    assert_eq!(stale.resource_sample_age_ms, Some(10_000));
    assert!(!stale.provider_pause_resume);
    assert!(!stale.aggregate_provider_memory_and_pids);
}

fn inference_plan() -> Plan {
    toml::from_str("[validation]\nbase_image='image'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='a'\nworker='worker-01'\ndescription='fixture'\nacceptance=['pass']\nscope=['a']\n[[tasks]]\nid='b'\nworker='worker-02'\ndescription='fixture'\nacceptance=['pass']\nscope=['b']\n").unwrap()
}

fn budget_goal(
    registry: &mut Registry,
    policy: crate::config::inference::BudgetPolicy,
) -> (Uuid, Uuid) {
    let project = Uuid::new_v4();
    registry
        .connection()
        .execute(
            "INSERT INTO projects VALUES(?1,'/fixture/.git')",
            [project.to_string()],
        )
        .unwrap();
    let goal = registry
        .goals()
        .create(
            project,
            crate::orchestration::goals::Definition {
                external_id: None,
                objective: "fixture",
                acceptance: &["pass".into()],
                deadline_unix_seconds: None,
                inference_budget: Some(policy),
            },
        )
        .unwrap();
    (project, goal.id)
}

fn initialize_budget_session(
    store: &mut Store,
    plan: &Plan,
    goal: Option<(Uuid, &str)>,
    provider: &str,
) {
    store
        .initialize(
            Path::new("/fixture/session.json"),
            plan,
            "digest",
            provider,
            None,
            goal.map(|(project, id)| {
                (
                    project,
                    crate::orchestration::goals::BindingRequest {
                        goal: id,
                        supersedes: None,
                    },
                )
            }),
        )
        .unwrap();
    for task in &plan.tasks {
        store
            .transition(&task.id, State::Queued, Update::default())
            .unwrap();
    }
}

fn measured(input: u64, output: u64) -> crate::provider::Usage {
    crate::provider::Usage {
        kind: crate::provider::UsageKind::Measured,
        input_tokens: Some(input),
        output_tokens: Some(output),
        cached_input_tokens: None,
    }
}

#[test]
fn strict_goal_output_reservations_are_atomic_across_sessions() {
    use crate::config::inference::BudgetPolicy;
    use crate::provider::Selection;
    use std::sync::{Arc, Barrier};
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let mut registry = Registry::open(Some(&directory), true).unwrap();
    let (project, goal) = budget_goal(
        &mut registry,
        BudgetPolicy {
            max_output_tokens: Some(5000),
            ..Default::default()
        },
    );
    let goal_id = goal.to_string();
    let sessions = [Uuid::new_v4(), Uuid::new_v4()];
    let mut config = Config::default();
    config.providers.selected = Selection::Anthropic;
    config.agents.max_workers = 4;
    let plan = inference_plan();
    for session in sessions {
        let mut store = Registry::open(Some(&directory), false)
            .unwrap()
            .into_tasks(session);
        initialize_budget_session(&mut store, &plan, Some((project, &goal_id)), "anthropic");
        if session == sessions[0] {
            configure_claim(&mut store, &config);
        } else {
            store.configure_concurrency(&config).unwrap();
        }
    }
    let barrier = Arc::new(Barrier::new(2));
    let grants = std::thread::scope(|scope| {
        let claims: Vec<_> = sessions
            .iter()
            .map(|session| {
                let directory = &directory;
                let config = &config;
                let task = &plan.tasks[0];
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    let mut peer = Registry::open(Some(directory), false)
                        .unwrap()
                        .into_tasks(*session);
                    barrier.wait();
                    let Decision::Granted(permit) = peer.claim(task, config, "source").unwrap()
                    else {
                        panic!("expected admission")
                    };
                    permit.assigned_output_token_limit.unwrap()
                })
            })
            .collect();
        claims
            .into_iter()
            .map(|claim| claim.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(grants.iter().sum::<u32>(), 5000);
    let reserved = registry.goals().budget(goal).unwrap();
    assert_eq!(reserved.reserved_output_tokens, 5000);
    assert_eq!(reserved.remaining_output_tokens, Some(0));
    let mut first = Registry::open(Some(&directory), false)
        .unwrap()
        .into_tasks(sessions[0]);
    let mut second = Registry::open(Some(&directory), false)
        .unwrap()
        .into_tasks(sessions[1]);
    assert!(matches!(
        first.claim(&plan.tasks[1], &config, "source").unwrap(),
        Decision::Deferred(_)
    ));
    first.dispatch_inference("a", 1).unwrap();
    first
        .settle_inference("a", 1, &measured(50, 100), "completed")
        .unwrap();
    first
        .transition("a", State::Applying, Update::default())
        .unwrap();
    let available = registry.goals().budget(goal).unwrap();
    assert_eq!(
        available.remaining_output_tokens,
        Some(u64::from(grants[0]) - 100)
    );
    let Decision::Granted(permit) = first.claim(&plan.tasks[1], &config, "source").unwrap() else {
        panic!("released reservation should admit another turn")
    };
    assert_eq!(permit.assigned_output_token_limit, Some(grants[0] - 100));
    second.dispatch_inference("a", 1).unwrap();
    second
        .settle_inference("a", 1, &crate::provider::Usage::default(), "timeout")
        .unwrap();
    second
        .transition("a", State::Failed, Update::default())
        .unwrap();
    assert!(matches!(
        second.claim(&plan.tasks[1], &config, "source").unwrap(),
        Decision::Denied("inference_accounting_unavailable")
    ));
    assert_eq!(second.load("b").unwrap().attempts, 0);
    // A reservation that never reached dispatch is released on recovery.
    first.reconcile_interrupted(true).unwrap();
    let report = registry.goals().budget(goal).unwrap();
    assert_eq!(report.reserved_output_tokens, 0);
    assert_eq!(report.accounted_output_tokens, 100 + u64::from(grants[1]));
    assert_eq!(report.usage.measured_turns, 1);
    assert_eq!(report.usage.unavailable_turns, 1);
    assert_eq!(report.usage.not_dispatched_turns, 1);
    assert!(report.usage.total_tokens().is_none());
}

#[test]
fn strict_unsupported_budgets_and_deadlines_deny_without_dispatch() {
    use crate::config::inference::BudgetPolicy;
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let mut store = Registry::open(Some(&directory), true)
        .unwrap()
        .into_tasks(session);
    let config = Config::default();
    let mut plan = inference_plan();
    plan.tasks[0].inference_budget = Some(BudgetPolicy {
        max_total_tokens: Some(1000),
        ..Default::default()
    });
    plan.tasks[1].inference_budget = Some(BudgetPolicy {
        deadline_unix_seconds: Some(0),
        ..Default::default()
    });
    initialize_budget_session(&mut store, &plan, None, "codex");
    configure_claim(&mut store, &config);
    assert!(matches!(
        store.claim(&plan.tasks[0], &config, "source").unwrap(),
        Decision::Denied("inference_enforcement_unavailable")
    ));
    store.request_concurrency(&config, 0).unwrap();
    assert!(
        store
            .check_inference_denial(&plan.tasks[1], &config)
            .unwrap()
    );
    let report = store.report().unwrap();
    assert_eq!(report.inference.attempts, 0);
    assert!(
        report
            .tasks
            .iter()
            .all(|task| task.state == State::Failed && task.attempts == 0)
    );
    assert!(
        journal::read(store.db(), session, 0, 100)
            .unwrap()
            .iter()
            .any(|event| event.event_type == "inference.budget"
                && event
                    .reason
                    .as_ref()
                    .is_some_and(|reason| reason.code == "inference_enforcement_unavailable"))
    );
}

#[test]
fn best_effort_total_budget_preserves_unknown_charges_and_repair_caps() {
    use crate::config::inference::{BudgetMode, BudgetPolicy};
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("state");
    let session = Uuid::new_v4();
    let mut store = Registry::open(Some(&directory), true)
        .unwrap()
        .into_tasks(session);
    let mut config = Config::default();
    config.agents.repair_enabled = true;
    let mut plan = inference_plan();
    plan.inference_budget = Some(BudgetPolicy {
        mode: BudgetMode::BestEffort,
        max_total_tokens: Some(1000),
        max_repair_attempts: Some(0),
        ..Default::default()
    });
    initialize_budget_session(&mut store, &plan, None, "codex");
    configure_claim(&mut store, &config);
    let id = session.to_string();
    assert!(matches!(
        inference::decide(store.db(), &id, "a", &config, true, 1, (0, 0)).unwrap(),
        Decision::Denied("inference_repair_budget_exhausted")
    ));
    let Decision::Granted(first) = store.claim(&plan.tasks[0], &config, "source").unwrap() else {
        panic!("first admission")
    };
    assert_eq!(first.reserved_total_tokens, Some(1000));
    assert!(matches!(
        store.claim(&plan.tasks[1], &config, "source").unwrap(),
        Decision::Deferred(_)
    ));
    store.dispatch_inference("a", 1).unwrap();
    store
        .settle_inference("a", 1, &measured(200, 100), "completed")
        .unwrap();
    store
        .transition("a", State::Applying, Update::default())
        .unwrap();
    let Decision::Granted(second) = store.claim(&plan.tasks[1], &config, "source").unwrap() else {
        panic!("second admission")
    };
    assert_eq!(second.reserved_total_tokens, Some(700));
    store.dispatch_inference("b", 1).unwrap();
    store
        .settle_inference("b", 1, &crate::provider::Usage::default(), "cancelled")
        .unwrap();
    store
        .transition("b", State::Cancelled, Update::default())
        .unwrap();
    let view = store.report().unwrap().inference;
    assert_eq!(view.accounted_total_tokens, 1000);
    assert_eq!(view.remaining_total_tokens, Some(0));
    assert_eq!(view.usage.measured_input_tokens, Some(200));
    assert_eq!(view.usage.measured_output_tokens, Some(100));
    assert_eq!(view.usage.total_tokens(), None);
    assert_eq!(view.usage.unavailable_turns, 1);
    assert!(
        journal::read(store.db(), session, 0, 100)
            .unwrap()
            .iter()
            .any(|event| event.event_type == "inference.budget"
                && event
                    .reason
                    .as_ref()
                    .is_some_and(|reason| reason.code == "inference_token_budget_exhausted"))
    );
}
