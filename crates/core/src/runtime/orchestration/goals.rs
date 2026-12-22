use std::{collections::BTreeSet, fs::File};

use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    evidence,
    project::Project,
    quality::{self, CandidateInspection},
    runtime::{database::Registry, tasks::inference::BudgetReport},
};

pub use super::goal_store::{BindingRequest, Definition, Goal, GoalSession};

use super::goal_store::EventReference;
use super::{SessionReport, State, session_report};

#[derive(Serialize)]
struct Criterion {
    number: usize,
    description: String,
    confirmed: bool,
}

#[derive(Serialize)]
struct SessionResult {
    binding: GoalSession,
    report: Option<SessionReport>,
    candidates: Vec<CandidateInspection>,
    events: Vec<EventReference>,
    verified_candidate: Option<Uuid>,
    blockers: Vec<String>,
}

#[derive(Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub goal: Goal,
    pub ready_for_confirmation: bool,
    pub blockers: Vec<String>,
    criteria: Vec<Criterion>,
    sessions: Vec<SessionResult>,
    pub provider_attempts: u64,
    pub validation_attempts: u64,
    pub inference_tokens: Option<u64>,
    pub inference_usage_status: &'static str,
    pub inference_budget: BudgetReport,
}

impl Report {
    pub fn completed(&self) -> bool {
        self.goal.completed_at.is_some()
    }

    pub fn summary(&self) -> String {
        let mut summary = format!(
            "Goal {} ({})\n{}\n",
            self.goal.id, self.goal.status, self.goal.objective
        );
        for (index, criterion) in self.goal.acceptance.iter().enumerate() {
            summary.push_str(&format!(
                "  {}. {} [{}]\n",
                index + 1,
                criterion,
                if self.completed() {
                    "confirmed"
                } else {
                    "pending confirmation"
                }
            ));
        }
        for session in &self.sessions {
            summary.push_str(&format!(
                "Session {}{}\n",
                session.binding.session_id,
                if session.binding.superseded_by.is_some() {
                    " (superseded)"
                } else {
                    ""
                }
            ));
            if let Some(report) = &session.report {
                summary.push_str(&report.markdown);
            }
            for candidate in &session.candidates {
                summary.push_str(&format!(
                    "Candidate {} at {}. {}\n",
                    candidate.candidate.id,
                    candidate.candidate.revision,
                    candidate.blocker.as_deref().unwrap_or("Verified proposal")
                ));
            }
            for event in &session.events {
                summary.push_str(&format!(
                    "Event {} {} {}\n",
                    event.sequence,
                    event.event_type,
                    event.reason.as_deref().unwrap_or("")
                ));
            }
        }
        summary.push_str(&format!(
            "Inference: {:?} total tokens ({}), {} provider attempts, {} output tokens reserved.\n",
            self.inference_tokens,
            self.inference_usage_status,
            self.provider_attempts,
            self.inference_budget.reserved_output_tokens
        ));
        for blocker in &self.blockers {
            summary.push_str(&format!("Pending: {blocker}\n"));
        }
        summary
    }
}

pub fn create(config: &Config, definition: Definition<'_>) -> Result<Goal> {
    let project = local_project(config)?;
    Registry::open(config.execution.state_dir.as_deref(), true)?
        .goals()
        .create(project.project_id, definition)
}

pub fn budget(config: &Config, selector: &str) -> Result<BudgetReport> {
    let project = local_project(config)?;
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let goal = registry.goals().get(project.project_id, selector)?;
    registry.goals().budget(goal.id)
}

pub async fn report(config: &Config, selector: &str) -> Result<Report> {
    let project = local_project(config)?;
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let goal = registry.goals().get(project.project_id, selector)?;
    let sessions = registry.goals().sessions(goal.id)?;
    collect(config, &mut registry, goal, sessions, None).await
}

pub async fn complete(config: &Config, selector: &str, accepted: &[usize]) -> Result<Report> {
    let project = local_project(config)?;
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let goal = registry.goals().get(project.project_id, selector)?;
    let sessions = registry.goals().sessions(goal.id)?;
    if goal.completed_at.is_some() {
        return collect(config, &mut registry, goal, sessions, None).await;
    }
    let confirmed = accepted.iter().copied().collect::<BTreeSet<_>>();
    if confirmed.len() != accepted.len()
        || confirmed
            .iter()
            .any(|number| !(1..=goal.acceptance.len()).contains(number))
    {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Confirm each criterion by its distinct one-based number.",
        ));
    }
    let _domain = registry.host_domain().await?;
    let quality_lease = registry.quality_lease(&project.git_common_dir)?;
    let _sessions = sessions
        .iter()
        .map(|binding| registry.orchestration_lease(binding.session_id))
        .collect::<Result<Vec<_>>>()?;
    let expected = registry.goals().sessions(goal.id)?;
    if expected != sessions {
        return Err(Error::new(
            ErrorCode::GateBlocked,
            "Goal sessions changed during verification. Retrieve the report and retry.",
        ));
    }
    let mut report = collect(config, &mut registry, goal, sessions, Some(&quality_lease)).await?;
    if confirmed.len() != report.goal.acceptance.len() {
        report.blockers.push(
            "Explicit confirmation of every declared Goal acceptance criterion is required.".into(),
        );
        return Ok(report);
    }
    if !report.ready_for_confirmation {
        return Ok(report);
    }
    let selected = report.sessions.iter().filter(|session| session.binding.superseded_by.is_none()).map(|session| {
        let result = session.report.as_ref().expect("verified session");
        let proposal = session.candidates.iter().find(|candidate| Some(candidate.candidate.id) == session.verified_candidate).and_then(|candidate| candidate.proposal.as_ref()).expect("verified proposal");
        json!({"session":session.binding.session_id,"plan_digest":session.binding.plan_digest,"provider_config_digest":session.binding.provider_config_digest,"tasks":result.tasks.iter().map(|task|json!({"task":task.task.id,"worker":task.task.worker,"branch":task.branch,"commit":task.task.result_commit,"validation_run":task.task.validation_run})).collect::<Vec<_>>(),"proposal":proposal})
    }).collect::<Vec<_>>();
    let proof = json!({"confirmed_criteria":confirmed,"sessions":selected});
    registry.goals().complete(&report.goal, &expected, &proof)?;
    report.goal = registry
        .goals()
        .get(project.project_id, &report.goal.id.to_string())?;
    for criterion in &mut report.criteria {
        criterion.confirmed = true;
    }
    report.ready_for_confirmation = false;
    Ok(report)
}

async fn collect(
    config: &Config,
    registry: &mut Registry,
    goal: Goal,
    bindings: Vec<GoalSession>,
    held: Option<&File>,
) -> Result<Report> {
    let criteria = goal
        .acceptance
        .iter()
        .enumerate()
        .map(|(index, description)| Criterion {
            number: index + 1,
            description: description.clone(),
            confirmed: goal.completed_at.is_some(),
        })
        .collect();
    let inference_budget = registry.goals().budget(goal.id)?;
    let mut report = Report {
        schema_version: 1,
        goal,
        ready_for_confirmation: false,
        blockers: Vec::new(),
        criteria,
        sessions: Vec::with_capacity(bindings.len()),
        provider_attempts: inference_budget.attempts,
        validation_attempts: 0,
        inference_tokens: inference_budget.usage.total_tokens(),
        inference_usage_status: inference_budget.usage.availability(),
        inference_budget,
    };
    if bindings.is_empty() {
        report
            .blockers
            .push("Associate at least one immutable orchestration session with this Goal.".into());
    }
    for binding in bindings {
        let session = collect_session(config, registry, binding, held).await?;
        if let Some(result) = &session.report {
            report.validation_attempts += result
                .tasks
                .iter()
                .map(|task| u64::from(task.task.validation_attempts))
                .sum::<u64>();
        }
        if session.binding.superseded_by.is_none() {
            report.blockers.extend(
                session
                    .blockers
                    .iter()
                    .map(|blocker| format!("Session {}: {blocker}", session.binding.session_id)),
            );
        }
        report.sessions.push(session);
    }
    report.ready_for_confirmation = !report.completed() && report.blockers.is_empty();
    Ok(report)
}

async fn collect_session(
    config: &Config,
    registry: &mut Registry,
    binding: GoalSession,
    held: Option<&File>,
) -> Result<SessionResult> {
    let ids = registry.goals().candidate_ids(binding.session_id)?;
    let events = registry.goals().event_references(binding.session_id)?;
    let mut result = SessionResult {
        binding,
        report: None,
        candidates: Vec::new(),
        events,
        verified_candidate: None,
        blockers: Vec::new(),
    };
    let report = match session_report(config, result.binding.session_id).await {
        Ok(report) => report,
        Err(error) => {
            result.blockers.push(error.message);
            return Ok(result);
        }
    };
    if !report.plan_available
        || report.plan_digest.as_ref() != Some(&result.binding.plan_digest)
        || result.binding.provider_config_digest.is_none()
    {
        result
            .blockers
            .push("The immutable plan or provider configuration identity is unavailable.".into());
    }
    if report.tasks.is_empty() {
        result
            .blockers
            .push("No recorded task outcomes are available.".into());
    }
    for task in &report.tasks {
        let validation = task
            .task
            .validation_run
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .and_then(|id| report.runs.iter().find(|run| run.run_id == id));
        let verified = task.task.state == State::Passed
            && task.task.result_commit.is_some()
            && validation.is_some_and(|run| {
                run.session_id == result.binding.session_id.to_string()
                    && run.worker == task.task.worker
                    && Some(run.revision.as_str()) == task.task.result_commit.as_deref()
                    && [&run.build, &run.test].iter().all(|phase| {
                        phase
                            .as_ref()
                            .and_then(|value| value.get("status"))
                            .and_then(|value| value.as_str())
                            == Some("passed")
                    })
                    && evidence::required_verified(config, run.run_id).unwrap_or(false)
            });
        if !verified {
            result.blockers.push(format!(
                "Task {} has no verified passing validation for its recorded commit ({:?}).",
                task.task.id, task.task.state
            ));
        }
    }
    result.candidates = quality::inspect_candidates(
        config,
        &result.binding.manifest,
        result.binding.session_id,
        &ids,
        held,
    )
    .await?;
    result.verified_candidate = result
        .candidates
        .iter()
        .find(|inspection| {
            inspection.proposal.as_ref().is_some_and(|proposal| {
                proposal
                    .candidate
                    .provenance
                    .as_ref()
                    .is_some_and(|origin| origin.target.is_some())
                    && proposal.candidate.members.len() == report.tasks.len()
                    && report.tasks.iter().all(|task| {
                        proposal.candidate.members.iter().any(|member| {
                            member.worker == task.task.worker
                                && Some(&member.revision) == task.task.result_commit.as_ref()
                                && member.branch.as_ref() == task.branch.as_ref()
                        })
                    })
            })
        })
        .map(|candidate| candidate.candidate.id);
    if result.verified_candidate.is_none() {
        result.blockers.push("A current approved integration proposal with an explicitly recorded target and every task revision is required.".into());
    }
    result.report = Some(report);
    Ok(result)
}

fn local_project(config: &Config) -> Result<&Project> {
    config.project.as_ref().ok_or_else(|| {
        Error::new(
            ErrorCode::InvalidArguments,
            "Goal coordination requires a project-local registry.",
        )
    })
}
