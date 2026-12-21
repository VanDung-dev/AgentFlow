pub mod events;
pub(crate) mod goal_store;
pub mod goals;
mod plan;
mod store;
mod workspace;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
    time::Duration,
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::Serialize;
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    config::Config,
    discovery::{host, storage},
    error::{Error, ErrorCode, Result},
    execution::{
        self, Phase, RunRequest,
        registry::{self, Registry},
        snapshot,
    },
    provider::{self, Job, Provider, Selection, cancelled},
    worktree::WorkspaceState,
};

use self::{
    plan::{Plan, Task},
    store::{Store, Update},
};

pub use store::{SessionStatus, State, TaskStatus};

pub fn status(config: &Config, session: Uuid) -> Result<SessionStatus> {
    Store::open(config, session)?.report()
}

#[derive(Serialize)]
pub struct CancelReport {
    pub schema_version: u32,
    pub session_id: Uuid,
    pub cancellation_requests: usize,
}

pub fn cancel(config: &Config, session: Uuid, task: Option<&str>) -> Result<CancelReport> {
    let count = Store::open(config, session)?.request_cancel(task)?;
    Ok(CancelReport {
        schema_version: 1,
        session_id: session,
        cancellation_requests: count,
    })
}

pub(crate) fn reconcile_interrupted(
    config: &Config,
    session: Uuid,
    apply: bool,
) -> Result<Vec<String>> {
    Store::open(config, session)?.reconcile_interrupted(apply)
}

pub async fn run(
    config: &Config,
    plan_file: &Path,
    manifest: &Path,
    remote_authorized: bool,
    supervised: bool,
) -> Result<SessionStatus> {
    run_with_goal(
        config,
        plan_file,
        manifest,
        remote_authorized,
        supervised,
        None,
    )
    .await
}

pub async fn run_with_goal(
    config: &Config,
    plan_file: &Path,
    manifest: &Path,
    remote_authorized: bool,
    supervised: bool,
    goal: Option<goals::BindingRequest<'_>>,
) -> Result<SessionStatus> {
    if !remote_authorized {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Use --allow-remote-inference to authorize sending the task and accessible source to the selected provider.",
        ));
    }
    let (plan, plan_snapshot) = Plan::load(plan_file)?;
    let session = snapshot::read_session(manifest)?;
    crate::project::validate_session(config, &session)?;
    let goal = goal
        .map(|request| {
            config
                .project
                .as_ref()
                .map(|project| (project.project_id, request))
                .ok_or_else(|| plan::invalid("Goal binding requires project-local state."))
        })
        .transpose()?;
    if plan.tasks.iter().any(|task| {
        !session.worktrees.iter().any(|worker| {
            worker.worker_id == task.worker && worker.state == WorkspaceState::Created
        })
    }) {
        return Err(plan::invalid(
            "Every task must have a created worktree in the supplied manifest.",
        ));
    }
    let state = registry::state_path(config.execution.state_dir.as_deref())?;
    if (config.project.is_none() && state.starts_with(&session.repository))
        || state.starts_with(&session.git_common_dir)
        || session
            .worktrees
            .iter()
            .any(|worktree| state.starts_with(&worktree.path))
    {
        return Err(plan::invalid(
            "Orchestration state must be outside the repository and worker worktrees.",
        ));
    }
    let registry = Registry::open(Some(&state), true)?;
    let _domain = registry.host_domain().await?;
    let lease = registry.orchestration_lease(session.session_id)?;
    let mut store = Store::new(registry, session.session_id);
    let settings = &config.providers;
    let encoded = match settings.selected {
        Selection::Codex => serde_json::to_vec(&plan),
        Selection::Anthropic => serde_json::to_vec(&(
            &plan,
            &settings.anthropic_model,
            &settings.anthropic_key_file,
        )),
        Selection::Ollama => serde_json::to_vec(&(
            &plan,
            &settings.ollama_model,
            settings.ollama_port.unwrap_or(11434),
        )),
    }
    .map_err(|_| plan::invalid("Could not encode the task plan."))?;
    let provider_config = match settings.selected {
        Selection::Codex => {
            serde_json::to_vec(&(settings.selected.name(), &settings.codex_auth_file))
        }
        Selection::Anthropic => serde_json::to_vec(&(
            settings.selected.name(),
            &settings.anthropic_model,
            &settings.anthropic_key_file,
        )),
        Selection::Ollama => serde_json::to_vec(&(
            settings.selected.name(),
            &settings.ollama_model,
            settings.ollama_port.unwrap_or(11434),
        )),
    }
    .map_err(|_| plan::invalid("Could not encode the provider configuration identity."))?;
    store.initialize(
        &session.manifest,
        &plan,
        &snapshot::sha256(&encoded),
        settings.selected.name(),
        Some(&snapshot::sha256(&provider_config)),
        goal,
    )?;
    if let Some(project) = &config.project {
        crate::evidence::save_plan(project, session.session_id, plan_snapshot.as_bytes())?;
    }
    store.reconcile_interrupted(true)?;
    if store
        .report()?
        .tasks
        .iter()
        .all(|task| task.state.terminal())
    {
        return store.report();
    }
    if supervised {
        let allocation = crate::resources::Reservation::new(config, 50);
        let impossible = config
            .resources
            .cpu_budget_millis
            .is_some_and(|cap| u64::from(cap) < allocation.cpu_millis)
            || config
                .resources
                .memory_budget_mib
                .is_some_and(|cap| u64::from(cap) * 1024 * 1024 < allocation.memory_bytes)
            || config
                .storage
                .docker_budget_gb
                .is_some_and(|cap| u64::from(cap) * 1_000_000_000 < allocation.storage_bytes);
        if impossible {
            store.session_action("configured_budget_insufficient","The configured capacity ceiling is smaller than one managed validation reservation. Adjust the explicit policy before resuming.")?;
            return store.report();
        }
    }
    let credential = match settings.selected {
        Selection::Codex => &settings.codex_auth_file,
        Selection::Anthropic => &settings.anthropic_key_file,
        Selection::Ollama => &None,
    };
    if let Some(path) = credential
        && let Ok(path) = path.canonicalize()
        && (path.starts_with(&session.repository)
            || config
                .project
                .as_ref()
                .is_some_and(|project| path.starts_with(&project.state_root))
            || session
                .worktrees
                .iter()
                .any(|worker| path.starts_with(&worker.path)))
    {
        store.session_action(
            "unsafe_provider_credential",
            "The provider authentication file must be outside all source workspaces.",
        )?;
        return Err(plan::invalid(
            "The provider authentication file must be outside all source workspaces.",
        ));
    }
    if let Err(error) = execution::check_environment(config, &plan.validation.base_image).await {
        store.session_action("validation_environment_unavailable", &error.message)?;
        return Err(error);
    }
    let provider = match provider::connect(config).await {
        Ok(provider) => provider,
        Err(error) => {
            store.session_action("provider_unavailable", &error.message)?;
            return Err(error);
        }
    };
    let controller = Controller {
        provider: provider.as_ref(),
        config,
        plan: &plan,
        manifest: &session.manifest,
        session: session.session_id,
        lease: &lease,
        workspace: &session.repository,
        supervised,
    };
    controller.coordinate(&mut store).await
}

struct Controller<'a> {
    provider: &'a dyn Provider,
    config: &'a Config,
    plan: &'a Plan,
    manifest: &'a Path,
    session: Uuid,
    lease: &'a File,
    workspace: &'a Path,
    supervised: bool,
}

#[derive(Clone, Copy)]
enum Progress {
    Advanced,
    Capacity,
    ActionRequired,
}

impl Controller<'_> {
    async fn coordinate(&self, store: &mut Store) -> Result<SessionStatus> {
        let mut jobs = FuturesUnordered::new();
        let (shutdown, shutdown_requested) = watch::channel(false);
        let result = async {
        let mut running = BTreeSet::new();
        let mut deferred = BTreeSet::new();
        let mut action_required = BTreeSet::new();
        let mut interrupted = false;
        let bound = self.config.agents.max_workers + self.config.resources.max_workloads;
        loop {
            let states = store.tasks()?;
            let mut finalized = false;
            let mut eligible = self.plan.tasks.iter().collect::<Vec<_>>();
            eligible.sort_by_key(|task| (std::cmp::Reverse(task.priority), &task.id));
            for task in eligible {
                let record = &states[&task.id];
                if record.state.terminal() || running.contains(task.id.as_str()) {
                    continue;
                }
                if record.cancel_requested {
                    store.transition(&task.id, State::Cancelled, Update::default())?;
                    finalized = true;
                    continue;
                }
                if matches!(record.state, State::Created | State::Queued)
                    && task.depends_on.iter().any(|id| {
                        let state = states[id].state;
                        state.terminal() && state != State::Passed
                    })
                {
                    store.transition(
                        &task.id,
                        State::Blocked,
                        Update {
                            detail: Some("A prerequisite did not pass managed validation."),
                            ..Update::default()
                        },
                    )?;
                    finalized = true;
                    continue;
                }
                if !ready(task, &states)
                    || deferred.contains(task.id.as_str())
                    || action_required.contains(task.id.as_str())
                    || running.len() as u32 >= bound
                {
                    continue;
                }
                if record.state == State::Created {
                    store.transition(&task.id, State::Queued, Update::default())?;
                }
                running.insert(task.id.as_str());
                jobs.push(self.task(task, shutdown_requested.clone()));
            }
            if jobs.is_empty() {
                if finalized {
                    continue;
                }
                let report=store.report()?;
                if !self.supervised || deferred.is_empty() || !action_required.is_empty() || report.tasks.iter().all(|task|task.state.terminal()) {return Ok(report);}
                let period=Duration::from_secs(self.config.resources.monitor_interval_seconds);
                tokio::select! {
                    biased;
                    signal=tokio::signal::ctrl_c(), if !interrupted=>{
                        signal.map_err(|_|Error::new(ErrorCode::Io,"Could not install the orchestration interrupt handler."))?;
                        store.request_cancel(None)?;let _=shutdown.send(true);interrupted=true;
                    }
                    sampled=async {tokio::time::sleep(period).await;execution::observe_idle(self.config,self.workspace).await}=>{
                        if let Err(error)=sampled && error.code!=ErrorCode::ResourceDeferred {
                            store.session_action("resource_observation_unavailable",&error.message)?;
                            return store.report();
                        }
                    }
                }
                deferred.clear();continue;
            }
            let completed = tokio::select! {
                biased;
                signal = tokio::signal::ctrl_c(), if !interrupted => {
                    if signal.is_err() {
                        return Err(Error::new(ErrorCode::Io, "Could not install the orchestration interrupt handler."));
                    }
                    store.request_cancel(None)?;
                    let _ = shutdown.send(true);
                    interrupted = true;
                    continue;
                }
                completed = jobs.next() => completed.expect("active task future"),
            };
            let (task, result) = completed;
            running.remove(task);
            match result?{Progress::Advanced=>deferred.clear(),Progress::Capacity=>{deferred.insert(task);},Progress::ActionRequired=>{action_required.insert(task);}}
        }
        }.await;
        if result.is_err() {
            // Keep driving the child futures so their provider groups and owned
            // Docker resources can reach their normal cancellation cleanup.
            let _ = shutdown.send(true);
            while jobs.next().await.is_some() {}
        }
        result
    }

    async fn task<'a>(
        &'a self,
        task: &'a Task,
        shutdown: watch::Receiver<bool>,
    ) -> (&'a str, Result<Progress>) {
        let run = async {
            let mut store = Store::open(self.config, self.session)?;
            let (signal, cancel) = watch::channel(false);
            let mut cancellation_store = Store::open(self.config, self.session)?;
            let result = {
                let worker = self.perform(&mut store, task, cancel);
                tokio::pin!(worker);
                tokio::select! {
                    biased;
                    () = cancelled(shutdown) => {
                        let _ = signal.send(true);
                        worker.await
                    }
                    cancelled = wait_for_cancel(&mut cancellation_store, &task.id) => {
                        let _ = signal.send(true);
                        let result = worker.await;
                        cancelled.and(result)
                    }
                    result = &mut worker => result,
                }
            };
            match result {
                Ok(progress) => Ok(progress),
                Err(error) => self.finish_error(&mut store, task, &error),
            }
        }
        .await;
        (&task.id, run)
    }

    fn finish_error(&self, store: &mut Store, task: &Task, error: &Error) -> Result<Progress> {
        let status = store.load(&task.id)?;
        if error.code == ErrorCode::ResourceDeferred {
            store.defer(&task.id, &error.message, None)?;
            return Ok(Progress::Capacity);
        }
        if error.code == ErrorCode::Registry || error.code == ErrorCode::InvalidTransition {
            return Err(Error::new(error.code, error.message.clone()));
        }
        let action = match error.code {
            ErrorCode::ProviderUnavailable => Some("provider_unavailable"),
            ErrorCode::DockerUnavailable | ErrorCode::DockerFailed => {
                Some("validation_environment_unavailable")
            }
            ErrorCode::ScopeViolation => Some("worker_scope_violation"),
            ErrorCode::UnsafeResource => Some("unverified_resource"),
            ErrorCode::InvalidWorkspace
            | ErrorCode::InvalidConfig
            | ErrorCode::InvalidPlan
            | ErrorCode::DirtyRepository
            | ErrorCode::GitUnavailable
            | ErrorCode::GitFailed => Some("task_environment_unavailable"),
            _ => None,
        };
        if self.supervised
            && matches!(status.state, State::Queued | State::Waiting)
            && let Some(code) = action
        {
            store.action_required(&task.id, code, &error.message)?;
            return Ok(Progress::ActionRequired);
        }
        let next = if error.code == ErrorCode::Cancelled {
            State::Cancelled
        } else if status.state == State::Running
            && matches!(error.code, ErrorCode::Timeout | ErrorCode::ProviderFailed)
            && status.attempts < self.config.agents.max_attempts
        {
            State::Crashed
        } else {
            State::Failed
        };
        store.transition(
            &task.id,
            next,
            Update {
                detail: Some(&error.message),
                action_required: action,
                ..Update::default()
            },
        )?;
        Ok(Progress::Advanced)
    }

    async fn perform(
        &self,
        store: &mut Store,
        task: &Task,
        cancel: watch::Receiver<bool>,
    ) -> Result<Progress> {
        let mut record = store.load(&task.id)?;
        if *cancel.borrow() || record.cancel_requested {
            return Err(cancel_error());
        }
        let source =
            snapshot::inspect(self.manifest, &task.worker, self.config.git_timeout()).await?;
        crate::project::validate_session(self.config, &source.session)?;
        if matches!(record.state, State::Crashed | State::Recovering) {
            if record.state == State::Crashed {
                store.transition(&task.id, State::Recovering, Update::default())?;
            }
            let resumable = record
                .result_commit
                .as_deref()
                .or(record.source_commit.as_deref())
                == Some(&source.revision);
            let next = if !resumable {
                State::Failed
            } else if record.result_commit.is_some() {
                State::Waiting
            } else if record.attempts < self.config.agents.max_attempts {
                State::Queued
            } else {
                State::Failed
            };
            store.transition(&task.id, next, Update {
                detail: (next == State::Failed).then_some("Recovery boundary or attempt limit could not be verified. Workspace preserved."),
                ..Update::default()
            })?;
            if next == State::Failed {
                return Ok(Progress::Advanced);
            }
            record = store.load(&task.id)?;
        }
        let revision = if record.state == State::Queued {
            let dependencies = store.tasks()?;
            for required in &task.requires_source {
                let Some(commit) = dependencies[required].result_commit.as_deref() else {
                    store.action_required(
                        &task.id,
                        "prerequisite_revision_unavailable",
                        "A prerequisite result revision is unavailable.",
                    )?;
                    return Ok(Progress::ActionRequired);
                };
                if !workspace::includes(&source, commit, self.config).await? {
                    store.action_required(&task.id,"source_prerequisite_missing","The assigned worker revision does not contain a required prerequisite commit.")?;
                    return Ok(Progress::ActionRequired);
                }
            }
            let packet = packet(self, task, &source, &dependencies)?;
            if !provider_admission(self.config, &source.workspace).await? || *cancel.borrow() {
                return if *cancel.borrow() {
                    Err(cancel_error())
                } else {
                    store.defer(
                        &task.id,
                        "Provider admission deferred by host resource policy.",
                        None,
                    )?;
                    Ok(Progress::Capacity)
                };
            }
            if !store.claim(task, self.config, &source.revision)? {
                store.defer(
                    &task.id,
                    "Provider admission deferred by the active worker limit.",
                    None,
                )?;
                return Ok(Progress::Capacity);
            }
            let view = workspace::View::create(&source, self.config).await?;
            let proposal = self
                .provider
                .execute(
                    Job {
                        view: &view.root,
                        packet: &packet,
                        policy: self.config,
                        lease: self.lease,
                    },
                    cancel.clone(),
                )
                .await?;
            if *cancel.borrow() || store.cancellation(&task.id)? {
                return Err(cancel_error());
            }
            store.transition(
                &task.id,
                State::Applying,
                Update {
                    thread: Some(&proposal.thread),
                    ..Update::default()
                },
            )?;
            let revision =
                workspace::apply(self.config, self.manifest, &source, task, proposal.edits).await?;
            store.transition(
                &task.id,
                State::Waiting,
                Update {
                    revision: Some(&revision),
                    detail: Some("Awaiting managed validation admission."),
                    ..Update::default()
                },
            )?;
            revision
        } else if record.state == State::Waiting {
            if record.result_commit.as_ref() != Some(&source.revision) {
                return Err(Error::new(
                    ErrorCode::InvalidWorkspace,
                    "Worker HEAD changed since the provider result was recorded.",
                ));
            }
            source.revision
        } else {
            return Err(Error::new(
                ErrorCode::InvalidTransition,
                "Task is outside an executable lifecycle state.",
            ));
        };
        if *cancel.borrow() || store.cancellation(&task.id)? {
            return Err(cancel_error());
        }
        if store.load(&task.id)?.validation_attempts >= self.config.agents.max_attempts {
            return Err(Error::new(
                ErrorCode::InvalidWorkspace,
                "Managed validation attempt limit exhausted.",
            ));
        }
        let stage = |phase| {
            let mut connection = Store::open(self.config, self.session)?;
            connection.transition(
                &task.id,
                match phase {
                    Phase::Build => State::Building,
                    Phase::Test => State::Testing,
                },
                Update::default(),
            )
        };
        let report = execution::run_controlled(
            self.config,
            RunRequest {
                manifest: self.manifest,
                worker: &task.worker,
                base_image: &self.plan.validation.base_image,
                build_script: &self.plan.validation.build_script,
                test_script: &self.plan.validation.test_script,
                priority: task.priority,
                expected_revision: Some(&revision),
                task: Some(&task.id),
                attempt: Some(store.load(&task.id)?.validation_attempts.saturating_add(1)),
            },
            cancelled(cancel.clone()),
            &stage,
        )
        .await?;
        let cancelled = *cancel.borrow()
            || report
                .failure
                .as_ref()
                .is_some_and(|error| error.code == ErrorCode::Cancelled);
        let pressure = report
            .failure
            .as_ref()
            .is_some_and(|error| error.code == ErrorCode::ResourcePressure);
        let current = store.load(&task.id)?;
        if !cancelled && pressure && current.validation_attempts < self.config.agents.max_attempts {
            let detail = "Resource protection stopped validation. The committed revision can be revalidated.";
            if current.state == State::Waiting {
                store.defer(&task.id, detail, Some(&report.run_id))?;
            } else {
                store.transition(
                    &task.id,
                    State::Waiting,
                    Update {
                        validation_run: Some(&report.run_id),
                        detail: Some(detail),
                        ..Update::default()
                    },
                )?;
            }
            return Ok(Progress::Capacity);
        }
        let (next, detail) = if cancelled {
            (State::Cancelled, "Managed validation was cancelled.")
        } else if report.exit_code() == 0 && report.source_commit == revision {
            (
                State::Passed,
                "Managed build and tests passed for the recorded source.",
            )
        } else {
            (
                State::Failed,
                "Managed validation failed or was stopped. Inspect the recorded execution run.",
            )
        };
        store.transition(
            &task.id,
            next,
            Update {
                validation_run: Some(&report.run_id),
                detail: Some(detail),
                ..Update::default()
            },
        )?;
        Ok(Progress::Advanced)
    }
}

fn ready(task: &Task, states: &BTreeMap<String, TaskStatus>) -> bool {
    task.depends_on
        .iter()
        .all(|id| states[id].state == State::Passed)
}

async fn wait_for_cancel(store: &mut Store, task: &str) -> Result<()> {
    loop {
        if store.cancellation(task)? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn provider_admission(config: &Config, workspace: &Path) -> Result<bool> {
    if !execution::provider_admission_allowed(config)? {
        return Ok(false);
    }
    let host = host::discover().await;
    let memory = host
        .memory
        .available_bytes
        .as_value()
        .or_else(|| host.memory.reclaimable_estimate_bytes.as_value());
    let total = host.memory.total_bytes.as_value();
    let memory_ok = memory.zip(total).is_some_and(|(headroom, total)| {
        *headroom
            >= (*total / 100 * u64::from(config.resources.memory_soft_percent))
                .max(512 * 1024 * 1024)
    });
    let cpu_ok = host
        .cpu
        .utilization_percent
        .as_value()
        .is_some_and(|usage| *usage < f64::from(config.resources.cpu_soft_percent));
    let temporary = config
        .project
        .as_ref()
        .map_or_else(std::env::temp_dir, crate::project::Project::temporary_root);
    let disk_ok = [workspace, temporary.as_path()].into_iter().all(|path| {
        storage::fs_measurement(path).is_some_and(|disk| {
            disk.available_bytes > u64::from(config.storage.minimum_free_space_gb) * 1_000_000_000
                && disk.used_percent < f64::from(config.storage.soft_limit_percent)
        })
    });
    Ok(memory_ok && cpu_ok && disk_ok)
}

fn packet(
    controller: &Controller<'_>,
    task: &Task,
    source: &snapshot::Source,
    deps: &BTreeMap<String, TaskStatus>,
) -> Result<Vec<u8>> {
    let dependencies: BTreeMap<_, _> = task
        .depends_on
        .iter()
        .map(|id| (id, &deps[id].result_commit))
        .collect();
    if controller.config.providers.selected != Selection::Codex {
        return serde_json::to_vec(&serde_json::json!({
            "task": task, "worker_revision": source.revision, "dependency_commits": dependencies,
        }))
        .map_err(|_| plan::invalid("Could not encode the provider task packet."));
    }
    let packet = serde_json::json!({
        "task": task, "base_commit": source.session.base_commit,
        "worker_revision": source.revision, "assigned_branch": source.branch,
        "assigned_worktree": source.workspace, "dependency_commits": dependencies,
        "validation": controller.plan.validation, "limits": controller.config.execution,
        "provider_process_cpu_seconds": controller.config.agents.process_cpu_seconds,
        "provider_timeout_seconds": controller.config.agents.timeout_seconds,
    });
    let prompt = "Implement the assigned local software task using the current directory as the read-only source view. Return only the requested JSON schema. Each edit is a relative path within the task scope and its complete replacement UTF-8 content, or null to delete an existing file. Keep changes scoped to allowed paths. AgentFlow applies edits and commits in the assigned worker worktree, runs the supplied validation in restricted Docker, and records actual evidence. Do not attempt builds, tests, credential access, remote actions, Git integration, or agent delegation in this provider session.\n\n";
    let mut input = prompt.as_bytes().to_vec();
    serde_json::to_writer(&mut input, &packet)
        .map_err(|_| plan::invalid("Could not encode the provider task packet."))?;
    Ok(input)
}

fn cancel_error() -> Error {
    Error::new(ErrorCode::Cancelled, "Task cancellation requested.")
}
