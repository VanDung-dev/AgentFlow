pub(crate) mod docker;
pub(crate) mod host;
pub(crate) mod storage;

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::{
    config::Config,
    git::{self, GitDiscovery},
    observation::Observation,
    process,
};

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub state_root: Option<PathBuf>,
    pub project_id: Option<uuid::Uuid>,
    pub host: host::Host,
    pub storage: storage::Storage,
    pub docker: docker::Docker,
    pub git: GitDiscovery,
    pub providers: Vec<Provider>,
}

#[derive(Debug, Serialize)]
pub struct Provider {
    pub name: &'static str,
    pub executable_on_path: bool,
    pub managed_sessions: Observation<bool>,
    pub sandbox_capabilities: Observation<bool>,
    pub native_subagent_control: Observation<bool>,
}

pub async fn discover(directory: &Path, config: &Config) -> Report {
    let deadline = config.probe_timeout();
    let (host, docker, git) = tokio::join!(
        host::discover(),
        docker::discover(config.docker.enabled, deadline, config.project.as_ref()),
        git::discover(directory, deadline),
    );
    let repo = git.repository.as_value().map(|repo| repo.root.clone());
    let target = directory.to_path_buf();
    let root = config.git.workspace_root.clone();
    let storage = tokio::task::spawn_blocking(move || {
        storage::discover(&target, repo.as_deref(), root.as_deref(), deadline)
    })
    .await
    .unwrap_or_else(|_| storage::Storage::unavailable("Filesystem measurement did not complete."));
    let providers = [("Codex", "codex"), ("Claude Code", "claude")]
        .into_iter()
        .map(|(name, binary)| Provider {
            name,
            executable_on_path: process::executable(binary).is_some(),
            managed_sessions: if binary == "codex" {
                Observation::unavailable("Inspect the installed adapter with agentflow provider.")
            } else {
                Observation::unsupported("No AgentFlow adapter is installed for this provider.")
            },
            sandbox_capabilities: Observation::unavailable(
                "Run agentflow provider --verify-sandbox to probe Codex.",
            ),
            native_subagent_control: Observation::unsupported(
                "AgentFlow manages independent Codex processes.",
            ),
        })
        .collect();
    Report {
        schema_version: 1,
        state_root: config.execution.state_dir.clone(),
        project_id: config.project.as_ref().map(|project| project.project_id),
        host,
        storage,
        docker,
        git,
        providers,
    }
}
