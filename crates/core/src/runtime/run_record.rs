use crate::{
    config::ExecutionPolicy,
    error::{Error, ErrorCode},
    resources::{Budget, Report, Reservation},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
    pub kind: String,
    pub relative_path: Option<PathBuf>,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub format: String,
    pub status: String,
    pub detail: Option<String>,
    pub required: bool,
    pub pinned: bool,
}

#[derive(Debug, Serialize)]
pub struct RunReport {
    pub schema_version: u32,
    pub run_id: String,
    pub state_root: std::path::PathBuf,
    pub project_id: String,
    pub evidence_manifest: Option<std::path::PathBuf>,
    pub evidence_files: Vec<Reference>,
    pub engine_version: String,
    pub engine_architecture: String,
    pub source_commit: String,
    pub snapshot_sha256: String,
    pub base_image_id: String,
    pub output_image_id: Option<String>,
    pub limits: ExecutionPolicy,
    pub reservation: Reservation,
    pub build: Evidence,
    pub test: Evidence,
    pub failure: Option<Error>,
    pub cleanup: Vec<CleanupEntry>,
}

impl RunReport {
    pub fn exit_code(&self) -> u8 {
        if self
            .failure
            .as_ref()
            .is_some_and(|failure| failure.code == ErrorCode::Cancelled)
        {
            130
        } else if self.failure.is_none()
            && self.build.status == Status::Passed
            && self.test.status == Status::Passed
            && self
                .cleanup
                .iter()
                .all(|entry| matches!(entry.action, "removed" | "absent"))
        {
            0
        } else {
            1
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    Skipped,
    Unavailable,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub status: Status,
    pub exit_code: Option<i32>,
    pub oom_killed: Option<bool>,
    pub elapsed_ms: Option<u64>,
    pub container_id: Option<String>,
    pub image_id: Option<String>,
    pub script_sha256: Option<String>,
    pub logs: &'static str,
    #[serde(skip)]
    pub(crate) capture: Option<crate::process::BoundedOutput>,
}

impl Evidence {
    pub(crate) fn pending() -> Self {
        Self {
            status: Status::Skipped,
            exit_code: None,
            oom_killed: None,
            elapsed_ms: None,
            container_id: None,
            image_id: None,
            script_sha256: None,
            logs: "discarded_by_policy",
            capture: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CleanupReport {
    pub schema_version: u32,
    pub run_id: String,
    pub dry_run: bool,
    pub entries: Vec<CleanupEntry>,
}

impl CleanupReport {
    pub fn exit_code(&self) -> u8 {
        u8::from(
            self.entries
                .iter()
                .any(|entry| matches!(entry.action, "retained" | "unverified" | "deferred")),
        )
    }
}

#[derive(Debug, Serialize)]
pub struct CleanupEntry {
    pub role: String,
    pub resource_id: Option<String>,
    pub action: &'static str,
    pub stopped: bool,
}

#[derive(Debug)]
pub(crate) struct RunIdentity {
    pub(crate) run: String,
    pub(crate) engine: String,
    pub(crate) project: String,
    pub(crate) session: String,
    pub(crate) worker: String,
    pub(crate) revision: String,
    pub(crate) base_image: String,
    pub(crate) build_script: String,
    pub(crate) test_script: String,
}

impl RunIdentity {
    pub(crate) fn labels<'a>(&'a self, role: &'a str) -> [(&'static str, &'a str); 7] {
        [
            ("io.agentflow.managed", "true"),
            ("io.agentflow.project", &self.project),
            ("io.agentflow.session", &self.session),
            ("io.agentflow.agent", &self.worker),
            ("io.agentflow.run", &self.run),
            ("io.agentflow.role", role),
            ("io.agentflow.revision", &self.revision),
        ]
    }
}

#[derive(Debug, Serialize)]
pub struct ResourceStatus {
    pub schema_version: u32,
    pub state_root: std::path::PathBuf,
    pub project_id: Option<Uuid>,
    pub reserved: Budget,
    pub unknown_reservations: u32,
    pub engines: Vec<EngineStatus>,
    pub concurrency: Vec<crate::runtime::tasks::concurrency::ConcurrencyStatus>,
}

#[derive(Debug, Serialize)]
pub struct EngineStatus {
    pub engine_id: String,
    pub sample_age_ms: u64,
    pub report: Report,
}
