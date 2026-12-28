#[path = "support/child.rs"]
mod child;
use child::ChildGuard;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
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
                "set -eu\ncmp common.txt artifact\nif test -e broken.txt; then printf 'remove broken fixture marker\\n' >&2; exit 41; fi\n",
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
fn local_policy_is_discovered_from_invocation_directory() {
    let fixture = Fixture::new(&format!("sha256:{}", "a".repeat(64)));
    fs::copy(&fixture.config, fixture.repo.join(".agentflow.toml")).unwrap();
    let mut cli = Command::new(env!("CARGO_BIN_EXE_agentflow"));
    if std::env::var_os("DOCKER_CONFIG").is_none()
        && let Some(home) = std::env::var_os("HOME")
    {
        cli.env("DOCKER_CONFIG", PathBuf::from(home).join(".docker"));
    }
    cli.current_dir(&fixture.repo)
        .env("HOME", fixture.root.join("home"))
        .args(["--json", "quality", "--manifest", &fixture.manifest, "init"]);
    assert_eq!(json(&mut cli, 0)["session"], fixture.session_id);
}

#[test]
#[ignore = "requires Docker and AGENTFLOW_LIVE_BASE, with local disposable SSH signing keys"]
fn verified_proposal_applies_to_a_clean_target_checkout() {
    let base =
        std::env::var("AGENTFLOW_LIVE_BASE").expect("provide a preloaded immutable Linux image ID");
    let fixture = Fixture::new(&base);
    let public_key = |name: &str| {
        fs::read_to_string(fixture.root.join(format!("{name}.pub")))
            .unwrap()
            .split_ascii_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    };
    fs::write(
        &fixture.config,
        format!(
            "[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=10\n\
             [quality]\nbase_image='{base}'\nbuild_script='ci/build.sh'\nunit_script='ci/unit.sh'\n\
             [quality.reviewers.reviewer]\npublic_key='{}'\n\
             [quality.approvers.approver]\npublic_key='{}'\n",
            public_key("reviewer"),
            public_key("approver"),
        ),
    )
    .unwrap();
    json(&mut fixture.quality("init"), 0);

    let one = &fixture.workers[0];
    fs::write(one.join("common.txt"), "one\n").unwrap();
    git(one, &["add", "common.txt"]);
    git(one, &["commit", "-qm", "worker change"]);
    json(fixture.quality("check").args(["--subject", "worker-01"]), 0);
    let (review, proof) = fixture.sign("worker-01", "review", "reviewer", false);
    assert_eq!(
        json(&mut fixture.record(&review, &proof), 0)["eligible"],
        true
    );
    let candidate = json(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01"]),
        0,
    );
    let id = candidate["id"].as_str().unwrap();
    let report = json(fixture.quality("check").args(["--subject", id]), 0);
    for name in ["build", "unit_test", "integration", "regression"] {
        assert_eq!(gate(&report, name)["status"], "passed", "{name}");
    }
    assert_eq!(
        gate(&report, "integration")["execution_run"],
        gate(&report, "unit_test")["execution_run"]
    );
    let (review, proof) = fixture.sign(id, "review", "reviewer", false);
    json(&mut fixture.record(&review, &proof), 0);
    let (approval, proof) = fixture.sign(id, "approval", "approver", false);
    assert_eq!(
        json(&mut fixture.record(&approval, &proof), 0)["eligible"],
        true
    );
    let proposal = json(fixture.integration("proposal").args(["--candidate", id]), 0);
    assert_eq!(
        git(&fixture.repo, &["rev-parse", "HEAD"]),
        fixture.parent_head
    );

    fs::write(fixture.repo.join("untracked.txt"), "keep me\n").unwrap();
    error(
        fixture.integration("apply").args(["--candidate", id]),
        "dirty_repository",
    );
    fs::remove_file(fixture.repo.join("untracked.txt")).unwrap();
    let applied = json(fixture.integration("apply").args(["--candidate", id]), 0);
    assert_eq!(applied["branch"], "primary");
    assert_eq!(applied["previous_revision"], fixture.parent_head);
    assert_eq!(applied["revision"], proposal["candidate"]["revision"]);
    assert_eq!(
        git(&fixture.repo, &["rev-parse", "HEAD"]),
        proposal["candidate"]["revision"].as_str().unwrap()
    );
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("common.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(
        json(fixture.integration("proposal").args(["--candidate", id]), 0)["candidate"],
        proposal["candidate"]
    );
    error(
        fixture.integration("apply").args(["--candidate", id]),
        "gate_blocked",
    );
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
    assert_eq!(gate(&failed, "integration")["status"], "passed", "{failed}");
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

#[test]
#[ignore = "requires Docker and AGENTFLOW_LIVE_BASE, with a local provider fixture and disposable SSH keys"]
fn goal_requires_all_current_proposals_and_explicit_acceptance_across_sessions() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let mut fixture = Fixture::new(&base);
    let auth = fixture.root.join("auth.json");
    fs::write(&auth, "{}").unwrap();
    fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
    let config = fs::read_to_string(&fixture.config).unwrap();
    fs::write(&fixture.config,format!("{config}\n[providers]\ncodex_auth_file={}\n[agents]\nmax_workers=1\ntimeout_seconds=30\nmax_attempts=3\nmax_validation_attempts=3\nmax_repair_attempts=1\nrepair_enabled=true\n[[evidence.artifacts]]\nname='built-artifact'\nphase='build'\npath='artifact'\nformat='text'\nrequired=true\n",serde_json::to_string(&auth).unwrap())).unwrap();
    let provider_dir = fixture.root.join("bin");
    fs::create_dir(&provider_dir).unwrap();
    let calls = fixture.root.join("provider-calls");
    let mut script = String::from(
        "#!/bin/sh\nset -eu\ncase \"$1\" in\n--version) printf '%s\\n' 'codex-cli 0.177.4'; exit ;;\nexec) printf '%s\\n' '--json --ephemeral --output-schema --skip-git-repo-check'; exit ;;\nsandbox) if [ \"$2\" = --help ]; then printf '%s\\n' '--permission-profile --include-managed-config'; fi; exit ;;\nmcp) printf '%s\\n' '[]'; exit ;;\n--strict-config) ;;\n*) exit 88 ;;\nesac\ninput=$(/bin/cat)\n",
    );
    let poll_event =
        serde_json::json!({"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":10}});
    script.push_str(&format!("case \"$input\" in *'\"id\":\"status-poll\"'*) printf '%s\\n' '{poll_event}'; exit ;; esac\n"));
    script.push_str(&format!(
        "printf 'call\\n' >> '{}'\n",
        calls.to_string_lossy().replace('\'', "'\"'\"'")
    ));
    for event in [
        serde_json::json!({"type":"thread.started","thread_id":"d7cf705a-eaa0-4ccf-93a5-2c171f81f410"}),
        serde_json::json!({"type":"turn.started"}),
    ] {
        script.push_str(&format!("printf '%s\\n' '{event}'\n"));
    }
    let edits = serde_json::json!([{"path":"common.txt","content":"one\ntwo\n"},{"path":"feature-a.txt","content":"a\n"},{"path":"feature-b.txt","content":"b\n"}]);
    let mut broken = edits.clone();
    broken
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"path":"broken.txt","content":"repair fixture\n"}));
    let proposal = |edits: Value| serde_json::json!({"type":"item.completed","item":{"type":"agent_message","text":serde_json::json!({"edits":edits}).to_string()}});
    let repair = proposal(serde_json::json!([{"path":"broken.txt","content":null}]));
    let broken = proposal(broken);
    let success = proposal(edits);
    script.push_str(&format!("case \"$input\" in *'\"repair\":'*) printf '%s\\n' '{repair}' ;; *'\"id\":\"first-goal-task\"'*) printf '%s\\n' '{broken}' ;; *) printf '%s\\n' '{success}' ;; esac\n"));
    let usage = serde_json::json!({"type":"turn.completed","usage":{"input_tokens":80,"cached_input_tokens":20,"output_tokens":20}});
    script.push_str(&format!("printf '%s\\n' '{usage}'\n"));
    let provider = provider_dir.join("codex");
    fs::write(&provider, script).unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![provider_dir];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();

    let goal = json(
        fixture.cli().args([
            "goal",
            "create",
            "--external-id",
            "host:integration-fixture",
            "--objective",
            "Deliver two verified sessions",
            "--acceptance",
            "First revision accepted",
            "--acceptance",
            "Second revision accepted",
            "--budget-mode",
            "best-effort",
            "--max-total-tokens",
            "300",
            "--max-output-tokens",
            "60",
            "--max-repair-attempts",
            "1",
        ]),
        0,
    );
    let goal_id = goal["id"].as_str().unwrap();
    let orchestrate = |fixture: &Fixture, task: &str| {
        let plan = fixture.root.join(format!("{task}.toml"));
        fs::write(&plan,format!("[inference_budget]\nmode='best_effort'\nmax_total_tokens=200\n[validation]\nbase_image='{base}'\nbuild_script='ci/build.sh'\ntest_script='ci/unit.sh'\n[[tasks]]\nid='{task}'\nworker='worker-01'\ndescription='Implement fixture'\nacceptance=['Build and unit gate pass']\nscope=['common.txt','feature-a.txt','feature-b.txt','broken.txt']\n[tasks.inference_budget]\nmode='best_effort'\nmax_output_tokens=40\n")).unwrap();
        let mut command = fixture.cli();
        command
            .env("PATH", &path)
            .args(["orchestrate", "--manifest", &fixture.manifest, "--plan"])
            .arg(plan)
            .args(["--allow-remote-inference", "--wait", "--goal", goal_id]);
        let report = if task == "first-goal-task" {
            let blocker = uuid::Uuid::new_v4().to_string();
            let db = Connection::open(fixture.state.join("registry.sqlite3")).unwrap();
            db.execute("INSERT INTO orchestration_sessions(id,manifest,plan_digest,provider) VALUES(?1,'fixture','fixture','codex')",[&blocker]).unwrap();
            db.execute("INSERT INTO orchestration_tasks(session,id,worker,priority,state,agent_limit) VALUES(?1,'capacity-holder','worker-01',100,'running',1)",[&blocker]).unwrap();
            drop(db);
            let mut watcher = ChildGuard::start(fixture.cli().args([
                "session",
                "watch",
                "--id",
                &fixture.session_id,
                "--follow",
                "--jsonl",
            ]));
            let stream = BufReader::new(watcher.take_stdout());
            let (send, receive) = mpsc::channel::<Value>();
            let reader = std::thread::spawn(move || {
                for line in stream.lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    if send.send(serde_json::from_str(&line).unwrap()).is_err() {
                        break;
                    }
                }
            });
            let supervisor = ChildGuard::start(&mut command);
            let deferred = loop {
                let event = receive
                    .recv_timeout(Duration::from_secs(45))
                    .expect("Goal resource deferral");
                if event["event_type"] == "task.deferred" && event["task_id"] == task {
                    break event;
                }
            };
            assert!(
                !calls.exists(),
                "wait admission must not dispatch a provider"
            );
            let during_wait = json(fixture.cli().args(["status"]), 0);
            // Defined polling baseline: three fixture model status requests at
            // the same deferred checkpoint, with actual fixture usage receipts.
            let mut baseline_tokens = 0;
            for _ in 0..3 {
                let mut model = Command::new(&provider)
                    .arg("--strict-config")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                model
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(br#"{"task":{"id":"status-poll"}}"#)
                    .unwrap();
                let response = model.wait_with_output().unwrap();
                assert!(response.status.success());
                let receipt: Value = serde_json::from_slice(&response.stdout).unwrap();
                baseline_tokens += receipt["usage"]["input_tokens"].as_u64().unwrap()
                    + receipt["usage"]["output_tokens"].as_u64().unwrap();
            }
            assert_eq!(baseline_tokens, 150);
            let db = Connection::open(fixture.state.join("registry.sqlite3")).unwrap();
            db.execute("UPDATE orchestration_tasks SET state='passed' WHERE session=?1 AND id='capacity-holder'",[&blocker]).unwrap();
            drop(db);
            let waited_output = fixture
                .cli()
                .args([
                    "session",
                    "wait",
                    "--id",
                    &fixture.session_id,
                    "--until",
                    "terminal",
                    "--timeout-seconds",
                    "60",
                ])
                .output()
                .unwrap();
            if !waited_output.status.success() {
                let status = json(
                    fixture
                        .cli()
                        .args(["session", "status", "--id", &fixture.session_id]),
                    0,
                );
                let replay = output(
                    fixture.cli().args([
                        "session",
                        "watch",
                        "--id",
                        &fixture.session_id,
                        "--jsonl",
                    ]),
                    0,
                );
                supervisor.interrupt();
                let stopped = supervisor.finish();
                panic!(
                    "Goal wait failed: {}\nstatus: {status}\ncoordinator: {}\nevents: {}",
                    String::from_utf8_lossy(&waited_output.stdout),
                    String::from_utf8_lossy(&stopped.stderr),
                    String::from_utf8_lossy(&replay.stdout)
                );
            }
            let waited: Value = serde_json::from_slice(&waited_output.stdout).unwrap();
            let complete = supervisor.finish();
            assert_eq!(
                complete.status.code(),
                Some(0),
                "{}",
                String::from_utf8_lossy(&complete.stderr)
            );
            watcher.interrupt();
            assert_eq!(watcher.finish().status.code(), Some(130));
            reader.join().unwrap();
            let replay = output(
                fixture.cli().args([
                    "session",
                    "watch",
                    "--id",
                    &fixture.session_id,
                    "--after",
                    &deferred["sequence"].as_u64().unwrap().to_string(),
                    "--jsonl",
                ]),
                0,
            );
            let events: Vec<Value> = String::from_utf8(replay.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert!(
                events
                    .iter()
                    .any(|e| e["event_type"] == "task.repair_requested")
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e["event_type"] == "session.completed")
                    .count(),
                1
            );
            assert!(
                events
                    .windows(2)
                    .all(|pair| pair[0]["sequence"].as_u64().unwrap()
                        < pair[1]["sequence"].as_u64().unwrap())
            );
            let start = events
                .iter()
                .find(|e| {
                    e["event_type"] == "task.transition" && e["payload"]["state"] == "running"
                })
                .unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["event_type"] == "inference.usage_recorded")
                    .count(),
                2
            );
            let delay = start["recorded_at_ms"]
                .as_u64()
                .unwrap()
                .saturating_sub(deferred["recorded_at_ms"].as_u64().unwrap());
            eprintln!(
                "Phase 13 Goal wait: deferral {} ms; delivery {} ms; 0 idle provider calls versus 3 deterministic polling calls / {} fixture tokens; wait sample CPU {:?}, memory headroom {:?}, storage {:?}",
                delay,
                waited["event_latency_ms"],
                baseline_tokens,
                during_wait["engines"][0]["report"]["sample"]["host_cpu_used_percent"],
                during_wait["engines"][0]["report"]["sample"]["host_memory_headroom_bytes"],
                during_wait["engines"][0]["report"]["sample"]["workspace_filesystem"]["available_bytes"]
            );
            serde_json::from_slice(&complete.stdout).unwrap()
        } else {
            json(&mut command, 0)
        };
        assert_eq!(report["goal_id"], goal_id);
        assert_eq!(report["tasks"][0]["state"], "passed");
        if task == "first-goal-task" {
            assert_eq!(report["tasks"][0]["attempts"], 2);
            assert_eq!(report["tasks"][0]["validation_attempts"], 2);
            assert_eq!(
                report["tasks"][0]["inference"]["usage"]["measured_turns"],
                2
            );
            assert_eq!(report["inference"]["accounted_total_tokens"], 200);
        }
        report["tasks"][0]["result_commit"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let qualify_worker = |fixture: &Fixture| {
        json(&mut fixture.quality("init"), 0);
        json(fixture.quality("check").args(["--subject", "worker-01"]), 0);
        let (statement, signature) = fixture.sign("worker-01", "review", "reviewer", false);
        assert_eq!(
            json(&mut fixture.record(&statement, &signature), 0)["eligible"],
            true
        );
    };
    let approve = |fixture: &Fixture, id: &str| {
        json(fixture.quality("check").args(["--subject", id]), 0);
        let (review, signature) = fixture.sign(id, "review", "reviewer", false);
        assert_eq!(
            json(&mut fixture.record(&review, &signature), 0)["eligible"],
            false
        );
        let pending = json(
            fixture.cli().args([
                "goal", "complete", "--id", goal_id, "--accept", "1", "--accept", "2",
            ]),
            1,
        );
        let inspection = pending["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["binding"]["session_id"] == fixture.session_id)
            .unwrap()["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["candidate"]["id"] == id)
            .unwrap();
        assert_eq!(
            gate(&inspection["quality"], "final_approval")["status"],
            "unavailable"
        );
        let (approval, signature) = fixture.sign(id, "approval", "approver", false);
        assert_eq!(
            json(&mut fixture.record(&approval, &signature), 0)["eligible"],
            true
        );
        json(fixture.integration("proposal").args(["--candidate", id]), 0)
    };
    let first_session = fixture.session_id.clone();
    let first_manifest = fixture.manifest.clone();
    let first_commit = orchestrate(&fixture, "first-goal-task");
    qualify_worker(&fixture);
    let first_candidate = json(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01"]),
        0,
    );
    let first_id = first_candidate["id"].as_str().unwrap();
    let no_approval = json(
        fixture.cli().args([
            "goal", "complete", "--id", goal_id, "--accept", "1", "--accept", "2",
        ]),
        1,
    );
    assert_eq!(no_approval["goal"]["status"], "active");
    let first_proposal = approve(&fixture, first_id);
    assert_eq!(
        first_proposal["candidate"]["members"][0]["revision"],
        first_commit
    );
    assert_eq!(first_proposal["approvals"][0]["signer"], "approver");

    git(&fixture.repo, &["branch", "release"]);
    let created = json(
        fixture
            .cli()
            .args(["worktree", "create", "--target-branch", "release"]),
        0,
    );
    fixture.manifest = created["manifest"].as_str().unwrap().to_owned();
    fixture.session_id = created["session_id"].as_str().unwrap().to_owned();
    let second_commit = orchestrate(&fixture, "second-goal-task");
    assert_ne!(first_commit, second_commit);
    qualify_worker(&fixture);
    let stale_candidate = json(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01"]),
        0,
    );
    let stale_id = stale_candidate["id"].as_str().unwrap();
    let stale_proposal = approve(&fixture, stale_id);
    let advanced = git(
        &fixture.repo,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "advance intended target",
        ],
    );
    git(&fixture.repo, &["branch", "-f", "release", &advanced]);
    error(
        fixture
            .integration("proposal")
            .args(["--candidate", stale_id]),
        "gate_blocked",
    );
    error(
        fixture
            .integration("prepare")
            .args(["--worker", "worker-01"]),
        "gate_blocked",
    );
    let stale = json(
        fixture.cli().args([
            "goal", "complete", "--id", goal_id, "--accept", "1", "--accept", "2",
        ]),
        1,
    );
    assert_eq!(stale["goal"]["status"], "active");
    let inspection = stale["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["binding"]["session_id"] == fixture.session_id)
        .unwrap()["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["candidate"]["id"] == stale_id)
        .unwrap();
    assert!(inspection["proposal"].is_null());
    assert_eq!(
        inspection["recorded_assessment"]["id"],
        stale_proposal["assessment"]
    );
    assert!(inspection["recorded_assessment"]["attestations"].as_array().unwrap().iter().any(|attestation|attestation["kind"]=="approval" && attestation["approved"]==true));
    let refreshed = json(
        fixture.integration("prepare").args([
            "--worker",
            "worker-01",
            "--target-branch",
            "release",
        ]),
        0,
    );
    let refreshed_id = refreshed["id"].as_str().unwrap();
    assert_eq!(refreshed["provenance"]["target"]["revision"], advanced);
    assert_eq!(refreshed["provenance"]["pinned_base"], fixture.parent_head);
    let second_proposal = approve(&fixture, refreshed_id);
    assert_eq!(second_proposal["base_revision"], advanced);
    assert_eq!(
        second_proposal["candidate"]["members"][0]["revision"],
        second_commit
    );

    let report = json(
        fixture
            .cli()
            .args(["goal", "report", "--id", "host:integration-fixture"]),
        0,
    );
    assert_eq!(report["ready_for_confirmation"], true, "{report}");
    assert_eq!(report["provider_attempts"], 3);
    assert_eq!(report["inference_tokens"], 300);
    assert_eq!(report["inference_usage_status"], "measured");
    assert_eq!(report["inference_budget"]["remaining_total_tokens"], 0);
    assert_eq!(report["inference_budget"]["remaining_output_tokens"], 0);
    assert_eq!(report["inference_budget"]["repair_attempts"], 1);
    let budget = json(fixture.cli().args(["goal", "budget", "--id", goal_id]), 0);
    assert_eq!(budget["usage"]["measured_turns"], 3);
    assert_eq!(budget["usage"]["measured_input_tokens"], 240);
    assert_eq!(budget["usage"]["measured_output_tokens"], 60);
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let first = sessions
        .iter()
        .find(|session| session["binding"]["session_id"] == first_session)
        .unwrap();
    let second = sessions
        .iter()
        .find(|session| session["binding"]["session_id"] == fixture.session_id)
        .unwrap();
    assert_ne!(
        first["report"]["tasks"][0]["branch"],
        second["report"]["tasks"][0]["branch"]
    );
    assert_eq!(first["verified_candidate"], first_id);
    assert_eq!(second["verified_candidate"], refreshed_id);
    for session in sessions {
        assert!(session["binding"]["provider_config_digest"].is_string());
        assert!(session["report"]["plan_available"].as_bool().unwrap());
        assert!(
            session["report"]["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|run| run["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|file| file["kind"]
                        .as_str()
                        .is_some_and(|kind| kind.contains("built-artifact"))
                        && file["status"] == "available"))
        );
    }
    let pending = json(
        fixture
            .cli()
            .args(["goal", "complete", "--id", goal_id, "--accept", "1"]),
        1,
    );
    assert_eq!(pending["goal"]["status"], "active");
    // Applying the verified candidate moves its target and must not block completion.
    let applied = refreshed["revision"].as_str().unwrap();
    assert_ne!(applied, advanced);
    git(&fixture.repo, &["branch", "-f", "release", applied]);
    let completed = json(
        fixture.cli().args([
            "goal", "complete", "--id", goal_id, "--accept", "1", "--accept", "2",
        ]),
        0,
    );
    assert_eq!(completed["goal"]["status"], "completed");
    assert_eq!(
        completed["goal"]["completion"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        completed["criteria"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["confirmed"] == true)
    );
    assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 3);
    let retained_bytes: u64 = sessions
        .iter()
        .flat_map(|session| session["report"]["runs"].as_array().unwrap())
        .flat_map(|run| run["files"].as_array().unwrap())
        .filter_map(|file| file["size"].as_u64())
        .sum();
    let registry_bytes = fs::metadata(fixture.state.join("registry.sqlite3"))
        .unwrap()
        .len();
    eprintln!(
        "Phase 13 Goal: 3 provider turns / 300 fixture-reported tokens, polling baseline 450; {} retained evidence bytes, {} registry bytes; two verified proposals",
        retained_bytes, registry_bytes
    );
    assert!(retained_bytes > 0);

    let replay = output(
        fixture
            .cli()
            .args(["session", "watch", "--id", &fixture.session_id, "--jsonl"]),
        0,
    );
    assert!(
        String::from_utf8(replay.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|event| event["event_type"] == "goal.completed" && event["goal_id"] == goal_id)
    );
    assert_eq!(
        git(&fixture.repo, &["rev-parse", "HEAD"]),
        fixture.parent_head
    );
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
    let modified = Path::new(first_candidate["worktree"].as_str().unwrap());
    git(
        modified,
        &["commit", "--allow-empty", "-qm", "modified candidate"],
    );
    fixture.manifest = first_manifest;
    error(
        fixture
            .integration("proposal")
            .args(["--candidate", first_id]),
        "gate_blocked",
    );
    let history = json(fixture.cli().args(["goal", "status", "--id", goal_id]), 0);
    assert_eq!(history["goal"]["status"], "completed");
    assert!(!history["blockers"].as_array().unwrap().is_empty());
}
