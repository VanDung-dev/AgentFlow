use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    evidence::{Reference, RunEvidence, atomic_file, inspect, redact, verify_file},
    foundation::digest::sha256,
    runtime::database::Registry,
};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use uuid::Uuid;
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::Io, message)
}

#[derive(Serialize)]
pub struct TaskReport {
    pub session_id: Uuid,
    pub goal_id: Option<String>,
    pub provenance: Option<crate::git::Provenance>,
    pub task: super::TaskStatus,
    pub branch: Option<String>,
    pub acceptance: Option<Vec<String>>,
    pub runs: Vec<Uuid>,
    pub changed_paths: Option<Vec<String>>,
    pub changes_base_commit: Option<String>,
    pub changes_patch: Option<PathBuf>,
    pub patch_sha256: Option<String>,
    pub patch_redacted: bool,
    pub changes_unavailable: Option<String>,
}

#[derive(Serialize)]
pub struct SessionReport {
    pub schema_version: u32,
    pub state_root: PathBuf,
    pub session_id: Uuid,
    pub goal_id: Option<String>,
    pub provenance: Option<crate::git::Provenance>,
    pub plan_digest: Option<String>,
    pub provider: Option<String>,
    pub provider_config_digest: Option<String>,
    pub concurrency: Option<super::ConcurrencyStatus>,
    pub inference: Option<crate::runtime::tasks::inference::BudgetReport>,
    pub manifest: PathBuf,
    pub plan_available: bool,
    pub tasks: Vec<TaskReport>,
    pub runs: Vec<RunEvidence>,
    pub markdown: String,
    pub report_json: Option<PathBuf>,
    pub report_markdown: Option<PathBuf>,
}

pub async fn session_report(config: &Config, session: Uuid) -> Result<SessionReport> {
    use std::fmt::Write as _;
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let root = crate::runtime::database::state_path(config.execution.state_dir.as_deref())?;
    let id = session.to_string();
    let crate::runtime::evidence_catalog::SessionRecord {
        manifest,
        binding,
        plan,
    } = registry.evidence_catalog().session(session)?;
    let manifest = manifest
        .or_else(|| {
            config.project.as_ref().map(|project| {
                project
                    .worktree_root()
                    .join(format!("session-{}", session.simple()))
                    .join("session.json")
            })
        })
        .ok_or_else(|| invalid("Session manifest is unavailable."))?;
    let ownership = crate::worktree::read_session(&manifest, Some(config))?;
    if ownership.session_id != session {
        return Err(invalid(
            "Session report manifest does not match its registry identity.",
        ));
    }
    let plan = plan.and_then(
        |crate::runtime::evidence_catalog::PlanReference { path, digest, size }| {
            if Path::new(&path) != PathBuf::from("sessions").join(&id).join("plan.toml") {
                return None;
            }
            let reference = Reference {
                kind: "plan".into(),
                relative_path: Some(path.into()),
                sha256: Some(digest),
                size: Some(u64::from(size)),
                format: "application/toml".into(),
                status: "available".into(),
                detail: None,
                required: true,
                pinned: true,
            };
            verify_file(&root, &reference).ok().and_then(|bytes| {
                toml::from_str::<toml::Value>(std::str::from_utf8(&bytes).ok()?).ok()
            })
        },
    );
    let ids = registry.evidence_catalog().session_runs(session)?;
    let runs = ids
        .into_iter()
        .map(|id| {
            inspect(
                &mut registry,
                config,
                Uuid::parse_str(&id).map_err(|_| invalid("Invalid run ID."))?,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let mut tasks = Vec::new();
    let mut patches = Vec::new();
    let goal_id = binding.as_ref().and_then(|binding| binding.goal_id.clone());
    let mut concurrency = None;
    let mut inference = None;
    if binding.is_some() {
        let status = super::status(config, session)?;
        concurrency = status.concurrency;
        inference = Some(status.inference);
        for task in status.tasks {
            let branch = ownership
                .worktrees
                .iter()
                .find(|worker| worker.worker_id == task.worker)
                .map(|worker| worker.branch.clone());
            let acceptance = plan
                .as_ref()
                .and_then(|plan| {
                    plan.get("tasks")?
                        .as_array()?
                        .iter()
                        .find(|entry| {
                            entry.get("id").and_then(toml::Value::as_str) == Some(&task.id)
                        })?
                        .get("acceptance")?
                        .as_array()
                })
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                });
            let task_runs = runs
                .iter()
                .filter(|run| {
                    run.task.as_ref() == Some(&task.id)
                        || task.validation_run.as_deref() == Some(&run.run_id.to_string())
                })
                .map(|run| run.run_id)
                .collect();
            let mut task_report = TaskReport {
                session_id: session,
                goal_id: goal_id.clone(),
                provenance: ownership.provenance.clone(),
                task,
                branch,
                acceptance,
                runs: task_runs,
                changed_paths: None,
                changes_base_commit: None,
                changes_patch: None,
                patch_sha256: None,
                patch_redacted: false,
                changes_unavailable: None,
            };
            let base = task_report
                .task
                .provider_attempts
                .first()
                .map(|attempt| attempt.source_commit.as_str())
                .or(task_report.task.source_commit.as_deref());
            if let (Some(base), Some(revision)) = (base, &task_report.task.result_commit) {
                let valid = |id: &str| {
                    matches!(id.len(), 40 | 64)
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                };
                if valid(base) && valid(revision) {
                    task_report.changes_base_commit = Some(base.to_owned());
                    let git = crate::git::Git::new(&ownership.repository, config.git_timeout())?;
                    match git.changed_paths(base, revision).await {
                        Ok(paths) => {
                            task_report.changed_paths = Some(paths);
                            if config.project.is_some() && safe_task_id(&task_report.task.id) {
                                match git
                                    .run(
                                        &[
                                            "diff",
                                            "--no-ext-diff",
                                            "--no-textconv",
                                            "--binary",
                                            base,
                                            revision,
                                            "--",
                                        ],
                                        "task change report",
                                    )
                                    .await
                                {
                                    Ok(raw) => {
                                        let text = redact(&config.evidence, &raw).into_bytes();
                                        let relative = PathBuf::from("sessions")
                                            .join(&id)
                                            .join("tasks")
                                            .join(&task_report.task.id)
                                            .join("changes.patch");
                                        task_report.patch_redacted = text != raw;
                                        task_report.patch_sha256 = Some(sha256(&text));
                                        task_report.changes_patch = Some(relative.clone());
                                        patches.push((relative, text));
                                    }
                                    Err(error) => {
                                        task_report.changes_unavailable = Some(error.message)
                                    }
                                }
                            }
                        }
                        Err(error) => task_report.changes_unavailable = Some(error.message),
                    }
                } else {
                    task_report.changes_unavailable = Some("Task revisions are invalid.".into());
                }
            } else {
                task_report.changes_unavailable = Some("Task has no committed result yet.".into());
            }
            tasks.push(task_report);
        }
    }
    let mut markdown = format!(
        "# Session {session}\n\nProject state `{}`\n\nManifest `{}`\n\n",
        root.display(),
        ownership.manifest.display()
    );
    if let Some(goal) = &goal_id {
        writeln!(markdown, "Goal `{goal}`\n").expect("string write");
    }
    if let Some(limits) = &concurrency {
        writeln!(markdown, "Provider turns: {} active, {} effective, {} requested, {} configured. Docker workloads: {} active, {} effective, {} configured. Admission: {}.\n",
            limits.active_provider_turns, limits.effective_max_workers, limits.requested_max_workers, limits.configured_max_workers,
            limits.active_docker_workloads, limits.effective_docker_workloads, limits.configured_max_workloads, limits.reason).expect("string write");
    }
    if let Some(budget) = &inference {
        writeln!(markdown, "Inference: {:?} total tokens ({}); {} provider attempts, remaining accounted total {:?}, output {:?}.\n",
            budget.usage.total_tokens(), budget.usage.availability(), budget.attempts, budget.remaining_total_tokens, budget.remaining_output_tokens).expect("string write");
    }
    if let Some(origin) = &ownership.provenance {
        writeln!(
            markdown,
            "Source branch `{}` at `{}`. Target {}.\n",
            origin.source_branch.as_deref().unwrap_or("detached HEAD"),
            origin.pinned_base,
            origin.target.as_ref().map_or_else(
                || "unset".into(),
                |target| format!("`{}` at `{}`", target.branch, target.revision)
            )
        )
        .expect("string write");
    }
    for task in &tasks {
        writeln!(markdown,"## {}\n\nState {:?}. Attempts {}. Validation attempts {}.\n\nBranch `{}`. Commit `{}`.\n\n{}\n",task.task.id,task.task.state,task.task.attempts,task.task.validation_attempts,task.branch.as_deref().unwrap_or("unavailable"),task.task.result_commit.as_deref().unwrap_or("unavailable"),task.task.detail.as_deref().unwrap_or("")).expect("string write");
        if let Some(acceptance) = &task.acceptance {
            for item in acceptance {
                writeln!(markdown, "- Acceptance: {item}").expect("string write");
            }
        }
        for attempt in &task.task.provider_attempts {
            writeln!(
                markdown,
                "- Provider attempt {} ({}) from `{}` to `{}`{}",
                attempt.attempt,
                attempt.status,
                attempt.source_commit,
                attempt.result_commit.as_deref().unwrap_or("unavailable"),
                attempt
                    .repair_run
                    .as_ref()
                    .map_or_else(String::new, |run| format!(" after failed run `{run}`"))
            )
            .expect("string write");
        }
        if let Some(paths) = &task.changed_paths {
            for path in paths {
                writeln!(markdown, "- Changed `{path}`").expect("string write");
            }
        }
        if let Some(path) = &task.changes_patch {
            writeln!(
                markdown,
                "- Patch `{}`{}",
                path.display(),
                if task.patch_redacted {
                    " (redacted for reporting)"
                } else {
                    ""
                }
            )
            .expect("string write");
        }
    }
    for run in &runs {
        writeln!(
            markdown,
            "\n## Run {}\n\nWorker `{}`. Revision `{}`. State {}.\n",
            run.run_id, run.worker, run.revision, run.state
        )
        .expect("string write");
        for (phase, evidence) in [("Build", &run.build), ("Test", &run.test)] {
            writeln!(
                markdown,
                "- {phase}: {} (exit {})",
                evidence
                    .as_ref()
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("unavailable"),
                evidence
                    .as_ref()
                    .and_then(|value| value.get("exit_code"))
                    .and_then(Value::as_i64)
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unavailable".into())
            )
            .expect("string write");
        }
        for reference in &run.files {
            writeln!(
                markdown,
                "- {}: {} {}",
                reference.kind,
                reference.status,
                reference
                    .relative_path
                    .as_ref()
                    .map(|path| format!("`{}`", path.display()))
                    .unwrap_or_default()
            )
            .expect("string write");
        }
        for summary in &run.test_summaries {
            writeln!(
                markdown,
                "- Test cases in {}: {} total, {} passed, {} failed, {} skipped, {} errors",
                summary.reference,
                summary.total,
                summary.passed,
                summary.failed,
                summary.skipped,
                summary.errors
            )
            .expect("string write");
        }
    }
    let directory = PathBuf::from("sessions").join(&id);
    let mut report = SessionReport {
        schema_version: 1,
        state_root: root,
        session_id: session,
        goal_id,
        provenance: ownership.provenance,
        plan_digest: binding.as_ref().map(|binding| binding.plan_digest.clone()),
        provider: binding.as_ref().map(|binding| binding.provider.clone()),
        concurrency,
        inference,
        provider_config_digest: binding.and_then(|binding| binding.provider_config_digest),
        manifest: ownership.manifest,
        plan_available: plan.is_some(),
        tasks,
        runs,
        markdown,
        report_json: None,
        report_markdown: None,
    };
    if config.project.is_some() {
        report.report_json = Some(directory.join("report.json"));
        report.report_markdown = Some(directory.join("report.md"));
        for (path, bytes) in patches {
            atomic_file(&report.state_root, &path, &bytes, true)?;
        }
        for task in &report.tasks {
            if !safe_task_id(&task.task.id) {
                return Err(invalid("Invalid task identity for report publication."));
            }
            atomic_file(
                &report.state_root,
                &directory
                    .join("tasks")
                    .join(&task.task.id)
                    .join("result.json"),
                &serde_json::to_vec_pretty(task)
                    .map_err(|_| invalid("Could not encode task report."))?,
                true,
            )?;
            for run in report
                .runs
                .iter()
                .filter(|run| task.runs.contains(&run.run_id))
            {
                atomic_file(
                    &report.state_root,
                    &directory
                        .join("tasks")
                        .join(&task.task.id)
                        .join("attempts")
                        .join(run.run_id.to_string())
                        .join("result.json"),
                    &serde_json::to_vec_pretty(run)
                        .map_err(|_| invalid("Could not encode validation attempt report."))?,
                    true,
                )?;
            }
        }
        atomic_file(
            &report.state_root,
            report.report_json.as_deref().expect("report path"),
            &serde_json::to_vec_pretty(&report)
                .map_err(|_| invalid("Could not encode session report."))?,
            true,
        )?;
        atomic_file(
            &report.state_root,
            report.report_markdown.as_deref().expect("report path"),
            report.markdown.as_bytes(),
            true,
        )?;
    }
    Ok(report)
}

fn safe_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
