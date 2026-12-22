use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    error::{Error, ErrorCode, Result},
    resources::now_ms,
};

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    SessionStarted,
    SessionCompleted,
    SessionActionRequired,
    SessionRecovered,
    TaskTransition,
    TaskCompleted,
    TaskDeferred,
    TaskRepairRequested,
    TaskCommitIntent,
    TaskCancellationRequested,
    ValidationCompleted,
    EvidenceAvailability,
    ResourcePressure,
    SessionConcurrency,
    InferenceUsage,
    InferenceBudget,
    ResourceProtection,
    IntegrationState,
    EvidencePinned,
    EvidenceRetentionIntent,
    EvidenceRetention,
    GoalCreated,
    GoalSessionBound,
    GoalCompleted,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::SessionStarted => "session.started",
            Self::SessionCompleted => "session.completed",
            Self::SessionActionRequired => "session.action_required",
            Self::SessionRecovered => "session.recovered",
            Self::TaskTransition => "task.transition",
            Self::TaskCompleted => "task.completed",
            Self::TaskDeferred => "task.deferred",
            Self::TaskRepairRequested => "task.repair_requested",
            Self::TaskCommitIntent => "task.commit_intent",
            Self::TaskCancellationRequested => "task.cancellation_requested",
            Self::ValidationCompleted => "validation.completed",
            Self::EvidenceAvailability => "evidence.availability",
            Self::ResourcePressure => "resource.pressure",
            Self::SessionConcurrency => "session.concurrency_changed",
            Self::InferenceUsage => "inference.usage_recorded",
            Self::InferenceBudget => "inference.budget",
            Self::ResourceProtection => "resource.protection",
            Self::IntegrationState => "integration.state_changed",
            Self::EvidencePinned => "evidence.pinned",
            Self::EvidenceRetentionIntent => "evidence.retention_intent",
            Self::EvidenceRetention => "evidence.retention",
            Self::GoalCreated => "goal.created",
            Self::GoalSessionBound => "goal.session_bound",
            Self::GoalCompleted => "goal.completed",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Info,
    Warning,
    Error,
    Critical,
}
impl Severity {
    fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

#[derive(Default)]
pub(crate) struct Subject<'a> {
    pub session: Option<&'a str>,
    pub task: Option<&'a str>,
    pub attempt: Option<u32>,
    pub run: Option<&'a str>,
    pub revision: Option<&'a str>,
}

pub(crate) fn emit(
    db: &Connection,
    kind: Kind,
    severity: Severity,
    subject: Subject<'_>,
    reason: Option<&str>,
    payload: Value,
) -> Result<()> {
    let timestamp = i64::try_from(now_ms())
        .map_err(|_| error("Event timestamp exceeded the supported range."))?;
    let project:Option<String>=db.query_row("SELECT coalesce((SELECT project FROM runs WHERE id=?1),(SELECT project FROM sessions WHERE id=?2),(SELECT CASE WHEN count(*)=1 THEN min(id) END FROM projects))",params![subject.run,subject.session],|row|row.get(0)).map_err(sql)?;
    let goal: Option<String> = if matches!(kind, Kind::GoalCreated | Kind::GoalCompleted) {
        payload
            .get("goal_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        db.query_row("SELECT goal FROM goal_sessions WHERE session=?1 OR session=(SELECT session FROM integration_candidates WHERE id=?1)",[subject.session],|row|row.get(0)).optional().map_err(sql)?
    };
    db.execute("INSERT INTO project_events(event_type,recorded_at_ms,severity,project_id,session,task,attempt,run,revision,reason,payload,goal_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",params![kind.name(),timestamp,severity.name(),project,subject.session,subject.task,subject.attempt,subject.run,subject.revision,reason,payload.to_string(),goal]).map_err(sql)?;
    Ok(())
}

pub(crate) fn emit_run(
    db: &Connection,
    run: &str,
    kind: Kind,
    severity: Severity,
    reason: Option<&str>,
    payload: Value,
) -> Result<()> {
    let (session,task,attempt,revision)=db.query_row("SELECT r.session,c.task,c.attempt,r.revision FROM runs r LEFT JOIN run_contexts c ON c.run=r.id WHERE r.id=?1",[run],|row|Ok((row.get::<_,String>(0)?,row.get::<_,Option<String>>(1)?,row.get::<_,Option<u32>>(2)?,row.get::<_,String>(3)?))).map_err(sql)?;
    emit(
        db,
        kind,
        severity,
        Subject {
            session: Some(&session),
            task: task.as_deref(),
            attempt,
            run: Some(run),
            revision: Some(&revision),
        },
        reason,
        payload,
    )
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EventReason {
    pub code: String,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub schema_version: u32,
    pub sequence: u64,
    pub event_type: String,
    pub recorded_at_ms: u64,
    pub severity: Severity,
    pub project_id: Option<String>,
    pub goal_id: Option<String>,
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub attempt: Option<u32>,
    pub run_id: Option<String>,
    pub revision: Option<String>,
    pub reason: Option<EventReason>,
    pub payload: Value,
}

impl Event {
    pub fn terminal(&self) -> bool {
        self.event_type == "session.completed"
    }
    pub fn action_required(&self) -> bool {
        self.event_type == "session.action_required"
    }
}

pub(crate) fn session_registered(db: &Connection, session: Uuid) -> Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_sessions WHERE id=?1 UNION ALL SELECT 1 FROM sessions WHERE id=?1 UNION ALL SELECT 1 FROM quality_sessions WHERE session=?1 UNION ALL SELECT 1 FROM integration_candidates WHERE id=?1)",[session.to_string()],|row|row.get(0)).map_err(sql)
}

pub(crate) fn read(db: &Connection, session: Uuid, after: u64, limit: u32) -> Result<Vec<Event>> {
    let cursor = i64::try_from(after).map_err(|_| {
        Error::new(
            ErrorCode::InvalidArguments,
            "Event cursor exceeds the supported range.",
        )
    })?;
    let mut stmt=db.prepare("SELECT sequence,schema_version,event_type,recorded_at_ms,severity,session,task,attempt,run,revision,reason,payload,project_id,goal_id FROM project_events WHERE sequence>?1 AND (session=?2 OR (session IS NULL AND (goal_id IS NULL OR goal_id=(SELECT goal FROM goal_sessions WHERE session=?2))) OR session IN (SELECT id FROM integration_candidates WHERE session=?2)) ORDER BY sequence LIMIT ?3").map_err(sql)?;
    let rows = stmt
        .query_map(params![cursor, session.to_string(), limit], |row| {
            let decode = |index, raw: String| {
                serde_json::from_str::<Value>(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        index,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            };
            let severity: String = row.get(4)?;
            let severity =
                serde_json::from_value::<Severity>(Value::String(severity)).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        4,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
            let payload = decode(11, row.get(11)?)?;
            let reason = row.get::<_, Option<String>>(10)?.map(|code| EventReason {
                code,
                detail: payload
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
            let sequence: i64 = row.get(0)?;
            let timestamp: i64 = row.get(3)?;
            Ok(Event {
                schema_version: row.get(1)?,
                sequence: sequence
                    .try_into()
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, sequence))?,
                event_type: row.get(2)?,
                recorded_at_ms: timestamp
                    .try_into()
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(3, timestamp))?,
                severity,
                project_id: row.get(12)?,
                goal_id: row.get(13)?,
                session_id: row.get(5)?,
                task_id: row.get(6)?,
                attempt: row.get(7)?,
                run_id: row.get(8)?,
                revision: row.get(9)?,
                reason,
                payload,
            })
        })
        .map_err(sql)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(sql)
}

pub(crate) fn terminal_outcome(db: &Connection, session: Uuid) -> Result<Option<u8>> {
    db.query_row("SELECT CASE WHEN sum(state='cancelled')>0 THEN 130 WHEN sum(state IN ('failed','blocked'))>0 THEN 1 ELSE 0 END FROM orchestration_tasks WHERE session=?1 GROUP BY session HAVING count(*)>0 AND sum(state NOT IN ('passed','failed','cancelled','blocked'))=0",[session.to_string()],|row|row.get::<_,u8>(0)).optional().map_err(sql)
}

fn error(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
fn sql(_: rusqlite::Error) -> Error {
    error("Could not record or replay project events.")
}
