use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::inference::{self, BudgetReport, Scope};
use crate::{
    config::inference::BudgetPolicy,
    error::{Error, ErrorCode, Result},
    runtime::event_journal::{self as journal, Kind, Severity, Subject},
};

fn sql_error(_: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::Registry,
        "Could not read or update the Goal registry.",
    )
}

#[derive(Debug, Serialize)]
pub struct Goal {
    pub schema_version: u32,
    pub id: Uuid,
    pub project_id: Uuid,
    pub external_id: Option<String>,
    pub objective: String,
    pub acceptance: Vec<String>,
    pub deadline_unix_seconds: Option<i64>,
    pub inference_budget: Option<BudgetPolicy>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub status: &'static str,
    pub completion: Option<Value>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct GoalSession {
    pub session_id: Uuid,
    pub manifest: PathBuf,
    pub plan_digest: String,
    pub provider: String,
    pub provider_config_digest: Option<String>,
    pub supersedes: Option<Uuid>,
    pub superseded_by: Option<Uuid>,
}

#[derive(Serialize)]
pub(crate) struct EventReference {
    pub sequence: i64,
    pub event_type: String,
    pub task_id: Option<String>,
    pub reason: Option<String>,
    pub payload: Value,
}

pub struct Definition<'a> {
    pub external_id: Option<&'a str>,
    pub objective: &'a str,
    pub acceptance: &'a [String],
    pub deadline_unix_seconds: Option<u64>,
    pub inference_budget: Option<BudgetPolicy>,
}

#[derive(Clone, Copy)]
pub struct BindingRequest<'a> {
    pub goal: &'a str,
    pub supersedes: Option<Uuid>,
}

pub(crate) struct GoalStore<'a> {
    db: &'a mut Connection,
}

impl<'a> GoalStore<'a> {
    pub(crate) fn new(db: &'a mut Connection) -> Self {
        Self { db }
    }
    pub(crate) fn create(&mut self, project: Uuid, definition: Definition<'_>) -> Result<Goal> {
        let text_ok =
            |text: &str| !text.trim().is_empty() && text.len() <= 8192 && !text.contains('\0');
        if !text_ok(definition.objective)
            || !(1..=64).contains(&definition.acceptance.len())
            || definition.acceptance.iter().any(|text| !text_ok(text))
            || definition
                .external_id
                .is_some_and(|id| !text_ok(id) || id.len() > 512)
            || definition
                .deadline_unix_seconds
                .is_some_and(|deadline| deadline > i64::MAX as u64)
        {
            return Err(invalid(
                "Supply a bounded objective, one to 64 nonempty acceptance criteria, and an optional external ID and deadline.",
            ));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let id = Uuid::new_v4();
        if let Some(external) = definition.external_id
            && resolve(&tx, project, external)?.is_some()
        {
            return Err(invalid(
                "That external Goal identifier already exists in this project.",
            ));
        }
        tx.execute("INSERT INTO goals(id,project,external_id,objective,acceptance,deadline_unix_seconds,inference_budget) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![id.to_string(),project.to_string(),definition.external_id,definition.objective,serde_json::to_string(definition.acceptance).map_err(|_| invalid("Could not encode acceptance criteria."))?,definition.deadline_unix_seconds.map(|deadline| deadline as i64),inference::encode_policy(definition.inference_budget.as_ref())?]).map_err(sql_error)?;
        journal::emit(
            &tx,
            Kind::GoalCreated,
            Severity::Info,
            Subject::default(),
            None,
            json!({"goal_id":id}),
        )?;
        tx.commit().map_err(sql_error)?;
        self.get(project, &id.to_string())
    }

    pub(crate) fn get(&self, project: Uuid, selector: &str) -> Result<Goal> {
        let id = resolve(self.db, project, selector)?
            .ok_or_else(|| invalid("Goal was not found in this project."))?;
        let (external_id, objective, acceptance, deadline, created, completed, completion, inference_budget) = self.db.query_row(
            "SELECT external_id,objective,acceptance,deadline_unix_seconds,created_at,completed_at,completion,inference_budget FROM goals WHERE id=?1 AND project=?2",
            params![id.to_string(),project.to_string()], |row| Ok((row.get(0)?,row.get(1)?,row.get::<_,String>(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get::<_,Option<String>>(6)?,row.get::<_,Option<String>>(7)?))).map_err(sql_error)?;
        Ok(Goal {
            schema_version: 1,
            id,
            project_id: project,
            external_id,
            objective,
            acceptance: serde_json::from_str(&acceptance)
                .map_err(|_| invalid("Invalid stored acceptance criteria."))?,
            deadline_unix_seconds: deadline,
            inference_budget: inference_budget
                .map(|raw| {
                    serde_json::from_str(&raw)
                        .map_err(|_| invalid("Invalid stored Goal inference budget."))
                })
                .transpose()?,
            created_at: created,
            completed_at: completed,
            status: if completed.is_some() {
                "completed"
            } else {
                "active"
            },
            completion: completion
                .map(|raw| {
                    serde_json::from_str(&raw)
                        .map_err(|_| invalid("Invalid stored Goal completion."))
                })
                .transpose()?,
        })
    }

    pub(crate) fn budget(&self, goal: Uuid) -> Result<BudgetReport> {
        inference::report(self.db, Scope::Goal(&goal.to_string()))
    }

    pub(crate) fn sessions(&self, goal: Uuid) -> Result<Vec<GoalSession>> {
        sessions(self.db, goal)
    }

    pub(crate) fn candidate_ids(&self, session: Uuid) -> Result<Vec<Uuid>> {
        let mut query = self
            .db
            .prepare(
                "SELECT id FROM integration_candidates WHERE session=?1 ORDER BY updated_at,id",
            )
            .map_err(sql_error)?;
        query
            .query_map([session.to_string()], |row| row.get::<_, String>(0))
            .map_err(sql_error)?
            .map(|id| uuid(&id.map_err(sql_error)?))
            .collect()
    }

    pub(crate) fn event_references(&self, session: Uuid) -> Result<Vec<EventReference>> {
        let mut query = self.db.prepare("SELECT sequence,event_type,task,reason,payload FROM project_events WHERE session=?1 AND event_type IN ('task.deferred','task.repair_requested','session.action_required','session.recovered','inference.usage_recorded','inference.budget') ORDER BY sequence").map_err(sql_error)?;
        query
            .query_map([session.to_string()], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(sql_error)?
            .map(|row| {
                let (sequence, event_type, task_id, reason, payload) = row.map_err(sql_error)?;
                Ok(EventReference {
                    sequence,
                    event_type,
                    task_id,
                    reason,
                    payload: serde_json::from_str(&payload)
                        .map_err(|_| invalid("Invalid stored event reference."))?,
                })
            })
            .collect()
    }

    pub(crate) fn complete(
        &mut self,
        goal: &Goal,
        expected: &[GoalSession],
        completion: &Value,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        if sessions(&tx, goal.id)? != expected {
            return Err(invalid(
                "Goal sessions changed during verification. Retrieve the updated Goal report and retry.",
            ));
        }
        let changed = tx.execute("UPDATE goals SET completed_at=unixepoch(),completion=?3 WHERE id=?1 AND project=?2 AND completed_at IS NULL",
            params![goal.id.to_string(),goal.project_id.to_string(),completion.to_string()]).map_err(sql_error)?;
        if changed != 1 {
            return Err(invalid(
                "Goal completion state changed. Retrieve the stored result.",
            ));
        }
        journal::emit(
            &tx,
            Kind::GoalCompleted,
            Severity::Info,
            Subject::default(),
            None,
            json!({"goal_id":goal.id,"report":{"goal_id":goal.id}}),
        )?;
        tx.commit().map_err(sql_error)
    }
}

pub(crate) fn bind(
    db: &Connection,
    project: Uuid,
    session: Uuid,
    request: BindingRequest<'_>,
) -> Result<()> {
    let goal = resolve(db, project, request.goal)?
        .ok_or_else(|| invalid("Goal was not found in this project."))?;
    let session_id = session.to_string();
    let existing = db
        .query_row(
            "SELECT goal,supersedes FROM goal_sessions WHERE session=?1",
            [&session_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let predecessor = request.supersedes.map(|id| id.to_string());
    if let Some((linked, previous)) = existing {
        if linked != goal.to_string() || predecessor.is_some() && previous != predecessor {
            return Err(invalid(
                "A session is already bound to a different Goal or plan replacement.",
            ));
        }
        return Ok(());
    }
    let active = db
        .query_row(
            "SELECT completed_at IS NULL FROM goals WHERE id=?1",
            [goal.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql_error)?;
    if !active {
        return Err(invalid(
            "A completed Goal cannot accept additional sessions.",
        ));
    }
    if let Some(previous) = &predecessor {
        let eligible = previous != &session_id && db.query_row("SELECT EXISTS(SELECT 1 FROM goal_sessions s WHERE s.session=?1 AND s.goal=?2 AND NOT EXISTS(SELECT 1 FROM goal_sessions WHERE supersedes=s.session) AND EXISTS(SELECT 1 FROM orchestration_tasks WHERE session=s.session) AND NOT EXISTS(SELECT 1 FROM orchestration_tasks WHERE session=s.session AND state NOT IN ('passed','failed','cancelled','blocked')))", params![previous,goal.to_string()], |row| row.get::<_,bool>(0)).map_err(sql_error)?;
        if !eligible {
            return Err(invalid(
                "Only a terminal, unsuperseded session of this Goal can be replaced.",
            ));
        }
    }
    db.execute(
        "INSERT INTO goal_sessions(session,goal,supersedes) VALUES(?1,?2,?3)",
        params![session_id, goal.to_string(), predecessor],
    )
    .map_err(sql_error)?;
    journal::emit(
        db,
        Kind::GoalSessionBound,
        Severity::Info,
        Subject {
            session: Some(&session_id),
            ..Default::default()
        },
        None,
        json!({"goal_id":goal,"supersedes":request.supersedes}),
    )
}

fn sessions(db: &Connection, goal: Uuid) -> Result<Vec<GoalSession>> {
    let mut query = db.prepare("SELECT s.id,s.manifest,s.plan_digest,s.provider,g.supersedes,replacement.session,s.provider_config_digest FROM goal_sessions g JOIN orchestration_sessions s ON s.id=g.session LEFT JOIN goal_sessions replacement ON replacement.supersedes=g.session WHERE g.goal=?1 ORDER BY g.bound_at,s.id").map_err(sql_error)?;
    query
        .query_map([goal.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get(6)?,
            ))
        })
        .map_err(sql_error)?
        .map(|row| {
            let (
                id,
                manifest,
                plan_digest,
                provider,
                supersedes,
                replacement,
                provider_config_digest,
            ) = row.map_err(sql_error)?;
            Ok(GoalSession {
                session_id: uuid(&id)?,
                manifest: manifest.into(),
                plan_digest,
                provider,
                provider_config_digest,
                supersedes: supersedes.as_deref().map(uuid).transpose()?,
                superseded_by: replacement.as_deref().map(uuid).transpose()?,
            })
        })
        .collect()
}

fn resolve(db: &Connection, project: Uuid, selector: &str) -> Result<Option<Uuid>> {
    db.query_row("SELECT id FROM goals WHERE project=?1 AND (id=?2 OR external_id=?2) ORDER BY (id=?2) DESC LIMIT 1", params![project.to_string(),selector], |row| row.get::<_,String>(0)).optional().map_err(sql_error)?.as_deref().map(uuid).transpose()
}

fn uuid(raw: &str) -> Result<Uuid> {
    Uuid::parse_str(raw).map_err(|_| invalid("Invalid stored Goal identity."))
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidArguments, message)
}
