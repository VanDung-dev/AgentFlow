use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    config::{
        Config,
        inference::{BudgetMode, BudgetPolicy},
    },
    error::{Error, ErrorCode, Result},
    provider::{Usage, UsageCapabilities, UsageKind},
    runtime::event_journal::{self as journal, Kind, Severity, Subject},
};

#[derive(Clone, Copy)]
pub(super) enum Scope<'a> {
    Goal(&'a str),
    Session(&'a str),
    Task(&'a str, &'a str),
}

impl<'a> Scope<'a> {
    fn selectors(self) -> (Option<&'a str>, Option<&'a str>, Option<&'a str>) {
        match self {
            Self::Goal(goal) => (Some(goal), None, None),
            Self::Session(session) => (None, Some(session), None),
            Self::Task(session, task) => (None, Some(session), Some(task)),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Goal(_) => "goal",
            Self::Session(_) => "session",
            Self::Task(_, _) => "task",
        }
    }

    fn policy(self, db: &Connection) -> Result<(Option<BudgetPolicy>, Option<u64>)> {
        let (raw, deadline): (Option<String>, Option<i64>) = match self {
            Self::Goal(goal) => db
                .query_row(
                    "SELECT inference_budget,deadline_unix_seconds FROM goals WHERE id=?1",
                    [goal],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(sql)?,
            Self::Session(session) => (
                db.query_row(
                    "SELECT inference_budget FROM orchestration_sessions WHERE id=?1",
                    [session],
                    |row| row.get(0),
                )
                .map_err(sql)?,
                None,
            ),
            Self::Task(session, task) => (
                db.query_row(
                    "SELECT inference_budget FROM orchestration_tasks WHERE session=?1 AND id=?2",
                    params![session, task],
                    |row| row.get(0),
                )
                .map_err(sql)?,
                None,
            ),
        };
        let policy: Option<BudgetPolicy> = raw
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|_| invalid("Invalid stored inference policy."))
            })
            .transpose()?;
        if let Some(policy) = &policy {
            policy
                .validate()
                .map_err(|_| invalid("Invalid stored inference limits."))?;
        }
        let deadline = deadline
            .map(|n| u64::try_from(n).map_err(|_| invalid("Invalid stored Goal deadline.")))
            .transpose()?;
        let deadline = minimum(
            deadline,
            policy.as_ref().and_then(|p| p.deadline_unix_seconds),
        );
        Ok((policy, deadline))
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct UsageTotals {
    pub measured_turns: u64,
    pub estimated_turns: u64,
    pub unavailable_turns: u64,
    pub pending_turns: u64,
    pub not_dispatched_turns: u64,
    pub unknown_output_turns: u64,
    pub bound_violations: u64,
    pub measured_input_tokens: Option<u64>,
    pub measured_output_tokens: Option<u64>,
    pub estimated_input_tokens: Option<u64>,
    pub estimated_output_tokens: Option<u64>,
}

impl UsageTotals {
    /// A Goal-wide total is available only if every dispatched turn was
    /// fully measured. Partial measured subtotals are always exposed.
    pub fn total_tokens(&self) -> Option<u64> {
        if self.unavailable_turns != 0
            || self.estimated_turns != 0
            || self.pending_turns != 0
            || self.measured_turns == 0
        {
            return None;
        }
        self.measured_input_tokens?
            .checked_add(self.measured_output_tokens?)
    }

    pub fn availability(&self) -> &'static str {
        if self.total_tokens().is_some() {
            "measured"
        } else if self.measured_input_tokens.is_some() || self.measured_output_tokens.is_some() {
            "partial"
        } else if self.estimated_turns != 0 {
            "estimated"
        } else {
            "unavailable"
        }
    }

    fn record(&mut self, usage: &Usage) {
        match usage.kind {
            UsageKind::Measured => {
                add_known(&mut self.measured_input_tokens, usage.input_tokens);
                add_known(&mut self.measured_output_tokens, usage.output_tokens);
                if usage.total_tokens().is_some() {
                    self.measured_turns += 1;
                } else {
                    self.unavailable_turns += 1;
                }
                self.unknown_output_turns += u64::from(usage.output_tokens.is_none());
            }
            UsageKind::Estimated => {
                self.estimated_turns += 1;
                self.unknown_output_turns += 1;
                add_known(&mut self.estimated_input_tokens, usage.input_tokens);
                add_known(&mut self.estimated_output_tokens, usage.output_tokens);
            }
            UsageKind::Unavailable => {
                self.unavailable_turns += 1;
                self.unknown_output_turns += 1;
            }
        }
    }
}

fn add_known(total: &mut Option<u64>, count: Option<u64>) {
    if let Some(count) = count {
        *total = Some(total.unwrap_or(0).saturating_add(count));
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BudgetReport {
    pub scope: &'static str,
    pub goal_id: Option<String>,
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub policy: Option<BudgetPolicy>,
    pub deadline_unix_seconds: Option<u64>,
    pub attempts: u64,
    pub repair_attempts: u64,
    pub usage: UsageTotals,
    /// Budget charges are deliberately distinct from measured usage; a
    /// missing receipt consumes its reserved allowance conservatively.
    pub accounted_total_tokens: u64,
    pub accounted_output_tokens: u64,
    pub reserved_total_tokens: u64,
    pub reserved_output_tokens: u64,
    pub remaining_total_tokens: Option<u64>,
    pub remaining_output_tokens: Option<u64>,
    pub remaining_repair_attempts: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnAccounting {
    pub state: String,
    pub reserved_total_tokens: Option<u64>,
    pub reserved_output_tokens: Option<u64>,
    pub output_token_limit: Option<u32>,
    pub usage: Usage,
    pub outcome: Option<String>,
    pub bound_violation: bool,
}

impl TurnAccounting {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let raw: Option<String> = row.get(4)?;
        let usage = raw
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        4,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            state: row.get(0)?,
            reserved_total_tokens: optional_tokens(row, 1)?,
            reserved_output_tokens: optional_tokens(row, 2)?,
            output_token_limit: row.get(3)?,
            usage,
            outcome: row.get(5)?,
            bound_violation: row.get(6)?,
        })
    }

    fn aggregate(&self, report: &mut BudgetReport) {
        match self.state.as_str() {
            "reserved" | "dispatched" => {
                report.usage.pending_turns += 1;
                report.reserved_total_tokens = report
                    .reserved_total_tokens
                    .saturating_add(self.reserved_total_tokens.unwrap_or(0));
                report.reserved_output_tokens = report
                    .reserved_output_tokens
                    .saturating_add(self.reserved_output_tokens.unwrap_or(0));
            }
            "not_dispatched" => report.usage.not_dispatched_turns += 1,
            _ => {
                report.usage.record(&self.usage);
                report.usage.bound_violations += u64::from(self.bound_violation);
                let known = self
                    .usage
                    .input_tokens
                    .unwrap_or(0)
                    .saturating_add(self.usage.output_tokens.unwrap_or(0));
                report.accounted_total_tokens = report.accounted_total_tokens.saturating_add(
                    if self.usage.kind == UsageKind::Measured {
                        self.usage
                            .total_tokens()
                            .unwrap_or_else(|| known.max(self.reserved_total_tokens.unwrap_or(0)))
                    } else {
                        known.max(self.reserved_total_tokens.unwrap_or(0))
                    },
                );
                report.accounted_output_tokens = report.accounted_output_tokens.saturating_add(
                    if self.usage.kind == UsageKind::Measured {
                        self.usage
                            .output_tokens
                            .unwrap_or(self.reserved_output_tokens.unwrap_or(0))
                    } else {
                        self.usage
                            .output_tokens
                            .unwrap_or(0)
                            .max(self.reserved_output_tokens.unwrap_or(0))
                    },
                );
            }
        }
    }
}

fn optional_tokens(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|n| u64::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, n)))
        .transpose()
}

const FILTER: &str = "WHERE (?1 IS NULL OR EXISTS(SELECT 1 FROM goal_sessions g WHERE g.session=t.session AND g.goal=?1)) AND (?2 IS NULL OR t.session=?2) AND (?3 IS NULL OR t.id=?3)";
const TURN_COLUMNS: &str = "i.state,i.reserved_total_tokens,i.reserved_output_tokens,i.output_token_limit,i.usage,i.outcome,i.bound_violation";

pub(super) fn report(db: &Connection, scope: Scope<'_>) -> Result<BudgetReport> {
    let (policy, deadline_unix_seconds) = scope.policy(db)?;
    let (goal, session, task) = scope.selectors();
    let args = params![goal, session, task];
    let attempts: i64 = db
        .query_row(
            &format!("SELECT coalesce(sum(t.attempts),0) FROM orchestration_tasks t {FILTER}"),
            args,
            |row| row.get(0),
        )
        .map_err(sql)?;
    let repair_attempts: i64 = db.query_row(&format!("SELECT count(*) FROM orchestration_attempts a JOIN orchestration_tasks t ON a.session=t.session AND a.task=t.id {FILTER} AND a.repair_run IS NOT NULL"), args, |row| row.get(0)).map_err(sql)?;
    let mut result = BudgetReport {
        scope: scope.label(),
        goal_id: goal.map(str::to_owned),
        session_id: session.map(str::to_owned),
        task_id: task.map(str::to_owned),
        policy,
        deadline_unix_seconds,
        attempts: attempts as u64,
        repair_attempts: repair_attempts as u64,
        ..Default::default()
    };
    let mut stmt = db.prepare(&format!("SELECT {TURN_COLUMNS} FROM inference_turns i JOIN orchestration_tasks t ON i.session=t.session AND i.task=t.id {FILTER}")).map_err(sql)?;
    let mut rows = 0_u64;
    for turn in stmt.query_map(args, TurnAccounting::read).map_err(sql)? {
        turn.map_err(sql)?.aggregate(&mut result);
        rows += 1;
    }
    // Pre-Phase-13 counters can include attempts for which no receipt was
    // ever produced. They remain unknown, including across superseded sessions.
    let historical = result.attempts.saturating_sub(rows);
    result.usage.unavailable_turns += historical;
    result.usage.unknown_output_turns += historical;
    if let Some(policy) = &result.policy {
        result.remaining_total_tokens = policy.max_total_tokens.map(|limit| {
            limit
                .saturating_sub(result.accounted_total_tokens)
                .saturating_sub(result.reserved_total_tokens)
        });
        result.remaining_output_tokens = policy.max_output_tokens.map(|limit| {
            limit
                .saturating_sub(result.accounted_output_tokens)
                .saturating_sub(result.reserved_output_tokens)
        });
        result.remaining_repair_attempts = policy
            .max_repair_attempts
            .map(|limit| u64::from(limit).saturating_sub(result.repair_attempts));
    }
    Ok(result)
}

fn reports(db: &Connection, session: &str, task: &str) -> Result<Vec<BudgetReport>> {
    let goal: Option<String> = db
        .query_row(
            "SELECT goal FROM goal_sessions WHERE session=?1",
            [session],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let mut reports = Vec::new();
    if let Some(goal) = &goal {
        reports.push(report(db, Scope::Goal(goal))?);
    }
    reports.push(report(db, Scope::Session(session))?);
    reports.push(report(db, Scope::Task(session, task))?);
    Ok(reports)
}

fn minimum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a.into_iter().chain(b).min()
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Permit {
    pub scopes: Vec<BudgetReport>,
    pub reserved_total_tokens: Option<u64>,
    pub reserved_output_tokens: Option<u64>,
    pub assigned_output_token_limit: Option<u32>,
    pub deadline_unix_seconds: u64,
    pub provider_attempts_remaining: u32,
    pub validation_attempts_remaining: u32,
    pub repair_attempts_remaining: u32,
}

pub(crate) enum Decision {
    Granted(Permit),
    Deferred(&'static str),
    Denied(&'static str),
}

pub(super) fn decide(
    db: &Connection,
    session: &str,
    task: &str,
    config: &Config,
    repair: bool,
    now: u64,
    counts: (u32, u32),
) -> Result<Decision> {
    let scopes = reports(db, session, task)?;
    let capability = UsageCapabilities::for_selection(config.providers.selected);
    let mut deadline = now.saturating_add(config.agents.timeout_seconds);
    let mut total = None;
    let mut output = None;
    let repairs = scopes
        .last()
        .expect("task scope")
        .repair_attempts
        .min(u64::from(u32::MAX)) as u32;
    let mut repair_remaining = config.agents.max_repair_attempts.saturating_sub(repairs);
    for scope in &scopes {
        if let Some(limit) = scope.deadline_unix_seconds {
            if limit <= now {
                return Ok(Decision::Denied("inference_deadline_exhausted"));
            }
            deadline = deadline.min(limit);
        }
        let Some(policy) = &scope.policy else {
            continue;
        };
        if policy.mode == BudgetMode::Strict {
            if policy.max_total_tokens.is_some()
                || (policy.max_output_tokens.is_some()
                    && capability.maximum_request_output_tokens.is_none())
            {
                return Ok(Decision::Denied("inference_enforcement_unavailable"));
            }
            if policy.max_output_tokens.is_some()
                && (scope.usage.unknown_output_turns != 0 || scope.usage.bound_violations != 0)
            {
                return Ok(Decision::Denied("inference_accounting_unavailable"));
            }
        }
        if let Some(remaining) = scope.remaining_repair_attempts {
            repair_remaining = repair_remaining.min(remaining.min(u64::from(u32::MAX)) as u32);
            if repair && remaining == 0 {
                return Ok(Decision::Denied("inference_repair_budget_exhausted"));
            }
        }
        if policy
            .max_total_tokens
            .is_some_and(|cap| scope.accounted_total_tokens >= cap)
            || policy
                .max_output_tokens
                .is_some_and(|cap| scope.accounted_output_tokens >= cap)
        {
            return Ok(Decision::Denied("inference_token_budget_exhausted"));
        }
        total = minimum(total, scope.remaining_total_tokens);
        output = minimum(output, scope.remaining_output_tokens);
    }
    if total == Some(0) || output == Some(0) {
        return Ok(Decision::Deferred(
            "Inference budget capacity is reserved by another provider turn.",
        ));
    }
    let assigned = capability.maximum_request_output_tokens.map(|cap| {
        u64::from(cap)
            .min(total.unwrap_or(u64::MAX))
            .min(output.unwrap_or(u64::MAX)) as u32
    });
    let reserved_output = output.map(|remaining| {
        remaining
            .min(assigned.map_or(u64::MAX, u64::from))
            .min(total.unwrap_or(u64::MAX))
    });
    Ok(Decision::Granted(Permit {
        scopes,
        reserved_total_tokens: total,
        reserved_output_tokens: reserved_output,
        assigned_output_token_limit: assigned,
        deadline_unix_seconds: deadline,
        provider_attempts_remaining: config
            .agents
            .max_attempts
            .saturating_sub(counts.0.saturating_add(1)),
        validation_attempts_remaining: config.agents.validation_limit().saturating_sub(counts.1),
        repair_attempts_remaining: if config.agents.repair_enabled {
            repair_remaining.saturating_sub(u32::from(repair))
        } else {
            0
        },
    }))
}

pub(super) fn reserve(
    db: &Connection,
    session: &str,
    task: &str,
    attempt: u32,
    permit: &Permit,
) -> Result<()> {
    db.execute("INSERT INTO inference_turns(session,task,attempt,state,reserved_total_tokens,reserved_output_tokens,output_token_limit) VALUES(?1,?2,?3,'reserved',?4,?5,?6)", params![session,task,attempt,permit.reserved_total_tokens.map(|n| n as i64),permit.reserved_output_tokens.map(|n| n as i64),permit.assigned_output_token_limit]).map_err(sql)?;
    Ok(())
}

pub(super) fn dispatch(db: &Connection, session: &str, task: &str, attempt: u32) -> Result<()> {
    if db.execute("UPDATE inference_turns SET state='dispatched' WHERE session=?1 AND task=?2 AND attempt=?3 AND state='reserved'", params![session,task,attempt]).map_err(sql)? != 1 {
        return Err(invalid("Provider dispatch has no pending inference reservation."));
    }
    Ok(())
}

pub(super) fn accounting(
    db: &Connection,
    session: &str,
    task: &str,
    attempt: u32,
) -> Result<Option<TurnAccounting>> {
    db.query_row(&format!("SELECT {TURN_COLUMNS} FROM inference_turns i WHERE session=?1 AND task=?2 AND attempt=?3"), params![session,task,attempt], TurnAccounting::read).optional().map_err(sql)
}

pub(super) fn settle(
    db: &Connection,
    session: &str,
    task: &str,
    attempt: u32,
    usage: &Usage,
    outcome: &str,
) -> Result<bool> {
    let Some(before) = accounting(db, session, task, attempt)? else {
        return Ok(false);
    };
    if !matches!(before.state.as_str(), "reserved" | "dispatched") {
        return Ok(before.bound_violation);
    }
    let scopes_before = reports(db, session, task)?;
    let dispatched = before.state == "dispatched";
    let violation = dispatched
        && usage.kind == UsageKind::Measured
        && before
            .output_token_limit
            .zip(usage.output_tokens)
            .is_some_and(|(limit, actual)| actual > u64::from(limit));
    let state = if dispatched {
        "settled"
    } else {
        "not_dispatched"
    };
    let raw = dispatched
        .then(|| {
            serde_json::to_string(usage).map_err(|_| invalid("Could not encode provider usage."))
        })
        .transpose()?;
    db.execute("UPDATE inference_turns SET state=?4,usage=?5,outcome=?6,bound_violation=?7 WHERE session=?1 AND task=?2 AND attempt=?3",params![session,task,attempt,state,raw,outcome,violation]).map_err(sql)?;
    let receipt = accounting(db, session, task, attempt)?.expect("settled inference receipt");
    let scopes_after = reports(db, session, task)?;
    journal::emit(
        db,
        Kind::InferenceUsage,
        if violation || (dispatched && usage.total_tokens().is_none()) {
            Severity::Warning
        } else {
            Severity::Info
        },
        Subject {
            session: Some(session),
            task: Some(task),
            attempt: Some(attempt),
            ..Default::default()
        },
        Some(if violation {
            "provider_output_bound_exceeded"
        } else {
            outcome
        }),
        json!({"accounting":receipt,"budgets":scopes_after}),
    )?;
    for (old, new) in scopes_before.iter().zip(&scopes_after) {
        if let Some(policy) = &new.policy {
            let level = |report: &BudgetReport| {
                [
                    (policy.max_total_tokens, report.accounted_total_tokens),
                    (policy.max_output_tokens, report.accounted_output_tokens),
                ]
                .into_iter()
                .filter_map(|(cap, used)| {
                    cap.map(|cap| {
                        if used >= cap {
                            2
                        } else if used >= cap.saturating_mul(4).div_ceil(5) {
                            1
                        } else {
                            0
                        }
                    })
                })
                .max()
                .unwrap_or(0)
            };
            if level(new) > level(old) {
                emit_budget(
                    db,
                    session,
                    task,
                    attempt,
                    if level(new) == 2 {
                        "inference_token_budget_exhausted"
                    } else {
                        "inference_budget_threshold"
                    },
                    new,
                )?;
            }
            if policy.mode == BudgetMode::Strict
                && policy.max_output_tokens.is_some()
                && (new.usage.unknown_output_turns > old.usage.unknown_output_turns || violation)
            {
                emit_budget(
                    db,
                    session,
                    task,
                    attempt,
                    "inference_accounting_unavailable",
                    new,
                )?;
            }
        }
    }
    Ok(violation)
}

fn emit_budget(
    db: &Connection,
    session: &str,
    task: &str,
    attempt: u32,
    reason: &str,
    budget: &BudgetReport,
) -> Result<()> {
    journal::emit(
        db,
        Kind::InferenceBudget,
        Severity::Warning,
        Subject {
            session: Some(session),
            task: Some(task),
            attempt: Some(attempt),
            ..Default::default()
        },
        Some(reason),
        json!({"budget":budget}),
    )
}

pub(super) fn denied(db: &Connection, session: &str, task: &str, reason: &str) -> Result<()> {
    let scopes = reports(db, session, task)?;
    journal::emit(
        db,
        Kind::InferenceBudget,
        Severity::Warning,
        Subject {
            session: Some(session),
            task: Some(task),
            ..Default::default()
        },
        Some(reason),
        json!({"budgets":scopes}),
    )
}

pub(super) fn encode_policy(policy: Option<&BudgetPolicy>) -> Result<Option<String>> {
    policy
        .map(|p| {
            p.validate()?;
            serde_json::to_string(p).map_err(|_| invalid("Could not encode inference budget."))
        })
        .transpose()
}

fn sql(_: rusqlite::Error) -> Error {
    invalid("Could not read or update inference accounting.")
}
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
