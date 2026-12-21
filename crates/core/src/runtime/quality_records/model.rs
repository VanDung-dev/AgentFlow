use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(usize)]
pub enum Gate {
    Build,
    UnitTest,
    StaticAnalysis,
    Security,
    IndependentReview,
    Integration,
    Regression,
    FinalApproval,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    Skipped,
    Unavailable,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GateResult {
    pub gate: Gate,
    pub required: bool,
    pub status: Outcome,
    pub execution_run: Option<String>,
    pub exit_code: Option<i32>,
    pub snapshot: Option<String>,
    pub script_sha256: Option<String>,
    pub image_id: Option<String>,
    pub container_id: Option<String>,
    pub engine_version: Option<String>,
    pub engine_architecture: Option<String>,
    pub reason: Option<String>,
}

impl GateResult {
    pub(crate) fn new(gate: Gate, required: bool, status: Outcome, reason: &str) -> Self {
        Self {
            gate,
            required,
            status,
            execution_run: None,
            exit_code: None,
            snapshot: None,
            script_sha256: None,
            image_id: None,
            container_id: None,
            engine_version: None,
            engine_architecture: None,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub session: Uuid,
    pub subject: String,
    pub revision: String,
    pub policy_sha256: String,
    pub assessment: Option<Uuid>,
    pub protected_changes: Vec<String>,
    pub gates: Vec<GateResult>,
    pub eligible: bool,
}

impl Report {
    pub fn exit_code(&self) -> u8 {
        if self.eligible {
            0
        } else if self
            .gates
            .iter()
            .any(|gate| gate.required && gate.status == Outcome::Cancelled)
        {
            130
        } else {
            1
        }
    }
    pub(crate) fn machine_passed(&self) -> bool {
        self.gates
            .iter()
            .filter(|result| !matches!(result.gate, Gate::IndependentReview | Gate::FinalApproval))
            .all(|result| !result.required || result.status == Outcome::Passed)
    }
    pub fn check_exit_code(&self) -> u8 {
        if self
            .gates
            .iter()
            .any(|gate| gate.required && gate.status == Outcome::Cancelled)
        {
            130
        } else if self.machine_passed() {
            0
        } else {
            1
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/quality/model.rs"]
mod tests;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Review,
    Approval,
}

impl Kind {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Approval => "approval",
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Statement {
    pub schema_version: u32,
    pub session: Uuid,
    pub subject: String,
    pub assessment: Uuid,
    pub revision: String,
    pub policy_sha256: String,
    pub gates_sha256: String,
    pub review_sha256: Option<String>,
    pub protected_changes: Vec<String>,
    pub kind: Kind,
    pub signer: String,
    pub approve: bool,
    pub approve_protected_changes: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Member {
    pub worker: String,
    pub revision: String,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
    Provisioning,
    Merging,
    Conflicted,
    Merged,
}

impl CandidateState {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Merging => "merging",
            Self::Conflicted => "conflicted",
            Self::Merged => "merged",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    pub schema_version: u32,
    pub id: Uuid,
    pub source_session: Uuid,
    pub manifest: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub revision: String,
    pub members: Vec<Member>,
    pub next_member: usize,
    pub state: CandidateState,
    pub provenance: Option<crate::git::Provenance>,
}

impl Candidate {
    pub(crate) fn integration_base<'a>(&'a self, source_base: &'a str) -> &'a str {
        self.provenance
            .as_ref()
            .map_or(source_base, |origin| origin.integration_base())
    }
}

#[derive(Debug, Serialize)]
pub struct ApprovalReference {
    pub signer: String,
    pub signature_sha256: String,
    pub review_sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Proposal {
    pub schema_version: u32,
    pub candidate: Candidate,
    pub base_revision: String,
    pub assessment: Uuid,
    pub policy_sha256: String,
    pub approvals: Vec<ApprovalReference>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Binding {
    pub schema_version: u32,
    pub session: Uuid,
    pub base_revision: String,
    pub policy_sha256: String,
}
