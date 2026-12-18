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

pub(super) struct Docker {
    program: PathBuf,
    endpoint: String,
    config: tempfile::TempDir,
    deadline: Duration,
    pub engine: Engine,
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
        let config = tempfile::tempdir()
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

    pub async fn inspect(&self, kind: &str, reference: &str) -> Result<Object> {
        self.json(&[kind, "inspect", "--format", "{{json .}}", "--", reference])
            .await
    }

    pub async fn inspect_optional(&self, resource: &Resource) -> Result<Option<Object>> {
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

    pub async fn container(&self, plan: ContainerPlan<'_>) -> Result<String> {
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
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn inspect_fixture(metadata: Value) -> Object {
        serde_json::from_value(metadata).unwrap()
    }

    #[test]
    fn ownership_requires_the_full_id_and_each_run_label() {
        let id = "a".repeat(64);
        let run = RunIdentity {
            run: "run-id".into(),
            engine: "engine-id".into(),
            project: "project-id".into(),
            session: "session-id".into(),
            worker: "worker-01".into(),
            revision: "revision".into(),
            base_image: "".into(),
            build_script: "".into(),
            test_script: "".into(),
        };
        let resource = Resource {
            role: "build".into(),
            kind: "container".into(),
            name: "fixture-container".into(),
            id: Some(id.clone()),
        };
        let labels: BTreeMap<_, _> = run.labels("build").into_iter().collect();
        let good = json!({"Id":id,"Config":{"Labels":labels}});
        inspect_fixture(good.clone())
            .owned(&run, &resource)
            .unwrap();

        for key in labels.keys() {
            let mut mismatched = good.clone();
            mismatched["Config"]["Labels"][*key] = json!("wrong-owner");
            assert_eq!(
                inspect_fixture(mismatched)
                    .owned(&run, &resource)
                    .unwrap_err()
                    .code,
                ErrorCode::UnsafeResource,
                "{key}"
            );
        }
        for invalid in ["b".repeat(64), "a".repeat(12)] {
            let mut mismatched = good.clone();
            mismatched["Id"] = json!(invalid);
            assert_eq!(
                inspect_fixture(mismatched)
                    .owned(&run, &resource)
                    .unwrap_err()
                    .code,
                ErrorCode::UnsafeResource
            );
        }
    }

    #[test]
    fn cleanup_retains_active_or_non_disposable_containers() {
        let resource = Resource {
            role: "build".into(),
            kind: "container".into(),
            name: "fixture".into(),
            id: None,
        };
        let safe = json!({
            "Id":"a".repeat(64), "Mounts":[{"Type":"tmpfs"}], "Config":{"User":"65532:65532"},
            "State":{"Running":false,"Status":"exited","ExitCode":0,"OOMKilled":false},
            "HostConfig":{"NanoCpus":250000000,"Memory":134217728,"MemorySwap":134217728,
                "PidsLimit":32,"Privileged":false,"ReadonlyRootfs":false,"NetworkMode":"none",
                "IpcMode":"none","CgroupnsMode":"private"}
        });
        inspect_fixture(safe.clone()).removable(&resource).unwrap();
        for (field, value) in [
            ("/State/Running", json!(true)),
            ("/HostConfig/Privileged", json!(true)),
            ("/Config/User", json!("0:0")),
            ("/Mounts/0/Type", json!("bind")),
            ("/Mounts/0/Type", json!("volume")),
            ("/Mounts", Value::Null),
        ] {
            let mut refused = safe.clone();
            *refused.pointer_mut(field).unwrap() = value;
            assert_eq!(
                inspect_fixture(refused)
                    .removable(&resource)
                    .unwrap_err()
                    .code,
                ErrorCode::UnsafeResource,
                "{field}"
            );
        }
    }

    #[test]
    fn cleanup_retains_external_image_aliases_and_attached_networks() {
        let image = Resource {
            role: "image".into(),
            kind: "image".into(),
            name: "fixture:local".into(),
            id: None,
        };
        let id = format!("sha256:{}", "a".repeat(64));
        let own_digest = format!("fixture@{id}");
        let safe = json!({"Id":id,"RepoTags":[image.name],"RepoDigests":[own_digest]});
        inspect_fixture(safe.clone()).removable(&image).unwrap();
        for (field, reference) in [
            ("RepoTags", "unrelated:latest"),
            ("RepoDigests", "unrelated@sha256:other"),
        ] {
            let mut referred = safe.clone();
            referred[field]
                .as_array_mut()
                .unwrap()
                .push(json!(reference));
            assert_eq!(
                inspect_fixture(referred)
                    .removable(&image)
                    .unwrap_err()
                    .code,
                ErrorCode::UnsafeResource
            );
        }

        let network = Resource {
            role: "network".into(),
            kind: "network".into(),
            name: "fixture".into(),
            id: None,
        };
        inspect_fixture(json!({"Id":"a".repeat(64),"Containers":{}}))
            .removable(&network)
            .unwrap();
        for containers in [Value::Null, json!({"unrelated-container":{}})] {
            assert_eq!(
                inspect_fixture(json!({"Id":"a".repeat(64),"Containers":containers}))
                    .removable(&network)
                    .unwrap_err()
                    .code,
                ErrorCode::UnsafeResource
            );
        }
    }
}
