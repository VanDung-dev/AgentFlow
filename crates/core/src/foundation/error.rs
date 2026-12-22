use std::{fmt, path::PathBuf};

use serde::Serialize;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArguments,
    InvalidConfig,
    InvalidPath,
    GitUnavailable,
    NotRepository,
    DirtyRepository,
    NoCommit,
    UnsupportedRepository,
    UnsafeWorkspaceRoot,
    GitFailed,
    Io,
    Timeout,
    Cancelled,
    DockerUnavailable,
    DockerFailed,
    Registry,
    Busy,
    InvalidWorkspace,
    UnsafeResource,
    ResourceDeferred,
    ResourcePressure,
    InvalidPlan,
    ProviderUnavailable,
    ProviderFailed,
    InferenceBudget,
    ScopeViolation,
    InvalidTransition,
    GateBlocked,
    InvalidAttestation,
    IntegrationConflict,
}

#[derive(Debug, Serialize)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_manifest: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_exit_code: Option<i32>,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            session_manifest: None,
            tool_exit_code: None,
        }
    }

    pub(crate) fn with_manifest(mut self, path: PathBuf) -> Self {
        self.session_manifest = Some(path);
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)?;
        if let Some(code) = self.tool_exit_code {
            write!(formatter, " (tool exited {code})")?;
        }
        if let Some(path) = &self.session_manifest {
            write!(
                formatter,
                " Inspect the preserved session manifest at {}.",
                path.display()
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}
