use serde::Serialize;
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Request {
    pub validation_run: String,
    pub validation_attempt: u32,
    pub provider_attempt: u32,
    pub revision: String,
    pub phase: String,
    pub exit_code: i32,
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Attempt {
    pub attempt: u32,
    pub source_commit: String,
    pub repair_run: Option<String>,
    pub provider_thread: Option<String>,
    pub intended_commit: Option<String>,
    pub result_commit: Option<String>,
    pub status: String,
    pub inference: Option<super::inference::TurnAccounting>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Limits {
    pub enabled: bool,
    pub provider_remaining: u32,
    pub validation_remaining: u32,
    pub repair_remaining: u32,
    pub deadline_unix_seconds: u64,
    pub goal_deadline_unix_seconds: Option<u64>,
}

impl Limits {
    pub(crate) fn denial(&self, now: u64) -> Option<&'static str> {
        if !self.enabled {
            Some("repair_disabled")
        } else if self.provider_remaining == 0
            || self.validation_remaining == 0
            || self.repair_remaining == 0
        {
            Some("repair_attempt_limit_exhausted")
        } else if self
            .goal_deadline_unix_seconds
            .is_some_and(|deadline| deadline <= now)
        {
            Some("repair_deadline_exhausted")
        } else {
            None
        }
    }
}
