use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusqlite::Connection;
use serde_json::{Value, json};

fn command(cmd: &mut Command, code: i32) -> Output {
    let output = cmd.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{cmd:?}\nstdout {}\nstderr {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json_output(cmd: &mut Command, code: i32) -> Value {
    serde_json::from_slice(&command(cmd, code).stdout).unwrap()
}

#[test]
fn orchestration_requires_explicit_remote_authorization() {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_agentflow"));
    let denied = command(
        cli.args([
            "--json",
            "orchestrate",
            "--plan",
            "unused",
            "--manifest",
            "unused",
        ]),
        2,
    );
    let error: Value = serde_json::from_slice(&denied.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_arguments");
}

#[test]
#[ignore = "requires local Docker and AGENTFLOW_LIVE_BASE; the Codex process is a local fixture"]
fn orchestration_records_retry_scope_dependencies_and_real_container_validation() {
    let base =
        std::env::var("AGENTFLOW_LIVE_BASE").expect("A preloaded Linux image ID is required");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = root.join("primary");
    let state = repo.join(".agentflow");
    let home = root.join("home");
    let bin = root.join("bin");
    for path in [&repo, &home, &bin] {
        fs::create_dir(path).unwrap();
    }
    let auth = root.join("fixture-auth.json");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&auth)
        .unwrap()
        .write_all(b"{}")
        .unwrap();

    let policy = root.join("policy.toml");
    fs::write(&policy, format!(
        "[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=12\n[providers]\ncodex_auth_file={}\n[agents]\nmax_workers=2\nmax_attempts=2\ntimeout_seconds=20\n[resources]\nmax_workloads=1\n",
        serde_json::to_string(&auth).unwrap()
    )).unwrap();
    let mut prefix = vec![bin.clone()];
    prefix.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(prefix).unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentflow"));
        cmd.current_dir(&repo)
            .env("PATH", &path)
            .env("HOME", &home)
            .env("AGENTFLOW_AMBIENT_SECRET", "fixture-only");
        if std::env::var_os("DOCKER_CONFIG").is_none()
            && let Some(user_home) = std::env::var_os("HOME")
        {
            cmd.env("DOCKER_CONFIG", PathBuf::from(user_home).join(".docker"));
        }
        cmd.arg("--config").arg(&policy).arg("--json");
        cmd
    };

    let plan = root.join("plan.toml");
    let mut plan_text = format!(
        "[validation]\nbase_image='{base}'\nbuild_script='build.sh'\ntest_script='test.sh'\n"
    );
    let definitions = [
        ("first", "worker-01", "first.txt", "", 95),
        ("second", "worker-02", "second.txt", "", 90),
        ("after", "worker-03", "after.txt", "'first','second'", 80),
        ("outside", "worker-04", "outside.txt", "", 10),
        ("blocked", "worker-05", "blocked.txt", "'outside'", 0),
        ("cancel-me", "worker-06", "cancelled.txt", "", 15),
        ("exhausted", "worker-07", "exhausted.txt", "", 20),
        (
            "blocked-by-retries",
            "worker-08",
            "unstarted.txt",
            "'exhausted'",
            0,
        ),
    ];
    for (id, worker, file, deps, priority) in definitions {
        fs::write(repo.join(file), "original\n").unwrap();
        plan_text.push_str(&format!(
            "\n[[tasks]]\nid='{id}'\nworker='{worker}'\ndescription='Update the assigned file'\nacceptance=['Managed scripts pass']\nscope=['{file}']\ndepends_on=[{deps}]\npriority={priority}\n"
        ));
    }
    fs::write(&plan, plan_text).unwrap();
    fs::write(
        repo.join("build.sh"),
        "set -eu\ncat first.txt second.txt after.txt > artifact\n",
    )
    .unwrap();
    fs::write(
        repo.join("test.sh"),
        "set -eu\ncat first.txt second.txt after.txt | cmp - artifact\n",
    )
    .unwrap();
    git(&repo, &["init", "-qb", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "fixture"]);
    let original = git(&repo, &["rev-parse", "HEAD"]);
    let session = json_output(
        cli()
            .arg("--repo")
            .arg(&repo)
            .args(["worktree", "create", "--count", "8"]),
        0,
    );
    let manifest = session["manifest"].as_str().unwrap();
    let id = session["session_id"].as_str().unwrap();

    let rendezvous = root.join("parallel-provider-ready");
    command(Command::new("mkfifo").arg(&rendezvous), 0);
    install_codex_fixture(
        &bin.join("codex"),
        &root.join("transient-failure"),
        &rendezvous,
        &policy,
        &repo,
        id,
    );
    let report = json_output(
        cli()
            .args([
                "orchestrate",
                "--allow-remote-inference",
                "--manifest",
                manifest,
                "--plan",
            ])
            .arg(&plan),
        130,
    );
    let lookup = |id: &str| {
        report["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["id"] == id)
            .unwrap()
    };
    for (index, (id, file)) in [
        ("first", "first.txt"),
        ("second", "second.txt"),
        ("after", "after.txt"),
    ]
    .into_iter()
    .enumerate()
    {
        let task = lookup(id);
        assert_eq!(task["state"], "passed", "{task}");
        assert!(task["provider_thread"].is_string());
        assert_eq!(task["validation_attempts"], 1);
        let path = Path::new(session["worktrees"][index]["path"].as_str().unwrap());
        assert_eq!(
            fs::read_to_string(path.join(file)).unwrap(),
            "implemented\n"
        );
        assert_eq!(git(path, &["rev-parse", "HEAD"]), task["result_commit"]);
    }
    assert_eq!(lookup("first")["attempts"], 2);
    assert_eq!(lookup("outside")["state"], "failed");
    assert_eq!(lookup("blocked")["state"], "blocked");
    assert_eq!(lookup("blocked")["attempts"], 0);
    assert_eq!(lookup("cancel-me")["state"], "cancelled");
    assert_eq!(lookup("cancel-me")["attempts"], 1);
    assert_eq!(lookup("cancel-me")["cancel_requested"], true);
    assert_eq!(lookup("exhausted")["state"], "failed");
    assert_eq!(lookup("exhausted")["attempts"], 2);
    assert_eq!(lookup("exhausted")["validation_attempts"], 0);
    assert!(lookup("exhausted")["result_commit"].is_null());
    assert_eq!(lookup("blocked-by-retries")["state"], "blocked");
    assert_eq!(lookup("blocked-by-retries")["attempts"], 0);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), original);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(
            Path::new(session["worktrees"][3]["path"].as_str().unwrap()).join("test.sh")
        )
        .unwrap(),
        fs::read_to_string(repo.join("test.sh")).unwrap(),
    );

    let db = Connection::open(state.join("registry.sqlite3")).unwrap();
    let sequence = |task: &str, phase: &str| {
        db.query_row(
            "SELECT min(sequence) FROM orchestration_events WHERE task=?1 AND new_state=?2",
            [task, phase],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    let retry_running: i64 = db.query_row(
        "SELECT max(sequence) FROM orchestration_events WHERE task='first' AND new_state='running'",
        [], |row| row.get(0),
    ).unwrap();
    assert!(retry_running < sequence("second", "applying"));
    assert!(sequence("second", "running") < sequence("first", "applying"));
    assert!(sequence("after", "running") > sequence("first", "passed"));
    assert!(sequence("after", "running") > sequence("second", "passed"));
    for task in ["first", "second", "after"] {
        let current = lookup(task);
        let run = current["validation_run"].as_str().unwrap();
        let successful: i64 = db
            .query_row(
                "SELECT count(*) FROM evidence e JOIN runs r ON e.run=r.id
             WHERE r.id=?1 AND r.revision=?2 AND json_extract(e.result,'$.status')='passed'",
                [run, current["result_commit"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(successful, 2);
    }
    let status = json_output(cli().args(["session", "status", "--id", id]), 0);
    assert_eq!(status["session_id"], report["session_id"]);
    assert_eq!(status["tasks"], report["tasks"]);
    assert_eq!(
        status["concurrency"]["configured_max_workers"],
        report["concurrency"]["configured_max_workers"]
    );
    assert_eq!(status["concurrency"]["active_provider_turns"], 0);
    assert_eq!(status["concurrency"]["active_docker_workloads"], 0);
    assert!(status["concurrency"]["resource_sample_age_ms"].is_number());
    let journal = command(cli().args(["session", "watch", "--id", id, "--jsonl"]), 0);
    let events: Vec<Value> = String::from_utf8(journal.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|event| event["event_type"] == "task.deferred"
                && event["payload"]["state"] == "waiting"),
        "the overlapping validations should defer one committed worker"
    );
    assert_eq!(lookup("second")["attempts"], 1);
    let durable = json_output(cli().args(["session", "report", "--id", id]), 0);
    assert_eq!(durable["plan_available"], true);
    assert_eq!(durable["tasks"].as_array().unwrap().len(), 8);
    assert_eq!(durable["runs"].as_array().unwrap().len(), 3);
    let first = durable["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task"]["id"] == "first")
        .unwrap();
    assert_eq!(first["changed_paths"], serde_json::json!(["first.txt"]));
    assert!(
        state
            .join(first["changes_patch"].as_str().unwrap())
            .is_file()
    );
    assert_eq!(
        fs::read(state.join("sessions").join(id).join("plan.toml")).unwrap(),
        fs::read(&plan).unwrap()
    );
    assert!(
        state
            .join(durable["report_markdown"].as_str().unwrap())
            .is_file()
    );
    assert!(
        durable["runs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|run| run["manifest"].is_object()
                && run["task"].is_string()
                && run["attempt"] == 1)
    );
    let repeated = json_output(
        cli()
            .args([
                "orchestrate",
                "--allow-remote-inference",
                "--manifest",
                manifest,
                "--plan",
            ])
            .arg(&plan),
        130,
    );
    assert_eq!(repeated["session_id"], report["session_id"]);
    assert_eq!(repeated["goal_id"], report["goal_id"]);
    assert_eq!(repeated["tasks"], report["tasks"]);
    assert_eq!(
        repeated["concurrency"]["requested_max_workers"],
        report["concurrency"]["requested_max_workers"]
    );
    assert_eq!(repeated["concurrency"]["active_provider_turns"], 0);
}

fn git(path: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(path)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=AgentFlow Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args);
    String::from_utf8(command(&mut cmd, 0).stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn install_codex_fixture(
    executable: &Path,
    retry: &Path,
    rendezvous: &Path,
    policy: &Path,
    repo: &Path,
    session: &str,
) {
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
[ -z "${AGENTFLOW_AMBIENT_SECRET:-}" ]
[ -f "$CODEX_HOME/auth.json" ]
input=$(/bin/cat)
case "$input" in
"#,
    );
    let retry = retry.to_str().unwrap().replace('\'', "'\"'\"'");
    let rendezvous = rendezvous.to_str().unwrap().replace('\'', "'\"'\"'");
    let policy = policy.to_str().unwrap().replace('\'', "'\"'\"'");
    let repo = repo.to_str().unwrap().replace('\'', "'\"'\"'");
    let agentflow = env!("CARGO_BIN_EXE_agentflow").replace('\'', "'\"'\"'");
    script.push_str(&format!(
        "*'\"id\":\"cancel-me\"'*)\n(cd '{repo}' && '{agentflow}' --config '{policy}' session cancel --id '{session}' --task cancel-me >/dev/null)\nexec /bin/sleep 30\n;;\n"
    ));
    script.push_str("*'\"id\":\"exhausted\"'*) exit 47 ;;\n");
    for (task, file) in [
        ("first", "first.txt"),
        ("second", "second.txt"),
        ("after", "after.txt"),
        ("outside", "test.sh"),
    ] {
        script.push_str(&format!("*'\"id\":\"{task}\"'*)\n"));
        if task == "first" {
            script.push_str(&format!(
                "if /bin/mkdir '{retry}' 2>/dev/null; then exit 47; fi\nprintf 'ready\\n' > '{rendezvous}'\n"
            ));
        }
        if task == "second" {
            // Both provider calls must enter before either can publish proposed edits.
            script.push_str(&format!(
                "IFS= read -r ready < '{rendezvous}'\n[ \"$ready\" = ready ]\n"
            ));
        }
        let events = [
            json!({"type":"thread.started","thread_id":"d7cf705a-eaa0-4ccf-93a5-2c171f81f410"}),
            json!({"type":"turn.started"}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":json!({"edits":[{"path":file,"content":"implemented\n"}]}).to_string()}}),
            json!({"type":"turn.completed"}),
        ];
        for line in events {
            script.push_str(&format!("printf '%s\\n' '{line}'\n"));
        }
        script.push_str(";;\n");
    }
    script.push_str("*) exit 89 ;;\nesac\n");
    fs::write(executable, script).unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
}
