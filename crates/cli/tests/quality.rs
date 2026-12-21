use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use rusqlite::Connection;
use serde_json::Value;

fn output(command: &mut Command, expected: i32) -> Output {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{command:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json(command: &mut Command, expected: i32) -> Value {
    serde_json::from_slice(&output(command, expected).stdout).unwrap()
}

fn git(root: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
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
    String::from_utf8(output(&mut cmd, 0).stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    state: PathBuf,
    config: PathBuf,
    manifest: String,
    session_id: String,
    parent_head: String,
    workers: [PathBuf; 2],
}

impl Fixture {
    fn new(base: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let state = repo.join(".agentflow");
        let config = root.join("agentflow.toml");
        for path in [&repo, &root.join("home")] {
            fs::create_dir(path).unwrap();
        }
        let key = |name: &str| {
            let path = root.join(name);
            output(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                    .arg(&path),
                0,
            );
            let public = fs::read_to_string(path.with_extension("pub")).unwrap();
            public
                .split_ascii_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        };
        let review_key = key("reviewer");
        let final_key = key("approver");
        let self_key = key("affiliate");
        fs::write(&config, format!(
            "[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=10\n\
             [quality]\nbase_image='{base}'\nbuild_script='ci/build.sh'\nunit_script='ci/unit.sh'\nintegration_script='ci/integration.sh'\nregression_script='ci/regression.sh'\n\
             [quality.static_analysis]\nscript='ci/static.sh'\nrequired=true\n\
             [quality.security]\nscript='ci/security.sh'\nrequired=true\n\
             [quality.reviewers.reviewer]\npublic_key='{review_key}'\n\
             [quality.reviewers.affiliate]\npublic_key='{self_key}'\nworker='worker-01'\n\
             [quality.approvers.approver]\npublic_key='{final_key}'\n",
        )).unwrap();

        fs::create_dir(repo.join("ci")).unwrap();
        for (path, content) in [
            ("common.txt", "base\n"),
            ("baseline.txt", "baseline\n"),
            ("ci/build.sh", "set -eu\ncat common.txt > artifact\n"),
            (
                "ci/unit.sh",
                "set -eu\ncmp common.txt artifact\nif test -e broken.txt; then exit 41; fi\n",
            ),
            ("ci/static.sh", "set -eu\ntest -s common.txt\n"),
            ("ci/security.sh", "set -eu\ntest ! -e private.pem\n"),
            (
                "ci/integration.sh",
                "set -eu\ntest -e feature-a.txt\ntest -e feature-b.txt\nprintf 'one\\ntwo\\n' | cmp - artifact\n",
            ),
            (
                "ci/regression.sh",
                "set -eu\nprintf 'baseline\\n' | cmp - baseline.txt\n",
            ),
        ] {
            fs::write(repo.join(path), content).unwrap();
        }
        git(&repo, &["init", "-qb", "primary"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "fixture base"]);
        let parent_head = git(&repo, &["rev-parse", "HEAD"]);
        let created = json(
            cli_at(&root, &config)
                .arg("--repo")
                .arg(&repo)
                .args(["worktree", "create", "--count", "2"]),
            0,
        );
        let workers = [0, 1]
            .map(|index| PathBuf::from(created["worktrees"][index]["path"].as_str().unwrap()));
        Self {
            _temp: temp,
            root,
            repo,
            state,
            config,
            manifest: created["manifest"].as_str().unwrap().into(),
            session_id: created["session_id"].as_str().unwrap().into(),
            parent_head,
            workers,
        }
    }

    fn cli(&self) -> Command {
        cli_at(&self.root, &self.config)
    }

    fn quality(&self, action: &str) -> Command {
        let mut cli = self.cli();
        cli.args(["quality", "--manifest", &self.manifest, action]);
        cli
    }

    fn integration(&self, action: &str) -> Command {
        let mut cli = self.cli();
        cli.args(["integrate", "--manifest", &self.manifest, action]);
        cli
    }

    fn sign(&self, subject: &str, kind: &str, signer: &str, protected: bool) -> (PathBuf, PathBuf) {
        self.sign_decision(subject, kind, signer, true, protected)
    }

    fn sign_decision(
        &self,
        subject: &str,
        kind: &str,
        signer: &str,
        approve: bool,
        protected: bool,
    ) -> (PathBuf, PathBuf) {
        let mut cli = self.quality("statement");
        cli.args(["--subject", subject, "--kind", kind, "--signer", signer]);
        if !approve {
            cli.arg("--reject");
        }
        if protected {
            cli.arg("--approve-protected-changes");
        }
        let statement = output(&mut cli, 0).stdout;
        let path = self.root.join(format!("{subject}-{kind}.json"));
        fs::write(&path, statement).unwrap();
        let signature = self.signature(&path, signer, "agentflow-quality-v1");
        (path, signature)
    }

    fn signature(&self, path: &Path, signer: &str, namespace: &str) -> PathBuf {
        let signature = path.with_extension("json.sig");
        if signature.exists() {
            fs::remove_file(&signature).unwrap();
        }
        output(
            Command::new("ssh-keygen")
                .args(["-Y", "sign", "-f"])
                .arg(self.root.join(signer))
                .args(["-n", namespace])
                .arg(path),
            0,
        );
        signature
    }

    fn record(&self, statement: &Path, signature: &Path) -> Command {
        let mut cli = self.quality("record");
        cli.arg("--statement")
            .arg(statement)
            .arg("--signature")
            .arg(signature);
        cli
    }
}

fn cli_at(root: &Path, config: &Path) -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_agentflow"));
    if std::env::var_os("DOCKER_CONFIG").is_none()
        && let Some(home) = std::env::var_os("HOME")
    {
        cli.env("DOCKER_CONFIG", PathBuf::from(home).join(".docker"));
    }
    cli.current_dir(root.join("repo"))
        .env("HOME", root.join("home"))
        .args(["--json", "--config"])
        .arg(config);
    cli
}

fn gate<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["gates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|value| value["gate"] == name)
        .unwrap()
}

fn error(command: &mut Command, code: &str) {
    let report: Value = serde_json::from_slice(&output(command, 1).stderr).unwrap();
    assert_eq!(report["error"]["code"], code);
}

#[test]
fn quality_requires_explicit_policy() {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_agentflow"));
    let denied = output(
        cli.args(["--json", "quality", "--manifest", "unused", "init"]),
        2,
    );
    let report: Value = serde_json::from_slice(&denied.stderr).unwrap();
    assert_eq!(report["error"]["code"], "invalid_config");
}

#[test]
#[ignore = "requires Docker and AGENTFLOW_LIVE_BASE, with local disposable SSH signing keys"]
fn verified_integration_requires_current_signed_gates_and_rebuilds_after_conflict() {
    let base =
        std::env::var("AGENTFLOW_LIVE_BASE").expect("provide a preloaded immutable Linux image ID");
    let fixture = Fixture::new(&base);
    assert_eq!(
        json(&mut fixture.quality("init"), 0)["session"],
        fixture.session_id
    );

    let [one, two] = &fixture.workers;
    fs::write(one.join("common.txt"), "one\n").unwrap();
    fs::write(one.join("feature-a.txt"), "a\n").unwrap();
    fs::write(
        one.join("ci/static.sh"),
        "# reviewed script change\nset -eu\ntest -s common.txt\n",
    )
    .unwrap();
    git(one, &["add", "."]);
    git(one, &["commit", "-qm", "first worker"]);
    fs::write(two.join("common.txt"), "two\n").unwrap();
    fs::write(two.join("feature-b.txt"), "b\n").unwrap();
    fs::write(two.join("broken.txt"), "fixture failure\n").unwrap();
    git(two, &["add", "."]);
    git(two, &["commit", "-qm", "second worker failed validation"]);

    let bad = json(fixture.quality("check").args(["--subject", "worker-02"]), 1);
    assert_eq!(gate(&bad, "unit_test")["exit_code"], 41);
    assert_eq!(gate(&bad, "unit_test")["status"], "failed");
    error(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-02"]),
        "gate_blocked",
    );

    let first = json(fixture.quality("check").args(["--subject", "worker-01"]), 0);
    assert_eq!(
        first["protected_changes"],
        serde_json::json!(["ci/static.sh"])
    );
    assert_eq!(gate(&first, "independent_review")["status"], "unavailable");
    error(
        fixture.quality("statement").args([
            "--subject",
            "worker-01",
            "--kind",
            "review",
            "--signer",
            "affiliate",
            "--approve-protected-changes",
        ]),
        "invalid_attestation",
    );
    error(
        fixture.quality("statement").args([
            "--subject",
            "worker-01",
            "--kind",
            "review",
            "--signer",
            "reviewer",
        ]),
        "invalid_attestation",
    );
    let (old_review, old_proof) = fixture.sign("worker-01", "review", "reviewer", true);
    for (name, signer, namespace) in [
        ("wrong-key.json", "approver", "agentflow-quality-v1"),
        ("wrong-namespace.json", "reviewer", "agentflow-fixture"),
    ] {
        let copy = fixture.root.join(name);
        fs::copy(&old_review, &copy).unwrap();
        let proof = fixture.signature(&copy, signer, namespace);
        error(
            &mut fixture.record(&old_review, &proof),
            "invalid_attestation",
        );
    }
    let changed = fixture.root.join("changed-bytes.json");
    let mut bytes = fs::read(&old_review).unwrap();
    bytes.push(b' ');
    fs::write(&changed, bytes).unwrap();
    error(
        &mut fixture.record(&changed, &old_proof),
        "invalid_attestation",
    );
    assert_eq!(
        json(&mut fixture.record(&old_review, &old_proof), 0)["eligible"],
        true
    );

    git(
        one,
        &["commit", "--allow-empty", "-qm", "advance worker revision"],
    );
    assert_eq!(
        json(
            fixture.quality("status").args(["--subject", "worker-01"]),
            1
        )["assessment"],
        Value::Null
    );
    error(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01"]),
        "gate_blocked",
    );
    json(fixture.quality("check").args(["--subject", "worker-01"]), 0);
    error(
        &mut fixture.record(&old_review, &old_proof),
        "invalid_attestation",
    );
    let (review, proof) = fixture.sign("worker-01", "review", "reviewer", true);
    assert_eq!(
        json(&mut fixture.record(&review, &proof), 0)["eligible"],
        true
    );

    git(two, &["rm", "--", "broken.txt"]);
    git(two, &["commit", "-qm", "correct the unit failure"]);
    json(fixture.quality("check").args(["--subject", "worker-02"]), 0);
    let (review, proof) = fixture.sign("worker-02", "review", "reviewer", false);
    assert_eq!(
        json(&mut fixture.record(&review, &proof), 0)["eligible"],
        true
    );
    let worker_revisions = [
        git(one, &["rev-parse", "HEAD"]),
        git(two, &["rev-parse", "HEAD"]),
    ];

    let conflict = json(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01", "--worker", "worker-02"]),
        1,
    );
    assert_eq!(conflict["state"], "conflicted");
    let id = conflict["id"].as_str().unwrap();
    let action = json(
        fixture.cli().args([
            "session",
            "wait",
            "--id",
            &fixture.session_id,
            "--until",
            "action-required",
            "--timeout-seconds",
            "0",
        ]),
        0,
    );
    assert_eq!(action["event"]["reason"]["code"], "integration_conflict");
    assert_eq!(action["event"]["payload"]["candidate_id"], id);
    let merged_path = Path::new(conflict["worktree"].as_str().unwrap());
    let unresolved = git(merged_path, &["ls-files", "--unmerged"]);
    assert!(!unresolved.is_empty());
    let recovery = json(fixture.cli().args(["recover", "--apply"]), 1);
    assert_eq!(recovery["integrations"][0]["id"], id);
    assert_eq!(recovery["integrations"][0]["state"], "conflicted");
    assert!(
        recovery["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| {
                session["id"] == id && session["workspaces"][0]["state"] == "conflicted"
            })
    );
    assert_eq!(git(merged_path, &["ls-files", "--unmerged"]), unresolved);
    error(
        fixture.quality("check").args(["--subject", id]),
        "gate_blocked",
    );
    fs::write(merged_path.join("common.txt"), "one\ntwo\n").unwrap();
    git(merged_path, &["add", "--", "common.txt"]);
    let candidate = json(fixture.integration("resume").args(["--candidate", id]), 0);
    assert_eq!(candidate["state"], "merged");

    let report = json(fixture.quality("check").args(["--subject", id]), 0);
    assert_eq!(report["revision"], candidate["revision"]);
    for name in [
        "build",
        "unit_test",
        "static_analysis",
        "security",
        "integration",
        "regression",
    ] {
        let gate = gate(&report, name);
        assert_eq!(gate["status"], "passed", "{gate}");
        assert_eq!(gate["exit_code"], 0);
        let db = Connection::open(fixture.state.join("registry.sqlite3")).unwrap();
        let revision: String = db
            .query_row(
                "SELECT revision FROM runs WHERE id=?1",
                [gate["execution_run"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revision, candidate["revision"]);
    }
    error(
        fixture.quality("statement").args([
            "--subject",
            id,
            "--kind",
            "approval",
            "--signer",
            "approver",
        ]),
        "gate_blocked",
    );
    error(
        fixture.integration("proposal").args(["--candidate", id]),
        "gate_blocked",
    );
    let (review, proof) = fixture.sign(id, "review", "reviewer", true);
    assert_eq!(
        json(&mut fixture.record(&review, &proof), 0)["eligible"],
        false
    );
    let (approval, proof) = fixture.sign(id, "approval", "approver", false);
    assert_eq!(
        json(&mut fixture.record(&approval, &proof), 0)["eligible"],
        true
    );
    let proposal = json(fixture.integration("proposal").args(["--candidate", id]), 0);
    assert_eq!(proposal["candidate"]["revision"], candidate["revision"]);
    assert_eq!(proposal["base_revision"], fixture.parent_head);
    assert_eq!(
        git(&fixture.repo, &["rev-parse", "HEAD"]),
        fixture.parent_head
    );
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
    assert_eq!(git(one, &["rev-parse", "HEAD"]), worker_revisions[0]);
    assert_eq!(git(two, &["rev-parse", "HEAD"]), worker_revisions[1]);
    let run = gate(&report, "build")["execution_run"].as_str().unwrap();
    let durable = json(fixture.cli().args(["evidence", "show", "--run", run]), 0);
    let log = durable["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["kind"] == "build_log")
        .unwrap();
    let log = fixture.state.join(log["relative_path"].as_str().unwrap());
    let original = fs::read(&log).unwrap();
    fs::write(&log, "tampered").unwrap();
    error(
        fixture.integration("proposal").args(["--candidate", id]),
        "gate_blocked",
    );
    fs::write(&log, original).unwrap();
    assert_eq!(
        json(fixture.integration("proposal").args(["--candidate", id]), 0)["candidate"]["revision"],
        candidate["revision"]
    );

    let bad = json(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01", "--worker", "worker-02"]),
        1,
    );
    let bad_id = bad["id"].as_str().unwrap();
    let bad_tree = Path::new(bad["worktree"].as_str().unwrap());
    fs::write(bad_tree.join("common.txt"), "one\ntwo\n").unwrap();
    fs::write(bad_tree.join("baseline.txt"), "regressed\n").unwrap();
    git(bad_tree, &["add", "--", "common.txt", "baseline.txt"]);
    json(
        fixture.integration("resume").args(["--candidate", bad_id]),
        0,
    );
    let failed = json(fixture.quality("check").args(["--subject", bad_id]), 1);
    assert_eq!(gate(&failed, "integration")["status"], "passed");
    assert_eq!(gate(&failed, "regression")["status"], "failed");
    assert_eq!(gate(&failed, "regression")["exit_code"], 1);
    error(
        fixture.quality("statement").args([
            "--subject",
            bad_id,
            "--kind",
            "review",
            "--signer",
            "reviewer",
            "--approve-protected-changes",
        ]),
        "gate_blocked",
    );
    error(
        fixture
            .integration("proposal")
            .args(["--candidate", bad_id]),
        "gate_blocked",
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("baseline.txt")).unwrap(),
        "baseline\n"
    );

    let (rejection, signature) = fixture.sign_decision(id, "approval", "approver", false, false);
    let veto = json(&mut fixture.record(&rejection, &signature), 0);
    assert_eq!(gate(&veto, "final_approval")["status"], "failed");
    assert_eq!(veto["eligible"], false);
    error(
        fixture.integration("proposal").args(["--candidate", id]),
        "gate_blocked",
    );
}
