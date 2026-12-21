use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    evidence,
    foundation::digest::sha256,
    runtime::run_record::{RunReport, Status},
};

pub(crate) use crate::runtime::tasks::repair_model::Limits;
pub use crate::runtime::tasks::repair_model::{Attempt, Request};

#[derive(Serialize)]
pub(super) struct Packet {
    pub failed: Request,
    pub diagnostics: String,
    pub limits: Limits,
}

pub(super) struct Identity<'a> {
    pub session: Uuid,
    pub task: &'a str,
    pub worker: &'a str,
    pub revision: &'a str,
    pub validation_attempt: u32,
    pub provider_attempt: u32,
}

pub(super) fn failed_phase(report: &RunReport) -> Option<&'static str> {
    if report.failure.is_some()
        || report
            .cleanup
            .iter()
            .any(|entry| !matches!(entry.action, "removed" | "absent"))
    {
        return None;
    }
    let eligible = |phase: &crate::execution::Evidence| {
        phase.status == Status::Failed
            && phase.exit_code.is_some_and(implementation_exit)
            && phase.oom_killed == Some(false)
    };
    if eligible(&report.build) && report.test.status == Status::Skipped {
        Some("build")
    } else if report.build.status == Status::Passed && eligible(&report.test) {
        Some("test")
    } else {
        None
    }
}

fn implementation_exit(code: i32) -> bool {
    (1..=124).contains(&code)
}

pub(super) fn diagnose(
    config: &Config,
    identity: Identity<'_>,
    run: &str,
    phase: &str,
) -> Result<(Request, String)> {
    let id = Uuid::parse_str(run).map_err(|_| blocked("Invalid failed validation run ID."))?;
    let evidence = evidence::show(config, id)?;
    if evidence.session_id != identity.session.to_string()
        || evidence.task.as_deref() != Some(identity.task)
        || evidence.worker != identity.worker
        || evidence.revision != identity.revision
        || evidence.attempt != Some(identity.validation_attempt)
        || evidence.provider_attempt != Some(identity.provider_attempt)
        || evidence.state != "finished"
    {
        return Err(blocked(
            "Failed evidence does not match the registered task, revision and validation attempt.",
        ));
    }
    let manifest = evidence
        .manifest
        .as_ref()
        .ok_or_else(|| blocked("Failed run has no verified manifest."))?;
    let recorded = &manifest["run"];
    let gate = &recorded[phase];
    let code = gate["exit_code"]
        .as_i64()
        .and_then(|code| i32::try_from(code).ok())
        .filter(|code| implementation_exit(*code))
        .ok_or_else(|| blocked("Failed validation has no actionable process exit."))?;
    if !recorded
        .get("failure")
        .is_some_and(|failure| failure.is_null())
        || gate["status"] != "failed"
        || gate["oom_killed"] != false
        || !recorded["cleanup"].as_array().is_some_and(|entries| {
            entries
                .iter()
                .all(|entry| matches!(entry["action"].as_str(), Some("removed" | "absent")))
        })
        || !matches!(phase, "build" | "test")
        || (phase == "build" && recorded["test"]["status"] != "skipped")
        || (phase == "test" && recorded["build"]["status"] != "passed")
    {
        return Err(blocked(
            "Validation failure is not eligible for an implementation repair.",
        ));
    }
    let diagnostics = evidence.repair_excerpt(config, phase)?;
    let fingerprint = sha256(format!("{phase}\n{code}\n{diagnostics}").as_bytes());
    Ok((
        Request {
            validation_run: run.into(),
            validation_attempt: identity.validation_attempt,
            provider_attempt: identity.provider_attempt,
            revision: identity.revision.into(),
            phase: phase.into(),
            exit_code: code,
            fingerprint,
        },
        diagnostics,
    ))
}

fn blocked(message: &'static str) -> Error {
    Error::new(ErrorCode::GateBlocked, message)
}

#[cfg(test)]
#[path = "../../../tests/unit/orchestration/repair.rs"]
mod tests;
