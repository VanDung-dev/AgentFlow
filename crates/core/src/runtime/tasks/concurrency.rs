use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    resources::{Pressure, Report, State},
    runtime::event_journal::{self as journal, Kind, Severity, Subject},
};

#[derive(Clone, Debug, Serialize)]
pub struct ConcurrencyStatus {
    pub schema_version: u32,
    pub session_id: Uuid,
    pub configured_max_workers: u32,
    pub requested_max_workers: u32,
    pub effective_max_workers: u32,
    pub project_provider_ceiling: u32,
    pub active_provider_turns: u32,
    pub project_active_provider_turns: u32,
    pub configured_max_workloads: u32,
    pub effective_docker_workloads: u32,
    pub active_docker_workloads: u32,
    pub project_active_docker_workloads: u32,
    pub resource_state: Option<State>,
    pub resource_pressure: Option<Pressure>,
    pub resource_sample_age_ms: Option<u64>,
    pub reason: &'static str,
    pub adaptive_concurrency: bool,
    pub provider_pause_resume: bool,
    pub aggregate_provider_memory_and_pids: bool,
}

impl ConcurrencyStatus {
    pub(crate) fn available(&self) -> u32 {
        self.effective_max_workers
            .saturating_sub(self.active_provider_turns)
            .min(
                self.project_provider_ceiling
                    .saturating_sub(self.project_active_provider_turns),
            )
    }
}

struct Settings {
    configured: u32,
    requested: Option<u32>,
    adaptive: bool,
    workloads: u32,
    max_age: u64,
    cooldown: u64,
    policy: String,
    observation_unavailable: bool,
}

impl Settings {
    fn read(db: &Connection, session: &str) -> Result<Option<Self>> {
        db.query_row(
            "SELECT configured_workers,requested_workers,adaptive,configured_workloads,sample_max_age_ms,cooldown_ms,resource_policy,observation_unavailable FROM session_concurrency WHERE session=?1",
            [session],
            |row| Ok(Self {
                configured: row.get(0)?, requested: row.get(1)?, adaptive: row.get(2)?,
                workloads: row.get(3)?, max_age: u64::from(row.get::<_, u32>(4)?), cooldown: u64::from(row.get::<_, u32>(5)?), policy: row.get(6)?, observation_unavailable: row.get(7)?,
            }),
        ).optional().map_err(sql)
    }

    fn configure(db: &Connection, session: &str, config: &Config) -> Result<()> {
        db.execute(
            "INSERT INTO session_concurrency(session,configured_workers,adaptive,configured_workloads,sample_max_age_ms,cooldown_ms,resource_policy)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(session) DO UPDATE SET configured_workers=excluded.configured_workers,
             requested_workers=min(requested_workers,excluded.configured_workers),
             adaptive=excluded.adaptive,configured_workloads=excluded.configured_workloads,
             sample_max_age_ms=excluded.sample_max_age_ms,cooldown_ms=excluded.cooldown_ms,resource_policy=excluded.resource_policy",
            params![session, config.agents.max_workers, config.agents.adaptive_concurrency,
                config.resources.max_workloads, (config.resources.monitor_interval_seconds * 3000) as u32,
                (config.resources.cooldown_seconds * 1000) as u32, resource_policy(config)?],
        ).map_err(sql)?;
        Ok(())
    }
}

pub(crate) fn resource_policy(config: &Config) -> Result<String> {
    serde_json::to_string(&(&config.resources, &config.storage))
        .map_err(|_| invalid("Could not encode resource policy."))
}

pub(crate) fn configure(db: &Connection, session: &str, config: &Config, now: u64) -> Result<()> {
    Settings::configure(db, session, config)?;
    publish(db, session, now)?;
    Ok(())
}

pub(crate) fn request(
    db: &Connection,
    session: &str,
    config: &Config,
    ceiling: u32,
    now: u64,
) -> Result<ConcurrencyStatus> {
    if Settings::read(db, session)?.is_none() {
        let known: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM orchestration_sessions WHERE id=?1)",
                [session],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !known {
            return Err(invalid("The orchestration session is not registered."));
        }
        Settings::configure(db, session, config)?;
    }
    let settings = Settings::read(db, session)?.expect("configured session");
    if ceiling > settings.configured {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Requested provider ceiling exceeds the session's configured max_workers.",
        ));
    }
    db.execute(
        "UPDATE session_concurrency SET requested_workers=?2 WHERE session=?1",
        params![session, ceiling],
    )
    .map_err(sql)?;
    publish(db, session, now)
}

#[derive(Clone, Copy)]
struct ResourceLimit {
    provider: u32,
    docker: u32,
    state: Option<State>,
    pressure: Option<Pressure>,
    age: Option<u64>,
    reason: &'static str,
}

impl ResourceLimit {
    fn unavailable(reason: &'static str) -> Self {
        Self {
            provider: 0,
            docker: 0,
            state: None,
            pressure: None,
            age: None,
            reason,
        }
    }

    fn from_report(report: &Report, settings: &Settings, now: u64) -> Self {
        let age = now.saturating_sub(report.sample.measured_at_ms);
        let mut limit = Self {
            provider: report.provider_ceiling(
                settings.configured,
                settings.adaptive,
                settings.cooldown,
            ),
            docker: report.capacity.workloads.min(settings.workloads),
            state: Some(report.state),
            pressure: Some(report.pressure),
            age: Some(age),
            reason: match report.state {
                State::Normal => "normal",
                State::Pressure => "resource_pressure",
                State::Throttled => "resource_throttled",
                State::Critical => "resource_critical",
                State::Recovery => "resource_recovery",
            },
        };
        if age > settings.max_age || report.sample.measured_at_ms > now {
            limit.provider = 0;
            limit.docker = 0;
            limit.reason = "resource_sample_stale";
        } else if report.state == State::Normal && limit.provider == 0 {
            limit.reason = "provider_memory_floor";
        }
        limit
    }

    fn restrict(&mut self, other: Self) {
        if (other.provider, other.docker) < (self.provider, self.docker)
            || (other.provider == self.provider && other.state == Some(State::Critical))
        {
            self.state = other.state;
            self.pressure = other.pressure;
            self.reason = other.reason;
        }
        self.provider = self.provider.min(other.provider);
        self.docker = self.docker.min(other.docker);
        self.age = self.age.max(other.age);
    }
}

fn resource_limit(db: &Connection, settings: &Settings, now: u64) -> Result<ResourceLimit> {
    let mut query = db.prepare(
        "SELECT engine,current_json,policy,
         EXISTS(SELECT 1 FROM runs r JOIN reservations a ON a.run=r.id WHERE a.released_at IS NULL AND r.engine=resource_status.engine)
         FROM resource_status ORDER BY engine",
    ).map_err(sql)?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .map_err(sql)?;
    let mut latest = None;
    let mut active: Option<ResourceLimit> = None;
    for row in rows {
        let (_, raw, policy, held) = row.map_err(sql)?;
        let report: Report =
            serde_json::from_str(&raw).map_err(|_| invalid("Invalid resource observation."))?;
        if policy != settings.policy {
            if held {
                return Ok(ResourceLimit::unavailable("resource_policy_conflict"));
            }
            continue;
        }
        let limit = ResourceLimit::from_report(&report, settings, now);
        if latest
            .as_ref()
            .is_none_or(|(at, _)| report.sample.measured_at_ms >= *at)
        {
            latest = Some((report.sample.measured_at_ms, limit));
        }
        if held {
            if let Some(current) = &mut active {
                current.restrict(limit);
            } else {
                active = Some(limit);
            }
        }
    }
    let missing: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs r JOIN reservations a ON a.run=r.id WHERE a.released_at IS NULL AND NOT EXISTS(SELECT 1 FROM resource_status s WHERE s.engine=r.engine))",
        [], |row| row.get(0),
    ).map_err(sql)?;
    if missing {
        return Ok(ResourceLimit::unavailable("resource_sample_unavailable"));
    }
    let Some((_, mut result)) = latest else {
        return Ok(ResourceLimit::unavailable("resource_sample_unavailable"));
    };
    if let Some(active) = active {
        result.restrict(active);
    }
    Ok(result)
}

pub(crate) fn status(
    db: &Connection,
    session: &str,
    now: u64,
) -> Result<Option<ConcurrencyStatus>> {
    let Some(settings) = Settings::read(db, session)? else {
        return Ok(None);
    };
    let requested = settings.requested.unwrap_or(settings.configured);
    let (project_active, active, hard_cap): (u32, u32, u32) = db.query_row(
        "SELECT count(*),count(CASE WHEN session=?1 THEN 1 END),coalesce(min(agent_limit),?2) FROM orchestration_tasks WHERE state='running'",
        params![session, settings.configured], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).map_err(sql)?;
    let (docker_active, session_docker): (u32,u32) = db.query_row(
        "SELECT count(*),count(CASE WHEN r.session=?1 THEN 1 END) FROM reservations a JOIN runs r ON r.id=a.run WHERE a.released_at IS NULL",
        [session], |row| Ok((row.get(0)?,row.get(1)?)),
    ).map_err(sql)?;
    let conflicting: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_tasks t JOIN session_concurrency c ON c.session=t.session WHERE t.state='running' AND c.resource_policy!=?1)",
        [&settings.policy], |row| row.get(0),
    ).map_err(sql)?;
    let limit = if conflicting {
        ResourceLimit::unavailable("resource_policy_conflict")
    } else if settings.observation_unavailable {
        ResourceLimit::unavailable("resource_observation_unavailable")
    } else {
        resource_limit(db, &settings, now)?
    };
    let project_cap = settings.configured.min(hard_cap).min(limit.provider);
    let effective = requested.min(project_cap);
    let reason = if requested == 0 {
        "operator_paused"
    } else if project_cap < requested {
        if project_cap < limit.provider {
            "project_provider_ceiling"
        } else {
            limit.reason
        }
    } else if requested < settings.configured {
        "operator_ceiling"
    } else {
        limit.reason
    };
    Ok(Some(ConcurrencyStatus {
        schema_version: 1,
        session_id: Uuid::parse_str(session).map_err(|_| invalid("Invalid session identity."))?,
        configured_max_workers: settings.configured,
        requested_max_workers: requested,
        effective_max_workers: effective,
        project_provider_ceiling: project_cap,
        active_provider_turns: active,
        project_active_provider_turns: project_active,
        configured_max_workloads: settings.workloads,
        effective_docker_workloads: limit.docker,
        active_docker_workloads: session_docker,
        project_active_docker_workloads: docker_active,
        resource_state: limit.state,
        resource_pressure: limit.pressure,
        resource_sample_age_ms: limit.age,
        reason,
        adaptive_concurrency: settings.adaptive,
        provider_pause_resume: false,
        aggregate_provider_memory_and_pids: false,
    }))
}

fn sessions(db: &Connection) -> Result<Vec<String>> {
    let mut query = db.prepare(
        "SELECT c.session FROM session_concurrency c WHERE EXISTS(SELECT 1 FROM orchestration_tasks t WHERE t.session=c.session AND t.state NOT IN ('passed','failed','cancelled','blocked')) ORDER BY c.session",
    ).map_err(sql)?;
    query
        .query_map([], |row| row.get(0))
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)
}

pub(crate) fn active_sessions(db: &Connection, now: u64) -> Result<Vec<ConcurrencyStatus>> {
    sessions(db)?
        .into_iter()
        .map(|id| {
            status(db, &id, now)?.ok_or_else(|| invalid("Missing session concurrency settings."))
        })
        .collect()
}

pub(crate) fn observation_failed(db: &Connection, session: &str, now: u64) -> Result<()> {
    db.execute(
        "UPDATE session_concurrency SET observation_unavailable=1 WHERE session=?1",
        [session],
    )
    .map_err(sql)?;
    publish(db, session, now)?;
    Ok(())
}

pub(crate) fn observed(db: &Connection, policy: &str, now: u64) -> Result<()> {
    db.execute("UPDATE session_concurrency SET observation_unavailable=0 WHERE resource_policy=?1 AND observation_unavailable=1", [policy]).map_err(sql)?;
    publish_all(db, now)
}

pub(crate) fn publish_all(db: &Connection, now: u64) -> Result<()> {
    for session in sessions(db)? {
        publish(db, &session, now)?;
    }
    Ok(())
}

pub(crate) fn publish(db: &Connection, session: &str, now: u64) -> Result<ConcurrencyStatus> {
    let status = status(db, session, now)?
        .ok_or_else(|| invalid("Missing session concurrency settings."))?;
    // Age and running counts are observations, not admission decisions. Task
    // transitions already record the starts and releases of provider slots.
    let decision = json!([
        status.configured_max_workers,
        status.requested_max_workers,
        status.effective_max_workers,
        status.project_provider_ceiling,
        status.configured_max_workloads,
        status.effective_docker_workloads,
        status.resource_state,
        status.reason,
        status.adaptive_concurrency,
    ])
    .to_string();
    let changed = db.execute(
        "UPDATE session_concurrency SET last_event=?2 WHERE session=?1 AND last_event IS NOT ?2",
        params![session, decision],
    ).map_err(sql)?;
    if changed != 0 {
        let severity = match status.resource_state {
            Some(State::Critical) => Severity::Critical,
            Some(State::Pressure | State::Throttled) => Severity::Warning,
            _ if status.effective_max_workers == 0 => Severity::Warning,
            _ => Severity::Info,
        };
        journal::emit(
            db,
            Kind::SessionConcurrency,
            severity,
            Subject {
                session: Some(session),
                ..Default::default()
            },
            Some(status.reason),
            serde_json::to_value(&status)
                .map_err(|_| invalid("Could not encode concurrency event."))?,
        )?;
    }
    Ok(status)
}

fn sql(_: rusqlite::Error) -> Error {
    invalid("Could not read or update session concurrency.")
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
