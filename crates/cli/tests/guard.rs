use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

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

/// Unlike the other fixtures, Git runs with the repository's hooks enabled.
fn git(directory: &Path, args: &[&str], code: i32) -> String {
    let result = output(
        Command::new("git")
            .current_dir(directory)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args),
        code,
    );
    let text = if code == 0 {
        result.stdout
    } else {
        result.stderr
    };
    String::from_utf8(text).unwrap().trim_end().to_owned()
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        // The quote and space exercise the paths embedded in the hook.
        let repo = temp.path().canonicalize().unwrap().join("it's a repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-qb", "main"], 0);
        fs::write(repo.join(".gitignore"), ".agentflow*\n").unwrap();
        fs::write(repo.join("build.sh"), "set -eu\n").unwrap();
        fs::write(repo.join("test.sh"), "set -eu\ntest ! -e broken\n").unwrap();
        git(&repo, &["add", "."], 0);
        git(&repo, &["commit", "-qm", "base"], 0);
        Self { _temp: temp, repo }
    }

    fn agentflow(&self, args: &[&str], code: i32) -> Value {
        let result = output(
            Command::new(env!("CARGO_BIN_EXE_agentflow"))
                .current_dir(&self.repo)
                .arg("--json")
                .args(args),
            code,
        );
        serde_json::from_slice(if code == 0 || result.stderr.is_empty() {
            &result.stdout
        } else {
            &result.stderr
        })
        .unwrap()
    }

    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "main"], 0)
    }
}

fn commit(worker: &Path, file: &str) -> String {
    fs::write(worker.join(file), "content\n").unwrap();
    git(worker, &["add", "."], 0);
    git(worker, &["commit", "-qm", file], 0);
    git(worker, &["rev-parse", "HEAD"], 0)
}

fn worker(session: &Value, index: usize) -> (PathBuf, &str) {
    let tree = &session["worktrees"][index];
    (
        tree["path"].as_str().unwrap().into(),
        tree["branch"].as_str().unwrap(),
    )
}

#[test]
fn guard_refuses_unvalidated_workers_and_leaves_other_git_work_alone() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    let session = fixture.agentflow(&["worktree", "create", "--count", "2"], 0);
    let foreign = repo.join(".git/hooks/reference-transaction");
    fs::write(&foreign, "#!/bin/sh\n").unwrap();
    fixture.agentflow(&["guard", "install"], 1);
    assert_eq!(fs::read_to_string(&foreign).unwrap(), "#!/bin/sh\n");
    fs::remove_file(&foreign).unwrap();
    fixture.agentflow(&["guard", "install"], 0);
    fixture.agentflow(&["guard", "install"], 0);

    let (path, branch) = worker(&session, 0);
    let tip = commit(&path, "feature");
    let base = fixture.head();
    for args in [
        &["merge", "--ff-only", branch][..],
        &["merge", "--no-ff", "--no-edit", branch],
        &["branch", "copy", branch],
    ] {
        let refused = git(repo, args, 128);
        assert!(refused.contains(&tip), "{refused}");
        assert!(refused.contains("agentflow guard: refused"), "{refused}");
        git(repo, &["reset", "-q", "--merge"], 0);
        assert_eq!(fixture.head(), base);
    }

    // The branch has moved on, but its earlier commit is still an unvalidated worker commit.
    commit(&path, "later");
    let refused = git(repo, &["merge", "--ff-only", &tip], 128);
    assert!(refused.contains(&tip), "{refused}");
    assert_eq!(fixture.head(), base);

    // Ordinary commits, branches and merges pass, including one that brings in the
    // base commit of a worker without commits of its own.
    git(repo, &["checkout", "-q", "--orphan", "other"], 0);
    git(repo, &["commit", "-qm", "unrelated root"], 0);
    git(
        repo,
        &[
            "merge",
            "-q",
            "--no-edit",
            "--allow-unrelated-histories",
            "main",
        ],
        0,
    );
    git(repo, &["checkout", "-q", "main"], 0);
    git(repo, &["branch", "-D", "other"], 0);
    fixture.agentflow(&["worktree", "create"], 0);

    let error = fixture.agentflow(&["run", "--manifest", "unused", "--worker", "worker-01"], 2);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("validation.base_image")
    );
}

#[test]
#[ignore = "requires a local Docker Engine and a preloaded AGENTFLOW_LIVE_BASE image"]
fn guard_admits_only_the_exact_commit_that_passed() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".agentflow.toml"),
        format!(
            "[validation]\nbase_image='{base}'\nbuild_script='build.sh'\ntest_script='test.sh'\n"
        ),
    )
    .unwrap();
    let session = fixture.agentflow(&["worktree", "create", "--count", "2"], 0);
    fixture.agentflow(&["guard", "install"], 0);
    let manifest = session["manifest"].as_str().unwrap();
    let run = |worker, code| {
        fixture.agentflow(&["run", "--manifest", manifest, "--worker", worker], code)
    };

    let (good, good_branch) = worker(&session, 0);
    let (bad, bad_branch) = worker(&session, 1);
    let tip = commit(&good, "feature");
    commit(&bad, "broken");
    run("worker-01", 0);
    run("worker-02", 1);
    let verified = fixture.agentflow(&["evidence", "verify", "--revision", &tip], 0);
    assert_eq!(verified["revision"], tip);
    git(
        &fixture.repo,
        &["merge", "-q", "--no-edit", bad_branch],
        128,
    );
    git(&fixture.repo, &["merge", "-q", "--no-edit", good_branch], 0);
    assert_eq!(fixture.head(), tip);
    commit(&good, "later");
    git(&fixture.repo, &["merge", "-q", good_branch], 128);
    assert_eq!(fixture.head(), tip);
}
