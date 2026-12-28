use std::{
    fs,
    os::unix::{
        fs::{PermissionsExt, symlink},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

fn output(command: &mut Command, exit: i32) -> Output {
    let result = command.output().unwrap();
    assert_eq!(
        result.status.code(),
        Some(exit),
        "{command:?}\nstdout {}\nstderr {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    result
}

fn report(command: &mut Command, exit: i32) -> Value {
    serde_json::from_slice(&output(command, exit).stdout).unwrap()
}

fn installed_binary() -> std::ffi::OsString {
    std::env::var_os("AGENTFLOW_INSTALL_TEST_BIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentflow").into())
}

fn git(repo: &Path, words: &[&str], exit: i32) -> String {
    String::from_utf8(
        output(
            Command::new("git")
                .current_dir(repo)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Recovery Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(words),
            exit,
        )
        .stdout,
    )
    .unwrap()
    .trim_end()
    .to_owned()
}

struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
    primary: PathBuf,
    policy: PathBuf,
    state: PathBuf,
    manifest: PathBuf,
    id: String,
    base: String,
    workers: Vec<PathBuf>,
}

impl Fixture {
    fn new(count: u8, docker: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let primary = path.join("primary");
        let workspace_root = path.join("workers");
        let state = path.join("state");
        let home = path.join("home");
        let policy = path.join("policy.toml");
        for directory in [&primary, &workspace_root, &home] {
            fs::create_dir(directory).unwrap();
        }
        fs::write(&policy, format!("[docker]\nenabled={docker}\n[execution]\nstate_dir={}\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=15\n",
            serde_json::to_string(&state).unwrap())).unwrap();
        git(&primary, &["init", "-qb", "main"], 0);
        fs::write(primary.join("base.txt"), "preserved\n").unwrap();
        fs::write(primary.join("build.sh"), "set -eu\nsleep 30\n").unwrap();
        fs::write(primary.join("test.sh"), "set -eu\ntest -f base.txt\n").unwrap();
        git(&primary, &["add", "."], 0);
        git(&primary, &["commit", "-qm", "base"], 0);
        let base = git(&primary, &["rev-parse", "HEAD"], 0);
        let session = report(
            Command::new(installed_binary())
                .args(["--json", "--config"])
                .arg(&policy)
                .arg("--repo")
                .arg(&primary)
                .args([
                    "worktree",
                    "create",
                    "--count",
                    &count.to_string(),
                    "--root",
                ])
                .arg(&workspace_root),
            0,
        );
        Self {
            root,
            home,
            primary,
            policy,
            state,
            base,
            manifest: session["manifest"].as_str().unwrap().into(),
            id: session["session_id"].as_str().unwrap().to_owned(),
            workers: session["worktrees"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["path"].as_str().unwrap().into())
                .collect(),
        }
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(installed_binary());
        command
            .env("HOME", &self.home)
            .env_remove("DOCKER_CONTEXT")
            .args(["--json", "--config"])
            .arg(&self.policy);
        command
    }

    fn recover(&self) -> Command {
        let mut command = self.cli();
        command.args(["recover", "--manifest"]).arg(&self.manifest);
        command
    }

    fn db(&self) -> Connection {
        Connection::open(self.state.join("registry.sqlite3")).unwrap()
    }
}

#[test]
fn reconciles_journals_but_preserves_changes_conflicts_and_missing_checkouts() {
    let fixture = Fixture::new(5, false);
    let [pristine, dirty, left, right, missing] = fixture.workers.as_slice() else {
        unreachable!()
    };
    fs::write(dirty.join("base.txt"), "staged\n").unwrap();
    git(dirty, &["add", "base.txt"], 0);
    fs::write(dirty.join("base.txt"), "unstaged\n").unwrap();
    fs::write(dirty.join("local.txt"), "untracked\n").unwrap();
    let saved_index = git(dirty, &["show", ":base.txt"], 0);
    for (path, contents) in [(left, "left"), (right, "right")] {
        fs::write(path.join("base.txt"), contents).unwrap();
        git(path, &["commit", "-qam", contents], 0);
    }
    let right_head = git(right, &["rev-parse", "HEAD"], 0);
    git(left, &["merge", "--no-edit", &right_head], 1);
    let conflict = fs::read(left.join("base.txt")).unwrap();
    let unresolved = git(left, &["ls-files", "-u"], 0);
    assert!(!unresolved.is_empty());
    let preserved = fixture.root.path().join("checkout-moved-for-fixture");
    fs::rename(missing, &preserved).unwrap();

    // A lost atomic manifest write can leave a correctly materialized tree marked planned.
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&fixture.manifest).unwrap()).unwrap();
    manifest["worktrees"][0]["state"] = json!("planned");
    manifest["worktrees"][1]["state"] = json!("planned");
    fs::write(&fixture.manifest, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let preview = report(&mut fixture.recover(), 1);
    let observations = preview["worktrees"][0]["workspaces"].as_array().unwrap();
    for (index, expected) in [
        "ready_to_adopt",
        "changes_preserved",
        "conflicted",
        "commits_preserved",
        "missing_checkout",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(observations[index]["state"], expected);
    }
    assert_eq!(
        fs::read(&fixture.manifest).unwrap(),
        serde_json::to_vec(&manifest).unwrap()
    );

    let db = fixture.db();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES (?1,?2,'fixture','codex')",
        params![fixture.id, fixture.manifest.to_str().unwrap()]).unwrap();
    for (id, worker, state, cancel) in [
        ("active", "worker-01", "building", 0),
        ("cancelled", "worker-02", "applying", 1),
        ("passed", "worker-04", "passed", 0),
    ] {
        db.execute("INSERT INTO orchestration_tasks(session,id,worker,state,priority,cancel_requested) VALUES (?1,?2,?3,?4,50,?5)",
            params![fixture.id, id, worker, state, cancel]).unwrap();
    }
    let git_dir = fixture.primary.join(".git");
    db.execute(
        "INSERT INTO quality_sessions VALUES (?1,?2,?3,?4,'fixture')",
        params![
            fixture.id,
            fixture.manifest.to_str().unwrap(),
            git_dir.to_str().unwrap(),
            fixture.base
        ],
    )
    .unwrap();
    db.execute("INSERT INTO quality_assessments(id,session,subject,revision,protected_paths,gates) VALUES (?1,?2,'worker-01',?3,'[]','[]')",
        params![uuid::Uuid::new_v4().to_string(), fixture.id, fixture.base]).unwrap();
    let preview = report(&mut fixture.recover(), 1);
    assert_eq!(
        preview["orchestration"][0]["interrupted_tasks"],
        json!(["active", "cancelled"])
    );
    assert_eq!(preview["quality"][0]["active"], false);
    assert_eq!(
        db.query_row("SELECT count(*) FROM orchestration_events", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );

    let applied = report(fixture.recover().arg("--apply"), 1);
    assert_eq!(
        applied["worktrees"][0]["workspaces"][0]["manifest_reconciled"],
        true
    );
    assert_eq!(
        applied["worktrees"][0]["workspaces"][1]["manifest_reconciled"],
        false
    );
    let tasks = report(
        fixture
            .cli()
            .args(["session", "status", "--id", &fixture.id]),
        0,
    );
    let states = tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| {
            (
                task["id"].as_str().unwrap(),
                task["state"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        [
            ("active", "crashed"),
            ("cancelled", "cancelled"),
            ("passed", "passed")
        ]
    );
    assert!(
        db.query_row(
            "SELECT finished_at IS NULL AND interrupted_at IS NOT NULL FROM quality_assessments",
            [],
            |row| row.get::<_, bool>(0)
        )
        .unwrap()
    );
    assert_eq!(git(pristine, &["rev-parse", "HEAD"], 0), fixture.base);
    assert_eq!(git(dirty, &["show", ":base.txt"], 0), saved_index);
    assert_eq!(
        fs::read_to_string(dirty.join("base.txt")).unwrap(),
        "unstaged\n"
    );
    assert_eq!(
        fs::read_to_string(dirty.join("local.txt")).unwrap(),
        "untracked\n"
    );
    assert_eq!(fs::read(left.join("base.txt")).unwrap(), conflict);
    assert_eq!(git(left, &["ls-files", "-u"], 0), unresolved);
    assert_eq!(git(left, &["rev-parse", "MERGE_HEAD"], 0), right_head);
    assert_eq!(
        fs::read_to_string(preserved.join("base.txt")).unwrap(),
        "preserved\n"
    );
    assert_eq!(
        git(&fixture.primary, &["rev-parse", "HEAD"], 0),
        fixture.base
    );
    assert_eq!(git(&fixture.primary, &["status", "--porcelain"], 0), "");
    let repeated = report(fixture.recover().arg("--apply"), 1);
    assert_eq!(repeated["quality"], json!([]));
    assert_eq!(
        repeated["worktrees"][0]["workspaces"][0]["manifest_reconciled"],
        false
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM orchestration_events", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        3
    );
}

#[test]
fn rejects_redirected_manifest_and_sqlite_sidecar_without_touching_target() {
    let fixture = Fixture::new(1, false);
    let contents = fs::read(&fixture.manifest).unwrap();
    let redirected = fixture.manifest.with_file_name("original.json");
    fs::rename(&fixture.manifest, &redirected).unwrap();
    symlink(&redirected, &fixture.manifest).unwrap();
    let error: Value =
        serde_json::from_slice(&output(fixture.recover().arg("--apply"), 1).stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_workspace");
    fs::remove_file(&fixture.manifest).unwrap();
    fs::rename(redirected, &fixture.manifest).unwrap();
    report(&mut fixture.recover(), 0);
    let protected = fixture.root.path().join("keep");
    fs::write(&protected, b"untouched").unwrap();
    symlink(&protected, fixture.state.join("registry.sqlite3-journal")).unwrap();
    let error: Value =
        serde_json::from_slice(&output(fixture.recover().arg("--apply"), 1).stderr).unwrap();
    assert_eq!(error["error"]["code"], "registry");
    assert_eq!(fs::read(&protected).unwrap(), b"untouched");
    assert_eq!(fs::read(&fixture.manifest).unwrap(), contents);
}

/// Register a run that recorded a container intent without a Docker object ID.
fn planned_run(fixture: &Fixture) -> (Connection, String) {
    let db = fixture.db();
    let id = uuid::Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO projects VALUES ('fixture',?1)",
        [fixture.primary.join(".git").to_str().unwrap()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sessions(id,project,repo,base,manifest) VALUES (?1,'fixture',?2,?3,?4)",
        params![
            fixture.id,
            fixture.primary.to_str().unwrap(),
            fixture.base,
            fixture.manifest.to_str().unwrap(),
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workers VALUES (?1,'worker-01',?2,?3)",
        params![
            fixture.id,
            fixture.workers[0].to_str().unwrap(),
            git(&fixture.workers[0], &["branch", "--show-current"], 0),
        ],
    )
    .unwrap();
    db.execute("INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state)
        VALUES (?1,'fixture-engine','fixture',?2,'worker-01',?3,'','','{}','build.sh','test.sh','running')", params![id, fixture.id, fixture.base]).unwrap();
    db.execute("INSERT INTO resources(run,role,kind,name,state) VALUES (?1,'build','container','fixture-build','planned')", [&id]).unwrap();
    db.execute("INSERT INTO reservations(run,priority,cpu_millis,memory_bytes,storage_bytes) VALUES (?1,50,250,134217728,0)", [&id]).unwrap();
    (db, id)
}

#[test]
fn unavailable_engine_keeps_an_unverified_reservation() {
    let fixture = Fixture::new(1, true);
    let missing = format!(
        "unix://{}",
        fixture.root.path().join("missing.sock").display()
    );
    let preview = report(fixture.recover().env("DOCKER_HOST", &missing), 1);
    assert_eq!(preview["docker"]["error"]["code"], "docker_unavailable");
    let (db, id) = planned_run(&fixture);
    let result = report(
        fixture
            .recover()
            .env("DOCKER_HOST", &missing)
            .arg("--apply"),
        1,
    );
    assert_eq!(result["docker"]["runs"][0]["state"], "interrupted");
    assert_eq!(
        result["docker"]["runs"][0]["resources"][0]["action"],
        "engine_unavailable"
    );
    assert_eq!(
        report(fixture.cli().arg("status"), 0)["reserved"]["workloads"],
        1
    );
    assert!(
        db.query_row(
            "SELECT state='interrupted' FROM runs WHERE id=?1",
            [&id],
            |row| row.get::<_, bool>(0)
        )
        .unwrap()
    );
}

#[test]
fn a_container_that_was_never_created_releases_its_reservation_after_a_grace_period() {
    let fixture = Fixture::new(1, true);
    let bin = fixture.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let engine = json!({"ID": "fixture-engine", "OSType": "linux", "Architecture": "aarch64",
        "NCPU": 8, "MemTotal": 8_589_934_592_u64, "MemoryLimit": true, "SwapLimit": true,
        "CpuCfsPeriod": true, "CpuCfsQuota": true, "PidsLimit": true, "ServerVersion": "fixture"});
    let program = bin.join("docker");
    fs::write(
        &program,
        format!("#!/bin/sh\ncase \"$*\" in\n*' info '*) echo '{engine}' ;;\n*' inspect '*) exit 1 ;;\n*' ls '*) ;;\n*) exit 42 ;;\nesac\n"),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    // Unix socket paths are short, so keep this one outside the nested fixture.
    let sockets = tempfile::tempdir_in("/tmp").unwrap();
    let socket = sockets.path().join("docker.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let recover = || {
        let mut command = fixture.recover();
        command
            .env("PATH", &path)
            .env("DOCKER_HOST", format!("unix://{}", socket.display()))
            .arg("--apply");
        command
    };
    report(&mut recover(), 0);
    let (db, id) = planned_run(&fixture);
    let action = |result: &Value| result["docker"]["runs"][0]["resources"][0]["action"].clone();
    let reserved = || report(fixture.cli().arg("status"), 0)["reserved"]["workloads"].clone();

    // The Engine could still be finishing the request.
    assert_eq!(action(&report(&mut recover(), 1)), "deferred");
    assert_eq!(reserved(), 1);

    db.execute(
        "UPDATE runs SET finished_at=finished_at-600 WHERE id=?1",
        [&id],
    )
    .unwrap();
    assert_eq!(action(&report(&mut recover(), 0)), "absent");
    assert_eq!(reserved(), 0);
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

struct TestContainer(String);

impl Drop for TestContainer {
    fn drop(&mut self) {
        let _ = docker()
            .args(["container", "rm", "--force", "--", &self.0])
            .output();
    }
}

struct LiveSession(String);

impl Drop for LiveSession {
    fn drop(&mut self) {
        let filter = format!("label=io.agentflow.session={}", self.0);
        if let Ok(result) = docker()
            .args([
                "container",
                "ls",
                "--all",
                "--no-trunc",
                "--quiet",
                "--filter",
                &filter,
            ])
            .output()
            && result.status.success()
            && let Ok(ids) = std::str::from_utf8(&result.stdout)
        {
            for id in ids
                .lines()
                .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                drop(TestContainer(id.to_owned()));
            }
        }
    }
}

fn crash_at(fixture: &Fixture, image: &str, phase: &str) {
    let bin = fixture.root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("docker"))
        .find(|file| file.is_file())
        .unwrap();
    let real = real.to_str().unwrap().replace('\'', "'\\''");
    let proxy = bin.join("docker");
    let intercept = if phase == "create" {
        format!("'{real}' \"$@\" >/dev/null || exit $?\n")
    } else {
        String::new()
    };
    fs::write(&proxy, format!("#!/bin/sh\nif [ \"${{5-}}\" = container ] && [ \"${{6-}}\" = {phase} ]; then\n{intercept}/bin/kill -KILL \"$PPID\"\nexit 0\nfi\nexec '{real}' \"$@\"\n")).unwrap();
    fs::set_permissions(&proxy, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let result = fixture
        .cli()
        .env("PATH", path)
        .args(["run", "--manifest"])
        .arg(&fixture.manifest)
        .args([
            "--worker",
            "worker-01",
            "--base-image",
            image,
            "--build-script",
            "build.sh",
            "--test-script",
            "test.sh",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.signal(), Some(9), "{result:?}");
}

#[test]
#[ignore = "requires local Docker and a preloaded AGENTFLOW_LIVE_BASE image"]
fn live_recovery_after_sigkill_and_unrecorded_docker_creation() {
    let image =
        std::env::var("AGENTFLOW_LIVE_BASE").expect("preload a Linux image and supply its full ID");
    let fixture = Fixture::new(2, true);
    let _guard = LiveSession(fixture.id.clone());
    let fixture_label = format!("test.agentflow.recovery={}", fixture.id);
    let unrelated = TestContainer(
        String::from_utf8(
            output(
                docker().args([
                    "container",
                    "create",
                    "--pull=never",
                    "--network=none",
                    "--label",
                    "io.agentflow.managed=true",
                    "--label",
                    &fixture_label,
                    "--entrypoint=/bin/sh",
                    &image,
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
    let db_status = |db: &Connection| {
        db.query_row(
        "SELECT r.id,r.state,x.state,x.docker_id,a.released_at IS NOT NULL FROM runs r
         JOIN resources x ON x.run=r.id AND x.role='build' JOIN reservations a ON a.run=r.id ORDER BY r.rowid DESC LIMIT 1",
        [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?, row.get::<_, bool>(4)?)),
    ).unwrap()
    };

    for phase in ["wait", "create"] {
        crash_at(&fixture, &image, phase);
        let db = fixture.db();
        let (run, state, intent, id, released) = db_status(&db);
        assert_eq!(state, "running");
        assert!(!released);
        assert_eq!(
            intent,
            if phase == "wait" {
                "created"
            } else {
                "planned"
            }
        );
        assert_eq!(id.is_some(), phase == "wait");
        let preview = report(&mut fixture.recover(), 1);
        assert!(preview["docker"]["error"].is_null(), "{preview}");
        assert_eq!(preview["docker"]["runs"][0]["state"], "interrupted");
        let container = &preview["docker"]["runs"][0]["resources"][0];
        assert_eq!(
            container["action"],
            if phase == "wait" {
                "would_stop"
            } else {
                "would_remove"
            }
        );
        let owned_id = container["resource_id"].as_str().unwrap();
        let owned = TestContainer(owned_id.to_owned());
        assert!(
            preview["docker"]["unclaimed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|object| object["reference"] == unrelated.0)
        );
        assert_eq!(db_status(&db).1, "running");

        if phase == "create" {
            // A known ID with different labels is never trusted merely because SQLite names it.
            db.execute(
                "UPDATE resources SET docker_id=?1,state='created' WHERE run=?2 AND role='build'",
                params![unrelated.0, run],
            )
            .unwrap();
            let refused = report(fixture.recover().arg("--apply"), 1);
            assert_eq!(
                refused["docker"]["runs"][0]["resources"][0]["action"],
                "unverified"
            );
            assert!(!db_status(&db).4);
            db.execute(
                "UPDATE resources SET docker_id=NULL,state='planned' WHERE run=?1 AND role='build'",
                [&run],
            )
            .unwrap();
        }
        let applied = report(fixture.recover().arg("--apply"), 1);
        assert!(applied["docker"]["error"].is_null(), "{applied}");
        assert_eq!(
            applied["docker"]["runs"][0]["resources"][0]["action"],
            "removed"
        );
        assert_eq!(
            applied["docker"]["runs"][0]["resources"][0]["stopped"],
            phase == "wait"
        );
        assert_eq!(
            db_status(&db),
            (
                run,
                "interrupted".into(),
                "removed".into(),
                Some(owned.0.clone()),
                true
            )
        );
        output(docker().args(["container", "inspect", "--", &owned.0]), 1);
        output(
            docker().args(["container", "inspect", "--", &unrelated.0]),
            0,
        );
    }
    let repeated = report(fixture.recover().arg("--apply"), 1);
    assert_eq!(repeated["docker"]["runs"], json!([]));
    assert_eq!(
        report(fixture.cli().arg("status"), 0)["reserved"]["workloads"],
        0
    );
    assert_eq!(
        git(&fixture.primary, &["rev-parse", "HEAD"], 0),
        fixture.base
    );
    output(docker().args(["image", "inspect", "--", &image]), 0);

    // Normal admission performs the same reconciliation before claiming a new reservation.
    crash_at(&fixture, &image, "create");
    let db = fixture.db();
    let interrupted_run = db_status(&db).0;
    let worker = &fixture.workers[1];
    fs::write(worker.join("build.sh"), "set -eu\ntest -f base.txt\n").unwrap();
    git(worker, &["commit", "-qam", "short independent build"], 0);
    let resumed = report(
        fixture
            .cli()
            .args(["run", "--manifest"])
            .arg(&fixture.manifest)
            .args([
                "--worker",
                "worker-02",
                "--base-image",
                &image,
                "--build-script",
                "build.sh",
                "--test-script",
                "test.sh",
            ]),
        0,
    );
    assert_eq!(resumed["build"]["exit_code"], 0);
    assert_eq!(resumed["test"]["exit_code"], 0);
    assert!(db.query_row("SELECT r.state='interrupted' AND a.released_at IS NOT NULL FROM runs r JOIN reservations a ON a.run=r.id WHERE r.id=?1", [interrupted_run], |row| row.get::<_, bool>(0)).unwrap());
    assert_eq!(
        report(fixture.cli().arg("status"), 0)["reserved"]["workloads"],
        0
    );
}
