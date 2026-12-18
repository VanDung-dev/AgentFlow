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
    pub(super) fn new(gate: Gate, required: bool, status: Outcome, reason: &str) -> Self {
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
    pub(super) fn machine_passed(&self) -> bool {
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
mod tests {
    use super::*;

    #[test]
    fn a_required_gate_needs_passing_evidence_and_propagates_cancellation() {
        let mut report = Report {
            schema_version: 1,
            session: Uuid::nil(),
            subject: "worker-01".into(),
            revision: "revision".into(),
            policy_sha256: "policy".into(),
            assessment: Some(Uuid::nil()),
            protected_changes: Vec::new(),
            gates: vec![
                GateResult::new(Gate::Build, true, Outcome::Passed, "fixture"),
                GateResult::new(Gate::StaticAnalysis, true, Outcome::Passed, "fixture"),
                GateResult::new(Gate::Security, false, Outcome::Unavailable, "fixture"),
                GateResult::new(
                    Gate::IndependentReview,
                    true,
                    Outcome::Unavailable,
                    "fixture",
                ),
            ],
            eligible: false,
        };
        assert!(report.machine_passed());
        assert_eq!(report.check_exit_code(), 0);
        assert_eq!(
            report.exit_code(),
            1,
            "independent approval has not been recorded"
        );

        for (status, exit) in [
            (Outcome::Failed, 1),
            (Outcome::Skipped, 1),
            (Outcome::Unavailable, 1),
            (Outcome::Cancelled, 130),
        ] {
            report.gates[1].status = status;
            assert!(!report.machine_passed(), "{status:?}");
            assert_eq!(report.check_exit_code(), exit);
            assert_eq!(report.exit_code(), exit);
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Review,
    Approval,
}

impl Kind {
    pub(super) fn key(self) -> &'static str {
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
    pub(super) fn key(self) -> &'static str {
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
}

#[derive(Debug, Serialize)]
pub struct Proposal {
    pub schema_version: u32,
    pub candidate: Candidate,
    pub base_revision: String,
    pub assessment: Uuid,
    pub policy_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Binding {
    pub schema_version: u32,
    pub session: Uuid,
    pub base_revision: String,
    pub policy_sha256: String,
}
