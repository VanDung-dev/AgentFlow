use std::{path::PathBuf, time::Duration};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::{
        registry::{self, Registry},
        snapshot::read_session,
    },
    project,
};

pub use crate::execution::journal::{Event, EventReason, Severity};

const BATCH: u32 = 256;
const REPLAY_INTERVAL: Duration = Duration::from_millis(200);

/// A cursor belongs to the selected registry. Each consumer keeps its own
/// continuation sequence and reads committed records without changing tasks.
pub struct EventStream {
    registry: Registry,
    session: Uuid,
    cursor: u64,
    state_root: PathBuf,
}

impl EventStream {
    pub fn open(config: &Config, session: Uuid, after: u64) -> Result<Self> {
        let state_root = registry::state_path(config.execution.state_dir.as_deref())?;
        let registry = Registry::open(Some(&state_root), false)?;
        if !registry.event_session_registered(session)? {
            // A local worktree-only session can be watched before orchestration
            // initializes its rows. Verify its canonical ownership manifest.
            let valid = config.project.as_ref().is_some_and(|context| {
                let path = context
                    .worktree_root()
                    .join(format!("session-{}", session.simple()))
                    .join("session.json");
                read_session(&path).is_ok_and(|manifest| {
                    manifest.session_id == session
                        && project::validate_session(config, &manifest).is_ok()
                })
            });
            if !valid {
                return Err(Error::new(
                    ErrorCode::InvalidWorkspace,
                    "Session is not registered in this project.",
                ));
            }
        }
        if after > i64::MAX as u64 {
            return Err(Error::new(
                ErrorCode::InvalidArguments,
                "Event cursor exceeds the supported range.",
            ));
        }
        Ok(Self {
            registry,
            session,
            cursor: after,
            state_root,
        })
    }

    pub fn next_batch(&mut self) -> Result<Vec<Event>> {
        let events = self
            .registry
            .events_after(self.session, self.cursor, BATCH)?;
        if let Some(last) = events.last() {
            self.cursor = last.sequence;
        }
        Ok(events)
    }

    pub async fn sleep_for_events() {
        tokio::time::sleep(REPLAY_INTERVAL).await;
    }
}

#[derive(Clone, Copy)]
pub enum Until {
    Terminal,
    ActionRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatus {
    Matched,
    Timeout,
    Interrupted,
}

#[derive(Debug, Serialize)]
pub struct WaitReport {
    pub schema_version: u32,
    pub state_root: PathBuf,
    pub session_id: Uuid,
    pub status: WaitStatus,
    pub next_cursor: u64,
    pub session_exit_code: Option<u8>,
    pub event: Option<Event>,
    pub observed_at_ms: u64,
    pub event_latency_ms: Option<u64>,
}

impl WaitReport {
    pub fn exit_code(&self) -> u8 {
        match self.status {
            WaitStatus::Matched => 0,
            WaitStatus::Timeout => 75,
            WaitStatus::Interrupted => 130,
        }
    }
}

pub async fn wait(
    config: &Config,
    session: Uuid,
    after: u64,
    until: Until,
    timeout: Option<Duration>,
) -> Result<WaitReport> {
    EventStream::open(config, session, after)?
        .wait_until(until, timeout, tokio::signal::ctrl_c())
        .await
}

impl EventStream {
    async fn wait_until(
        mut self,
        until: Until,
        timeout: Option<Duration>,
        interrupt: impl std::future::Future<Output = std::io::Result<()>>,
    ) -> Result<WaitReport> {
        let deadline = timeout
            .map(|timeout| {
                tokio::time::Instant::now()
                    .checked_add(timeout)
                    .ok_or_else(|| {
                        Error::new(
                            ErrorCode::InvalidArguments,
                            "Wait timeout exceeds the supported range.",
                        )
                    })
            })
            .transpose()?;
        tokio::pin!(interrupt);
        loop {
            tokio::select! {biased;signal=&mut interrupt=>{signal.map_err(|_|Error::new(ErrorCode::Io,"Could not install the event-wait interrupt handler."))?;return self.report(WaitStatus::Interrupted,None);},()=std::future::ready(())=>{}}
            // A replayed event returns its own sequence, even if a batch
            // includes later rows. Check the deadline between batches as well.
            let events = self.next_batch()?;
            let full_batch = events.len() == BATCH as usize;
            for event in events {
                if event.terminal()
                    || (matches!(until, Until::ActionRequired) && event.action_required())
                {
                    return self.report(WaitStatus::Matched, Some(event));
                }
            }
            if full_batch && deadline.is_none_or(|deadline| deadline > tokio::time::Instant::now())
            {
                continue;
            }
            if self
                .registry
                .event_terminal_outcome(self.session)?
                .is_some()
            {
                return self.report(WaitStatus::Matched, None);
            }
            let until_tick = deadline.map_or_else(
                || tokio::time::Instant::now() + REPLAY_INTERVAL,
                |deadline| deadline.min(tokio::time::Instant::now() + REPLAY_INTERVAL),
            );
            if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
                return self.report(WaitStatus::Timeout, None);
            }
            tokio::select! {
                biased;
                signal=&mut interrupt=>{
                    signal.map_err(|_|Error::new(ErrorCode::Io,"Could not install the event-wait interrupt handler."))?;
                    return self.report(WaitStatus::Interrupted,None);
                }
                ()=tokio::time::sleep_until(until_tick)=>{}
            }
        }
    }

    fn report(&self, status: WaitStatus, event: Option<Event>) -> Result<WaitReport> {
        let cursor = event.as_ref().map_or(self.cursor, |event| event.sequence);
        let outcome = self.registry.event_terminal_outcome(self.session)?;
        let observed_at_ms = crate::resources::now_ms();
        let event_latency_ms = event
            .as_ref()
            .map(|event| observed_at_ms.saturating_sub(event.recorded_at_ms));
        Ok(WaitReport {
            schema_version: 1,
            state_root: self.state_root.clone(),
            session_id: self.session,
            status,
            next_cursor: cursor,
            session_exit_code: outcome,
            event,
            observed_at_ms,
            event_latency_ms,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/orchestration/events.rs"]
mod tests;
