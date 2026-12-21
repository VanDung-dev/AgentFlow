use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::{Value, json};

fn output(command: &mut Command, code: i32) -> Output {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{command:?}\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn result(command: &mut Command, code: i32) -> Value {
    serde_json::from_slice(&output(command, code).stdout).unwrap()
}

fn git(root: &Path, args: &[&str]) -> String {
    String::from_utf8(
        output(
            Command::new("git")
                .current_dir(root)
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
        .stdout,
    )
    .unwrap()
    .trim()
    .into()
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

struct Fixture {
    _temporary: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    policy: PathBuf,
    plan: PathBuf,
    manifest: String,
    session: String,
    parent_head: String,
    worktrees: Value,
    path: std::ffi::OsString,
}

impl Fixture {
    fn new(base: &str, tasks: &[&str]) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let policy = root.join("policy.toml");
        let plan = root.join("plan.toml");
        let auth = root.join("auth.json");
        for path in [
            &repo,
            &root.join("home"),
            &root.join("bin"),
            &root.join("packets"),
        ] {
            fs::create_dir(path).unwrap();
        }
        fs::write(&auth, "{}").unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&policy,format!("[execution]\ncpu_millis=250\nmemory_mib=128\npids=32\ntimeout_seconds=15\ntest_filesystem='writable'\n[agents]\nmax_workers=2\nmax_attempts=3\nmax_validation_attempts=4\nmax_repair_attempts=2\nrepair_enabled=true\ntimeout_seconds=30\n[resources]\nmax_workloads=1\n[providers]\ncodex_auth_file={}\n[[evidence.artifacts]]\nname='cases'\nphase='test'\npath='report.json'\nformat='test_report'\nrequired=true\n",serde_json::to_string(&auth).unwrap())).unwrap();
        fs::write(repo.join("build.sh"),"set -eu\nif grep -q '^bad-build$' payload-*.txt; then printf 'compiler error: payload does not compile\\n' >&2; exit 23; fi\ncat payload-*.txt > artifact\n").unwrap();
        fs::write(repo.join("test.sh"),r#"set -eu
if grep -q '^missing-report$' artifact; then printf 'required report missing\n' >&2; exit 42; fi
if grep -q '^environment-127$' artifact; then printf 'command not found\n' >&2; exit 127; fi
if grep -q '^bad' artifact; then
  printf '{"tests":[{"name":"payload","status":"failed","message":"payload must be fixed"}]}' > report.json
  if grep -q '^bad-limit' artifact; then grep '^bad-limit' artifact >&2; else printf 'assertion failed: payload must be fixed\n' >&2; fi
  exit 41
fi
printf '{"tests":[{"name":"payload","status":"passed"}]}' > report.json
"#).unwrap();
        let mut plan_text = format!(
            "[validation]\nbase_image='{base}'\nbuild_script='build.sh'\ntest_script='test.sh'\n"
        );
        for (index, task) in tasks.iter().enumerate() {
            let path = format!("payload-{task}.txt");
            fs::write(repo.join(&path), "base\n").unwrap();
            plan_text.push_str(&format!("\n[[tasks]]\nid='{task}'\nworker='worker-{:02}'\ndescription='Implement the fixture'\nacceptance=['The payload test passes']\nscope=['{path}']\n",index+1));
        }
        fs::write(&plan, plan_text).unwrap();
        git(&repo, &["init", "-qb", "main"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "fixture"]);
        let parent_head = git(&repo, &["rev-parse", "HEAD"]);
        let mut paths = vec![root.join("bin")];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(paths).unwrap();
        let mut fixture = Self {
            _temporary: temporary,
            root,
            repo,
            policy,
            plan,
            manifest: String::new(),
            session: String::new(),
            parent_head,
            worktrees: Value::Null,
            path,
        };
        let created = result(
            fixture
                .cli()
                .args(["worktree", "create", "--count", &tasks.len().to_string()]),
            0,
        );
        fixture.manifest = created["manifest"].as_str().unwrap().into();
        fixture.session = created["session_id"].as_str().unwrap().into();
        fixture.worktrees = created["worktrees"].clone();
        fixture.install_provider(tasks);
        fixture
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentflow"));
        if std::env::var_os("DOCKER_CONFIG").is_none()
            && let Some(home) = std::env::var_os("HOME")
        {
            command.env("DOCKER_CONFIG", PathBuf::from(home).join(".docker"));
        }
        command
            .current_dir(&self.repo)
            .env("HOME", self.root.join("home"))
            .env("PATH", &self.path)
            .args(["--json", "--config"])
            .arg(&self.policy);
        command
    }

    fn orchestrate(&self) -> Command {
        let mut command = self.cli();
        command
            .args(["orchestrate", "--manifest", &self.manifest, "--plan"])
            .arg(&self.plan)
            .args(["--allow-remote-inference", "--wait"]);
        command
    }

    fn install_provider(&self, tasks: &[&str]) {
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
        let packets = quoted(self.root.join("packets").to_str().unwrap());
        for task in tasks {
            let file = format!("payload-{task}.txt");
            script.push_str(&format!("*'\"id\":\"{task}\"'*)\ncount=1\nwhile [ -e {packets}/{task}-$count ]; do count=$((count+1)); done\nprintf '%s' \"$input\" > {packets}/{task}-$count\ncase $count in\n1)\n"));
            let first = match *task {
                "build" => "bad-build\n",
                "missing" => "missing-report\n",
                "environment" => "environment-127\n",
                "limit" => "bad-limit-1\n",
                _ => "bad-first\n",
            };
            script.push_str(&turn(json!([{"path":file,"content":first}])));
            script.push_str(";;\n2)\ncase \"$input\" in *'\"repair\":'*) ;; *) exit 90 ;; esac\n");
            if *task == "cancel" {
                script.push_str(&format!("(cd {}; HOME={} PATH={} {} --config {} session cancel --id {} --task cancel >/dev/null)\n",quoted(self.repo.to_str().unwrap()),quoted(self.root.join("home").to_str().unwrap()),quoted(&self.path.to_string_lossy()),quoted(env!("CARGO_BIN_EXE_agentflow")),quoted(self.policy.to_str().unwrap()),quoted(&self.session)));
            }
            if *task == "recover" {
                script.push_str(&format!(
                    "touch {}\n",
                    quoted(self.root.join("crash-after-commit").to_str().unwrap())
                ));
            }
            let edits = match *task {
                "repeat" => json!([{"path":file,"content":"bad-second\n"}]),
                "limit" => json!([{"path":file,"content":"bad-limit-2\n"}]),
                "empty" => json!([]),
                "scope" => json!([{"path":"test.sh","content":"exit 0\n"}]),
                _ => json!([{"path":file,"content":"fixed\n"}]),
            };
            script.push_str(&turn(edits));
            script.push_str(";;\n3)\n");
            if *task == "limit" {
                script.push_str(&turn(json!([{"path":file,"content":"bad-limit-3\n"}])));
            } else {
                script.push_str("exit 91\n");
            }
            script.push_str(";;\n*) exit 92 ;;\nesac\n;;\n");
        }
        script.push_str("*) exit 89 ;;\nesac\n");
        let executable = self.root.join("bin/codex");
        fs::write(&executable, script).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn packet(&self, task: &str, attempt: u32) -> String {
        fs::read_to_string(self.root.join("packets").join(format!("{task}-{attempt}"))).unwrap()
    }

    fn report(&self) -> Value {
        result(
            self.cli()
                .args(["session", "report", "--id", &self.session]),
            0,
        )
    }
    fn events(&self) -> Vec<Value> {
        String::from_utf8(
            output(
                self.cli()
                    .args(["session", "watch", "--id", &self.session, "--jsonl"]),
                0,
            )
            .stdout,
        )
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
    }

    fn install_crash_shim(&self) {
        let real_git = String::from_utf8(output(Command::new("which").arg("git"), 0).stdout)
            .unwrap()
            .trim()
            .to_owned();
        let marker = quoted(self.root.join("crash-after-commit").to_str().unwrap());
        let script = format!(
            "#!/bin/sh\nset -eu\n{} \"$@\"\ncase \" $* \" in *' update-ref -m AgentFlow task recover '*) if [ -f {marker} ]; then /bin/rm {marker}; /bin/kill -KILL \"$PPID\"; fi ;; esac\n",
            quoted(&real_git)
        );
        let executable = self.root.join("bin/git");
        fs::write(&executable, script).unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

fn turn(edits: Value) -> String {
    [json!({"type":"thread.started","thread_id":"d7cf705a-eaa0-4ccf-93a5-2c171f81f410"}),json!({"type":"turn.started"}),json!({"type":"item.completed","item":{"type":"agent_message","text":json!({"edits":edits}).to_string()}}),json!({"type":"turn.completed"})].iter().map(|event|format!("printf '%s\\n' {}\n",quoted(&event.to_string()))).collect()
}

#[test]
#[ignore = "requires real Docker, preloaded AGENTFLOW_LIVE_BASE and a deterministic local provider fixture"]
fn repairs_verified_build_and_test_failures_and_escalates_without_extra_turns() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let tasks = [
        "test",
        "build",
        "repeat",
        "empty",
        "scope",
        "cancel",
        "missing",
        "limit",
        "environment",
    ];
    let fixture = Fixture::new(&base, &tasks);
    let status = result(&mut fixture.orchestrate(), 130);
    let lookup = |id: &str| {
        status["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["id"] == id)
            .unwrap()
    };
    for task in ["test", "build"] {
        let outcome = lookup(task);
        assert_eq!(outcome["state"], "passed", "{outcome}");
        assert_eq!(outcome["attempts"], 2);
        assert_eq!(outcome["validation_attempts"], 2);
        let first = &outcome["provider_attempts"][0];
        let second = &outcome["provider_attempts"][1];
        assert_eq!(first["result_commit"], second["source_commit"]);
        assert_ne!(first["result_commit"], second["result_commit"]);
        let packet = fixture.packet(task, 2);
        assert!(packet.contains(first["result_commit"].as_str().unwrap()));
        assert!(packet.contains("The payload test passes"));
        assert!(packet.contains("diagnostics"));
        assert!(packet.contains(if task == "build" {
            "compiler error: payload does not compile"
        } else {
            "assertion failed: payload must be fixed"
        }));
        assert!(fixture.packet(task, 1).contains("worker_revision"));
    }
    for (task, attempts, validations) in [
        ("repeat", 2, 2),
        ("empty", 2, 1),
        ("scope", 2, 1),
        ("missing", 1, 1),
        ("limit", 3, 3),
        ("environment", 1, 1),
    ] {
        let outcome = lookup(task);
        assert_eq!(outcome["state"], "failed", "{outcome}");
        assert_eq!(outcome["attempts"], attempts, "{task}");
        assert_eq!(outcome["validation_attempts"], validations, "{task}");
        assert!(
            !fixture
                .root
                .join("packets")
                .join(format!("{task}-{}", attempts + 1))
                .exists()
        );
    }
    assert_eq!(lookup("cancel")["state"], "cancelled");
    assert_eq!(lookup("cancel")["validation_attempts"], 1);
    let events = fixture.events();
    for (task, reason) in [
        ("repeat", "repair_repeated_failure"),
        ("empty", "repair_no_change"),
        ("scope", "worker_scope_violation"),
        ("limit", "repair_attempt_limit_exhausted"),
        ("missing", "validation_not_repairable"),
        ("environment", "validation_not_repairable"),
    ] {
        assert!(
            events.iter().any(|event| event["task_id"] == task
                && event["event_type"] == "session.action_required"
                && event["reason"]["code"] == reason),
            "missing {task} {reason}"
        );
    }
    let report = fixture.report();
    for task in ["test", "build"] {
        let runs = report["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|run| {
                run["task"] == task
                    && matches!(run["build"]["status"].as_str(), Some("passed" | "failed"))
            })
            .collect::<Vec<_>>();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["provider_attempt"], 1);
        assert_eq!(runs[1]["provider_attempt"], 2);
        assert!(runs.iter().all(|run| run["manifest"].is_object()));
        assert_ne!(runs[0]["revision"], runs[1]["revision"]);
        assert!(
            runs[0]["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file["kind"]
                    == if task == "build" {
                        "build_log"
                    } else {
                        "test_log"
                    }
                    && file["status"] == "available")
        );
    }
    assert_eq!(
        git(&fixture.repo, &["rev-parse", "HEAD"]),
        fixture.parent_head
    );
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
}

#[test]
#[ignore = "requires Docker, preloaded AGENTFLOW_LIVE_BASE and a deterministic local provider fixture"]
fn recovery_adopts_published_repair_commit_without_another_provider_turn() {
    let base = std::env::var("AGENTFLOW_LIVE_BASE").unwrap();
    let fixture = Fixture::new(&base, &["recover"]);
    fixture.install_crash_shim();
    let killed = fixture.orchestrate().output().unwrap();
    assert_eq!(
        killed.status.code(),
        None,
        "{}",
        String::from_utf8_lossy(&killed.stderr)
    );
    let interrupted = result(
        fixture
            .cli()
            .args(["session", "status", "--id", &fixture.session]),
        0,
    );
    let task = &interrupted["tasks"][0];
    assert_eq!(task["state"], "applying");
    assert_eq!(task["attempts"], 2);
    let intended = task["provider_attempts"][1]["intended_commit"]
        .as_str()
        .unwrap();
    let worker = Path::new(fixture.worktrees[0]["path"].as_str().unwrap());
    assert_eq!(git(worker, &["rev-parse", "HEAD"]), intended);
    let resumed = result(&mut fixture.orchestrate(), 0);
    let task = &resumed["tasks"][0];
    assert_eq!(task["state"], "passed");
    assert_eq!(task["attempts"], 2);
    assert_eq!(task["validation_attempts"], 2);
    assert_eq!(task["result_commit"], intended);
    assert!(!fixture.root.join("packets/recover-3").exists());
    assert_eq!(task["provider_attempts"][1]["result_commit"], intended);
    assert_eq!(task["provider_attempts"][1]["status"], "committed");
    assert_eq!(
        fixture.report()["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|run| run["task"] == "recover")
            .count(),
        2
    );
    assert!(
        fixture
            .events()
            .iter()
            .any(|event| event["event_type"] == "session.recovered")
    );
}
