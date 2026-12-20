use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::snapshot::sha256,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub base_image: String,
    pub build_script: String,
    pub unit_script: String,
    pub integration_script: String,
    pub regression_script: String,
    #[serde(default)]
    pub static_analysis: Check,
    #[serde(default)]
    pub security: Check,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    pub reviewers: BTreeMap<String, Signer>,
    pub approvers: BTreeMap<String, Signer>,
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
            || [
                &self.build_script,
                &self.unit_script,
                &self.integration_script,
                &self.regression_script,
            ]
            .into_iter()
            .chain(self.static_analysis.script.iter())
            .chain(self.security.script.iter())
            .chain(self.protected_paths.iter())
            .any(|path| !safe_relative(path))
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

    pub(super) fn digest(&self, config: &Config) -> Result<String> {
        let value = serde_json::to_vec(&(self, &config.execution))
            .map_err(|_| invalid("Could not serialize the effective quality policy."))?;
        Ok(sha256(&value))
    }

    pub(super) fn protects(&self, path: &str) -> bool {
        let path = path.to_ascii_lowercase();
        if path
            .split('/')
            .any(|part| matches!(part, ".gitattributes" | ".gitmodules" | ".agentflow.toml"))
        {
            return true;
        }
        [
            &self.build_script,
            &self.unit_script,
            &self.integration_script,
            &self.regression_script,
        ]
        .into_iter()
        .chain(self.static_analysis.script.iter())
        .chain(self.security.script.iter())
        .chain(self.protected_paths.iter())
        .any(|rule| {
            let rule = rule.to_ascii_lowercase();
            path == rule
                || path
                    .strip_prefix(&rule)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
    }
}

pub(super) fn valid_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn valid_revision_64(value: &str) -> bool {
    value.len() == 64 && valid_revision(value)
}

pub(super) fn worker_id(value: &str) -> bool {
    value
        .strip_prefix("worker-")
        .is_some_and(|tail| tail.len() == 2 && tail.bytes().all(|b| b.is_ascii_digit()))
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
            !part.is_empty() && !matches!(part, "." | "..") && !part.eq_ignore_ascii_case(".git")
        })
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidConfig, message)
}
