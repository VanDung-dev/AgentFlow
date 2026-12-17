use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::watch,
    time::timeout,
};

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    process,
};

use super::{Capabilities, Edit, Job, Output, Provider, cancelled};

pub struct Codex {
    program: PathBuf,
    version: String,
}

const PROFILE: &str = r#"
default_permissions = "agentflow"
approval_policy = "never"
web_search = "disabled"
cli_auth_credentials_store = "file"

[shell_environment_policy]
inherit = "none"

[permissions.agentflow.filesystem]
":root" = "deny"
":minimal" = "read"
":workspace_roots" = "read"

[permissions.agentflow.network]
enabled = false

[features]
apps = false
hooks = false
plugins = false
multi_agent = false
multi_agent_v2 = false
skill_mcp_dependency_install = false
use_legacy_landlock = false
"#;

const SCHEMA: &str = r#"{
  "type":"object","required":["edits"],"additionalProperties":false,
  "properties":{"edits":{"type":"array","items":{"type":"object",
    "required":["path","content"],"additionalProperties":false,
    "properties":{"path":{"type":"string"},"content":{"type":["string","null"]}}}}}
}"#;

impl Codex {
    pub async fn connect(config: &Config) -> Result<Self> {
        let program = process::executable("codex")
            .ok_or_else(|| unavailable("Codex CLI is absent from absolute PATH entries."))?;
        let mut command = Command::new(&program);
        command.arg("--version");
        let data = process::capture(command, config.probe_timeout())
            .await
            .map_err(|_| unavailable("Codex CLI version probe failed."))?;
        let value = process::single_line(&data)
            .ok()
            .and_then(|line| line.strip_prefix("codex-cli "))
            .filter(|value| {
                value.len() <= 48
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
            })
            .ok_or_else(|| unavailable("Unsupported Codex CLI version response."))?;
        // Validate the interface rather than assuming equivalent flags across releases.
        let codex = Self {
            program,
            version: value.to_owned(),
        };
        let fixture = tempfile::tempdir()
            .map_err(|_| unavailable("Could not create a private Codex probe directory."))?;
        let home = PrivateHome::new(fixture.path(), None)?;
        for (args, flags) in [
            (
                &["exec", "--help"][..],
                &[
                    "--json",
                    "--ephemeral",
                    "--output-schema",
                    "--skip-git-repo-check",
                ][..],
            ),
            (
                &["sandbox", "--help"][..],
                &["--permission-profile", "--include-managed-config"][..],
            ),
        ] {
            let mut command = codex.command(&home);
            command.args(args);
            let output = process::capture(command, config.probe_timeout())
                .await
                .map_err(|_| unavailable("Could not inspect the installed Codex CLI interface."))?;
            let output = std::str::from_utf8(&output)
                .map_err(|_| unavailable("Invalid Codex help response."))?;
            if flags.iter().any(|flag| !output.contains(flag)) {
                return Err(unavailable(
                    "The installed Codex CLI lacks a required managed-execution flag.",
                ));
            }
        }
        Ok(codex)
    }

    pub fn capabilities(&self, verified: bool) -> Capabilities {
        Capabilities {
            schema_version: 1,
            provider: "codex",
            version: Some(self.version.clone()),
            independent_sessions: true,
            structured_results: true,
            process_group_cancellation: true,
            native_subagent_control: false,
            pause_resume: false,
            aggregate_provider_memory_and_pids: false,
            sandbox_probe: if verified {
                "verified_read_only_workspace"
            } else {
                "required_before_dispatch"
            },
            remote_inference: true,
            command_network_policy: "disabled_in_permission_profile",
            filesystem_policy: "read_only_source_view_and_platform_minimum",
            credential_policy: "explicit_private_auth_file_with_empty_shell_environment",
        }
    }

    pub(crate) fn verify_auth(config: &Config) -> Result<()> {
        let path = config.providers.codex_auth_file.as_deref()
            .ok_or_else(|| unavailable("Set providers.codex_auth_file to an explicitly authorized private Codex auth.json."))?;
        copy_authorized(path)?;
        Ok(())
    }

    pub async fn verify(&self, config: &Config) -> Result<()> {
        let fixture = tempfile::tempdir().map_err(|_| {
            unavailable("Could not create a private Codex sandbox probe directory.")
        })?;
        let view = fixture
            .path()
            .canonicalize()
            .map_err(|_| unavailable("Could not resolve the Codex probe directory."))?
            .join("source");
        fs::create_dir(&view)
            .map_err(|_| unavailable("Could not create the Codex probe workspace."))?;
        let home = PrivateHome::new(view.parent().expect("temporary parent exists"), None)?;
        self.verify_view(config, &view, &home).await
    }

    async fn verify_view(&self, config: &Config, view: &Path, home: &PrivateHome) -> Result<()> {
        let visible = view.join(".agentflow-probe");
        private_write(&visible, b"read-only workspace")?;
        let hidden = home.path.join("private-probe");
        private_write(&hidden, b"outside workspace")?;
        let mut command = self.command(home);
        command.args(["sandbox", "--permission-profile", "agentflow", "--include-managed-config", "--cd"])
            .arg(view).args(["--", "/bin/sh", "-c",
                "set -eu; /bin/cat \"$1\" >/dev/null; if /bin/cat \"$2\" >/dev/null 2>&1; then exit 11; fi; if (: > \"$3\") 2>/dev/null; then exit 12; fi",
                "agentflow-sandbox"])
            .arg(&visible).arg(&hidden).arg(view.join(".agentflow-unexpected-write"));
        let result = process::capture(command, config.probe_timeout()).await;
        fs::remove_file(&visible)
            .map_err(|_| unavailable("Could not clear the private Codex probe marker."))?;
        result.map_err(|_| unavailable("Codex sandbox could not prove workspace read access, workspace write denial, and private-home read denial."))?;

        let mut mcp = self.command(home);
        mcp.args(["mcp", "list", "--json"]).current_dir(view);
        let output = process::capture(mcp, config.probe_timeout())
            .await
            .map_err(|_| unavailable("Could not verify the isolated Codex MCP configuration."))?;
        let configured: Vec<serde_json::Value> = serde_json::from_slice(&output)
            .map_err(|_| unavailable("Unexpected Codex MCP inventory response."))?;
        if !configured.is_empty() {
            return Err(unavailable(
                "Managed Codex execution requires no configured MCP servers.",
            ));
        }
        Ok(())
    }

    fn command(&self, home: &PrivateHome) -> Command {
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("LC_ALL", "C")
            .env("HOME", &home.path)
            .env("CODEX_HOME", &home.path)
            .env("TMPDIR", &home.temporary)
            .current_dir(&home.path);
        command
    }

    async fn run(&self, job: Job<'_>, cancel: watch::Receiver<bool>) -> Result<Output> {
        let authority = job.policy.providers.codex_auth_file.as_deref()
            .ok_or_else(|| unavailable("Set providers.codex_auth_file to an explicitly authorized private Codex auth.json."))?;
        if *cancel.borrow() {
            return Err(cancelled_error());
        }
        let home = PrivateHome::new(
            job.view
                .parent()
                .ok_or_else(|| unavailable("Missing private provider directory."))?,
            Some(authority),
        )?;
        tokio::select! {
            biased;
            () = cancelled(cancel.clone()) => return Err(cancelled_error()),
            verified = self.verify_view(job.policy, job.view, &home) => verified?,
        }
        let schema = home.path.join("result.schema.json");
        private_write(&schema, SCHEMA.as_bytes())?;
        let mut input = tempfile::tempfile()
            .map_err(|_| unavailable("Could not initialize private Codex input."))?;
        input
            .write_all(job.packet)
            .and_then(|()| std::io::Seek::rewind(&mut input))
            .map_err(|_| unavailable("Could not write private Codex input."))?;
        let mut command = self.command(&home);
        command
            .args([
                "--strict-config",
                "exec",
                "--ephemeral",
                "--json",
                "--color",
                "never",
                "--skip-git-repo-check",
                "--cd",
            ])
            .arg(job.view)
            .arg("--output-schema")
            .arg(schema)
            .arg("-")
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command.as_std_mut().process_group(0);
        let cpu = job.policy.agents.process_cpu_seconds;
        let lease = job.lease.as_raw_fd();
        // SAFETY: fcntl and setrlimit are async-signal-safe. Changing the child's
        // descriptor flag leaves the parent's close-on-exec flag untouched.
        unsafe {
            command.pre_exec(move || {
                retain_lease_for_exec(lease)?;
                let limit = libc::rlimit {
                    rlim_cur: cpu as libc::rlim_t,
                    rlim_max: cpu as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|_| unavailable("Could not start a restricted Codex process."))?;
        let pid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or_else(|| provider_failed("No controllable Codex process group."))?;
        let mut guard = ProcessGroup { pid, armed: true };
        let mut reader = child
            .stdout
            .take()
            .ok_or_else(|| provider_failed("Codex did not expose its JSON event stream."))?
            .take(4 * 1024 * 1024 + 1);
        let mut bytes = Vec::new();
        let outcome = tokio::select! {
            biased;
            () = cancelled(cancel) => Err(cancelled_error()),
            result = timeout(Duration::from_secs(job.policy.agents.timeout_seconds), async {
                reader.read_to_end(&mut bytes).await.map_err(|_| provider_failed("Codex event stream failed."))?;
                if bytes.len() > 4 * 1024 * 1024 { return Err(provider_failed("Codex exceeded the private event limit.")); }
                let status = child.wait().await.map_err(|_| provider_failed("Could not collect Codex exit status."))?;
                guard.armed = false;
                if !status.success() {
                    let mut error = provider_failed("Codex exited without a successful turn.");
                    error.tool_exit_code = status.code();
                    return Err(error);
                }
                Ok(())
            }) => result.unwrap_or_else(|_| Err(Error::new(ErrorCode::Timeout, "Codex worker exceeded its wall-clock deadline."))),
        };
        if let Err(error) = outcome {
            if child.id().is_some() {
                terminate(&mut child, pid).await;
                guard.armed = child.id().is_some();
            }
            return Err(error);
        }
        parse_events(&bytes)
    }
}

fn retain_lease_for_exec(lease: RawFd) -> io::Result<()> {
    // SAFETY: called in a pre-exec hook with the coordinator's open lease descriptor.
    unsafe {
        let flags = libc::fcntl(lease, libc::F_GETFD);
        if flags < 0 || libc::fcntl(lease, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

struct ProcessGroup {
    pid: i32,
    armed: bool,
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: the leader has not been reaped. Group ownership lasts
            // until the child's handle is dropped after this guard.
            unsafe {
                libc::kill(-self.pid, libc::SIGKILL);
            }
        }
    }
}

impl Provider for Codex {
    fn execute<'a>(
        &'a self,
        job: Job<'a>,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<Output>> + 'a>> {
        Box::pin(self.run(job, cancel))
    }
}

async fn terminate(child: &mut Child, pid: i32) {
    // SAFETY: the unreaped child is the leader of its own process group.
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    // SAFETY: wait has not reaped the child, so its process ID cannot be reused.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = timeout(Duration::from_secs(2), child.wait()).await;
}

struct PrivateHome {
    path: PathBuf,
    temporary: PathBuf,
}

impl PrivateHome {
    fn new(root: &Path, auth: Option<&Path>) -> Result<Self> {
        let path = root.join("codex-home");
        let temporary = root.join("codex-tmp");
        fs::create_dir(&path)
            .and_then(|()| fs::create_dir(&temporary))
            .map_err(|_| unavailable("Could not initialize the private Codex home."))?;
        private_write(&path.join("config.toml"), PROFILE.as_bytes())?;
        if let Some(auth) = auth {
            let data = copy_authorized(auth)?;
            private_write(&path.join("auth.json"), &data)?;
        }
        Ok(Self { path, temporary })
    }
}

fn copy_authorized(path: &Path) -> Result<Vec<u8>> {
    // SAFETY: geteuid has no arguments or side effects.
    let uid = unsafe { libc::geteuid() };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| {
            unavailable("Could not open the explicitly selected Codex authentication file.")
        })?;
    let metadata = file
        .metadata()
        .map_err(|_| unavailable("Invalid Codex authentication file."))?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || !(1..=262_144).contains(&metadata.len())
    {
        return Err(unavailable(
            "Codex authentication must be a private regular file owned by the current user.",
        ));
    }
    let mut data = Vec::new();
    file.take(262_145)
        .read_to_end(&mut data)
        .map_err(|_| unavailable("Could not read Codex authentication."))?;
    if serde_json::from_slice::<serde_json::Value>(&data)
        .ok()
        .filter(serde_json::Value::is_object)
        .is_none()
        || data.len() > 262_144
    {
        return Err(unavailable(
            "Invalid format or size for the selected Codex auth.json.",
        ));
    }
    Ok(data)
}

fn private_write(path: &Path, data: &[u8]) -> Result<()> {
    let mut file: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| unavailable("Could not initialize private Codex state."))?;
    file.write_all(data)
        .map_err(|_| unavailable("Could not write private Codex state."))
}

fn parse_events(bytes: &[u8]) -> Result<Output> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Edits {
        edits: Vec<Edit>,
    }
    let input =
        std::str::from_utf8(bytes).map_err(|_| provider_failed("Codex events are not UTF-8."))?;
    let mut thread = None;
    let mut active = false;
    let mut complete = false;
    let mut final_edit = None;
    for line in input.lines().filter(|line| !line.is_empty()) {
        let event: serde_json::Value =
            serde_json::from_str(line).map_err(|_| provider_failed("Invalid Codex JSON event."))?;
        match event["type"].as_str() {
            Some("thread.started") if thread.is_none() && !active => {
                thread = event["thread_id"]
                    .as_str()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok());
            }
            Some("turn.started") if thread.is_some() && !active && !complete => {
                active = true;
            }
            Some("item.completed") if active && event["item"]["type"] == "agent_message" => {
                final_edit = event["item"]["text"].as_str().map(str::to_owned);
            }
            Some("turn.completed") if active => {
                active = false;
                complete = true;
            }
            Some(
                "turn.failed" | "error" | "thread.started" | "turn.started" | "turn.completed",
            )
            | None => {
                return Err(provider_failed(
                    "Codex did not report a single completed turn.",
                ));
            }
            _ => {}
        }
    }
    let (Some(thread), Some(text)) = (thread, final_edit) else {
        return Err(provider_failed("Codex did not return structured edits."));
    };
    if !complete || text.len() > 512 * 1024 {
        return Err(provider_failed(
            "Codex returned incomplete or oversized edits.",
        ));
    }
    let edits: Edits = serde_json::from_str(&text)
        .map_err(|_| provider_failed("Codex result did not match the edit schema."))?;
    if edits.edits.len() > 32 {
        return Err(provider_failed("Codex exceeded the allowed edit count."));
    }
    Ok(Output {
        thread: thread.to_string(),
        edits: edits.edits,
    })
}

fn unavailable(message: &'static str) -> Error {
    Error::new(ErrorCode::ProviderUnavailable, message)
}
fn provider_failed(message: &'static str) -> Error {
    Error::new(ErrorCode::ProviderFailed, message)
}
fn cancelled_error() -> Error {
    Error::new(ErrorCode::Cancelled, "Codex worker cancelled.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_lease_blocks_recovery_until_child_exits() {
        use crate::execution::registry::exclusive_lock;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.lock");
        let lease = exclusive_lock(&path).unwrap();
        let fd = lease.as_raw_fd();
        let mut child = std::process::Command::new("/bin/cat");
        child.stdin(Stdio::piped()).stdout(Stdio::null());
        // SAFETY: the hook only changes the inherited descriptor's exec flag.
        unsafe {
            child.pre_exec(move || retain_lease_for_exec(fd));
        }
        let mut child = child.spawn().unwrap();
        drop(lease);
        let blocked = exclusive_lock(&path).unwrap_err();
        assert_eq!(blocked.code, ErrorCode::Busy);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(exclusive_lock(&path).is_ok());
    }

    #[test]
    fn accepts_completed_events_and_rejects_failed_or_incomplete_turns() {
        let open = "{\"type\":\"thread.started\",\"thread_id\":\"a5e79f9e-cede-4a3f-8ab8-a16049ecf062\"}\n{\"type\":\"turn.started\"}\n";
        let item = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"{\\\"edits\\\":[]}\"}}\n";
        assert!(
            parse_events(format!("{open}{item}{{\"type\":\"turn.completed\"}}\n").as_bytes())
                .is_ok()
        );
        assert!(parse_events(format!("{open}{item}").as_bytes()).is_err());
        assert!(
            parse_events(format!("{open}{item}{{\"type\":\"turn.failed\"}}\n").as_bytes()).is_err()
        );
        assert!(
            parse_events(
                format!("{open}{item}{{\"type\":\"turn.completed\"}}\n{{\"type\":\"error\"}}\n")
                    .as_bytes()
            )
            .is_err()
        );
    }
}
