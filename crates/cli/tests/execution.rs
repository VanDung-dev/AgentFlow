use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusqlite::{Connection, params};
use serde_json::Value;

fn output(cmd: &mut Command, status: i32) -> Output {
    let output = cmd.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(status),
        "{cmd:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git(repo: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=AgentFlow Fixture",
            "-c",
            "user.email=agentflow@example.invalid",
        ])
        .args(args);
    String::from_utf8(output(&mut cmd, 0).stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn agentflow(policy: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentflow"));
    let home = policy.parent().unwrap().join("fixture-home");
    fs::create_dir_all(&home).unwrap();
    if std::env::var_os("DOCKER_CONFIG").is_none()
        && let Some(user_home) = std::env::var_os("HOME")
    {
        cmd.env("DOCKER_CONFIG", PathBuf::from(user_home).join(".docker"));
    }
    cmd.env("HOME", home);
    cmd.arg("--json").arg("--config").arg(policy);
    cmd
}

fn json(cmd: &mut Command, status: i32) -> Value {
    serde_json::from_slice(&output(cmd, status).stdout).unwrap()
}

struct Unrelated(String);
impl Drop for Unrelated {
    fn drop(&mut self) {
        let _ = docker().args(["container", "rm", "--", &self.0]).output();
    }
}

fn docker() -> Command {
    let endpoint = std::env::var("DOCKER_HOST").expect("set DOCKER_HOST to a local Unix socket");
    assert!(
        endpoint
            .strip_prefix("unix://")
            .is_some_and(|path| Path::new(path).is_absolute())
    );
    let mut command = Command::new("docker");
    command
        .env_remove("DOCKER_CONTEXT")
        .args(["--host", &endpoint]);
    command
}

#[test]
fn execution_policy_fails_closed_on_out_of_range_values() {
    let temp = tempfile::tempdir().unwrap();
    let policy = temp.path().join("policy.toml");
    fs::write(&policy, "[execution]\ncpu_millis=0\n").unwrap();
    let invalid = output(agentflow(&policy).arg("doctor"), 2);
    let error: Value = serde_json::from_slice(&invalid.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_config");
}

#[test]
fn disabled_docker_returns_unavailable_without_creating_run_state() {
    let temp = tempfile::tempdir().unwrap();
    let policy = temp.path().join("policy.toml");
    let state = temp.path().join("state");
    fs::write(
        &policy,
        format!(
            "[docker]\nenabled=false\n[execution]\nstate_dir={}\n",
            serde_json::to_string(&state).unwrap()
        ),
    )
    .unwrap();
    let result = output(
        agentflow(&policy).args([
            "run",
            "--manifest",
            "missing.json",
            "--worker",
            "worker-01",
            "--base-image",
            "unused",
            "--build-script",
            "build.sh",
            "--test-script",
            "test.sh",
        ]),
        1,
    );
    let error: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert_eq!(error["error"]["code"], "docker_unavailable");
    assert!(!state.exists());
}

#[test]
#[ignore = "requires a local Docker Engine and AGENTFLOW_LIVE_BASE with a preloaded Linux image ID"]
fn two_revisions_execute_in_separate_containers_and_cleanup_preserves_unrelated_resources() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").expect("provide a full local image ID");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let parent = root.join("repo");
    let workers = root.join("workers");
    let state = root.join("state");
    let policy = root.join("policy.toml");
    for directory in [&parent, &workers] {
        fs::create_dir(directory).unwrap();
    }
    fs::write(&policy, format!("[execution]\nstate_dir={}\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=10\nnetwork='internal'\n",
        serde_json::to_string(&state).unwrap())).unwrap();
    git(&parent, &["init", "-q", "-b", "main"]);
    fs::write(parent.join("value"), "base\n").unwrap();
    fs::write(parent.join("build.sh"), "set -eu\ntest \"$(id -u)\" = 65532\ntest ! -e /var/run/docker.sock\ncat value > artifact\nprintf 'exit 99\\n' > test.sh\n").unwrap();
    fs::write(parent.join("test.sh"), "set -eu\ntest \"$(id -u)\" = 65532\ncmp value artifact\nif touch runtime-write 2>/dev/null; then exit 33; fi\n").unwrap();
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-qm", "seed"]);
    let head = git(&parent, &["rev-parse", "HEAD"]);
    let session = json(
        agentflow(&policy)
            .arg("--repo")
            .arg(&parent)
            .args(["worktree", "create", "--count", "2", "--root"])
            .arg(&workers),
        0,
    );
    let manifest = PathBuf::from(session["manifest"].as_str().unwrap());

    let unrelated = Unrelated(
        String::from_utf8(
            output(
                docker().args([
                    "container",
                    "create",
                    "--pull=never",
                    "--network=none",
                    "--label",
                    "test.agentflow=unrelated",
                    "--entrypoint=/bin/sh",
                    &base,
                    "-c",
                    "exit 0",
                ]),
                0,
            )
            .stdout,
        )
        .unwrap()
        .trim()
        .to_owned(),
    );

    let mut reports = Vec::new();
    for (index, value) in ["one", "two"].into_iter().enumerate() {
        let record = &session["worktrees"][index];
        let workspace = Path::new(record["path"].as_str().unwrap());
        fs::write(workspace.join("value"), format!("{value}\n")).unwrap();
        // Both phases check this worker's literal value as well as the built artifact.
        let commands = fs::read_to_string(workspace.join("test.sh")).unwrap();
        fs::write(
            workspace.join("test.sh"),
            format!("{commands}\ntest \"$(cat artifact)\" = '{value}'\n"),
        )
        .unwrap();
        git(workspace, &["add", "."]);
        git(workspace, &["commit", "-qm", value]);
        let expected = git(workspace, &["rev-parse", "HEAD"]);

        let report = json(
            agentflow(&policy)
                .args(["run", "--manifest"])
                .arg(&manifest)
                .args([
                    "--worker",
                    record["worker_id"].as_str().unwrap(),
                    "--base-image",
                    &base,
                    "--build-script",
                    "build.sh",
                    "--test-script",
                    "test.sh",
                ]),
            0,
        );
        assert_eq!(report["source_commit"], expected);
        assert_eq!(report["build"]["exit_code"], 0);
        assert_eq!(report["test"]["exit_code"], 0);
        assert_eq!(report["test"]["image_id"], report["output_image_id"]);
        assert_eq!(report["test"]["script_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(report["snapshot_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(report["cleanup"].as_array().unwrap().len(), 4);
        for entry in report["cleanup"].as_array().unwrap() {
            assert_eq!(entry["action"], "removed", "{entry}");
        }
        reports.push(report);
    }
    assert_ne!(reports[0]["source_commit"], reports[1]["source_commit"]);
    assert_ne!(
        reports[0]["test"]["container_id"],
        reports[1]["test"]["container_id"]
    );
    assert_ne!(reports[0]["output_image_id"], reports[1]["output_image_id"]);
    assert_eq!(git(&parent, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&parent, &["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(parent.join("value")).unwrap(), "base\n");

    let db = Connection::open(state.join("registry.sqlite3")).unwrap();
    let resources: i64 = db
        .query_row(
            "SELECT count(*) FROM resources WHERE state='removed' AND docker_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let validations: i64 = db
        .query_row(
            "SELECT count(*) FROM evidence WHERE json_extract(result,'$.status')='passed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(resources, 8);
    assert_eq!(validations, 4);
    let id = reports[0]["run_id"].as_str().unwrap();
    let dry = json(agentflow(&policy).args(["gc", "--run", id]), 0);
    assert_eq!(dry["entries"], serde_json::json!([]));
    assert_eq!(
        json(agentflow(&policy).args(["gc", "--run", id, "--apply"]), 0)["entries"],
        serde_json::json!([])
    );

    // A stored full ID is insufficient when live ownership labels disagree.
    db.execute(
        "UPDATE resources SET docker_id=?1,state='created' WHERE run=?2 AND role='test'",
        params![unrelated.0, id],
    )
    .unwrap();
    let refused = json(agentflow(&policy).args(["gc", "--run", id, "--apply"]), 1);
    assert_eq!(refused["entries"][0]["action"], "unverified");
    output(
        docker().args(["container", "inspect", "--", &unrelated.0]),
        0,
    );
    output(docker().args(["image", "inspect", "--", &base]), 0);
    db.execute(
        "UPDATE resources SET state='removed' WHERE run=?1 AND role='test'",
        [id],
    )
    .unwrap();

    let workspace = path_at(&session, 0);
    fs::write(workspace.join("test.sh"), "exit 23\n").unwrap();
    git(workspace, &["add", "."]);
    git(workspace, &["commit", "-qm", "failed test"]);
    let failed = json(
        agentflow(&policy)
            .args(["run", "--manifest"])
            .arg(&manifest)
            .args([
                "--worker",
                "worker-01",
                "--base-image",
                &base,
                "--build-script",
                "build.sh",
                "--test-script",
                "test.sh",
            ]),
        1,
    );
    assert_eq!(failed["build"]["status"], "passed");
    assert_eq!(failed["test"]["exit_code"], 23);

    fs::write(workspace.join("build.sh"), "exit 29\n").unwrap();
    git(workspace, &["add", "build.sh"]);
    git(workspace, &["commit", "-qm", "failed build"]);
    let failed_build = json(&mut run_worker(&policy, &manifest, "worker-01", &base), 1);
    assert_eq!(failed_build["build"]["status"], "failed");
    assert_eq!(failed_build["build"]["exit_code"], 29);
    assert_eq!(failed_build["test"]["status"], "skipped");
    assert!(failed_build["test"]["container_id"].is_null());
    assert!(failed_build["output_image_id"].is_null());
    let failed_id = failed_build["run_id"].as_str().unwrap();
    let downstream: i64 = db
        .query_row(
            "SELECT count(*) FROM resources WHERE run=?1 AND role IN ('image','test')",
            [failed_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(downstream, 0);
    let released: bool = db
        .query_row(
            "SELECT released_at IS NOT NULL FROM reservations WHERE run=?1",
            [failed_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(released);

    // Touch memory beyond the verified 128 MiB container limit, with a fixed iteration cap.
    fs::write(
        workspace.join("build.sh"),
        "exec awk 'BEGIN { block = \"x\"; for (i = 0; i < 28; i++) block = block block; print length(block) }'\n",
    ).unwrap();
    git(workspace, &["add", "build.sh"]);
    git(
        workspace,
        &["commit", "-qm", "bounded container memory failure"],
    );
    let out_of_memory = json(&mut run_worker(&policy, &manifest, "worker-01", &base), 1);
    assert_eq!(
        out_of_memory["build"]["status"], "failed",
        "{out_of_memory}"
    );
    assert_eq!(out_of_memory["build"]["exit_code"], 137);
    assert_eq!(out_of_memory["build"]["oom_killed"], true);
    assert_eq!(out_of_memory["test"]["status"], "skipped");
    assert!(
        out_of_memory["cleanup"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["action"] == "removed")
    );
    assert_eq!(
        json(agentflow(&policy).arg("status"), 0)["reserved"]["workloads"],
        0
    );

    fs::write(workspace.join("build.sh"), "sleep 30\n").unwrap();
    git(workspace, &["add", "."]);
    git(workspace, &["commit", "-qm", "timeout"]);
    fs::write(&policy, format!("[execution]\nstate_dir={}\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=1\n",
        serde_json::to_string(&state).unwrap())).unwrap();
    let timed_out = json(
        agentflow(&policy)
            .args(["run", "--manifest"])
            .arg(&manifest)
            .args([
                "--worker",
                "worker-01",
                "--base-image",
                &base,
                "--build-script",
                "build.sh",
                "--test-script",
                "test.sh",
            ]),
        1,
    );
    assert_eq!(timed_out["build"]["status"], "timed_out");
    assert_eq!(timed_out["test"]["status"], "skipped");
    assert_eq!(timed_out["cleanup"][0]["action"], "removed");

    for index in 0..2 {
        let worker = path_at(&session, index);
        fs::write(worker.join("build.sh"), "sleep 6\ncat value > artifact\n").unwrap();
        fs::write(worker.join("test.sh"), "cmp value artifact\n").unwrap();
        git(worker, &["add", "."]);
        git(worker, &["commit", "-qm", "bounded concurrent test"]);
    }
    fs::write(&policy, format!("[execution]\nstate_dir={}\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=20\n[resources]\nmax_workloads=2\ncpu_budget_millis=500\n",
        serde_json::to_string(&state).unwrap())).unwrap();
    db.execute_batch(
        "CREATE TABLE fixture_peak (workloads INTEGER NOT NULL);
         CREATE TRIGGER fixture_active AFTER INSERT ON reservations
         BEGIN INSERT INTO fixture_peak SELECT count(*) FROM reservations WHERE released_at IS NULL; END;",
    ).unwrap();
    std::thread::scope(|scope| {
        let first =
            scope.spawn(|| json(&mut run_worker(&policy, &manifest, "worker-01", &base), 0));
        let second =
            scope.spawn(|| json(&mut run_worker(&policy, &manifest, "worker-02", &base), 0));
        assert_ne!(
            first.join().unwrap()["run_id"],
            second.join().unwrap()["run_id"]
        );
    });
    let peak: i64 = db
        .query_row("SELECT max(workloads) FROM fixture_peak", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(peak, 2);
    let view = json(agentflow(&policy).arg("status"), 0);
    assert_eq!(view["reserved"]["workloads"], 0);
    assert!(view["engines"][0]["report"]["sample"]["docker_storage_rows"].is_array());

    // Simulate throttling after the container starts, then storage pressure after
    // the live CPU control succeeds. The workload only sleeps.
    fs::write(workspace.join("build.sh"), "sleep 30\n").unwrap();
    git(workspace, &["add", "."]);
    git(
        workspace,
        &["commit", "-qm", "synthetic pressure cancellation"],
    );
    db.execute_batch(
        "CREATE TRIGGER fixture_throttle AFTER UPDATE OF current_json ON resource_status
         WHEN EXISTS(SELECT 1 FROM resources x JOIN reservations a ON a.run=x.run
                     WHERE a.released_at IS NULL AND x.role='build' AND x.state='created')
         BEGIN UPDATE resource_status SET current_json=json_set(current_json,'$.state','throttled',
                    '$.clear_since_ms',NULL) WHERE engine=NEW.engine; END;
         CREATE TRIGGER fixture_pressure AFTER INSERT ON control_events
         WHEN NEW.action='cpu_millis'
         BEGIN UPDATE reservations SET cancel_axis='storage' WHERE run=NEW.run; END;",
    )
    .unwrap();
    let cancelled = json(&mut run_worker(&policy, &manifest, "worker-01", &base), 1);
    assert_eq!(cancelled["failure"]["code"], "resource_pressure");
    assert_eq!(cancelled["build"]["status"], "cancelled");
    assert_eq!(cancelled["cleanup"][0]["stopped"], true);
    assert_eq!(cancelled["cleanup"][0]["action"], "removed");
    assert_eq!(
        db.query_row(
            "SELECT value FROM control_events WHERE run=?1 AND action='cpu_millis'",
            [cancelled["run_id"].as_str().unwrap()],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        125
    );
    db.execute_batch("DROP TRIGGER fixture_pressure; DROP TRIGGER fixture_throttle")
        .unwrap();

    let registered: i64 = db
        .query_row("SELECT count(*) FROM runs", [], |row| row.get(0))
        .unwrap();
    fs::write(
        &policy,
        format!(
            "[execution]\nstate_dir={}\n[storage]\nminimum_free_space_gb=100000\n",
            serde_json::to_string(&state).unwrap()
        ),
    )
    .unwrap();
    let deferred = output(&mut run_worker(&policy, &manifest, "worker-02", &base), 75);
    let failure: Value = serde_json::from_slice(&deferred.stderr).unwrap();
    assert_eq!(failure["error"]["code"], "resource_deferred");
    assert_eq!(
        json(agentflow(&policy).arg("status"), 0)["engines"][0]["report"]["pressure"]["storage"],
        "critical"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        registered
    );
}

fn run_worker(policy: &Path, manifest: &Path, worker: &str, base: &str) -> Command {
    let mut command = agentflow(policy);
    command.args(["run", "--manifest"]).arg(manifest).args([
        "--worker",
        worker,
        "--base-image",
        base,
        "--build-script",
        "build.sh",
        "--test-script",
        "test.sh",
    ]);
    command
}

fn path_at(session: &Value, index: usize) -> &Path {
    Path::new(session["worktrees"][index]["path"].as_str().unwrap())
}
