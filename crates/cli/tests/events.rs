use rusqlite::{Connection, params};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    process::Child,
    sync::mpsc,
    time::Duration,
};

fn output(command: &mut Command, expected: i32) -> Output {
    let result = command.output().unwrap();
    assert_eq!(
        result.status.code(),
        Some(expected),
        "{command:?}\n{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    result
}
fn json(command: &mut Command, expected: i32) -> Value {
    serde_json::from_slice(&output(command, expected).stdout).unwrap()
}
fn git(repo: &Path, args: &[&str]) {
    output(
        Command::new("git")
            .current_dir(repo)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args),
        0,
    );
}
fn lines(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

struct Fixture {
    _temporary: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    policy: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(root.join("coordination-home")).unwrap();
        git(&repo, &["init", "-qb", "main"]);
        for (path, content) in [
            ("first.txt", "base\n"),
            ("after.txt", "base\n"),
            ("build.sh", "set -eu\nprintf 'build fixture\\n'\n"),
            ("test.sh", "set -eu\nprintf 'test fixture\\n'\n"),
        ] {
            fs::write(repo.join(path), content).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "seed"]);
        let policy = root.join("policy.toml");
        Self {
            _temporary: temporary,
            root,
            repo,
            policy,
        }
    }
    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentflow"));
        command
            .current_dir(&self.repo)
            .env("HOME", self.root.join("coordination-home"))
            .args(["--config"])
            .arg(&self.policy)
            .arg("--json");
        command
    }
}

#[test]
fn watch_replays_and_wait_reports_action_required_without_inference() {
    let fixture = Fixture::new();
    fs::write(&fixture.policy, "[docker]\nenabled=false\n").unwrap();
    let session = json(fixture.cli().args(["worktree", "create"]), 0);
    let id = session["session_id"].as_str().unwrap();
    let manifest = session["manifest"].as_str().unwrap();
    let plan = fixture.root.join("plan.toml");
    fs::write(&plan,format!("[validation]\nbase_image='sha256:{}'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='first'\nworker='worker-01'\ndescription='Fixture'\nacceptance=['Pass']\nscope=['first.txt']\n","a".repeat(64))).unwrap();
    let timeout = json(
        fixture
            .cli()
            .args(["session", "wait", "--id", id, "--timeout-seconds", "0"]),
        75,
    );
    assert_eq!(timeout["status"], "timeout");
    assert_eq!(timeout["next_cursor"], 0);
    let mut follower = ChildGuard::start(
        fixture
            .cli()
            .args(["session", "watch", "--id", id, "--follow", "--jsonl"]),
    );
    let mut stream = BufReader::new(follower.take_stdout());
    let denied = output(
        fixture
            .cli()
            .args(["orchestrate", "--manifest", manifest, "--plan"])
            .arg(&plan)
            .args(["--allow-remote-inference", "--wait"]),
        1,
    );
    let error: Value = serde_json::from_slice(&denied.stderr).unwrap();
    assert_eq!(error["error"]["code"], "docker_unavailable");
    let mut observed = Vec::new();
    loop {
        let mut line = String::new();
        assert!(
            stream.read_line(&mut line).unwrap() > 0,
            "watch ended before action event"
        );
        let event: Value = serde_json::from_str(&line).unwrap();
        let action = event["event_type"] == "session.action_required";
        observed.push(event);
        if action {
            break;
        }
    }
    follower.interrupt();
    assert_eq!(follower.finish().status.code(), Some(130));
    let event = observed.last().unwrap();
    assert_eq!(
        event["reason"]["code"],
        "validation_environment_unavailable"
    );
    assert_eq!(event["session_id"], id);
    assert!(
        observed
            .windows(2)
            .all(|pair| pair[0]["sequence"].as_u64() < pair[1]["sequence"].as_u64())
    );
    let wait = json(
        fixture.cli().args([
            "session",
            "wait",
            "--id",
            id,
            "--until",
            "action-required",
            "--timeout-seconds",
            "0",
        ]),
        0,
    );
    assert_eq!(wait["event"], *event);
    assert!(wait["session_exit_code"].is_null());
    let after = observed[0]["sequence"].as_u64().unwrap().to_string();
    let replay = lines(
        &output(
            fixture
                .cli()
                .args(["session", "watch", "--id", id, "--after", &after, "--jsonl"]),
            0,
        )
        .stdout,
    );
    assert_eq!(replay, observed[1..]);
    let state = json(fixture.cli().args(["session", "status", "--id", id]), 0);
    assert_eq!(state["tasks"][0]["state"], "created");
    assert_eq!(state["tasks"][0]["attempts"], 0);
    assert_eq!(state["tasks"][0]["cancel_requested"], false);
    let terminal = json(
        fixture
            .cli()
            .args(["session", "wait", "--id", id, "--timeout-seconds", "0"]),
        75,
    );
    assert_eq!(terminal["status"], "timeout");
    fs::write(
        &fixture.policy,
        "[docker]\nenabled=false\n[resources]\ncpu_budget_millis=50\n",
    )
    .unwrap();
    let deferred = json(
        fixture
            .cli()
            .args(["orchestrate", "--manifest", manifest, "--plan"])
            .arg(&plan)
            .args(["--allow-remote-inference", "--wait"]),
        75,
    );
    assert_eq!(deferred["tasks"][0]["attempts"], 0);
    let cursor = event["sequence"].as_u64().unwrap().to_string();
    let blocked = json(
        fixture.cli().args([
            "session",
            "wait",
            "--id",
            id,
            "--until",
            "action-required",
            "--after",
            &cursor,
            "--timeout-seconds",
            "0",
        ]),
        0,
    );
    assert_eq!(
        blocked["event"]["reason"]["code"],
        "configured_budget_insufficient"
    );
}

#[test]
fn goal_binding_replays_and_replanning_preserves_previous_sessions() {
    let fixture = Fixture::new();
    fs::write(
        &fixture.policy,
        "[docker]\nenabled=false\n[resources]\ncpu_budget_millis=50\n",
    )
    .unwrap();
    let goal = json(
        fixture.cli().args([
            "goal",
            "create",
            "--external-id",
            "host:goal-fixture",
            "--objective",
            "Verify two revisions",
            "--acceptance",
            "First passes",
            "--acceptance",
            "Second passes",
            "--deadline-unix-seconds",
            "2000000000",
        ]),
        0,
    );
    let goal_id = goal["id"].as_str().unwrap();
    let other = json(
        fixture.cli().args([
            "goal",
            "create",
            "--objective",
            "Other",
            "--acceptance",
            "Pass",
        ]),
        0,
    );
    let other_id = other["id"].as_str().unwrap();
    let foreign = Fixture::new();
    fs::write(&foreign.policy, "[docker]\nenabled=false\n").unwrap();
    json(foreign.cli().args(["init"]), 0);
    output(foreign.cli().args(["goal", "status", "--id", goal_id]), 2);
    let session = json(fixture.cli().args(["worktree", "create"]), 0);
    let id = session["session_id"].as_str().unwrap();
    let manifest = session["manifest"].as_str().unwrap();
    let plan = fixture.root.join("goal-plan.toml");
    let plan_text = format!(
        "[validation]\nbase_image='sha256:{}'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='first'\nworker='worker-01'\ndescription='Fixture'\nacceptance=['Pass']\nscope=['first.txt']\n",
        "a".repeat(64)
    );
    fs::write(&plan, &plan_text).unwrap();
    let orchestrate = |manifest: &str, goal: &str| {
        let mut cli = fixture.cli();
        cli.args(["orchestrate", "--manifest", manifest, "--plan"])
            .arg(&plan)
            .args(["--allow-remote-inference", "--wait", "--goal", goal]);
        cli
    };
    let started = json(&mut orchestrate(manifest, "host:goal-fixture"), 75);
    assert_eq!(started["goal_id"], goal_id);
    output(&mut orchestrate(manifest, other_id), 2);
    fs::write(
        &plan,
        plan_text.replace("description='Fixture'", "description='Rewritten'"),
    )
    .unwrap();
    output(&mut orchestrate(manifest, goal_id), 1);
    fs::write(&plan, &plan_text).unwrap();
    let replay = lines(
        &output(
            fixture
                .cli()
                .args(["session", "watch", "--id", id, "--jsonl"]),
            0,
        )
        .stdout,
    );
    assert!(replay.iter().any(|event|event["event_type"]=="goal.session_bound" && event["goal_id"]==goal_id));
    assert!(!replay.iter().any(|event| event["goal_id"] == other_id));
    let incomplete = json(
        fixture.cli().args([
            "goal", "complete", "--id", goal_id, "--accept", "1", "--accept", "2",
        ]),
        1,
    );
    assert_eq!(incomplete["goal"]["status"], "active");
    assert_eq!(incomplete["criteria"][0]["confirmed"], false);
    let replacement = json(fixture.cli().args(["worktree", "create"]), 0);
    let replacement_manifest = replacement["manifest"].as_str().unwrap();
    output(
        orchestrate(replacement_manifest, goal_id).args(["--supersedes", id]),
        2,
    );
    json(fixture.cli().args(["session", "cancel", "--id", id]), 0);
    let cancelled = json(&mut orchestrate(manifest, goal_id), 130);
    assert_eq!(cancelled["tasks"][0]["state"], "cancelled");
    let new = json(
        orchestrate(replacement_manifest, goal_id).args(["--supersedes", id]),
        75,
    );
    assert_eq!(new["goal_id"], goal_id);
    let report = json(fixture.cli().args(["goal", "report", "--id", goal_id]), 0);
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let historical = sessions
        .iter()
        .find(|row| row["binding"]["session_id"] == id)
        .unwrap();
    assert_eq!(
        historical["binding"]["superseded_by"],
        replacement["session_id"]
    );
    assert_eq!(
        historical["report"]["tasks"][0]["task"]["state"],
        "cancelled"
    );
    assert!(
        historical["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["reason"] == "configured_budget_insufficient")
    );
    assert_eq!(report["provider_attempts"], 0);
    assert!(report["inference_tokens"].is_null());
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn start(command: &mut Command) -> Self {
        Self(Some(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }
    fn finish(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
    fn interrupt(&self) {
        if let Some(child) = &self.0 {
            let _ = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .output();
        }
    }
    fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.0.as_mut().unwrap().stdout.take().unwrap()
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.interrupt();
        if let Some(mut child) = self.0.take() {
            let id = child.id().to_string();
            let (send, receive) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let _ = send.send(child.wait());
            });
            if receive.recv_timeout(Duration::from_secs(10)).is_err() {
                let _ = Command::new("kill").args(["-TERM", &id]).output();
            }
            waiter.join().unwrap();
        }
    }
}

fn provider_fixture(path: &Path, calls: &Path, gate: Option<&Path>) {
    let calls = calls.to_str().unwrap().replace('\'', "'\"'\"'");
    let mut script = String::from(
        r#"#!/bin/sh
set -eu
case "$1" in
--version) printf '%s\n' 'codex-cli 0.177.4'; exit ;;
exec) printf '%s\n' '--json --ephemeral --output-schema --skip-git-repo-check'; exit ;;
sandbox) if [ "$2" = --help ]; then printf '%s\n' '--permission-profile --include-managed-config'; fi; exit ;;
mcp) printf '%s\n' '[]'; exit ;;
--strict-config) ;;
*) exit 88 ;;
esac
input=$(/bin/cat)
case "$input" in
"#,
    );
    for (task, file) in [("first", "first.txt"), ("after", "after.txt")] {
        script.push_str(&format!(
            "*'\"id\":\"{task}\"'*)\nprintf '%s\\n' '{task}' >> '{calls}'\n"
        ));
        if task == "first"
            && let Some(gate) = gate
        {
            let gate = gate.to_str().unwrap().replace('\'', "'\"'\"'");
            script.push_str(&format!("printf 'ready\\n' > '{gate}/provider-ready'\ncat '{gate}/provider-release' >/dev/null\n"));
        }
        for event in [
            serde_json::json!({"type":"thread.started","thread_id":"d7cf705a-eaa0-4ccf-93a5-2c171f81f410"}),
            serde_json::json!({"type":"turn.started"}),
            serde_json::json!({"type":"item.completed","item":{"type":"agent_message","text":serde_json::json!({"edits":[{"path":file,"content":"implemented\n"}]}).to_string()}}),
            serde_json::json!({"type":"turn.completed"}),
        ] {
            script.push_str(&format!("printf '%s\\n' '{event}'\n"));
        }
        script.push_str(";;\n");
    }
    script.push_str("*) exit 89 ;;\nesac\n");
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
#[ignore = "requires local Docker with preloaded AGENTFLOW_LIVE_BASE; provider is a deterministic local fixture"]
fn supervised_capacity_wait_replays_events_and_requires_no_extra_inference() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let fixture = Fixture::new();
    let auth = fixture.root.join("auth.json");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&auth)
        .unwrap()
        .write_all(b"{}")
        .unwrap();
    fs::write(&fixture.policy,format!("[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=10\n[agents]\nmax_workers=1\nmax_attempts=2\ntimeout_seconds=20\n[providers]\ncodex_auth_file={}\n",serde_json::to_string(&auth).unwrap())).unwrap();
    let bin = fixture.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let calls = fixture.root.join("provider-calls");
    provider_fixture(&bin.join("codex"), &calls, None);
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let cli = || {
        let mut command = fixture.cli();
        command.env("PATH", &path);
        command
    };
    let session = json(cli().args(["worktree", "create", "--count", "2"]), 0);
    let id = session["session_id"].as_str().unwrap();
    let manifest = session["manifest"].as_str().unwrap();
    let state = fixture.repo.join(".agentflow");
    let plan = fixture.root.join("plan.toml");
    fs::write(&plan,format!("[validation]\nbase_image='{base}'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='first'\nworker='worker-01'\ndescription='First'\nacceptance=['Pass']\nscope=['first.txt']\n[[tasks]]\nid='after'\nworker='worker-02'\ndescription='After'\nacceptance=['Pass']\nscope=['after.txt']\ndepends_on=['first']\nrequires_source=['first']\n")).unwrap();
    // Inject an occupied provider slot in the disposable project registry.
    let blocker = uuid::Uuid::new_v4().to_string();
    let db = Connection::open(state.join("registry.sqlite3")).unwrap();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,'fixture','fixture','codex')",[&blocker]).unwrap();
    db.execute("INSERT INTO orchestration_tasks(session,id,worker,priority,state,agent_limit) VALUES(?1,'capacity-holder','worker-01',100,'running',1)",[&blocker]).unwrap();
    drop(db);
    let mut follower =
        ChildGuard::start(cli().args(["session", "watch", "--id", id, "--follow", "--jsonl"]));
    let reader = BufReader::new(follower.take_stdout());
    let (sender, receiver) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        for line in reader.lines() {
            let Ok(line) = line else {
                break;
            };
            let event: Value = serde_json::from_str(&line).unwrap();
            if sender.send(event).is_err() {
                break;
            }
        }
    });
    let waiter = ChildGuard::start(cli().args([
        "session",
        "wait",
        "--id",
        id,
        "--until",
        "action-required",
        "--timeout-seconds",
        "60",
    ]));
    let orchestrate = || {
        let mut command = cli();
        command
            .args(["orchestrate", "--manifest", manifest, "--plan"])
            .arg(&plan)
            .args(["--allow-remote-inference", "--wait"]);
        command
    };
    let supervisor = ChildGuard::start(&mut orchestrate());
    let mut events = Vec::new();
    loop {
        let event = receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("deferred task event");
        let deferred = event["event_type"] == "task.deferred" && event["task_id"] == "first";
        events.push(event);
        if deferred {
            break;
        }
    }
    assert!(!calls.exists());
    let timeout = json(
        cli().args(["session", "wait", "--id", id, "--timeout-seconds", "0"]),
        75,
    );
    assert_eq!(timeout["status"], "timeout");
    // Phase 12 observes capacity before the first scheduling decision.
    assert!(
        events
            .iter()
            .any(|event| event["event_type"] == "resource.pressure")
    );
    assert!(!calls.exists());
    let db = Connection::open(state.join("registry.sqlite3")).unwrap();
    db.execute(
        "UPDATE orchestration_tasks SET state='passed' WHERE session=?1 AND id='capacity-holder'",
        params![blocker],
    )
    .unwrap();
    drop(db);
    loop {
        let event = receiver
            .recv_timeout(Duration::from_secs(45))
            .expect("validation/action-required event");
        let action =
            event["event_type"] == "session.action_required" && event["task_id"] == "after";
        events.push(event);
        if action {
            break;
        }
    }
    assert_eq!(fs::read_to_string(&calls).unwrap(), "first\n");
    let result = supervisor.finish();
    assert_eq!(
        result.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let first = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == "first")
        .unwrap();
    assert_eq!(first["state"], "passed");
    assert_eq!(first["attempts"], 1);
    let after = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == "after")
        .unwrap();
    assert_eq!(after["state"], "queued");
    assert_eq!(after["attempts"], 0);
    let waiting = waiter.finish();
    assert_eq!(waiting.status.code(), Some(0));
    let waiting: Value = serde_json::from_slice(&waiting.stdout).unwrap();
    assert_eq!(
        waiting["event"]["reason"]["code"],
        "source_prerequisite_missing"
    );
    assert_eq!(
        waiting["event"]["sequence"],
        events.last().unwrap()["sequence"]
    );
    eprintln!(
        "Phase 9 fixture: action delivery latency {} ms; 0 status polls; 1 provider invocation before intervention",
        waiting["event_latency_ms"]
    );
    assert!(
        events
            .iter()
            .any(|event| event["event_type"] == "validation.completed"
                && event["task_id"] == "first")
    );
    assert!(
        events
            .iter()
            .any(|event| event["event_type"] == "evidence.availability"
                && event["task_id"] == "first"
                && event["payload"]["kind"] == "manifest")
    );
    let cursor = events[0]["sequence"].as_u64().unwrap().to_string();
    let replay = lines(
        &output(
            cli().args([
                "session", "watch", "--id", id, "--after", &cursor, "--jsonl",
            ]),
            0,
        )
        .stdout,
    );
    assert_eq!(replay, events[1..]);
    follower.interrupt();
    assert_eq!(follower.finish().status.code(), Some(130));
    reader.join().unwrap();
    let durable = json(cli().args(["session", "report", "--id", id]), 0);
    assert_eq!(durable["runs"].as_array().unwrap().len(), 1);
    assert!(durable["runs"][0]["manifest"].is_object());
    assert_eq!(fs::read_to_string(&calls).unwrap(), "first\n");
    let worker = Path::new(session["worktrees"][1]["path"].as_str().unwrap());
    git(
        worker,
        &[
            "merge",
            "--ff-only",
            first["result_commit"].as_str().unwrap(),
        ],
    );
    let completed = json(&mut orchestrate(), 0);
    assert!(
        completed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["state"] == "passed")
    );
    assert_eq!(fs::read_to_string(&calls).unwrap(), "first\nafter\n");
    let terminal = json(
        cli().args([
            "session",
            "wait",
            "--id",
            id,
            "--until",
            "terminal",
            "--timeout-seconds",
            "0",
        ]),
        0,
    );
    assert_eq!(terminal["event"]["event_type"], "session.completed");
    assert_eq!(terminal["session_exit_code"], 0);
}

#[test]
#[ignore = "requires local Docker with preloaded AGENTFLOW_LIVE_BASE and a deterministic gated provider fixture"]
fn operator_ceiling_drains_provider_and_reopens_while_docker_is_busy() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let fixture = Fixture::new();
    let auth = fixture.root.join("auth.json");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&auth)
        .unwrap()
        .write_all(b"{}")
        .unwrap();
    fs::write(&fixture.policy, format!(
        "[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=60\n[resources]\nmax_workloads=1\nmonitor_interval_seconds=1\ncooldown_seconds=3\n[agents]\nmax_workers=1\nmax_attempts=1\ntimeout_seconds=60\nadaptive_concurrency=true\n[providers]\ncodex_auth_file={}\n",
        serde_json::to_string(&auth).unwrap()
    )).unwrap();
    // Only the highest-priority worker's build waits at the FIFO gate.
    // The first provider is held independently by a host FIFO.
    fs::write(fixture.repo.join("build.sh"), "set -eu\nif grep -q implemented first.txt; then\n  mkfifo /tmp/agentflow-build-ready 2>/dev/null || test -p /tmp/agentflow-build-ready\n  mkfifo /tmp/agentflow-build-release 2>/dev/null || test -p /tmp/agentflow-build-release\n  printf 'ready\\n' > /tmp/agentflow-build-ready\n  cat /tmp/agentflow-build-release >/dev/null\nfi\nprintf 'build passed\\n'\n").unwrap();
    git(&fixture.repo, &["add", "build.sh"]);
    git(&fixture.repo, &["commit", "-qm", "gate first validation"]);
    let bin = fixture.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let calls = fixture.root.join("provider-calls");
    for name in ["provider-ready", "provider-release"] {
        output(Command::new("mkfifo").arg(fixture.root.join(name)), 0);
    }
    provider_fixture(&bin.join("codex"), &calls, Some(&fixture.root));
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    let cli = || {
        let mut command = fixture.cli();
        command.env("PATH", &path);
        command
    };
    let session = json(cli().args(["worktree", "create", "--count", "2"]), 0);
    let id = session["session_id"].as_str().unwrap();
    let manifest = session["manifest"].as_str().unwrap();
    let plan = fixture.root.join("plan.toml");
    // Deliberately list the lower-priority task first.
    fs::write(&plan, format!("[validation]\nbase_image='{base}'\nbuild_script='build.sh'\ntest_script='test.sh'\n[[tasks]]\nid='after'\nworker='worker-02'\ndescription='Second'\nacceptance=['Pass']\nscope=['after.txt']\npriority=10\n[[tasks]]\nid='first'\nworker='worker-01'\ndescription='First'\nacceptance=['Pass']\nscope=['first.txt']\npriority=100\n")).unwrap();
    let ready_path = fixture.root.join("provider-ready");
    let (ready_sender, ready_receiver) = mpsc::channel();
    let provider_ready = std::thread::spawn(move || {
        let ready = fs::read_to_string(ready_path).unwrap();
        let _ = ready_sender.send(ready);
    });
    let mut follower =
        ChildGuard::start(cli().args(["session", "watch", "--id", id, "--follow", "--jsonl"]));
    let stream = BufReader::new(follower.take_stdout());
    let (sender, receiver) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        for line in stream.lines() {
            let Ok(line) = line else {
                break;
            };
            if sender.send(serde_json::from_str(&line).unwrap()).is_err() {
                break;
            }
        }
    });
    let supervisor = ChildGuard::start(
        cli()
            .args(["orchestrate", "--manifest", manifest, "--plan"])
            .arg(&plan)
            .args(["--allow-remote-inference", "--wait"]),
    );
    assert_eq!(
        ready_receiver
            .recv_timeout(Duration::from_secs(35))
            .unwrap(),
        "ready\n"
    );
    provider_ready.join().unwrap();
    assert_eq!(fs::read_to_string(&calls).unwrap(), "first\n");
    let pause = json(
        cli().args(["session", "concurrency", "--id", id, "--max-workers", "0"]),
        0,
    );
    assert_eq!(pause["effective_max_workers"], 0);
    assert_eq!(pause["requested_max_workers"], 0);
    assert_eq!(pause["configured_max_workers"], 1);
    assert_eq!(pause["active_provider_turns"], 1);
    assert_eq!(pause["reason"], "operator_paused");
    assert!(pause["resource_sample_age_ms"].is_number());
    assert_eq!(pause["provider_pause_resume"], false);
    assert_eq!(pause["aggregate_provider_memory_and_pids"], false);
    let invalid = output(
        cli().args(["session", "concurrency", "--id", id, "--max-workers", "2"]),
        2,
    );
    let invalid: Value = serde_json::from_slice(&invalid.stderr).unwrap();
    assert_eq!(invalid["error"]["code"], "invalid_arguments");

    let mut events = Command::new("docker")
        .args([
            "events",
            "--since",
            "0",
            "--filter",
            "type=container",
            "--filter",
            "event=start",
            "--filter",
            &format!("label=io.agentflow.session={id}"),
            "--filter",
            "label=io.agentflow.agent=worker-01",
            "--filter",
            "label=io.agentflow.role=build",
            "--format",
            "{{.Actor.ID}}",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stream = events.stdout.take().unwrap();
    let (start_sender, start_receiver) = mpsc::channel();
    let docker_reader = std::thread::spawn(move || {
        let mut line = String::new();
        if BufReader::new(stream).read_line(&mut line).is_ok() && !line.trim().is_empty() {
            let _ = start_sender.send(line.trim().to_owned());
        }
    });
    fs::write(fixture.root.join("provider-release"), b"go\n").unwrap();
    let container = start_receiver.recv_timeout(Duration::from_secs(30));
    let _ = events.kill();
    let _ = events.wait();
    docker_reader.join().unwrap();
    let container = container.expect("first verified Docker build started");
    let ready = output(Command::new("docker").args([
        "exec", &container, "sh", "-c",
        "set -eu; mkfifo /tmp/agentflow-build-ready 2>/dev/null || test -p /tmp/agentflow-build-ready; cat /tmp/agentflow-build-ready",
    ]), 0);
    assert_eq!(ready.stdout, b"ready\n");
    let paused = json(cli().args(["session", "status", "--id", id]), 0);
    assert_eq!(paused["concurrency"]["active_provider_turns"], 0);
    assert_eq!(paused["concurrency"]["active_docker_workloads"], 1);
    assert_eq!(paused["concurrency"]["effective_max_workers"], 0);
    let pending = paused["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == "after")
        .unwrap();
    assert_eq!(pending["attempts"], 0);
    assert_eq!(fs::read_to_string(&calls).unwrap(), "first\n");
    let restored = json(
        cli().args(["session", "concurrency", "--id", id, "--max-workers", "1"]),
        0,
    );
    assert_eq!(restored["effective_max_workers"], 1);
    assert_eq!(restored["active_docker_workloads"], 1);
    let mut replay = Vec::new();
    loop {
        let event = receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("second provider transition while first build is held");
        let applied = event["event_type"] == "task.transition"
            && event["task_id"] == "after"
            && event["payload"]["state"] == "applying";
        replay.push(event);
        if applied {
            break;
        }
    }
    // The second turn completed while the first Docker reservation remained held.
    assert_eq!(fs::read_to_string(&calls).unwrap(), "first\nafter\n");
    let concurrent = json(cli().args(["status"]), 0);
    assert_eq!(concurrent["reserved"]["workloads"], 1);
    output(
        Command::new("docker").args([
            "exec",
            &container,
            "sh",
            "-c",
            "printf 'go\\n' > /tmp/agentflow-build-release",
        ]),
        0,
    );
    let result = supervisor.finish();
    assert_eq!(
        result.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(
        result["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["state"] == "passed" && task["attempts"] == 1)
    );
    assert_eq!(result["concurrency"]["active_provider_turns"], 0);
    assert_eq!(result["concurrency"]["active_docker_workloads"], 0);
    assert!(
        replay
            .iter()
            .any(|event| event["event_type"] == "session.concurrency_changed"
                && event["payload"]["reason"] == "operator_paused")
    );
    assert!(replay.iter().any(|event| {
        event["event_type"] == "session.concurrency_changed"
            && event["payload"]["requested_max_workers"] == 1
            && event["sequence"].as_u64().unwrap()
                > replay
                    .iter()
                    .find(|event| event["payload"]["reason"] == "operator_paused")
                    .unwrap()["sequence"]
                    .as_u64()
                    .unwrap()
    }));
    follower.interrupt();
    assert_eq!(follower.finish().status.code(), Some(130));
    reader.join().unwrap();
}
