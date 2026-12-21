use crate::error::{Error, ErrorCode, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub max_log_kib: u32,
    pub max_artifact_mib: u32,
    pub max_run_mib: u32,
    pub require_logs: bool,
    pub retention_days: u32,
    pub allow_binary: bool,
    pub redact_literals: Vec<String>,
    pub artifacts: Vec<Artifact>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_log_kib: 256,
            max_artifact_mib: 4,
            max_run_mib: 16,
            require_logs: true,
            retention_days: 0,
            allow_binary: false,
            redact_literals: Vec::new(),
            artifacts: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactFormat {
    Text,
    TestReport,
    Binary,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub phase: String,
    pub path: String,
    pub format: ArtifactFormat,
    #[serde(default)]
    pub required: bool,
}

impl Policy {
    pub(crate) fn validate(&self) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        if !(1..=4096).contains(&self.max_log_kib)
            || !(1..=64).contains(&self.max_artifact_mib)
            || !(1..=256).contains(&self.max_run_mib)
            || self.max_artifact_mib > self.max_run_mib
            || self.retention_days > 3650
            || self.artifacts.len() > 32
            || self.redact_literals.len() > 64
            || self
                .redact_literals
                .iter()
                .any(|value| value.is_empty() || value.len() > 4096)
            || self.artifacts.iter().any(|artifact| {
                !matches!(artifact.phase.as_str(), "build" | "test")
                    || artifact.name.is_empty()
                    || artifact.name.len() > 64
                    || !artifact
                        .name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
                    || !names.insert(artifact.name.to_ascii_lowercase())
                    || !artifact_path(&artifact.path)
                    || (artifact.format == ArtifactFormat::Binary && !self.allow_binary)
            })
            || self
                .artifacts
                .iter()
                .filter(|artifact| {
                    artifact.format == ArtifactFormat::TestReport && artifact.phase == "test"
                })
                .count()
                > 1
            || self
                .artifacts
                .iter()
                .filter(|artifact| {
                    artifact.format == ArtifactFormat::TestReport && artifact.phase == "build"
                })
                .count()
                > 1
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Invalid evidence limits, artifact declaration, or redaction policy.",
            ));
        }
        Ok(())
    }
    pub(crate) fn log_limit(&self) -> u64 {
        u64::from(self.max_log_kib) * 1024
    }
    pub(crate) fn artifact_limit(&self) -> u64 {
        u64::from(self.max_artifact_mib) * 1024 * 1024
    }
    pub(crate) fn run_limit(&self) -> u64 {
        u64::from(self.max_run_mib) * 1024 * 1024
    }
}

fn artifact_path(path: &str) -> bool {
    path.len() <= 240
        && path.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                && !part.eq_ignore_ascii_case(".agentflow")
                && !part.eq_ignore_ascii_case(".git")
                && !part.to_ascii_lowercase().starts_with(".env")
                && !matches!(
                    part.to_ascii_lowercase().as_str(),
                    ".ssh" | ".aws" | "auth.json" | ".netrc" | ".npmrc"
                )
                && !part.to_ascii_lowercase().ends_with(".pem")
                && !part.to_ascii_lowercase().ends_with(".key")
        })
}
