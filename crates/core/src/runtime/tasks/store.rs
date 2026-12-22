use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    runtime::event_journal::{self as journal, Kind, Severity, Subject},
};

use super::{
    attempt_store,
    concurrency::{self, ConcurrencyStatus},
    inference::{self, BudgetReport, Decision, Scope},
    plan::{Plan, Task},
    repair_model::{Attempt, Limits, Request},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Created,
    Queued,
    Running,
    Applying,
    Waiting,
    Building,
    Testing,
    AwaitingRepair,
    Passed,
    Failed,
    Cancelled,
    Crashed,
    Recovering,
    Blocked,
}

impl State {
    pub(crate) fn in_flight(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Applying | Self::Building | Self::Testing
        )
    }

    fn key(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Applying => "applying",
            Self::Waiting => "waiting",
            Self::Building => "building",
            Self::Testing => "testing",
            Self::AwaitingRepair => "awaiting_repair",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Crashed => "crashed",
            Self::Recovering => "recovering",
            Self::Blocked => "blocked",
        }
    }

    fn permits(self, next: Self) -> bool {
        use State::*;
        matches!(
            (self, next),
            (Created, Queued | Cancelled | Blocked)
                | (Queued, Running | Cancelled | Blocked | Failed)
                | (Running, Applying | Failed | Crashed | Cancelled)
                | (Applying, Waiting | Failed | Crashed | Cancelled)
                | (Waiting, Building | Failed | Cancelled)
                | (
                    Building,
                    Testing | Failed | Crashed | Waiting | Cancelled | AwaitingRepair
                )
                | (
                    Testing,
                    Passed | Failed | Crashed | Waiting | Cancelled | AwaitingRepair
                )
                | (AwaitingRepair, Running | Failed | Cancelled)
                | (Crashed, Recovering | Failed | Cancelled)
                | (
                    Recovering,
                    Queued | Waiting | AwaitingRepair | Failed | Cancelled
                )
        )
    }

    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Passed | Self::Failed | Self::Cancelled | Self::Blocked
        )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskStatus {
    pub id: String,
    pub worker: String,
    pub state: State,
    pub attempts: u32,
    pub validation_attempts: u32,
    pub priority: u8,
    pub cancel_requested: bool,
    pub source_commit: Option<String>,
    pub result_commit: Option<String>,
    pub provider_thread: Option<String>,
    pub validation_run: Option<String>,
    pub detail: Option<String>,
    pub provider_attempts: Vec<Attempt>,
    pub repair_request: Option<Request>,
    pub inference: BudgetReport,
}

#[derive(Debug, Serialize)]
pub struct SessionStatus {
    pub schema_version: u32,
    pub session_id: Uuid,
    pub goal_id: Option<String>,
    pub concurrency: Option<ConcurrencyStatus>,
    pub inference: BudgetReport,
    pub tasks: Vec<TaskStatus>,
}

impl SessionStatus {
    pub fn exit_code(&self) -> u8 {
        if self.tasks.iter().all(|task| task.state == State::Passed) {
            0
        } else if self.tasks.iter().any(|task| task.state == State::Cancelled) {
            130
        } else if self
            .tasks
            .iter()
            .any(|task| matches!(task.state, State::Failed | State::Blocked))
        {
            1
        } else {
            75
        }
    }
}

#[derive(Default)]
pub(crate) struct Update<'a> {
    pub source: Option<&'a str>,
    pub revision: Option<&'a str>,
    pub thread: Option<&'a str>,
    pub validation_run: Option<&'a str>,
    pub detail: Option<&'a str>,
    pub action_required: Option<&'a str>,
}

pub(crate) struct Store {
    db: Connection,
    _lock: std::fs::File,
    session: Uuid,
}

const TASK_COLUMNS: &str = "id,worker,state,attempts,priority,cancel_requested,source_commit,result_commit,provider_thread,validation_run,detail,validation_attempts";

impl Store {
    pub(in crate::runtime) fn from_parts(
        db: Connection,
        lock: std::fs::File,
        session: Uuid,
    ) -> Self {
        Self {
            db,
            _lock: lock,
            session,
        }
    }
    fn db(&mut self) -> &mut Connection {
        &mut self.db
    }

    fn write(&mut self) -> Result<rusqlite::Transaction<'_>> {
        self.db()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)
    }

    pub fn initialize(
        &mut self,
        manifest: &Path,
        plan: &Plan,
        digest: &str,
        provider: &str,
        provider_config_digest: Option<&str>,
        goal: Option<(Uuid, crate::runtime::tasks::goal_store::BindingRequest<'_>)>,
    ) -> Result<()> {
        let manifest = manifest
            .to_str()
            .ok_or_else(|| registry("Invalid orchestration manifest path."))?;
        let session = self.session.to_string();
        let tx = self.write()?;
        let created=tx.execute("INSERT OR IGNORE INTO orchestration_sessions(id,manifest,plan_digest,provider,provider_config_digest,inference_budget) VALUES (?1,?2,?3,?4,?5,?6)",
            params![session, manifest, digest, provider, provider_config_digest,inference::encode_policy(plan.inference_budget.as_ref())?]).map_err(sql)?;
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_sessions WHERE id=?1 AND manifest=?2 AND plan_digest=?3 AND provider=?4 AND (provider_config_digest IS NULL OR provider_config_digest=?5))",
            params![session, manifest, digest, provider, provider_config_digest], |row| row.get(0),
        ).map_err(sql)?;
        if !known {
            return Err(Error::new(
                ErrorCode::InvalidPlan,
                "A different plan or provider is already registered for this worktree session.",
            ));
        }
        if let Some(config_digest) = provider_config_digest {
            tx.execute("UPDATE orchestration_sessions SET provider_config_digest=?2 WHERE id=?1 AND provider_config_digest IS NULL",params![session,config_digest]).map_err(sql)?;
        }
        for task in &plan.tasks {
            tx.execute(
                "INSERT OR IGNORE INTO orchestration_tasks(session,id,worker,state,priority,inference_budget) VALUES (?1,?2,?3,'created',?4,?5)",
                params![session, task.id, task.worker, task.priority,inference::encode_policy(task.inference_budget.as_ref())?],
            ).map_err(sql)?;
        }
        if let Some((project, request)) = goal {
            crate::runtime::tasks::goal_store::bind(
                &tx,
                project,
                Uuid::parse_str(&session).expect("session UUID"),
                request,
            )?;
        }
        if created != 0 {
            journal::emit(
                &tx,
                Kind::SessionStarted,
                Severity::Info,
                Subject {
                    session: Some(&session),
                    ..Default::default()
                },
                None,
                json!({"task_count":plan.tasks.len(),"provider":provider,"report":{"session_id":session}}),
            )?;
        }
        tx.commit().map_err(sql)?;
        Ok(())
    }

    pub fn tasks(&mut self) -> Result<BTreeMap<String, TaskStatus>> {
        Ok(self
            .report()?
            .tasks
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect())
    }

    pub fn report(&mut self) -> Result<SessionStatus> {
        let session = self.session;
        let db = self.db();
        let goal_id: Option<Option<String>> = db
            .query_row(
                "SELECT g.goal FROM orchestration_sessions s LEFT JOIN goal_sessions g ON g.session=s.id WHERE s.id=?1",
                [session.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        let goal_id =
            goal_id.ok_or_else(|| registry("The orchestration session is not registered."))?;
        let mut statement = db.prepare(&format!("SELECT {TASK_COLUMNS} FROM orchestration_tasks WHERE session=?1 ORDER BY priority DESC,id")).map_err(sql)?;
        let mut tasks = statement
            .query_map([session.to_string()], task_row)
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)?;
        drop(statement);
        for task in &mut tasks {
            attach_attempts(db, &session.to_string(), task)?;
        }
        Ok(SessionStatus {
            schema_version: 1,
            session_id: session,
            goal_id,
            concurrency: concurrency::status(db, &session.to_string(), crate::resources::now_ms())?,
            inference: inference::report(db, Scope::Session(&session.to_string()))?,
            tasks,
        })
    }

    pub(crate) fn reconcile_interrupted(&mut self, apply: bool) -> Result<Vec<String>> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let tasks = {
            let mut statement = tx
                .prepare(&format!(
                    "SELECT {TASK_COLUMNS} FROM orchestration_tasks WHERE session=?1 ORDER BY id"
                ))
                .map_err(sql)?;
            statement
                .query_map([&session], task_row)
                .map_err(sql)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(sql)?
        };
        let mut interrupted = Vec::new();
        let mut reconciled = 0;
        for task in tasks {
            let mut state = task.state;
            if state.in_flight() {
                interrupted.push(task.id.clone());
                if apply {
                    change(
                        &tx,
                        &session,
                        &task.id,
                        state,
                        State::Crashed,
                        &Update {
                            detail: Some(
                                "Previous coordinator exited before recording completion. Workspace preserved.",
                            ),
                            ..Update::default()
                        },
                    )?;
                    state = State::Crashed;
                    reconciled += 1;
                }
            }
            if apply && task.cancel_requested && !state.terminal() {
                change(
                    &tx,
                    &session,
                    &task.id,
                    state,
                    State::Cancelled,
                    &Update::default(),
                )?;
                reconciled += 1;
            }
        }
        if apply && reconciled != 0 {
            journal::emit(
                &tx,
                Kind::SessionRecovered,
                Severity::Warning,
                Subject {
                    session: Some(&session),
                    ..Default::default()
                },
                Some("interrupted_coordinator"),
                json!({"interrupted_tasks":interrupted,"report":{"session_id":session}}),
            )?;
        }
        tx.commit().map_err(sql)?;
        Ok(interrupted)
    }

    pub fn load(&mut self, task: &str) -> Result<TaskStatus> {
        let session = self.session.to_string();
        let db = self.db();
        let mut record = current(db, &session, task)?;
        attach_attempts(db, &session, &mut record)?;
        Ok(record)
    }

    pub fn transition(&mut self, task: &str, next: State, update: Update<'_>) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let before = current(&tx, &session, task)?;
        change(&tx, &session, task, before.state, next, &update)?;
        tx.commit().map_err(sql)?;
        Ok(())
    }

    pub(crate) fn configure_concurrency(&mut self, config: &Config) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        concurrency::configure(&tx, &session, config, crate::resources::now_ms())?;
        tx.commit().map_err(sql)
    }

    pub(crate) fn request_concurrency(
        &mut self,
        config: &Config,
        ceiling: u32,
    ) -> Result<ConcurrencyStatus> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let status =
            concurrency::request(&tx, &session, config, ceiling, crate::resources::now_ms())?;
        tx.commit().map_err(sql)?;
        Ok(status)
    }

    pub(crate) fn refresh_concurrency(&mut self) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        concurrency::publish(&tx, &session, crate::resources::now_ms())?;
        tx.commit().map_err(sql)
    }

    pub(crate) fn observation_failed(&mut self) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        concurrency::observation_failed(&tx, &session, crate::resources::now_ms())?;
        tx.commit().map_err(sql)
    }

    pub fn claim(&mut self, task: &Task, config: &Config, source: &str) -> Result<Decision> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let before = current(&tx, &session, &task.id)?;
        if !matches!(before.state, State::Queued | State::AwaitingRepair) || before.cancel_requested
        {
            return Ok(Decision::Deferred(
                "Provider admission deferred by task state.",
            ));
        }
        let repair = if before.state == State::AwaitingRepair {
            Some(
                attempt_store::latest_request(&tx, &session, &task.id)?
                    .ok_or_else(|| registry("Pending repair has no recorded failed attempt."))?,
            )
        } else {
            None
        };
        let denial = if let Some(request) = &repair {
            if request.revision != source {
                Some("repair_source_changed")
            } else {
                attempt_store::limits(&tx, &session, &task.id, config)?
                    .denial(crate::resources::now_ms() / 1000)
            }
        } else {
            (before.attempts >= config.agents.max_attempts)
                .then_some("provider_attempt_limit_exhausted")
        };
        if let Some(code) = denial {
            change(
                &tx,
                &session,
                &task.id,
                before.state,
                State::Failed,
                &Update {
                    detail: Some(
                        "Provider or repair limit exhausted, or the failed revision changed.",
                    ),
                    action_required: Some(code),
                    ..Update::default()
                },
            )?;
            tx.commit().map_err(sql)?;
            return Ok(Decision::Denied(code));
        }
        let admission = concurrency::publish(&tx, &session, crate::resources::now_ms())?;
        if admission.available() == 0 {
            tx.commit().map_err(sql)?;
            return Ok(Decision::Deferred(
                "Provider admission deferred by the active worker limit.",
            ));
        }
        let permit = match inference::decide(
            &tx,
            &session,
            &task.id,
            config,
            repair.is_some(),
            crate::resources::now_ms() / 1000,
            (before.attempts, before.validation_attempts),
        )? {
            Decision::Granted(permit) => permit,
            Decision::Deferred(detail) => {
                tx.commit().map_err(sql)?;
                return Ok(Decision::Deferred(detail));
            }
            Decision::Denied(code) => {
                deny_inference(&tx, &session, &before, code)?;
                tx.commit().map_err(sql)?;
                return Ok(Decision::Denied(code));
            }
        };
        change(
            &tx,
            &session,
            &task.id,
            before.state,
            State::Running,
            &Update {
                source: Some(source),
                ..Update::default()
            },
        )?;
        attempt_store::start(
            &tx,
            &session,
            &task.id,
            before.attempts + 1,
            source,
            repair
                .as_ref()
                .map(|request| request.validation_run.as_str()),
        )?;
        inference::reserve(&tx, &session, &task.id, before.attempts + 1, &permit)?;
        tx.execute(
            "UPDATE orchestration_tasks SET agent_limit=?3 WHERE session=?1 AND id=?2",
            params![session, task.id, config.agents.max_workers],
        )
        .map_err(sql)?;
        concurrency::publish_all(&tx, crate::resources::now_ms())?;
        tx.commit().map_err(sql)?;
        Ok(Decision::Granted(permit))
    }

    /// A deadline or permanently exhausted budget must still be actionable
    /// when the operator has paused admissions or the host is throttled.
    pub(crate) fn check_inference_denial(&mut self, task: &Task, config: &Config) -> Result<bool> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let before = current(&tx, &session, &task.id)?;
        if !matches!(before.state, State::Queued | State::AwaitingRepair) || before.cancel_requested
        {
            return Ok(false);
        }
        let decision = inference::decide(
            &tx,
            &session,
            &task.id,
            config,
            before.state == State::AwaitingRepair,
            crate::resources::now_ms() / 1000,
            (before.attempts, before.validation_attempts),
        )?;
        let denied = if let Decision::Denied(code) = decision {
            deny_inference(&tx, &session, &before, code)?;
            true
        } else {
            false
        };
        tx.commit().map_err(sql)?;
        Ok(denied)
    }

    pub(crate) fn dispatch_inference(&mut self, task: &str, attempt: u32) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        inference::dispatch(&tx, &session, task, attempt)?;
        tx.commit().map_err(sql)
    }

    pub(crate) fn settle_inference(
        &mut self,
        task: &str,
        attempt: u32,
        usage: &crate::provider::Usage,
        outcome: &str,
    ) -> Result<bool> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let violated = inference::settle(&tx, &session, task, attempt, usage, outcome)?;
        tx.commit().map_err(sql)?;
        Ok(violated)
    }

    pub(crate) fn repair_limits(&mut self, task: &str, config: &Config) -> Result<Limits> {
        let session = self.session.to_string();
        attempt_store::limits(self.db(), &session, task, config)
    }

    pub(crate) fn queue_repair(
        &mut self,
        task: &str,
        request: &Request,
        config: &Config,
    ) -> Result<Option<&'static str>> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let before = current(&tx, &session, task)?;
        if before.cancel_requested {
            change(
                &tx,
                &session,
                task,
                before.state,
                State::Cancelled,
                &Update {
                    validation_run: Some(&request.validation_run),
                    ..Default::default()
                },
            )?;
            tx.commit().map_err(sql)?;
            return Ok(None);
        }
        if before.result_commit.as_deref() != Some(&request.revision)
            || before.validation_attempts != request.validation_attempt
            || before.attempts != request.provider_attempt
        {
            return Err(registry(
                "Repair request does not match the committed validation attempt.",
            ));
        }
        if let Some(code) = attempt_store::limits(&tx, &session, task, config)?
            .denial(crate::resources::now_ms() / 1000)
        {
            return Ok(Some(code));
        }
        if attempt_store::repeated(&tx, &session, task, request)? {
            return Ok(Some("repair_repeated_failure"));
        }
        attempt_store::record_request(&tx, &session, task, request)?;
        change(
            &tx,
            &session,
            task,
            before.state,
            State::AwaitingRepair,
            &Update {
                validation_run: Some(&request.validation_run),
                detail: Some("Recorded implementation failure awaits a bounded repair turn."),
                ..Default::default()
            },
        )?;
        let after = current(&tx, &session, task)?;
        journal::emit(
            &tx,
            Kind::TaskRepairRequested,
            Severity::Warning,
            task_subject(&tx, &session, &after)?,
            Some("implementation_validation_failed"),
            json!({"repair":request,"report":{"session_id":session}}),
        )?;
        tx.commit().map_err(sql)?;
        Ok(None)
    }

    pub(crate) fn record_intent(&mut self, task: &str, revision: &str) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let before = current(&tx, &session, task)?;
        if before.cancel_requested {
            return Err(Error::new(
                ErrorCode::Cancelled,
                "Task cancelled before worker commit publication.",
            ));
        }
        attempt_store::intent(&tx, &session, task, revision)?;
        journal::emit(
            &tx,
            Kind::TaskCommitIntent,
            Severity::Info,
            Subject {
                revision: Some(revision),
                ..task_subject(&tx, &session, &before)?
            },
            None,
            json!({"source_revision":before.source_commit,"intended_commit":revision}),
        )?;
        tx.commit().map_err(sql)?;
        Ok(())
    }

    pub fn request_cancel(&mut self, task: Option<&str>) -> Result<usize> {
        let session = self.session.to_string();
        // Resolve an explicitly selected task before recording its cancellation request.
        if let Some(task) = task {
            current(self.db(), &session, task)?;
        } else {
            self.report()?;
        }
        let tx = self.write()?;
        let pending = {
            let mut stmt=tx.prepare(&format!("SELECT {TASK_COLUMNS} FROM orchestration_tasks WHERE session=?1 AND (?2 IS NULL OR id=?2) AND cancel_requested=0 AND state NOT IN ('passed','failed','cancelled','blocked')")).map_err(sql)?;
            stmt.query_map(params![session, task], task_row)
                .map_err(sql)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(sql)?
        };
        let count=tx.execute(
            "UPDATE orchestration_tasks SET cancel_requested=1 WHERE session=?1 AND (?2 IS NULL OR id=?2)
             AND state NOT IN ('passed','failed','cancelled','blocked')",
            params![session, task],
        ).map_err(sql)?;
        for task in pending {
            journal::emit(
                &tx,
                Kind::TaskCancellationRequested,
                Severity::Warning,
                task_subject(&tx, &session, &task)?,
                Some("operator_cancellation"),
                json!({"state":task.state,"report":{"session_id":session}}),
            )?;
        }
        tx.commit().map_err(sql)?;
        Ok(count)
    }

    pub fn cancellation(&mut self, task: &str) -> Result<bool> {
        let session = self.session.to_string();
        self.db()
            .query_row(
                "SELECT cancel_requested FROM orchestration_tasks WHERE session=?1 AND id=?2",
                params![session, task],
                |row| row.get(0),
            )
            .map_err(sql)
    }

    pub fn defer(&mut self, task: &str, reason: &str, validation_run: Option<&str>) -> Result<()> {
        self.record_deferral(task, "resource_capacity", reason, validation_run, false)
    }

    pub fn action_required(&mut self, task: &str, code: &str, reason: &str) -> Result<()> {
        self.record_deferral(task, code, reason, None, true)
    }

    pub fn session_action(&mut self, code: &str, reason: &str) -> Result<()> {
        let session = self.session.to_string();
        journal::emit(
            &self.db,
            Kind::SessionActionRequired,
            Severity::Warning,
            Subject {
                session: Some(&session),
                ..Default::default()
            },
            Some(code),
            json!({"detail":reason,"report":{"session_id":session}}),
        )
    }

    fn record_deferral(
        &mut self,
        task: &str,
        code: &str,
        reason: &str,
        validation_run: Option<&str>,
        action: bool,
    ) -> Result<()> {
        let session = self.session.to_string();
        let tx = self.write()?;
        let before = current(&tx, &session, task)?;
        let changed=tx.execute("UPDATE orchestration_tasks SET detail=?3,validation_run=coalesce(?4,validation_run)
            WHERE session=?1 AND id=?2 AND state IN ('queued','waiting','awaiting_repair')",
            params![session, task, reason, validation_run]).map_err(sql)?;
        if changed != 0
            && (action
                || before.detail.as_deref() != Some(reason)
                || validation_run.is_some_and(|run| before.validation_run.as_deref() != Some(run)))
        {
            let after = current(&tx, &session, task)?;
            journal::emit(
                &tx,
                if action {
                    Kind::SessionActionRequired
                } else {
                    Kind::TaskDeferred
                },
                Severity::Warning,
                task_subject(&tx, &session, &after)?,
                Some(code),
                json!({"state":after.state,"detail":reason,"validation_run":after.validation_run,"report":{"session_id":session}}),
            )?;
        }
        tx.commit().map_err(sql)?;
        Ok(())
    }
}

fn current(db: &Connection, session: &str, task: &str) -> Result<TaskStatus> {
    db.query_row(
        &format!("SELECT {TASK_COLUMNS} FROM orchestration_tasks WHERE session=?1 AND id=?2"),
        params![session, task],
        task_row,
    )
    .optional()
    .map_err(sql)?
    .ok_or_else(|| registry("The requested task was not registered."))
}

fn task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskStatus> {
    let state: String = row.get(2)?;
    let state = serde_json::from_str(&format!("\"{state}\"")).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(TaskStatus {
        id: row.get(0)?,
        worker: row.get(1)?,
        state,
        attempts: row.get(3)?,
        validation_attempts: row.get(11)?,
        priority: row.get(4)?,
        cancel_requested: row.get(5)?,
        source_commit: row.get(6)?,
        result_commit: row.get(7)?,
        provider_thread: row.get(8)?,
        validation_run: row.get(9)?,
        detail: row.get(10)?,
        provider_attempts: Vec::new(),
        repair_request: None,
        inference: BudgetReport::default(),
    })
}

fn attach_attempts(db: &Connection, session: &str, task: &mut TaskStatus) -> Result<()> {
    task.provider_attempts = attempt_store::history(db, session, &task.id)?;
    task.repair_request = attempt_store::latest_request(db, session, &task.id)?;
    task.inference = inference::report(db, Scope::Task(session, &task.id))?;
    Ok(())
}

fn deny_inference(
    db: &Connection,
    session: &str,
    task: &TaskStatus,
    code: &'static str,
) -> Result<()> {
    inference::denied(db, session, &task.id, code)?;
    change(
        db,
        session,
        &task.id,
        task.state,
        State::Failed,
        &Update {
            detail: Some("Inference admission blocked by the configured budget or deadline."),
            action_required: Some(code),
            ..Default::default()
        },
    )
}

fn change(
    db: &Connection,
    session: &str,
    task: &str,
    previous: State,
    next: State,
    detail: &Update<'_>,
) -> Result<()> {
    if !previous.permits(next) {
        return Err(Error::new(
            ErrorCode::InvalidTransition,
            "Task state transition is not allowed.",
        ));
    }
    db.execute(
        "UPDATE orchestration_tasks SET state=?3,source_commit=coalesce(?4,source_commit),
         result_commit=CASE WHEN ?3='running' THEN NULL ELSE coalesce(?5,result_commit) END,provider_thread=CASE WHEN ?3='running' THEN NULL ELSE coalesce(?6,provider_thread) END,
         validation_run=CASE WHEN ?3='running' THEN NULL ELSE coalesce(?7,validation_run) END,detail=?8,updated_at=unixepoch(),
         attempts=attempts+CASE WHEN ?3='running' THEN 1 ELSE 0 END,
         validation_attempts=validation_attempts+CASE WHEN ?3='building' THEN 1 ELSE 0 END WHERE session=?1 AND id=?2",
        params![session, task, next.key(), detail.source, detail.revision, detail.thread, detail.validation_run, detail.detail],
    ).map_err(sql)?;
    db.execute(
        "INSERT INTO orchestration_events(session,task,old_state,new_state) VALUES (?1,?2,?3,?4)",
        params![session, task, previous.key(), next.key()],
    )
    .map_err(sql)?;
    let after = current(db, session, task)?;
    let attempt_status = match (previous, next) {
        (State::Running, State::Applying) => Some("proposal"),
        (State::Applying | State::Recovering, State::Waiting) => Some("committed"),
        (State::Running | State::Applying, State::Crashed) => Some("interrupted"),
        (State::Running | State::Applying, State::Failed) => Some("failed"),
        (State::Running | State::Applying, State::Cancelled) => Some("cancelled"),
        _ => None,
    };
    if let Some(status) = attempt_status {
        attempt_store::progress(
            db,
            session,
            task,
            after.attempts,
            status,
            detail.revision,
            detail.thread,
        )?;
    }
    let severity = match next {
        State::Failed | State::Blocked => Severity::Error,
        State::Cancelled | State::Crashed => Severity::Warning,
        _ => Severity::Info,
    };
    journal::emit(
        db,
        if next.terminal() {
            Kind::TaskCompleted
        } else {
            Kind::TaskTransition
        },
        severity,
        task_subject(db, session, &after)?,
        Some(if next.terminal() {
            "task_terminal"
        } else {
            "task_state_changed"
        }),
        json!({"previous":previous,"state":next,"attempts":after.attempts,"validation_attempts":after.validation_attempts,"cancel_requested":after.cancel_requested,"detail":after.detail,"source_revision":after.source_commit,"result_revision":after.result_commit,"validation_run":after.validation_run,"report":{"session_id":session}}),
    )?;
    if previous == State::Running {
        inference::settle(
            db,
            session,
            task,
            after.attempts,
            &crate::provider::Usage::default(),
            attempt_status.unwrap_or("interrupted"),
        )?;
        concurrency::publish_all(db, crate::resources::now_ms())?;
    }
    if let Some(code) = detail.action_required {
        journal::emit(
            db,
            Kind::SessionActionRequired,
            Severity::Warning,
            task_subject(db, session, &after)?,
            Some(code),
            json!({"state":next,"detail":after.detail,"validation_run":after.validation_run,"report":{"session_id":session}}),
        )?;
    }
    if next.terminal() {
        let id = Uuid::parse_str(session)
            .map_err(|_| registry("Invalid orchestration session identity."))?;
        if let Some(outcome) = journal::terminal_outcome(db, id)? {
            let published:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM project_events WHERE session=?1 AND event_type='session.completed')",[session],|row|row.get(0)).map_err(sql)?;
            if !published {
                journal::emit(
                    db,
                    Kind::SessionCompleted,
                    match outcome {
                        0 => Severity::Info,
                        130 => Severity::Warning,
                        _ => Severity::Error,
                    },
                    Subject {
                        session: Some(session),
                        ..Default::default()
                    },
                    Some("all_tasks_terminal"),
                    json!({"exit_code":outcome,"report":{"session_id":session}}),
                )?;
            }
        }
    }
    Ok(())
}

fn task_subject<'a>(
    db: &Connection,
    session: &'a str,
    task: &'a TaskStatus,
) -> Result<Subject<'a>> {
    let run = if let Some(run) = task.validation_run.as_deref() {
        let known: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1)",
                [run],
                |row| row.get(0),
            )
            .map_err(sql)?;
        known.then_some(run)
    } else {
        None
    };
    Ok(Subject {
        session: Some(session),
        task: Some(&task.id),
        attempt: Some(task.attempts),
        run,
        revision: task
            .result_commit
            .as_deref()
            .or(task.source_commit.as_deref()),
    })
}

fn registry(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
fn sql(_: rusqlite::Error) -> Error {
    registry("Could not read or update orchestration state.")
}

#[cfg(test)]
#[path = "../../../tests/unit/orchestration/store.rs"]
mod tests;
