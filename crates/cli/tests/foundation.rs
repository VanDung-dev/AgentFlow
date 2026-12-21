use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    repo: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("parent checkout");
        let root = temp.path().canonicalize().unwrap().join("worker worktrees");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&root).unwrap();
        git(&repo, &["init", "-q", "-b", "primary"]);
        git(&repo, &["config", "user.name", "AgentFlow Test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("payload.txt"), "committed\n").unwrap();
        git(&repo, &["add", "--", "payload.txt"]);
        git(&repo, &["commit", "-qm", "seed"]);
        Self { temp, repo, root }
    }

    fn cli(&self) -> Command {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_agentflow"));
        cli.args(["--repo"]).arg(&self.repo);
        cli
    }

    fn worktree(&self) -> Command {
        let mut cli = self.cli();
        cli.args(["--json", "worktree", "create", "--root"])
            .arg(&self.root);
        cli
    }

    fn shim(&self, name: &str, content: &str) -> PathBuf {
        let bin = self.temp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        executable(&bin.join(name), content);
        bin
    }
}

fn executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stdout(output: Output) -> Value {
    assert!(
        output.status.success(),
        "AgentFlow error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stderr(output: Output, code: i32) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty());
    serde_json::from_slice(&output.stderr).unwrap()
}

fn path(value: &Value) -> &Path {
    Path::new(value.as_str().unwrap())
}

#[test]
fn creates_independent_worktrees_and_preserves_parent_branch_content_and_index() {
    let fixture = Fixture::new();
    let branch = git(&fixture.repo, &["symbolic-ref", "HEAD"]);
    let base = git(&fixture.repo, &["rev-parse", "HEAD"]);
    let index = fs::read(fixture.repo.join(".git/index")).unwrap();
    let session = stdout(fixture.worktree().args(["--count", "2"]).output().unwrap());
    let workers = session["worktrees"].as_array().unwrap();
    assert_eq!(workers.len(), 2);
    assert_eq!(
        session["base_commit"].as_str().unwrap().as_bytes(),
        base.strip_suffix(b"\n").unwrap()
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(path(&session["manifest"])).unwrap()).unwrap();
    assert_eq!(manifest, session);
    assert_ne!(workers[0]["branch"], workers[1]["branch"]);
    for worker in workers {
        assert_eq!(worker["state"], "created");
        let workspace = path(&worker["path"]);
        assert_eq!(git(workspace, &["rev-parse", "HEAD"]), base);
        assert_eq!(
            git(workspace, &["symbolic-ref", "--short", "HEAD"]),
            format!("{}\n", worker["branch"].as_str().unwrap()).as_bytes()
        );
        assert_eq!(
            fs::read(workspace.join("payload.txt")).unwrap(),
            b"committed\n"
        );
        assert!(git(workspace, &["status", "--porcelain=v1"]).is_empty());
    }
    fs::write(
        path(&workers[0]["path"]).join("payload.txt"),
        b"worker one\n",
    )
    .unwrap();
    assert_eq!(
        fs::read(path(&workers[1]["path"]).join("payload.txt")).unwrap(),
        b"committed\n"
    );
    assert_eq!(
        fs::read(fixture.repo.join("payload.txt")).unwrap(),
        b"committed\n"
    );
    assert_eq!(git(&fixture.repo, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&fixture.repo, &["rev-parse", "HEAD"]), base);
    assert_eq!(fs::read(fixture.repo.join(".git/index")).unwrap(), index);
    assert!(git(&fixture.repo, &["status", "--porcelain=v1"]).is_empty());
    let second = stdout(fixture.worktree().output().unwrap());
    assert_ne!(session["session_id"], second["session_id"]);
    assert_ne!(workers[0]["path"], second["worktrees"][0]["path"]);
}

#[test]
fn source_and_target_provenance_handles_branch_names_and_detached_head() {
    let fixture = Fixture::new();
    let base = String::from_utf8(git(&fixture.repo, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    git(&fixture.repo, &["branch", "release"]);
    for branch in ["main", "master", "feature/next"] {
        git(&fixture.repo, &["checkout", "-qb", branch]);
        let session = stdout(fixture.worktree().output().unwrap());
        let origin = &session["provenance"];
        assert_eq!(origin["source_branch"], branch);
        assert_eq!(origin["pinned_base"], base);
        assert_eq!(origin["target"]["branch"], branch);
        assert_eq!(origin["target"]["revision"], base);
        let explicit = stdout(
            fixture
                .worktree()
                .args(["--target-branch", "release"])
                .output()
                .unwrap(),
        );
        assert_eq!(explicit["provenance"]["source_branch"], branch);
        assert_eq!(explicit["provenance"]["target"]["branch"], "release");
    }
    git(&fixture.repo, &["checkout", "--detach", "HEAD"]);
    let detached = stdout(fixture.worktree().output().unwrap());
    assert!(detached["provenance"]["source_branch"].is_null());
    assert!(detached["provenance"]["target"].is_null());
    let explicit = stdout(
        fixture
            .worktree()
            .args(["--target-branch", "release"])
            .output()
            .unwrap(),
    );
    assert!(explicit["provenance"]["source_branch"].is_null());
    assert_eq!(explicit["provenance"]["target"]["revision"], base);
    assert_eq!(
        git(&fixture.repo, &["rev-parse", "HEAD"]),
        format!("{base}\n").as_bytes()
    );
    assert!(git(&fixture.repo, &["status", "--porcelain"]).is_empty());
}

#[test]
fn dirty_initialization_requires_policy_and_uses_only_committed_head() {
    let fixture = Fixture::new();
    fs::write(fixture.repo.join("payload.txt"), "staged\n").unwrap();
    git(&fixture.repo, &["add", "--", "payload.txt"]);
    fs::write(fixture.repo.join("payload.txt"), "unstaged\n").unwrap();
    fs::write(fixture.repo.join("local.txt"), "untracked\n").unwrap();
    let before = git(&fixture.repo, &["status", "--porcelain=v1"]);
    let rejected = stderr(fixture.worktree().output().unwrap(), 1);
    assert_eq!(rejected["error"]["code"], "dirty_repository");
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
    let config = fixture.temp.path().join("policy.toml");
    fs::write(
        &config,
        format!(
            "[git]\ndirty_policy = 'committed_head'\nworkspace_root = {}\n",
            serde_json::to_string(fixture.root.to_str().unwrap()).unwrap()
        ),
    )
    .unwrap();
    let result = stdout(
        fixture
            .cli()
            .arg("--config")
            .arg(config)
            .args(["--json", "worktree", "create"])
            .output()
            .unwrap(),
    );
    assert_eq!(result["parent_had_changes"], true);
    let worker = path(&result["worktrees"][0]["path"]);
    assert_eq!(
        fs::read(worker.join("payload.txt")).unwrap(),
        b"committed\n"
    );
    assert!(!worker.join("local.txt").exists());
    assert_eq!(
        fs::read(fixture.repo.join("payload.txt")).unwrap(),
        b"unstaged\n"
    );
    assert_eq!(
        fs::read(fixture.repo.join("local.txt")).unwrap(),
        b"untracked\n"
    );
    assert_eq!(git(&fixture.repo, &["status", "--porcelain=v1"]), before);
}

#[test]
fn refuses_workspace_roots_inside_existing_checkouts_and_git_metadata() {
    let fixture = Fixture::new();
    let redirected = fixture.temp.path().join("alias");
    symlink(fixture.repo.join(".git"), &redirected).unwrap();
    for root in [&fixture.repo, &redirected] {
        let error = stderr(
            fixture
                .cli()
                .args(["--json", "worktree", "create", "--root"])
                .arg(root)
                .output()
                .unwrap(),
            1,
        );
        assert_eq!(error["error"]["code"], "unsafe_workspace_root");
    }
    let session = stdout(fixture.worktree().output().unwrap());
    let worker = path(&session["worktrees"][0]["path"]);
    let error = stderr(
        fixture
            .cli()
            .args(["--json", "worktree", "create", "--root"])
            .arg(worker)
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(error["error"]["code"], "unsafe_workspace_root");
}

#[test]
fn ignores_inherited_git_overrides_and_disables_hooks_and_checkout_filters() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join(".gitattributes"),
        "payload.txt filter=sentinel\n",
    )
    .unwrap();
    git(&fixture.repo, &["add", "--", ".gitattributes"]);
    git(&fixture.repo, &["commit", "-qm", "attributes"]);
    let hooks = fixture.temp.path().join("hooks");
    fs::create_dir(&hooks).unwrap();
    let marker = fixture.temp.path().join("unexpected-execution");
    let hook = "#!/bin/sh\n: > \"$AGENTFLOW_TEST_MARKER\"\nexit 1\n";
    executable(&hooks.join("reference-transaction"), hook);
    let filter = fixture.temp.path().join("filter");
    executable(&filter, hook);
    git(
        &fixture.repo,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    for key in [
        "filter.sentinel.clean",
        "filter.sentinel.smudge",
        "filter.sentinel.process",
    ] {
        git(&fixture.repo, &["config", key, filter.to_str().unwrap()]);
    }
    git(
        &fixture.repo,
        &["config", "filter.sentinel.required", "true"],
    );
    let result = stdout(
        fixture
            .worktree()
            .env("GIT_DIR", fixture.temp.path().join("nonexistent"))
            .env(
                "GIT_INDEX_FILE",
                fixture.temp.path().join("unexpected-index"),
            )
            .env("AGENTFLOW_TEST_MARKER", &marker)
            .output()
            .unwrap(),
    );
    assert!(!marker.exists());
    assert!(!fixture.temp.path().join("unexpected-index").exists());
    assert_eq!(
        fs::read(path(&result["worktrees"][0]["path"]).join("payload.txt")).unwrap(),
        b"committed\n"
    );
}

#[test]
fn failed_materialization_preserves_the_partial_session_and_original_checkout() {
    let fixture = Fixture::new();
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|path| path.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    let bin = fixture.shim(
        "git",
        r#"#!/bin/sh
case "$PWD" in
    */worker-02)
        for arg in "$@"; do
            if [ "$arg" = read-tree ]; then exit 42; fi
        done
        ;;
esac
exec "$AGENTFLOW_TEST_GIT" "$@"
"#,
    );
    let error = stderr(
        fixture
            .worktree()
            .args(["--count", "2"])
            .env("PATH", bin)
            .env("AGENTFLOW_TEST_GIT", real_git)
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(error["error"]["tool_exit_code"], 42);
    let manifest: Value =
        serde_json::from_slice(&fs::read(path(&error["error"]["session_manifest"])).unwrap())
            .unwrap();
    assert_eq!(manifest["worktrees"][0]["state"], "created");
    assert_eq!(manifest["worktrees"][1]["state"], "planned");
    assert!(
        path(&manifest["worktrees"][0]["path"])
            .join("payload.txt")
            .exists()
    );
    assert!(
        path(&manifest["worktrees"][1]["path"])
            .join(".git")
            .exists()
    );
    assert_eq!(
        git(&fixture.repo, &["symbolic-ref", "--short", "HEAD"]),
        b"primary\n"
    );
    assert!(git(&fixture.repo, &["status", "--porcelain=v1"]).is_empty());
}

#[test]
fn doctor_reports_real_host_git_and_explicitly_unavailable_docker_when_disabled() {
    let fixture = Fixture::new();
    let config = fixture.temp.path().join("policy.toml");
    fs::write(&config, "[docker]\nenabled = false\n").unwrap();
    let report = stdout(
        fixture
            .cli()
            .current_dir(fixture.temp.path())
            .arg("--config")
            .arg(&config)
            .args(["doctor", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(report["schema_version"], 1);
    assert_eq!(
        path(&report["state_root"]),
        fixture
            .temp
            .path()
            .canonicalize()
            .unwrap()
            .join(".agentflow")
    );
    assert_eq!(report["project_id"], Value::Null);
    assert!(!fixture.temp.path().join(".agentflow").exists());
    assert_eq!(report["host"]["operating_system"], std::env::consts::OS);
    let utilization = &report["host"]["cpu"]["utilization_percent"];
    match utilization["status"].as_str() {
        Some("available") => {
            assert!((0.0..=100.0).contains(&utilization["value"].as_f64().unwrap()))
        }
        Some("unavailable") => assert!(utilization["reason"].is_string()),
        status => panic!("Unexpected CPU observation status {status:?}"),
    }
    assert!(
        report["host"]["cpu"]["logical_cores"]["value"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        report["storage"]["selected_filesystem"]["value"]["capacity_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(report["storage"]["workspace_usage"]["status"], "available");
    assert_eq!(report["docker"]["engine_version"]["status"], "unavailable");
    assert_eq!(
        report["git"]["repository"]["value"]["status"]["value"]["has_changes"],
        false
    );
    assert_eq!(
        report["providers"][0]["managed_sessions"]["status"],
        "unavailable"
    );
    let output = fixture
        .cli()
        .arg("--config")
        .arg(config)
        .arg("doctor")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Host\n"));
    assert!(text.contains("Engine unavailable (Docker probes are disabled by policy.)"));
}

#[test]
fn doctor_does_not_contact_remote_docker_endpoints() {
    let fixture = Fixture::new();
    let bin = fixture.shim(
        "docker",
        r#"#!/bin/sh
case "$*" in
    --version) echo 'Docker version fixture' ;;
    "context show") echo remote ;;
    "buildx version") echo 'Buildx version fixture' ;;
    "context inspect "*) echo 'ssh://remote.example.invalid' ;;
    *) : > "$AGENTFLOW_TEST_MARKER"; exit 42 ;;
esac
"#,
    );
    let marker = fixture.temp.path().join("unexpected-engine-call");
    let report = stdout(
        fixture
            .cli()
            .args(["doctor", "--json"])
            .env("PATH", bin)
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .env("AGENTFLOW_TEST_MARKER", &marker)
            .output()
            .unwrap(),
    );
    assert_eq!(report["docker"]["context"]["value"], "remote");
    assert_eq!(
        report["docker"]["endpoint_transport"]["status"],
        "unsupported"
    );
    assert_eq!(report["docker"]["engine_version"]["status"], "unavailable");
    assert!(!marker.exists());
}

#[test]
fn doctor_pins_local_engine_probes_and_reports_distinct_capabilities() {
    let fixture = Fixture::new();
    let bin = fixture.shim("docker", r#"#!/bin/sh
case "$*" in
    --version) echo 'Docker version fixture'; exit ;;
    "context show") echo default; exit ;;
    "buildx version") echo 'Buildx version fixture'; exit ;;
    "context inspect "*) exit 43 ;;
esac
[ "$1" = --host ] && [ "$2" = unix:///fixture/docker.sock ] || exit 44
[ -z "$DOCKER_HOST$DOCKER_CONTEXT" ] || exit 45
shift 2
case "$*" in
    "version --format "*) echo 'fixture-engine' ;;
    "info --format "*) echo '{"architecture":"amd64","operating_system":"linux","logical_cpus":4,"memory_bytes":8589934592}' ;;
    "system df --format json") echo '{"Type":"Build Cache","Size":"20MB","Reclaimable":"5MB"}' ;;
    "buildx inspect default")
        [ -d "$BUILDX_CONFIG" ] && [ -z "$BUILDX_BUILDER" ] || exit 46
        printf 'Driver: docker\n Status: running\n BuildKit version: fixture-buildkit\n'
        ;;
    *) exit 47 ;;
esac
"#);
    let report = stdout(
        fixture
            .cli()
            .args(["doctor", "--json"])
            .env("PATH", bin)
            .env_remove("DOCKER_CONTEXT")
            .env("DOCKER_HOST", "unix:///fixture/docker.sock")
            .env("BUILDX_BUILDER", "unrelated")
            .output()
            .unwrap(),
    );
    let docker = &report["docker"];
    assert_eq!(docker["engine_version"]["value"], "fixture-engine");
    assert_eq!(docker["capacity"]["value"]["logical_cpus"], 4);
    assert_eq!(
        docker["capacity"]["value"]["memory_bytes"],
        8_589_934_592_u64
    );
    assert_eq!(docker["buildkit_version"]["value"], "fixture-buildkit");
    assert_eq!(docker["storage"]["value"][0]["size"], "20MB");
    assert!(!docker.to_string().contains("/fixture/docker.sock"));
}

#[test]
fn git_timeout_is_structured_and_does_not_create_session() {
    let fixture = Fixture::new();
    let bin = fixture.shim("git", "#!/bin/sh\nexec /bin/sleep 10\n");
    let config = fixture.temp.path().join("policy.toml");
    fs::write(&config, "[git]\noperation_timeout_seconds = 1\n").unwrap();
    let result = stderr(
        fixture
            .worktree()
            .arg("--config")
            .arg(config)
            .env("PATH", bin)
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(result["error"]["code"], "timeout");
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
}

#[test]
fn invalid_policy_returns_structured_error_without_echoing_input_values() {
    let fixture = Fixture::new();
    let config = fixture.temp.path().join("policy.toml");
    fs::write(&config, "private_value = 'nonpublic-test-value'\n").unwrap();
    let response = stderr(
        fixture
            .cli()
            .arg("--config")
            .arg(config)
            .args(["--json", "doctor"])
            .output()
            .unwrap(),
        2,
    );
    assert_eq!(response["error"]["code"], "invalid_config");
    assert!(!response.to_string().contains("nonpublic-test-value"));
}

#[test]
fn local_project_initialization_and_worktrees_preserve_source_and_index() {
    let fixture = Fixture::new();
    let invocation = fixture
        .repo
        .canonicalize()
        .unwrap()
        .join("nested [project]");
    fs::create_dir(&invocation).unwrap();
    fs::write(fixture.repo.join(".gitignore"), "local-user-file\n").unwrap();
    git(&fixture.repo, &["add", ".gitignore"]);
    git(&fixture.repo, &["commit", "-qm", "ignore"]);
    let index = fs::read(fixture.repo.join(".git/index")).unwrap();
    let head = git(&fixture.repo, &["rev-parse", "HEAD"]);
    let branch = git(&fixture.repo, &["symbolic-ref", "HEAD"]);
    let state = invocation.join(".agentflow");
    let init = stdout(
        fixture
            .cli()
            .current_dir(&invocation)
            .args(["init", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(path(&init["state_root"]), state);
    assert_eq!(path(&init["invocation_directory"]), invocation);
    assert_eq!(
        path(&init["repository"]),
        fixture.repo.canonicalize().unwrap()
    );
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(state.join("registry.sqlite3").is_file());
    assert!(state.join("tmp").is_dir());
    assert_eq!(
        stdout(
            fixture
                .cli()
                .current_dir(&invocation)
                .args(["init", "--json"])
                .output()
                .unwrap()
        ),
        init
    );
    let session = stdout(
        fixture
            .cli()
            .current_dir(&invocation)
            .args(["worktree", "create", "--count", "2", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(session["project"], init);
    let workers = session["worktrees"].as_array().unwrap();
    assert_eq!(workers.len(), 2);
    for worker in workers {
        let workspace = path(&worker["path"]);
        assert!(workspace.starts_with(state.join("worktrees")));
        assert_eq!(git(workspace, &["rev-parse", "HEAD"]), head);
        assert!(!workspace.join(".agentflow").exists());
        assert!(git(workspace, &["status", "--porcelain"]).is_empty());
    }
    assert_eq!(fs::read(fixture.repo.join(".git/index")).unwrap(), index);
    assert_eq!(
        fs::read_to_string(fixture.repo.join(".gitignore")).unwrap(),
        "local-user-file\n"
    );
    assert_eq!(git(&fixture.repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&fixture.repo, &["symbolic-ref", "HEAD"]), branch);
    assert!(git(&fixture.repo, &["status", "--porcelain"]).is_empty());
    let status = stdout(
        fixture
            .cli()
            .current_dir(&invocation)
            .args(["status", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(status["project_id"], init["project_id"]);
    assert_eq!(status["state_root"], init["state_root"]);
    let policy = fixture.temp.path().join("local-recovery.toml");
    fs::write(&policy, "[docker]\nenabled=false\n").unwrap();
    let recovery = stdout(
        fixture
            .cli()
            .current_dir(&invocation)
            .arg("--config")
            .arg(&policy)
            .args(["recover", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(recovery["worktrees"].as_array().unwrap().len(), 1);
    let worker = path(&workers[0]["path"]);
    let nested = stderr(
        fixture
            .cli()
            .current_dir(worker)
            .args(["init", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(nested["error"]["code"], "invalid_workspace");
    assert!(!worker.join(".agentflow").exists());
}

#[test]
fn projects_are_bound_to_the_invocation_and_reject_foreign_sessions() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    let invocation = fixture.temp.path().join("invocation");
    let second = fixture.temp.path().join("second");
    fs::create_dir(&invocation).unwrap();
    fs::create_dir(&second).unwrap();
    let session = stdout(
        fixture
            .cli()
            .current_dir(&invocation)
            .args(["worktree", "create", "--json"])
            .output()
            .unwrap(),
    );
    let state = invocation.canonicalize().unwrap().join(".agentflow");
    assert_eq!(path(&session["project"]["state_root"]), state);
    assert!(!fixture.repo.join(".agentflow").exists());
    let rebound = stderr(
        other
            .cli()
            .current_dir(&invocation)
            .args(["init", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(rebound["error"]["code"], "invalid_workspace");
    let metadata = other.repo.join(".git/objects");
    let unsafe_invocation = stderr(
        fixture
            .cli()
            .current_dir(&metadata)
            .args(["init", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(unsafe_invocation["error"]["code"], "invalid_workspace");
    assert!(!metadata.join(".agentflow").exists());
    let missing = stderr(
        fixture
            .cli()
            .current_dir(&second)
            .args(["status", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(missing["error"]["code"], "invalid_workspace");
    assert!(!second.join(".agentflow").exists());
    let init = stdout(
        fixture
            .cli()
            .current_dir(&second)
            .args(["init", "--json"])
            .output()
            .unwrap(),
    );
    assert_ne!(init["project_id"], session["project"]["project_id"]);
    let foreign = stderr(
        fixture
            .cli()
            .current_dir(&second)
            .args(["recover", "--json", "--manifest"])
            .arg(path(&session["manifest"]))
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(foreign["error"]["code"], "invalid_workspace");
    let status = stdout(
        Command::new(env!("CARGO_BIN_EXE_agentflow"))
            .current_dir(&invocation)
            .args(["status", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(status["project_id"], session["project"]["project_id"]);
    let override_policy = fixture.temp.path().join("legacy-override.toml");
    fs::write(
        &override_policy,
        format!(
            "[execution]\nstate_dir = {}\n",
            serde_json::to_string(&state).unwrap()
        ),
    )
    .unwrap();
    let override_error = stderr(
        fixture
            .cli()
            .current_dir(&second)
            .arg("--config")
            .arg(&override_policy)
            .args(["status", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(override_error["error"]["code"], "invalid_workspace");
    fs::copy(
        state.join("registry.sqlite3"),
        second.join(".agentflow/registry.sqlite3"),
    )
    .unwrap();
    let registry_error = stderr(
        fixture
            .cli()
            .current_dir(&second)
            .args(["status", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(registry_error["error"]["code"], "registry");
}

#[test]
fn refuses_symlink_tracked_and_unbound_project_state() {
    let fixture = Fixture::new();
    let state = fixture.repo.join(".agentflow");
    symlink(&fixture.root, &state).unwrap();
    let unsafe_state = stderr(
        fixture
            .cli()
            .current_dir(&fixture.repo)
            .args(["init", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(unsafe_state["error"]["code"], "invalid_workspace");
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
    fs::remove_file(&state).unwrap();
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(state.join("existing-data"), "preserve").unwrap();
    let unbound = stderr(
        fixture
            .cli()
            .current_dir(&fixture.repo)
            .args(["init", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(unbound["error"]["code"], "invalid_workspace");
    assert_eq!(
        fs::read_to_string(state.join("existing-data")).unwrap(),
        "preserve"
    );
    git(&fixture.repo, &["add", ".agentflow/existing-data"]);
    git(&fixture.repo, &["commit", "-qm", "tracked state"]);
    git(&fixture.repo, &["rm", ".agentflow/existing-data"]);
    let tracked = stderr(
        fixture
            .cli()
            .current_dir(&fixture.repo)
            .args(["init", "--json"])
            .output()
            .unwrap(),
        1,
    );
    assert_eq!(tracked["error"]["code"], "invalid_workspace");
    assert!(
        tracked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("tracked")
    );
    assert!(!state.join("project.json").exists());
}

#[test]
#[ignore = "requires the installed Codex CLI and an OS sandbox probe; no inference"]
fn local_project_codex_probe_denies_project_state_access() {
    let fixture = Fixture::new();
    stdout(
        fixture
            .cli()
            .current_dir(&fixture.repo)
            .args(["init", "--json"])
            .output()
            .unwrap(),
    );
    let report = stdout(
        fixture
            .cli()
            .current_dir(&fixture.repo)
            .args(["provider", "--verify-sandbox", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(report["sandbox_probe"], "verified_read_only_workspace");
    assert_eq!(
        fs::read_dir(fixture.repo.join(".agentflow/tmp"))
            .unwrap()
            .count(),
        0
    );
}
