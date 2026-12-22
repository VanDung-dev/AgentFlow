use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};

/// A budget restricts inference independently of validation resources.
/// Strict mode requires verifiable enforcement of every configured token cap.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetMode {
    #[default]
    Strict,
    BestEffort,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetPolicy {
    pub mode: BudgetMode,
    pub max_total_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub deadline_unix_seconds: Option<u64>,
    pub max_repair_attempts: Option<u32>,
}

impl BudgetPolicy {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.max_total_tokens.is_some_and(|n| n > 1_000_000_000_000)
            || self
                .max_output_tokens
                .is_some_and(|n| n > 1_000_000_000_000)
            || self
                .deadline_unix_seconds
                .is_some_and(|n| n > i64::MAX as u64)
            || self.max_repair_attempts.is_some_and(|n| n > 1_000_000)
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Inference budget exceeds the supported range.",
            ));
        }
        Ok(())
    }
}
