use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
};

use rusqlite::Connection;
use serde_json::Value;

fn output(command: &mut Command, code: i32) -> Output {
    let result = command.output().unwrap();
    assert_eq!(
        result.status.code(),
        Some(code),
        "{command:?}\n{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    result
}
fn json(command: &mut Command, code: i32) -> Value {
    serde_json::from_slice(&output(command, code).stdout).unwrap()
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
fn file<'a>(report: &'a Value, kind: &str) -> &'a Value {
    report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["kind"] == kind)
        .unwrap()
}
fn path(root: &Path, file: &Value) -> PathBuf {
    root.join(file["relative_path"].as_str().unwrap())
}

#[test]
#[ignore = "requires a local Docker Engine and a preloaded AGENTFLOW_LIVE_BASE image"]
fn durable_evidence_survives_cleanup_and_reports_actual_test_cases() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let policy = root.join("policy.toml");
    fs::create_dir(&repo).unwrap();
    fs::write(&policy,"[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=10\ntest_filesystem='writable'\n[evidence]\nmax_log_kib=1\nretention_days=1\nredact_literals=['fixture-value']\n[[evidence.artifacts]]\nname='report'\nphase='test'\npath='out/report.json'\nformat='test_report'\nrequired=true\n[[evidence.artifacts]]\nname='note'\nphase='test'\npath='out/note.txt'\nformat='text'\n[[evidence.artifacts]]\nname='unsafe'\nphase='test'\npath='alias/note.txt'\nformat='text'\n").unwrap();
    git(&repo, &["init", "-qb", "main"]);
    fs::write(repo.join("build.sh"),"set -eu\nprintf 'build stdout\\n'\nprintf 'build stderr\\n' >&2\nprintf 'secret=fixture-value\\n' >&2\nhead -c 2048 /dev/zero | tr '\\000' x\n").unwrap();
    fs::write(repo.join("test.sh"),"set -eu\nmkdir out\nprintf 'note\\n' > out/note.txt\nln -s out alias\nprintf 'test stdout\\n'\nprintf 'test stderr\\n' >&2\nif test -e fail; then printf '%s' '{\"tests\":[{\"name\":\"case-a\",\"status\":\"failed\",\"message\":\"fixture failure\"}]}' > out/report.json; exit 23; fi\nprintf '%s' '{\"tests\":[{\"name\":\"case-a\",\"status\":\"passed\"},{\"name\":\"case-b\",\"status\":\"skipped\"}]}' > out/report.json\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "seed"]);
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentflow"));
        command
            .current_dir(&repo)
            .arg("--config")
            .arg(&policy)
            .arg("--json");
        command
    };
    let session = json(cli().args(["worktree", "create"]), 0);
    let manifest = session["manifest"].as_str().unwrap();
    let worker = Path::new(session["worktrees"][0]["path"].as_str().unwrap());
    let state = repo.join(".agentflow");
    let run = |code| {
        json(
            cli().args([
                "run",
                "--manifest",
                manifest,
                "--worker",
                "worker-01",
                "--base-image",
                &base,
                "--build-script",
                "build.sh",
                "--test-script",
                "test.sh",
            ]),
            code,
        )
    };
    let successful = run(0);
    let id = successful["run_id"].as_str().unwrap();
    let report = json(cli().args(["evidence", "show", "--run", id]), 0);
    assert_eq!(file(&report, "build_log")["status"], "truncated");
    let log = fs::read_to_string(path(&state, file(&report, "build_log"))).unwrap();
    assert!(log.contains("build stdout"));
    assert!(log.contains("build stderr"));
    assert!(log.contains("[redacted]"));
    assert!(!log.contains("fixture-value"));
    assert_eq!(file(&report, "test_log")["status"], "available");
    assert_eq!(file(&report, "artifact:unsafe")["status"], "unavailable");
    assert_eq!(file(&report, "artifact:note")["status"], "available");
    let structured: Value =
        serde_json::from_slice(&fs::read(path(&state, file(&report, "artifact:report"))).unwrap())
            .unwrap();
    assert_eq!(structured["total"], 2);
    assert_eq!(structured["passed"], 1);
    assert_eq!(structured["skipped"], 1);
    assert_eq!(
        report["manifest"]["run"]["source_commit"],
        successful["source_commit"]
    );
    assert_eq!(report["manifest"]["run"]["cleanup"][0]["action"], "removed");
    fs::write(worker.join("fail"), "fail\n").unwrap();
    git(worker, &["add", "fail"]);
    git(worker, &["commit", "-qm", "fail"]);
    let failed = run(1);
    let failed_id = failed["run_id"].as_str().unwrap();
    let failed = json(cli().args(["evidence", "show", "--run", failed_id]), 0);
    assert_eq!(failed["test"]["exit_code"], 23);
    let structured: Value =
        serde_json::from_slice(&fs::read(path(&state, file(&failed, "artifact:report"))).unwrap())
            .unwrap();
    assert_eq!(structured["failed"], 1);
    assert!(path(&state, file(&report, "manifest")).is_file());
    assert_eq!(
        json(cli().args(["evidence", "show", "--run", id]), 0),
        report
    );
    let db = Connection::open(state.join("registry.sqlite3")).unwrap();
    db.execute(
        "UPDATE evidence_files SET created_at=unixepoch()-172800",
        [],
    )
    .unwrap();
    drop(db);
    json(cli().args(["evidence", "pin", "--run", failed_id]), 0);
    let preview = json(cli().args(["evidence", "gc"]), 0);
    assert_eq!(preview["files"].as_array().unwrap().len(), 1);
    assert_eq!(preview["files"][0]["kind"], "artifact:note");
    assert!(path(&state, file(&report, "artifact:note")).is_file());
    let removed = json(cli().args(["evidence", "gc", "--apply"]), 0);
    assert_eq!(removed["files"][0]["status"], "purged");
    assert!(!path(&state, file(&report, "artifact:note")).exists());
    assert!(path(&state, file(&report, "artifact:report")).is_file());
    let summary = json(
        cli().args([
            "session",
            "report",
            "--id",
            session["session_id"].as_str().unwrap(),
        ]),
        0,
    );
    assert_eq!(summary["runs"].as_array().unwrap().len(), 2);
    assert!(
        state
            .join(summary["report_json"].as_str().unwrap())
            .is_file()
    );
    assert!(summary["markdown"].as_str().unwrap().contains("exit 23"));
    fs::write(
        worker.join("test.sh"),
        "set -eu\nmkdir out\nprintf '%s' '{\"unsupported\":true}' > out/report.json\n",
    )
    .unwrap();
    git(worker, &["add", "test.sh"]);
    git(worker, &["commit", "-qm", "unrecognized report"]);
    let unavailable = run(1);
    assert_eq!(unavailable["test"]["exit_code"], 0);
    assert_eq!(unavailable["test"]["status"], "unavailable");
    let unavailable = json(
        cli().args([
            "evidence",
            "show",
            "--run",
            unavailable["run_id"].as_str().unwrap(),
        ]),
        0,
    );
    assert!(
        file(&unavailable, "artifact:report")["detail"]
            .as_str()
            .unwrap()
            .contains("summary unavailable")
    );
    let original_policy = fs::read_to_string(&policy).unwrap();
    fs::write(
        &policy,
        original_policy.replace("timeout_seconds=10", "timeout_seconds=2"),
    )
    .unwrap();
    fs::write(
        worker.join("build.sh"),
        "set -eu\nprintf 'timeout-start\\n'\nsleep 20\n",
    )
    .unwrap();
    git(worker, &["add", "build.sh"]);
    git(worker, &["commit", "-qm", "bounded timeout"]);
    let timed_out = run(1);
    assert_eq!(timed_out["build"]["status"], "timed_out");
    assert!(
        timed_out["cleanup"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["role"] == "build" && entry["stopped"] == true)
    );
    let timed_out = json(
        cli().args([
            "evidence",
            "show",
            "--run",
            timed_out["run_id"].as_str().unwrap(),
        ]),
        0,
    );
    assert_eq!(file(&timed_out, "build_log")["status"], "truncated");
    assert!(
        fs::read_to_string(path(&state, file(&timed_out, "build_log")))
            .unwrap()
            .contains("timeout-start")
    );
    fs::write(
        &policy,
        original_policy.replace("timeout_seconds=10", "timeout_seconds=30"),
    )
    .unwrap();
    fs::write(
        worker.join("build.sh"),
        "set -eu\nmkfifo /tmp/agentflow-ready 2>/dev/null || test -p /tmp/agentflow-ready\nprintf 'cancel-start\\n'\nprintf 'ready\\n' > /tmp/agentflow-ready\nsleep 30\n",
    )
    .unwrap();
    git(worker, &["add", "build.sh"]);
    git(worker, &["commit", "-qm", "cancel"]);
    let revision = String::from_utf8(
        output(
            Command::new("git")
                .current_dir(worker)
                .args(["rev-parse", "HEAD"]),
            0,
        )
        .stdout,
    )
    .unwrap();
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
            &format!("label=io.agentflow.revision={}", revision.trim()),
            "--filter",
            "label=io.agentflow.role=build",
            "--filter",
            &format!(
                "label=io.agentflow.session={}",
                session["session_id"].as_str().unwrap()
            ),
            "--format",
            "{{.Actor.ID}}",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stream = events.stdout.take().unwrap();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        if BufReader::new(stream).read_line(&mut line).is_ok() && !line.trim().is_empty() {
            let _ = send.send(line.trim().to_owned());
        }
    });
    let child = cli()
        .args([
            "run",
            "--manifest",
            manifest,
            "--worker",
            "worker-01",
            "--base-image",
            &base,
            "--build-script",
            "build.sh",
            "--test-script",
            "test.sh",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = receive.recv_timeout(Duration::from_secs(20));
    let _ = events.kill();
    let _ = events.wait();
    reader.join().unwrap();
    let ready = started.map(|container| {
        Command::new("docker").args([
            "exec", &container, "/bin/sh", "-c",
            "set -eu; mkfifo /tmp/agentflow-ready 2>/dev/null || test -p /tmp/agentflow-ready; cat /tmp/agentflow-ready",
        ]).output().unwrap()
    });
    output(
        Command::new("kill").arg("-INT").arg(child.id().to_string()),
        0,
    );
    let cancelled = child.wait_with_output().unwrap();
    let ready = ready.expect("container did not start in the bounded fixture");
    assert!(
        ready.status.success() && ready.stdout == b"ready\n",
        "container did not acknowledge the log marker: {ready:?}"
    );
    assert_eq!(
        cancelled.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&cancelled.stderr)
    );
    let cancelled: Value = serde_json::from_slice(&cancelled.stdout).unwrap();
    let cancelled = json(
        cli().args([
            "evidence",
            "show",
            "--run",
            cancelled["run_id"].as_str().unwrap(),
        ]),
        0,
    );
    assert_eq!(cancelled["build"]["status"], "cancelled");
    assert_eq!(file(&cancelled, "build_log")["status"], "truncated");
    assert!(
        fs::read_to_string(path(&state, file(&cancelled, "build_log")))
            .unwrap()
            .contains("cancel-start")
    );
}
