use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    config::ExecutionPolicy,
    error::{Error, ErrorCode, Result},
    foundation::digest::sha256,
    git::valid_revision,
    project_fs::worker_id,
};

#[derive(Clone, Debug, Serialize)]
pub struct Policy {
    pub base_image: String,
    pub build_script: String,
    pub unit_script: String,
    pub integration_script: String,
    pub regression_script: String,
    pub static_analysis: Check,
    pub security: Check,
    pub protected_paths: Vec<String>,
    pub reviewers: BTreeMap<String, Signer>,
    pub approvers: BTreeMap<String, Signer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyInput {
    base_image: String,
    build_script: String,
    unit_script: String,
    #[serde(default)]
    integration_script: Option<String>,
    #[serde(default)]
    regression_script: Option<String>,
    #[serde(default)]
    static_analysis: Check,
    #[serde(default)]
    security: Check,
    #[serde(default)]
    protected_paths: Vec<String>,
    reviewers: BTreeMap<String, Signer>,
    approvers: BTreeMap<String, Signer>,
}

impl<'de> Deserialize<'de> for Policy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let input = PolicyInput::deserialize(deserializer)?;
        let integration_script = input
            .integration_script
            .unwrap_or_else(|| input.unit_script.clone());
        let regression_script = input
            .regression_script
            .unwrap_or_else(|| input.unit_script.clone());
        Ok(Self {
            base_image: input.base_image,
            build_script: input.build_script,
            unit_script: input.unit_script,
            integration_script,
            regression_script,
            static_analysis: input.static_analysis,
            security: input.security,
            protected_paths: input.protected_paths,
            reviewers: input.reviewers,
            approvers: input.approvers,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Check {
    pub script: Option<String>,
    pub required: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Signer {
    pub public_key: String,
    pub worker: Option<String>,
}

impl Policy {
    pub(crate) fn validate(&self) -> Result<()> {
        if !self
            .base_image
            .strip_prefix("sha256:")
            .is_some_and(valid_revision_64)
            || self.protection_paths().any(|path| !safe_relative(path))
        {
            return Err(invalid(
                "Quality policy requires an immutable image ID and relative, non-metadata script and protection paths.",
            ));
        }
        if self.reviewers.is_empty() || self.approvers.is_empty() {
            return Err(invalid(
                "Quality policy requires independent reviewers and separate final approvers.",
            ));
        }
        let mut principals = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for (principal, signer) in self.reviewers.iter().chain(&self.approvers) {
            let mut public = signer.public_key.split(' ');
            let valid_key = public.next() == Some("ssh-ed25519")
                && public.next().is_some_and(|key| {
                    key.len() == 68
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
                })
                && public.next().is_none();
            if !valid_principal(principal)
                || !valid_key
                || !principals.insert(principal)
                || !keys.insert(&signer.public_key)
                || signer
                    .worker
                    .as_deref()
                    .is_some_and(|worker| !worker_id(worker))
            {
                return Err(invalid(
                    "Reviewers and approvers need distinct principals and distinct Ed25519 public keys.",
                ));
            }
        }
        if self
            .approvers
            .values()
            .any(|signer| signer.worker.is_some())
        {
            return Err(invalid(
                "Final approval identities cannot be assigned to a worker.",
            ));
        }
        Ok(())
    }

    pub(crate) fn digest(&self, execution: &ExecutionPolicy) -> Result<String> {
        let value = serde_json::to_vec(&(self, execution))
            .map_err(|_| invalid("Could not serialize the effective quality policy."))?;
        Ok(sha256(&value))
    }

    pub(crate) fn protects(&self, path: &str) -> bool {
        let path = path.to_ascii_lowercase();
        if path
            .split('/')
            .any(|part| matches!(part, ".gitattributes" | ".gitmodules" | ".agentflow.toml"))
        {
            return true;
        }
        self.protection_paths().any(|rule| {
            let rule = rule.to_ascii_lowercase();
            path == rule
                || path
                    .strip_prefix(&rule)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
    }

    pub(crate) fn protection_paths(&self) -> impl Iterator<Item = &String> {
        [
            &self.build_script,
            &self.unit_script,
            &self.integration_script,
            &self.regression_script,
        ]
        .into_iter()
        .chain(&self.static_analysis.script)
        .chain(&self.security.script)
        .chain(&self.protected_paths)
    }
}

fn valid_revision_64(value: &str) -> bool {
    value.len() == 64 && valid_revision(value)
}

fn valid_principal(value: &str) -> bool {
    (1..=48).contains(&value.len())
        && !value.starts_with("worker-")
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

fn safe_relative(path: &str) -> bool {
    path.len() <= 240
        && !path.contains(['\\', '\0', '\r', '\n'])
        && path.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.eq_ignore_ascii_case(".git")
                && !part.eq_ignore_ascii_case(".agentflow")
        })
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidConfig, message)
}
