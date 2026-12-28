pub mod evidence;
pub mod inference;
pub mod provider;
pub mod quality;

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::error::{Error, ErrorCode, Result};

const MAX_POLICY_BYTES: u64 = 64 * 1024;
pub const LOCAL_POLICY_FILE: &str = ".agentflow.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(skip)]
    pub project: Option<crate::project_fs::Project>,
    pub evidence: evidence::Policy,
    pub discovery: DiscoveryPolicy,
    pub docker: DockerPolicy,
    pub git: GitPolicy,
    pub execution: ExecutionPolicy,
    pub resources: ResourcePolicy,
    pub storage: StoragePolicy,
    pub agents: AgentPolicy,
    pub providers: ProviderPolicy,
    pub quality: Option<quality::Policy>,
    pub recovery: RecoveryPolicy,
    pub validation: ValidationDefaults,
}

/// Values `agentflow run` uses when the matching argument is omitted.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ValidationDefaults {
    pub base_image: Option<String>,
    pub build_script: Option<String>,
    pub test_script: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecoveryPolicy {
    /// Reconcile interrupted execution before admitting new Docker work.
    pub enabled: bool,
    /// Stop and remove verified disposable objects when recovery is applied.
    pub cleanup_orphans: bool,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            cleanup_orphans: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentPolicy {
    pub max_workers: u32,
    pub adaptive_concurrency: bool,
    pub max_attempts: u32,
    pub max_validation_attempts: Option<u32>,
    pub repair_enabled: bool,
    pub max_repair_attempts: u32,
    pub timeout_seconds: u64,
    pub process_cpu_seconds: u64,
}

impl Default for AgentPolicy {
    fn default() -> Self {
        Self {
            max_workers: 2,
            adaptive_concurrency: true,
            max_attempts: 2,
            max_validation_attempts: None,
            repair_enabled: false,
            max_repair_attempts: 1,
            timeout_seconds: 900,
            process_cpu_seconds: 60,
        }
    }
}

impl AgentPolicy {
    pub(crate) fn validation_limit(&self) -> u32 {
        self.max_validation_attempts.unwrap_or(self.max_attempts)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderPolicy {
    pub selected: provider::Selection,
    pub codex_auth_file: Option<PathBuf>,
    pub anthropic_key_file: Option<PathBuf>,
    pub anthropic_model: Option<String>,
    pub ollama_model: Option<String>,
    pub ollama_port: Option<u16>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResourcePolicy {
    pub monitor_interval_seconds: u64,
    pub report_interval_seconds: u64,
    pub cooldown_seconds: u64,
    pub max_workloads: u32,
    pub cpu_budget_millis: Option<u32>,
    pub memory_budget_mib: Option<u32>,
    pub host_reserve_percent: u32,
    pub engine_reserve_percent: u32,
    pub cpu_soft_percent: u32,
    pub cpu_throttle_percent: u32,
    pub cpu_critical_percent: u32,
    pub memory_soft_percent: u32,
    pub memory_throttle_percent: u32,
    pub memory_critical_percent: u32,
}

impl Default for ResourcePolicy {
    fn default() -> Self {
        Self {
            monitor_interval_seconds: 3,
            report_interval_seconds: 60,
            cooldown_seconds: 12,
            max_workloads: 4,
            cpu_budget_millis: None,
            memory_budget_mib: None,
            host_reserve_percent: 25,
            engine_reserve_percent: 25,
            cpu_soft_percent: 80,
            cpu_throttle_percent: 90,
            cpu_critical_percent: 97,
            memory_soft_percent: 20,
            memory_throttle_percent: 12,
            memory_critical_percent: 6,
        }
    }
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct StoragePolicy {
    pub soft_limit_percent: u32,
    pub hard_limit_percent: u32,
    pub minimum_free_space_gb: u32,
    pub estimated_workload_mib: u32,
    pub docker_budget_gb: Option<u32>,
    pub docker_backing_path: Option<PathBuf>,
    pub auto_cleanup: bool,
}

impl Default for StoragePolicy {
    fn default() -> Self {
        Self {
            soft_limit_percent: 80,
            hard_limit_percent: 90,
            minimum_free_space_gb: 20,
            estimated_workload_mib: 1024,
            docker_budget_gb: None,
            docker_backing_path: None,
            auto_cleanup: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionPolicy {
    #[serde(skip_serializing)]
    pub state_dir: Option<PathBuf>,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub pids: u32,
    pub timeout_seconds: u64,
    pub snapshot_mib: u32,
    pub network: ExecutionNetwork,
    pub test_filesystem: TestFilesystem,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self {
            state_dir: None,
            cpu_millis: 1000,
            memory_mib: 512,
            pids: 128,
            timeout_seconds: 600,
            snapshot_mib: 64,
            network: ExecutionNetwork::None,
            test_filesystem: TestFilesystem::ReadOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionNetwork {
    #[default]
    None,
    Internal,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestFilesystem {
    #[default]
    ReadOnly,
    Writable,
}

impl ExecutionPolicy {
    pub(crate) fn validate(&self) -> Result<()> {
        if self
            .state_dir
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
            || !(50..=64_000).contains(&self.cpu_millis)
            || !(64..=131_072).contains(&self.memory_mib)
            || !(4..=4096).contains(&self.pids)
            || !(1..=3600).contains(&self.timeout_seconds)
            || !(1..=128).contains(&self.snapshot_mib)
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Invalid execution limits or nonabsolute state directory.",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryPolicy {
    pub probe_timeout_seconds: u64,
}

impl Default for DiscoveryPolicy {
    fn default() -> Self {
        Self {
            probe_timeout_seconds: 5,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DockerPolicy {
    pub enabled: bool,
}

impl Default for DockerPolicy {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitPolicy {
    pub workspace_root: Option<PathBuf>,
    pub dirty_policy: DirtyPolicy,
    pub operation_timeout_seconds: u64,
}

impl Default for GitPolicy {
    fn default() -> Self {
        Self {
            workspace_root: None,
            dirty_policy: DirtyPolicy::Reject,
            operation_timeout_seconds: 60,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirtyPolicy {
    #[default]
    Reject,
    CommittedHead,
}

impl Config {
    pub fn bind_project(&mut self, project: &crate::project_fs::Project) {
        self.execution.state_dir = Some(project.state_root.clone());
        self.git.workspace_root = Some(project.worktree_root());
        self.project = Some(project.clone());
    }
}

impl crate::project_fs::Project {
    /// Bind the effective configuration to this project context.
    pub fn configure(&self, config: &mut Config) {
        config.bind_project(self);
    }
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        if !std::fs::metadata(path).is_ok_and(|info| info.is_file()) {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Policy path must be a readable regular file.",
            ));
        }
        let mut input = String::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(MAX_POLICY_BYTES + 1).read_to_string(&mut input))
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "Could not read policy as UTF-8."))?;
        if input.len() as u64 > MAX_POLICY_BYTES {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Policy exceeds 64 KiB.",
            ));
        }
        Self::parse(&input)
    }

    /// Load an explicit policy file, or discover `.agentflow.toml` in the invocation directory.
    pub fn load_local(path: Option<&Path>, invocation: &Path) -> Result<Self> {
        if let Some(path) = path {
            return Self::load(Some(path));
        }
        let local = invocation.join(LOCAL_POLICY_FILE);
        match std::fs::symlink_metadata(&local) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Ok(info) if info.file_type().is_file() => Self::load(Some(&local)),
            Ok(_) => Err(Error::new(
                ErrorCode::InvalidConfig,
                "The local .agentflow.toml policy must be a regular file, not a symlink or directory.",
            )),
            Err(_) => Err(Error::new(
                ErrorCode::InvalidConfig,
                "The local .agentflow.toml policy is inaccessible.",
            )),
        }
    }

    pub fn parse(input: &str) -> Result<Self> {
        let config: Self = toml::from_str(input).map_err(|error| {
            // TOML errors can include policy values and source lines.
            let message = error.span().map_or_else(
                || "Invalid TOML policy or unsupported policy field.".to_owned(),
                |span| {
                    format!(
                        "Invalid TOML policy or unsupported policy field near byte {}.",
                        span.start
                    )
                },
            );
            Error::new(ErrorCode::InvalidConfig, message)
        })?;
        if !(1..=60).contains(&config.discovery.probe_timeout_seconds)
            || !(1..=900).contains(&config.git.operation_timeout_seconds)
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Probe timeout must be 1 to 60 seconds and Git operation timeout must be 1 to 900 seconds.",
            ));
        }
        if config
            .git
            .workspace_root
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "The configured workspace root must be absolute.",
            ));
        }
        config.execution.validate()?;
        config.evidence.validate()?;
        config.validate_resources()?;
        if let Some(policy) = &config.quality {
            policy.validate()?;
        }
        if !(1..=16).contains(&config.agents.max_workers)
            || !(1..=5).contains(&config.agents.max_attempts)
            || !(1..=16).contains(&config.agents.validation_limit())
            || config.agents.max_repair_attempts > 5
            || !(1..=7200).contains(&config.agents.timeout_seconds)
            || !(1..=600).contains(&config.agents.process_cpu_seconds)
            || config
                .providers
                .codex_auth_file
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
            || config
                .providers
                .anthropic_key_file
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Invalid agent limits or nonabsolute provider credential path.",
            ));
        }
        Ok(config)
    }

    pub(crate) fn validate_resources(&self) -> Result<()> {
        let r = &self.resources;
        let s = &self.storage;
        if !(1..=60).contains(&r.monitor_interval_seconds)
            || !(r.monitor_interval_seconds..=600).contains(&r.report_interval_seconds)
            || !(r.monitor_interval_seconds..=600).contains(&r.cooldown_seconds)
            || !(1..=32).contains(&r.max_workloads)
            || r.cpu_budget_millis
                .is_some_and(|v| !(50..=1_000_000).contains(&v))
            || r.memory_budget_mib
                .is_some_and(|v| !(64..=4_000_000).contains(&v))
            || !(10..=90).contains(&r.host_reserve_percent)
            || !(10..=90).contains(&r.engine_reserve_percent)
            || !(10..r.cpu_throttle_percent).contains(&r.cpu_soft_percent)
            || r.cpu_throttle_percent >= r.cpu_critical_percent
            || r.cpu_critical_percent > 100
            || !(1..r.memory_throttle_percent).contains(&r.memory_critical_percent)
            || r.memory_throttle_percent >= r.memory_soft_percent
            || r.memory_soft_percent > 90
            || !(1..s.hard_limit_percent).contains(&s.soft_limit_percent)
            || s.hard_limit_percent > 99
            || !(1..=100_000).contains(&s.minimum_free_space_gb)
            || !(16..=10_000_000).contains(&s.estimated_workload_mib)
            || s.docker_budget_gb
                .is_some_and(|v| !(1..=100_000).contains(&v))
            || s.docker_backing_path
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Invalid resource intervals, budgets, or pressure thresholds.",
            ));
        }
        Ok(())
    }

    pub fn probe_timeout(&self) -> Duration {
        Duration::from_secs(self.discovery.probe_timeout_seconds)
    }

    pub fn git_timeout(&self) -> Duration {
        Duration::from_secs(self.git.operation_timeout_seconds)
    }
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;
