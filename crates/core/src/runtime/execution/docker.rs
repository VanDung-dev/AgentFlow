use std::{collections::BTreeMap, fs::File, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::{
    config::{Config, ExecutionPolicy, TestFilesystem},
    discovery::docker::{DockerCli, parse_disk_usage},
    error::{Error, ErrorCode, Result},
    process,
    resources::{StorageRow, docker_bytes},
};

use super::{RunIdentity, registry::Resource};

pub(crate) struct Docker {
    program: PathBuf,
    endpoint: String,
    config: crate::project_fs::TemporaryDirectory,
    deadline: Duration,
    engine: Engine,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Engine {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "OSType")]
    os_type: String,
    pub architecture: String,
    #[serde(rename = "NCPU")]
    pub cpus: u64,
    pub mem_total: u64,
    memory_limit: bool,
    swap_limit: bool,
    cpu_cfs_period: bool,
    cpu_cfs_quota: bool,
    pids_limit: bool,
    pub server_version: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Object {
    #[serde(alias = "ID")]
    pub id: String,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    config: Option<ImageConfig>,
    host_config: Option<HostConfig>,
    state: Option<ContainerState>,
    image: Option<String>,
    architecture: Option<String>,
    os: Option<String>,
    repo_tags: Option<Vec<String>>,
    repo_digests: Option<Vec<String>>,
    mounts: Option<Vec<Mount>>,
    containers: Option<BTreeMap<String, serde_json::Value>>,
    internal: Option<bool>,
    driver: Option<String>,
    options: Option<BTreeMap<String, String>>,
}

const IPV4_GATEWAY_MODE: &str = "com.docker.network.bridge.gateway_mode_ipv4";
const IPV6_GATEWAY_MODE: &str = "com.docker.network.bridge.gateway_mode_ipv6";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    r#type: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageConfig {
    labels: Option<BTreeMap<String, String>>,
    volumes: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default)]
    user: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HostConfig {
    nano_cpus: u64,
    memory: u64,
    memory_swap: i64,
    pids_limit: Option<u64>,
    privileged: bool,
    readonly_rootfs: bool,
    network_mode: String,
    ipc_mode: String,
    cgroupns_mode: String,
    cap_drop: Option<Vec<String>>,
    security_opt: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ContainerState {
    pub running: bool,
    status: String,
    pub exit_code: i32,
    #[serde(rename = "OOMKilled")]
    pub oom_killed: bool,
}

impl Docker {
    pub(super) fn engine_id(&self) -> &str {
        &self.engine.id
    }
    pub(super) fn engine_version(&self) -> &str {
        &self.engine.server_version
    }
    pub(super) fn engine_architecture(&self) -> &str {
        &self.engine.architecture
    }
    pub(super) fn engine_cpu_millis(&self) -> u64 {
        self.engine.cpus.saturating_mul(1000)
    }
    pub(super) fn engine_memory_bytes(&self) -> u64 {
        self.engine.mem_total
    }

    pub async fn connect(config: &Config) -> Result<Self> {
        if !config.docker.enabled {
            return Err(unavailable("Docker execution is disabled by policy."));
        }
        let deadline = config.probe_timeout();
        let (program, endpoint) =
            DockerCli::configured_endpoint(deadline)
                .await
                .ok_or_else(|| {
                    unavailable("Docker requires an accessible configured local Unix endpoint.")
                })?;
        let config = crate::project::temporary_directory(config.project.as_ref())
            .map_err(|_| unavailable("Could not isolate Docker client configuration."))?;
        let mut docker = Self {
            program,
            endpoint,
            config,
            deadline,
            engine: Engine::default(),
        };
        docker.engine = docker
            .json(&["info", "--format", "{{json .}}"])
            .await
            .map_err(|_| unavailable("Could not query the configured local Docker Engine."))?;
        if docker.engine.os_type != "linux" || docker.engine.id.is_empty() {
            return Err(unavailable(
                "Managed execution requires a Linux Docker Engine with a stable identifier.",
            ));
        }
        Ok(docker)
    }

    pub fn validate_limits(&self, policy: &ExecutionPolicy) -> Result<()> {
        let engine = &self.engine;
        if !(engine.memory_limit
            && engine.swap_limit
            && engine.cpu_cfs_period
            && engine.cpu_cfs_quota
            && engine.pids_limit)
        {
            return Err(unavailable(
                "Engine does not advertise all required CPU, memory, swap, and PID controls.",
            ));
        }
        if u64::from(policy.cpu_millis) > engine.cpus * 500 || memory(policy) > engine.mem_total / 2
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "One workload may reserve at most half the Engine's advertised CPU and memory.",
            ));
        }
        Ok(())
    }

    pub async fn base(&self, image: &str) -> Result<()> {
        if !valid_id("image", image) {
            return Err(Error::new(
                ErrorCode::InvalidArguments,
                "Select a preloaded base image by its full sha256 image ID.",
            ));
        }
        let object = self.inspect("image", image).await?;
        let Some(config) = object.config else {
            return Err(unsafe_resource(
                "Base image has no inspectable configuration.",
            ));
        };
        if object.id != image
            || object.os.as_deref() != Some("linux")
            || object.architecture.as_deref().map(normalized_arch)
                != Some(normalized_arch(&self.engine.architecture))
        {
            return Err(unsafe_resource(
                "Base image identity or architecture does not match the local Linux Engine. Emulation is unavailable.",
            ));
        }
        if config.volumes.is_some_and(|volumes| !volumes.is_empty())
            || config
                .labels
                .is_some_and(|labels| labels.contains_key("io.agentflow.managed"))
        {
            return Err(unsafe_resource(
                "Base image declares volumes or belongs to a managed AgentFlow run.",
            ));
        }
        Ok(())
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .arg("--config")
            .arg(self.config.path())
            .args(["--host", &self.endpoint]);
        command
    }

    pub async fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.call(args, self.deadline, None).await
    }

    pub async fn storage_accounting(&self) -> Option<Vec<StorageRow>> {
        let data = self
            .call(
                &["system", "df", "--format", "json"],
                self.deadline.min(Duration::from_secs(2)),
                None,
            )
            .await
            .ok()?;
        Some(
            parse_disk_usage(&data)?
                .into_iter()
                .map(|row| StorageRow {
                    category: row.resource_type,
                    approximate_bytes: docker_bytes(&row.size),
                    reclaimable: row.reclaimable,
                })
                .collect(),
        )
    }

    pub async fn container_load(&self) -> Option<(u64, u64)> {
        #[derive(Deserialize)]
        struct Row {
            #[serde(rename = "CPUPerc")]
            cpu: String,
            #[serde(rename = "MemUsage")]
            memory: String,
        }
        let data = self
            .call(
                &["container", "stats", "--no-stream", "--format", "json"],
                self.deadline.min(Duration::from_secs(2)),
                None,
            )
            .await
            .ok()?;
        let data = std::str::from_utf8(&data).ok()?;
        data.lines()
            .filter(|line| !line.trim().is_empty())
            .try_fold((0_u64, 0_u64), |(cpu, mem), line| {
                let row: Row = serde_json::from_str(line).ok()?;
                let percent = row.cpu.strip_suffix('%')?.parse::<f64>().ok()?;
                if !(0.0..100_000_000.0).contains(&percent) {
                    return None;
                }
                let used_memory = docker_bytes(row.memory.split_once('/')?.0.trim())?;
                Some((
                    cpu.checked_add((percent * 10.0).ceil() as u64)?,
                    mem.checked_add(used_memory)?,
                ))
            })
    }

    pub async fn running_managed(&self) -> Result<Vec<String>> {
        self.managed("container", false).await
    }

    pub async fn managed(&self, kind: &str, include_stopped: bool) -> Result<Vec<String>> {
        let mut args = vec![
            kind,
            "ls",
            "--filter",
            "label=io.agentflow.managed=true",
            "--format",
            if kind == "volume" {
                "{{.Name}}"
            } else {
                "{{.ID}}"
            },
        ];
        if kind != "volume" {
            args.push("--no-trunc");
        }
        if kind == "image" || (kind == "container" && include_stopped) {
            args.push("--all");
        }
        let bytes = self.run(&args).await?;
        let rows = std::str::from_utf8(&bytes)
            .map_err(|_| unsafe_resource("Invalid managed Docker inventory."))?;
        rows.lines()
            .map(|id| {
                if (kind == "volume"
                    && !id.is_empty()
                    && id.len() <= 255
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
                    || valid_id(kind, id)
                {
                    Ok(id.to_owned())
                } else {
                    Err(unsafe_resource(
                        "Invalid identifier in managed Docker inventory.",
                    ))
                }
            })
            .collect()
    }

    pub async fn update_cpu(&self, id: &str, milli: u32) -> Result<()> {
        let flag = format!("--cpus={}.{:03}", milli / 1000, milli % 1000);
        self.run(&["container", "update", &flag, "--", id]).await?;
        Ok(())
    }

    async fn call(
        &self,
        args: &[&str],
        deadline: Duration,
        input: Option<File>,
    ) -> Result<Vec<u8>> {
        let mut command = self.command();
        process::output(command.args(args), deadline, 4 * 1024 * 1024, input)
            .await
            .map_err(|failure| {
                let mut error = Error::new(
                    if matches!(failure, process::Failure::Timeout) {
                        ErrorCode::Timeout
                    } else {
                        ErrorCode::DockerFailed
                    },
                    format!(
                        "Docker {}: {}",
                        args[..args.len().min(2)].join(" "),
                        failure.reason()
                    ),
                );
                if let process::Failure::Exit(exit) = failure {
                    error.tool_exit_code = exit;
                }
                error
            })
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        serde_json::from_slice(&self.run(args).await?)
            .map_err(|_| unsafe_resource("Docker did not return the required inspection metadata."))
    }

    pub(super) async fn inspect(&self, kind: &str, reference: &str) -> Result<Object> {
        self.json(&[kind, "inspect", "--format", "{{json .}}", "--", reference])
            .await
    }

    pub(super) async fn inspect_optional(&self, resource: &Resource) -> Result<Option<Object>> {
        if !matches!(
            (resource.role.as_str(), resource.kind.as_str()),
            ("build" | "test", "container") | ("image", "image") | ("network", "network")
        ) || resource
            .id
            .as_ref()
            .is_some_and(|id| !valid_id(&resource.kind, id))
        {
            return Err(unsafe_resource(
                "Registry contains an invalid Docker resource identity.",
            ));
        }
        let reference = resource.id.as_deref().unwrap_or(&resource.name);
        match self.inspect(&resource.kind, reference).await {
            Ok(object) => Ok(Some(object)),
            Err(error) if error.tool_exit_code.is_some() => {
                let (all, template) = match resource.kind.as_str() {
                    "container" => (Some("--all"), "{{.ID}}\t{{.Names}}"),
                    "image" => (Some("--all"), "{{.ID}}\t{{.Repository}}:{{.Tag}}"),
                    "network" => (None, "{{.ID}}\t{{.Name}}"),
                    _ => return Err(unsafe_resource("Unknown registry resource kind.")),
                };
                let mut args = vec![
                    resource.kind.as_str(),
                    "ls",
                    "--no-trunc",
                    "--format",
                    template,
                ];
                args.extend(all);
                let inventory = self.run(&args).await?;
                let inventory = std::str::from_utf8(&inventory)
                    .map_err(|_| unsafe_resource("Docker inventory was not valid UTF-8."))?;
                for row in inventory.lines() {
                    let (id, name) = row.split_once('\t').ok_or_else(|| {
                        unsafe_resource("Docker returned an invalid ownership inventory.")
                    })?;
                    if !valid_id(&resource.kind, id) || name.is_empty() {
                        return Err(unsafe_resource(
                            "Docker returned an invalid ownership inventory.",
                        ));
                    }
                    if id == reference || name == reference {
                        return Err(unsafe_resource(
                            "Resource appeared in inventory but could not be inspected.",
                        ));
                    }
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub async fn network(&self, run: &RunIdentity, resource: &Resource) -> Result<String> {
        let mut arguments = vec![
            "network".to_owned(),
            "create".to_owned(),
            "--internal".to_owned(),
            "--driver=bridge".to_owned(),
            format!("--opt={IPV4_GATEWAY_MODE}=isolated"),
            format!("--opt={IPV6_GATEWAY_MODE}=isolated"),
        ];
        add_labels(&mut arguments, run.labels(&resource.role), "--label");
        arguments.push(resource.name.clone());
        self.created_id(resource, &arguments).await
    }

    pub(super) async fn container(&self, plan: ContainerPlan<'_>) -> Result<String> {
        let ContainerPlan {
            run,
            resource,
            image,
            directory,
            script,
            policy,
            network,
            read_only,
        } = plan;
        let mut args = vec![
            "container".into(),
            "create".into(),
            "--pull=never".into(),
            "--restart=no".into(),
            "--user=65532:65532".into(),
            "--entrypoint=/bin/sh".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges=true".into(),
            "--ipc=none".into(),
            "--cgroupns=private".into(),
            "--no-healthcheck".into(),
            "--log-driver=none".into(),
            "--tmpfs=/tmp:rw,noexec,nosuid,nodev,mode=1777,size=32m".into(),
            format!("--name={}", resource.name),
            format!("--workdir=/{directory}"),
            format!(
                "--cpus={}.{:03}",
                policy.cpu_millis / 1000,
                policy.cpu_millis % 1000
            ),
            format!("--memory={}", memory(policy)),
            format!("--memory-swap={}", memory(policy)),
            format!("--pids-limit={}", policy.pids),
            format!("--network={network}"),
        ];
        if read_only {
            args.push("--read-only".into());
        }
        add_labels(&mut args, run.labels(&resource.role), "--label");
        args.extend([image.to_owned(), script.to_owned()]);
        self.created_id(resource, &args).await
    }

    pub async fn copy(&self, id: &str, snapshot: File) -> Result<()> {
        self.call(
            &["container", "cp", "--archive", "-", &format!("{id}:/")],
            self.deadline,
            Some(snapshot),
        )
        .await?;
        Ok(())
    }

    pub async fn copy_test_script(&self, id: &str, path: &str) -> Result<Vec<u8>> {
        self.run(&["container", "cp", "--", &format!("{id}:{path}"), "-"])
            .await
    }

    pub async fn execute_captured(
        &self,
        id: &str,
        deadline: Duration,
        limit: u64,
        captured: &mut process::BoundedOutput,
    ) -> Result<i32> {
        let mut command = self.command();
        command.args(["container", "start", "--attach", "--", id]);
        let status = process::bounded_output(&mut command, deadline, limit, captured)
            .await
            .map_err(|error| match error {
                process::Failure::Timeout => Error::new(
                    ErrorCode::Timeout,
                    "Container execution exceeded its deadline.",
                ),
                _ => unavailable("Could not capture attached container output."),
            })?;
        let observed = self.inspect("container", id).await?;
        let state = observed.container_state()?;
        if state.running || state.status != "exited" || status.code() != Some(state.exit_code) {
            return Err(unsafe_resource(
                "Attached container exit and inspected state did not agree.",
            ));
        }
        captured.complete = true;
        Ok(state.exit_code)
    }

    pub async fn artifact(
        &self,
        id: &str,
        directory: &str,
        relative: &str,
        limit: u64,
    ) -> Result<Vec<u8>> {
        if !valid_id("container", id) {
            return Err(unsafe_resource("Invalid artifact container identity."));
        }
        let mut path = format!("/{directory}");
        let parts: Vec<_> = relative.split('/').collect();
        // Inspect each component before requesting a single file. The container
        // is stopped and owned, so path resolution cannot change through its code.
        self.artifact_stat(id, &path, true, limit).await?;
        for (index, part) in parts.iter().enumerate() {
            path.push('/');
            path.push_str(part);
            self.artifact_stat(id, &path, index + 1 != parts.len(), limit)
                .await?;
        }
        let mut command = self.command();
        command.args(["container", "cp", "--", &format!("{id}:{path}"), "-"]);
        let raw = process::output(
            &mut command,
            self.deadline,
            limit.saturating_add(64 * 1024),
            None,
        )
        .await
        .map_err(|_| {
            unsafe_resource("Declared artifact is unavailable or exceeds the copy bound.")
        })?;
        let mut archive = tar::Archive::new(raw.as_slice());
        let mut entries = archive
            .entries()
            .map_err(|_| unsafe_resource("Invalid artifact archive."))?;
        let mut entry = entries
            .next()
            .ok_or_else(|| unsafe_resource("Artifact archive is empty."))?
            .map_err(|_| unsafe_resource("Invalid artifact entry."))?;
        if !entry.header().entry_type().is_file()
            || entry.size() > limit
            || entry.path().ok().as_deref()
                != Some(std::path::Path::new(
                    parts.last().expect("artifact filename"),
                ))
        {
            return Err(unsafe_resource(
                "Artifact archive is not the requested bounded regular file.",
            ));
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes)
            .map_err(|_| unsafe_resource("Could not read artifact."))?;
        if entries.next().is_some() {
            return Err(unsafe_resource(
                "Artifact archive includes unexpected entries.",
            ));
        }
        Ok(bytes)
    }

    async fn artifact_stat(&self, id: &str, path: &str, directory: bool, limit: u64) -> Result<()> {
        let curl = process::executable("curl").ok_or_else(|| {
            unavailable("Artifact path verification requires curl with local Unix socket support.")
        })?;
        let socket = self.endpoint.strip_prefix("unix://").ok_or_else(|| {
            unsafe_resource("Artifact collection requires the local Unix Docker endpoint.")
        })?;
        let escaped = path
            .bytes()
            .map(|byte| format!("%{byte:02X}"))
            .collect::<String>();
        let url = format!("http://localhost/containers/{id}/archive?path={escaped}");
        let mut command = Command::new(curl);
        command.env_clear().args([
            "--disable",
            "--silent",
            "--show-error",
            "--fail",
            "--head",
            "--unix-socket",
            socket,
            &url,
        ]);
        let raw = process::output(&mut command, self.deadline, 64 * 1024, None)
            .await
            .map_err(|_| unsafe_resource("Declared artifact path is unavailable."))?;
        let headers = std::str::from_utf8(&raw)
            .map_err(|_| unsafe_resource("Invalid artifact path metadata."))?;
        let encoded = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("X-Docker-Container-Path-Stat"))
            .map(|(_, value)| value.trim())
            .ok_or_else(|| unsafe_resource("Docker did not provide artifact path metadata."))?;
        let decoded = decode_base64(encoded)
            .ok_or_else(|| unsafe_resource("Invalid artifact path metadata encoding."))?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PathStat {
            size: u64,
            mode: u32,
            link_target: String,
        }
        let stat: PathStat = serde_json::from_slice(&decoded)
            .map_err(|_| unsafe_resource("Invalid artifact path metadata."))?;
        // Go os.FileMode type bits, as returned by the Docker archive API.
        const DIRECTORY: u32 = 1 << 31;
        const TYPES: u32 =
            DIRECTORY | (1 << 27) | (1 << 26) | (1 << 25) | (1 << 24) | (1 << 21) | (1 << 19);
        if !stat.link_target.is_empty()
            || stat.mode & TYPES != if directory { DIRECTORY } else { 0 }
            || (!directory && stat.size > limit)
        {
            return Err(unsafe_resource(
                "Artifact path is a symlink, special file, or exceeds the size bound.",
            ));
        }
        Ok(())
    }

    pub async fn commit(
        &self,
        run: &RunIdentity,
        image: &Resource,
        container: &str,
        deadline: Duration,
    ) -> Result<String> {
        let mut args = vec!["container".to_owned(), "commit".to_owned()];
        for (name, value) in run.labels(&image.role) {
            args.extend(["--change".to_owned(), format!("LABEL {name}={value}")]);
        }
        args.extend([container.to_owned(), image.name.clone()]);
        let bytes = self.call(&as_args(&args), deadline, None).await?;
        parse_id("image", &bytes)
    }

    pub async fn execute(&self, id: &str, deadline: Duration) -> Result<i32> {
        tokio::time::timeout(deadline, async {
            self.run(&["container", "start", "--", id]).await?;
            let output = self
                .call(&["container", "wait", "--", id], deadline, None)
                .await?;
            process::single_line(&output)
                .ok()
                .and_then(|line| line.parse().ok())
                .ok_or_else(|| unsafe_resource("Docker did not return a container exit code."))
        })
        .await
        .map_err(|_| {
            Error::new(
                ErrorCode::Timeout,
                "Container execution exceeded its deadline.",
            )
        })?
    }

    async fn created_id(&self, resource: &Resource, arguments: &[String]) -> Result<String> {
        parse_id(&resource.kind, &self.run(&as_args(arguments)).await?)
    }
}

#[derive(Clone, Copy)]
pub(super) struct ContainerPlan<'a> {
    pub run: &'a RunIdentity,
    pub resource: &'a Resource,
    pub image: &'a str,
    pub directory: &'a str,
    pub script: &'a str,
    pub policy: &'a ExecutionPolicy,
    pub network: &'a str,
    pub read_only: bool,
}

pub(super) fn test_read_only(policy: &ExecutionPolicy) -> bool {
    policy.test_filesystem == TestFilesystem::ReadOnly
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    fn sextet(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if !value.len().is_multiple_of(4) {
        return None;
    }
    let mut output = Vec::with_capacity(value.len() / 4 * 3);
    let chunks = value.as_bytes().chunks_exact(4);
    let count = chunks.len();
    for (index, chunk) in chunks.enumerate() {
        let a = sextet(chunk[0])?;
        let b = sextet(chunk[1])?;
        output.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if chunk[3] != b'=' || index + 1 != count {
                return None;
            }
            continue;
        }
        let c = sextet(chunk[2])?;
        output.push((b << 4) | (c >> 2));
        if chunk[3] == b'=' {
            if index + 1 != count {
                return None;
            }
            continue;
        }
        let d = sextet(chunk[3])?;
        output.push((c << 6) | d);
    }
    Some(output)
}

impl Object {
    pub fn owned(&self, run: &RunIdentity, resource: &Resource) -> Result<()> {
        let observed = self
            .labels
            .as_ref()
            .or_else(|| self.config.as_ref()?.labels.as_ref());
        if !valid_id(&resource.kind, &self.id)
            || resource.id.as_ref().is_some_and(|id| id != &self.id)
            || !observed.is_some_and(|labels| {
                run.labels(&resource.role)
                    .iter()
                    .all(|(key, value)| labels.get(*key).is_some_and(|observed| observed == value))
            })
        {
            return Err(unsafe_resource(
                "Docker ID or ownership labels did not match the registry.",
            ));
        }
        Ok(())
    }

    pub fn controls(&self, plan: &ContainerPlan<'_>) -> Result<()> {
        let config = self
            .host_config
            .as_ref()
            .ok_or_else(|| unsafe_resource("Missing container controls."))?;
        let expected_swap = i64::try_from(memory(plan.policy)).expect("validated memory limit");
        if config.nano_cpus != u64::from(plan.policy.cpu_millis) * 1_000_000
            || config.memory != memory(plan.policy)
            || config.memory_swap != expected_swap
            || config.pids_limit != Some(u64::from(plan.policy.pids))
            || config.privileged
            || config.readonly_rootfs != plan.read_only
            || config.network_mode != plan.network
            || config.ipc_mode != "none"
            || config.cgroupns_mode != "private"
            || !config
                .cap_drop
                .as_ref()
                .is_some_and(|caps| caps.iter().any(|cap| cap.eq_ignore_ascii_case("ALL")))
            || !config.security_opt.as_ref().is_some_and(|options| {
                options
                    .iter()
                    .any(|value| value.starts_with("no-new-privileges"))
            })
            || self
                .config
                .as_ref()
                .is_none_or(|config| config.user != "65532:65532")
            || self.image.as_deref() != Some(plan.image)
            || self
                .mounts
                .as_ref()
                .is_some_and(|mounts| mounts.iter().any(|mount| mount.r#type != "tmpfs"))
        {
            return Err(unsafe_resource(
                "Created container did not match required isolation controls.",
            ));
        }
        Ok(())
    }

    pub fn container_state(&self) -> Result<&ContainerState> {
        self.state
            .as_ref()
            .ok_or_else(|| unsafe_resource("Container lifecycle state is unavailable."))
    }

    pub fn inactive(&self) -> Result<bool> {
        let state = self.container_state()?;
        Ok(!state.running && matches!(state.status.as_str(), "created" | "exited" | "dead"))
    }

    pub fn cpu_millis(&self) -> Option<u64> {
        self.host_config
            .as_ref()
            .map(|config| config.nano_cpus / 1_000_000)
    }

    pub fn internal_network(&self) -> Result<()> {
        let isolated = self.options.as_ref().is_some_and(|options| {
            [IPV4_GATEWAY_MODE, IPV6_GATEWAY_MODE]
                .iter()
                .all(|key| options.get(*key).is_some_and(|mode| mode == "isolated"))
        });
        if self.internal != Some(true) || self.driver.as_deref() != Some("bridge") || !isolated {
            return Err(unsafe_resource(
                "Docker did not create an internal bridge network.",
            ));
        }
        Ok(())
    }

    pub fn disposable_container(&self) -> bool {
        self.mounts
            .as_ref()
            .is_some_and(|mounts| mounts.iter().all(|mount| mount.r#type == "tmpfs"))
            && self
                .host_config
                .as_ref()
                .is_some_and(|config| !config.privileged)
            && self
                .config
                .as_ref()
                .is_some_and(|config| config.user == "65532:65532")
    }

    pub fn removable(&self, resource: &Resource) -> Result<()> {
        let safe = match resource.kind.as_str() {
            "container" => self.disposable_container() && self.inactive()?,
            "image" => {
                let own_digest = resource
                    .name
                    .rsplit_once(':')
                    .map(|(repository, _)| format!("{repository}@{}", self.id));
                self.repo_tags.as_ref().is_none_or(|tags| {
                    tags.is_empty() || tags == std::slice::from_ref(&resource.name)
                }) && self.repo_digests.as_ref().is_none_or(|digests| {
                    digests
                        .iter()
                        .all(|digest| Some(digest) == own_digest.as_ref())
                })
            }
            "network" => self.containers.as_ref().is_some_and(BTreeMap::is_empty),
            _ => false,
        };
        if !safe {
            return Err(unsafe_resource(
                "Resource is active, has external references, or has an unknown cleanup state.",
            ));
        }
        Ok(())
    }
}

fn as_args(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

fn add_labels(arguments: &mut Vec<String>, labels: [(&str, &str); 7], flag: &str) {
    for (name, value) in labels {
        arguments.extend([flag.to_owned(), format!("{name}={value}")]);
    }
}

fn memory(policy: &ExecutionPolicy) -> u64 {
    u64::from(policy.memory_mib) * 1024 * 1024
}

fn valid_id(kind: &str, value: &str) -> bool {
    let value = if kind == "image" {
        let Some(id) = value.strip_prefix("sha256:") else {
            return false;
        };
        id
    } else {
        value
    };
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn parse_id(kind: &str, output: &[u8]) -> Result<String> {
    process::single_line(output)
        .ok()
        .filter(|value| valid_id(kind, value))
        .map(str::to_owned)
        .ok_or_else(|| unsafe_resource("Docker returned an invalid resource identifier."))
}

fn normalized_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn unavailable(message: &'static str) -> Error {
    Error::new(ErrorCode::DockerUnavailable, message)
}

pub(super) fn unsafe_resource(message: &'static str) -> Error {
    Error::new(ErrorCode::UnsafeResource, message)
}

#[cfg(test)]
#[path = "../../../tests/unit/execution/docker.rs"]
mod tests;
