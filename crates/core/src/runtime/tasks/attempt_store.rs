use rusqlite::{Connection, OptionalExtension, params};

use super::repair_model::{Attempt, Limits, Request};
use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
};

pub(super) fn history(db: &Connection, session: &str, task: &str) -> Result<Vec<Attempt>> {
    let mut query = db.prepare("SELECT attempt,source_commit,repair_run,provider_thread,intended_commit,result_commit,status FROM orchestration_attempts WHERE session=?1 AND task=?2 ORDER BY attempt").map_err(sql)?;
    let mut history = query
        .query_map(params![session, task], |row| {
            Ok(Attempt {
                attempt: row.get(0)?,
                source_commit: row.get(1)?,
                repair_run: row.get(2)?,
                provider_thread: row.get(3)?,
                intended_commit: row.get(4)?,
                result_commit: row.get(5)?,
                status: row.get(6)?,
                inference: None,
            })
        })
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)?;
    for attempt in &mut history {
        attempt.inference = super::inference::accounting(db, session, task, attempt.attempt)?;
    }
    Ok(history)
}

pub(super) fn latest_request(
    db: &Connection,
    session: &str,
    task: &str,
) -> Result<Option<Request>> {
    db.query_row("SELECT validation_run,validation_attempt,provider_attempt,revision,phase,exit_code,fingerprint FROM repair_requests WHERE session=?1 AND task=?2 ORDER BY validation_attempt DESC LIMIT 1",params![session,task],|row|Ok(Request{validation_run:row.get(0)?,validation_attempt:row.get(1)?,provider_attempt:row.get(2)?,revision:row.get(3)?,phase:row.get(4)?,exit_code:row.get(5)?,fingerprint:row.get(6)?})).optional().map_err(sql)
}

pub(super) fn limits(
    db: &Connection,
    session: &str,
    task: &str,
    config: &Config,
) -> Result<Limits> {
    let (provider, validation, repairs, goal_deadline): (u32,u32,u32,Option<i64>)=db.query_row("SELECT t.attempts,t.validation_attempts,(SELECT count(*) FROM orchestration_attempts a WHERE a.session=t.session AND a.task=t.id AND a.repair_run IS NOT NULL),(SELECT g.deadline_unix_seconds FROM goal_sessions s JOIN goals g ON g.id=s.goal WHERE s.session=t.session) FROM orchestration_tasks t WHERE t.session=?1 AND t.id=?2",params![session,task],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).map_err(sql)?;
    let goal_deadline = goal_deadline.and_then(|value| u64::try_from(value).ok());
    let turn_deadline = crate::resources::now_ms() / 1000 + config.agents.timeout_seconds;
    Ok(Limits {
        enabled: config.agents.repair_enabled,
        provider_remaining: config.agents.max_attempts.saturating_sub(provider),
        validation_remaining: config.agents.validation_limit().saturating_sub(validation),
        repair_remaining: if config.agents.repair_enabled {
            config.agents.max_repair_attempts.saturating_sub(repairs)
        } else {
            0
        },
        deadline_unix_seconds: goal_deadline
            .map_or(turn_deadline, |deadline| deadline.min(turn_deadline)),
        goal_deadline_unix_seconds: goal_deadline,
    })
}

pub(super) fn repeated(
    db: &Connection,
    session: &str,
    task: &str,
    request: &Request,
) -> Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM repair_requests WHERE session=?1 AND task=?2 AND fingerprint=?3)",params![session,task,request.fingerprint],|row|row.get(0)).map_err(sql)
}

pub(super) fn record_request(
    db: &Connection,
    session: &str,
    task: &str,
    request: &Request,
) -> Result<()> {
    db.execute("INSERT INTO repair_requests(session,task,validation_run,validation_attempt,provider_attempt,revision,phase,exit_code,fingerprint) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![session,task,request.validation_run,request.validation_attempt,request.provider_attempt,request.revision,request.phase,request.exit_code,request.fingerprint]).map_err(sql)?;
    Ok(())
}

pub(super) fn start(
    db: &Connection,
    session: &str,
    task: &str,
    attempt: u32,
    source: &str,
    repair_run: Option<&str>,
) -> Result<()> {
    db.execute("INSERT INTO orchestration_attempts(session,task,attempt,source_commit,repair_run,status) VALUES(?1,?2,?3,?4,?5,'started')",params![session,task,attempt,source,repair_run]).map_err(sql)?;
    Ok(())
}

pub(super) fn intent(db: &Connection, session: &str, task: &str, revision: &str) -> Result<()> {
    let changed=db.execute("UPDATE orchestration_attempts SET intended_commit=?3 WHERE session=?1 AND task=?2 AND attempt=(SELECT attempts FROM orchestration_tasks WHERE session=?1 AND id=?2 AND state='applying' AND cancel_requested=0) AND status='proposal' AND (intended_commit IS NULL OR intended_commit=?3)",params![session,task,revision]).map_err(sql)?;
    if changed != 1 {
        return Err(Error::new(
            ErrorCode::InvalidTransition,
            "Could not persist the exact intended worker commit.",
        ));
    }
    Ok(())
}

pub(super) fn progress(
    db: &Connection,
    session: &str,
    task: &str,
    attempt: u32,
    status: &str,
    revision: Option<&str>,
    thread: Option<&str>,
) -> Result<()> {
    db.execute("UPDATE orchestration_attempts SET status=?4,result_commit=coalesce(?5,result_commit),provider_thread=coalesce(?6,provider_thread) WHERE session=?1 AND task=?2 AND attempt=?3",params![session,task,attempt,status,revision,thread]).map_err(sql)?;
    Ok(())
}

fn sql(_: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::Registry,
        "Could not read or update provider attempt history.",
    )
}
