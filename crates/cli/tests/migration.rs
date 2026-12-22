use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusqlite::{Connection, params};
use serde_json::Value;
use uuid::Uuid;

fn output(cmd: &mut Command, code: i32) -> Output {
    let result = cmd.output().unwrap();
    assert_eq!(
        result.status.code(),
        Some(code),
        "{cmd:?}\n{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    result
}
fn json(cmd: &mut Command, code: i32) -> Value {
    serde_json::from_slice(&output(cmd, code).stdout).unwrap()
}
fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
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
    )
    .stdout
}
fn cli(repo: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentflow"));
    cmd.current_dir(repo).arg("--json");
    cmd
}
fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

#[test]
fn migrates_only_verified_inactive_sessions_and_resumes_import_idempotently() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let a = root.join("a");
    let b = root.join("b");
    let worktrees = root.join("worktrees");
    let state = root.join("legacy");
    let policy = root.join("legacy.toml");
    for repo in [&a, &b] {
        fs::create_dir(repo).unwrap();
        git(repo, &["init", "-qb", "main"]);
        fs::write(repo.join("file"), "base\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", "base"]);
    }
    fs::create_dir(&worktrees).unwrap();
    fs::write(
        &policy,
        format!(
            "[docker]\nenabled=false\n[execution]\nstate_dir={}\n[git]\nworkspace_root={}\n",
            serde_json::to_string(&state).unwrap(),
            serde_json::to_string(&worktrees).unwrap()
        ),
    )
    .unwrap();
    json(cli(&root).arg("--config").arg(&policy).arg("recover"), 0);
    let create = |repo: &Path| {
        json(
            cli(&root)
                .arg("--config")
                .arg(&policy)
                .arg("--repo")
                .arg(repo)
                .args(["worktree", "create"]),
            0,
        )
    };
    let eligible = create(&a);
    let active = create(&a);
    let unrelated = create(&b);
    let project = Uuid::new_v4().to_string();
    let foreign = Uuid::new_v4().to_string();
    let db = Connection::open(state.join("registry.sqlite3")).unwrap();
    for (id, repo) in [(&project, &a), (&foreign, &b)] {
        db.execute(
            "INSERT INTO projects VALUES(?1,?2)",
            params![id, repo.join(".git").to_str().unwrap()],
        )
        .unwrap();
    }
    for (session, project) in [
        (&eligible, &project),
        (&active, &project),
        (&unrelated, &foreign),
    ] {
        db.execute(
            "INSERT INTO sessions(id,project,repo,base,manifest) VALUES(?1,?2,?3,?4,?5)",
            params![
                text(session, "session_id"),
                project,
                text(session, "repository"),
                text(session, "base_commit"),
                text(session, "manifest")
            ],
        )
        .unwrap();
        let worker = &session["worktrees"][0];
        db.execute(
            "INSERT INTO workers VALUES(?1,?2,?3,?4)",
            params![
                text(session, "session_id"),
                text(worker, "worker_id"),
                text(worker, "path"),
                text(worker, "branch")
            ],
        )
        .unwrap();
    }
    let id = text(&eligible, "session_id");
    let run = Uuid::new_v4().to_string();
    db.execute("INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state) VALUES(?1,'fixture',?2,?3,'worker-01',?4,'snapshot','image','{}','build.sh','test.sh','finished')",params![run,project,id,text(&eligible,"base_commit")]).unwrap();
    db.execute("INSERT INTO evidence VALUES(?1,'build','{\"status\":\"passed\",\"logs\":\"discarded_by_policy\"}')",[&run]).unwrap();
    let budget = serde_json::json!({"mode":"best_effort","max_total_tokens":500}).to_string();
    let usage = serde_json::json!({"kind":"measured","input_tokens":20,"output_tokens":10,"cached_input_tokens":null}).to_string();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider,inference_budget) VALUES(?1,?2,'digest','codex',?3)",params![id,text(&eligible,"manifest"),budget]).unwrap();
    db.execute("INSERT INTO orchestration_tasks(session,id,worker,priority,state,attempts,inference_budget) VALUES(?1,'task','worker-01',50,'passed',1,?2)",params![id,budget]).unwrap();
    db.execute("INSERT INTO orchestration_attempts(session,task,attempt,source_commit,status) VALUES(?1,'task',1,?2,'committed')",params![id,text(&eligible,"base_commit")]).unwrap();
    db.execute("INSERT INTO inference_turns(session,task,attempt,state,reserved_total_tokens,usage,outcome) VALUES(?1,'task',1,'settled',500,?2,'completed')",params![id,usage]).unwrap();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,?2,'digest','codex')",params![text(&active,"session_id"),text(&active,"manifest")]).unwrap();
    db.execute("INSERT INTO orchestration_tasks(session,id,worker,priority,state) VALUES(?1,'task','worker-01',50,'queued')",[text(&active,"session_id")]).unwrap();
    let ambiguous = Uuid::new_v4().to_string();
    db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,?2,'digest','codex')",params![ambiguous,root.join("missing/session.json").to_str().unwrap()]).unwrap();
    drop(db);
    let worker = PathBuf::from(text(&eligible["worktrees"][0], "path"));
    fs::write(worker.join("file"), "staged\n").unwrap();
    git(&worker, &["add", "file"]);
    fs::write(worker.join("file"), "unstaged\n").unwrap();
    fs::write(worker.join("untracked"), "untracked\n").unwrap();
    let status = git(&worker, &["status", "--porcelain=v1"]);
    let head = git(&worker, &["rev-parse", "HEAD"]);
    let migrate = || {
        let mut cmd = cli(&a);
        cmd.arg("migrate")
            .arg("--from-state")
            .arg(&state)
            .arg("--from-worktrees")
            .arg(&worktrees);
        cmd
    };
    let preview = json(&mut migrate(), 0);
    let entries = preview["sessions"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert!(
        entries
            .iter()
            .any(|entry| entry["session_id"] == ambiguous && entry["state"] == "retained")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["session_id"] == id && entry["state"] == "eligible")
    );
    assert!(
        entries.iter().any(
            |entry| entry["session_id"] == active["session_id"] && entry["state"] == "retained"
        )
    );
    assert!(!a.join(".agentflow").exists());
    let report = json(migrate().arg("--apply"), 0);
    assert_eq!(report["applied"], true);
    assert_eq!(report["project_id"], project);
    let manifest = report["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == id)
        .unwrap();
    let manifest = Path::new(text(manifest, "manifest"));
    let session: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    let new = Path::new(text(&session["worktrees"][0], "path"));
    assert_eq!(git(new, &["status", "--porcelain=v1"]), status);
    assert_eq!(git(new, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read_to_string(new.join("file")).unwrap(), "unstaged\n");
    assert_eq!(
        fs::read_to_string(new.join("untracked")).unwrap(),
        "untracked\n"
    );
    assert!(!worker.exists());
    assert!(Path::new(text(&eligible, "manifest")).is_file());
    assert!(Path::new(text(&active["worktrees"][0], "path")).is_dir());
    assert!(Path::new(text(&unrelated["worktrees"][0], "path")).is_dir());
    let db = Connection::open(a.join(".agentflow/registry.sqlite3")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM sessions", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM evidence", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT workspace FROM workers", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        new.to_str().unwrap()
    );
    let migrated_budget: String = db
        .query_row(
            "SELECT inference_budget FROM orchestration_sessions WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    let migrated_usage: String = db
        .query_row(
            "SELECT usage FROM inference_turns WHERE session=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated_budget, budget);
    assert_eq!(migrated_usage, usage);
    drop(db);
    assert_eq!(json(migrate().arg("--apply"), 0), report);
    // Recreate the boundary after Git relocation and before an import commit.
    let failed_import = Connection::open(a.join(".agentflow/registry.sqlite3")).unwrap();
    failed_import.execute_batch("DELETE FROM inference_turns; DELETE FROM orchestration_attempts; DELETE FROM orchestration_tasks; DELETE FROM orchestration_sessions; DELETE FROM evidence; DELETE FROM runs; DELETE FROM workers; DELETE FROM sessions; DELETE FROM migration_imports; CREATE TRIGGER reject_import BEFORE INSERT ON evidence BEGIN SELECT RAISE(ABORT,'fixture interruption'); END;").unwrap();
    drop(failed_import);
    fs::rename(
        a.join(".agentflow/migration.complete.json"),
        a.join(".agentflow/migration.pending.json"),
    )
    .unwrap();
    output(cli(&a).arg("status"), 1);
    output(migrate().arg("--apply"), 1);
    let failed_import = Connection::open(a.join(".agentflow/registry.sqlite3")).unwrap();
    assert_eq!(
        failed_import
            .query_row("SELECT count(*) FROM sessions", [], |row| row
                .get::<_, u32>(0))
            .unwrap(),
        0
    );
    assert!(git(new, &["status", "--porcelain=v1"]) == status);
    failed_import
        .execute_batch("DROP TRIGGER reject_import;")
        .unwrap();
    drop(failed_import);
    assert_eq!(json(migrate().arg("--apply"), 0), report);
    let source = Connection::open(state.join("registry.sqlite3")).unwrap();
    assert_eq!(
        source
            .query_row("SELECT count(*) FROM sessions", [], |row| row
                .get::<_, u32>(0))
            .unwrap(),
        3
    );
    assert!(git(&a, &["status", "--porcelain"]).is_empty());
}
