use std::fmt::{self, Display};

use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Observation<T> {
    Available { value: T },
    Unavailable { reason: String },
    Unsupported { reason: String },
}

impl<T> Observation<T> {
    pub fn available(value: T) -> Self {
        Self::Available { value }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    pub fn unsupported(reason: impl Into<String>) -> Self {
        Self::Unsupported {
            reason: reason.into(),
        }
    }

    pub fn as_value(&self) -> Option<&T> {
        match self {
            Self::Available { value } => Some(value),
            _ => None,
        }
    }
}

impl<T: Display> Display for Observation<T> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Available { value } => Display::fmt(value, out),
            Self::Unavailable { reason } => write!(out, "unavailable ({reason})"),
            Self::Unsupported { reason } => write!(out, "unsupported ({reason})"),
        }
    }
}
