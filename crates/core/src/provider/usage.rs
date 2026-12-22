use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Selection;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageKind {
    Measured,
    Estimated,
    #[default]
    Unavailable,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct Usage {
    pub kind: UsageKind,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
}

impl Usage {
    pub fn total_tokens(&self) -> Option<u64> {
        self.input_tokens?.checked_add(self.output_tokens?)
    }

    pub(super) fn normalize(selection: Selection, response: &Value) -> Self {
        let normalized = match selection {
            Selection::Codex => from_counts(
                count(&response["input_tokens"]),
                count(&response["output_tokens"]),
                count(&response["cached_input_tokens"]),
            ),
            Selection::Anthropic => anthropic(response),
            Selection::Ollama if response["done"] == true => from_counts(
                count(&response["prompt_eval_count"]),
                count(&response["eval_count"]),
                count(&response["prompt_eval_cached_count"]),
            ),
            Selection::Ollama => None,
        };
        normalized.unwrap_or_default()
    }
}

fn count(value: &Value) -> std::result::Result<Option<u64>, ()> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .filter(|value| *value <= 1_000_000_000_000)
        .map(Some)
        .ok_or(())
}

fn from_counts(
    input: std::result::Result<Option<u64>, ()>,
    output: std::result::Result<Option<u64>, ()>,
    cached: std::result::Result<Option<u64>, ()>,
) -> Option<Usage> {
    let input = input.ok()?;
    let output = output.ok()?;
    let cached = cached.ok()?;
    if cached
        .zip(input)
        .is_some_and(|(cached, input)| cached > input)
        || (input.is_none() && output.is_none())
    {
        return None;
    }
    Some(Usage {
        kind: UsageKind::Measured,
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
    })
}

fn anthropic(response: &Value) -> Option<Usage> {
    let usage = &response["usage"];
    let input = count(&usage["input_tokens"]).ok()?;
    let creation = count(&usage["cache_creation_input_tokens"]).ok()?;
    let cached = count(&usage["cache_read_input_tokens"]).ok()?;
    let total = input.and_then(|input| {
        input
            .checked_add(creation.unwrap_or(0))?
            .checked_add(cached.unwrap_or(0))
    });
    from_counts(
        Ok(total),
        count(&usage["output_tokens"]),
        cached.map_or(Ok(None), |n| Ok(Some(n))),
    )
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct UsageCapabilities {
    pub measured_usage: &'static str,
    pub estimated_usage: bool,
    pub maximum_request_output_tokens: Option<u32>,
    pub request_context_limit_tokens: Option<u32>,
    pub enforceable_total_token_limit: bool,
    pub external_subscription_quota: &'static str,
}

impl UsageCapabilities {
    pub(crate) fn for_selection(selection: Selection) -> Self {
        Self {
            measured_usage: "when_provider_reports",
            estimated_usage: false,
            maximum_request_output_tokens: (selection != Selection::Codex).then_some(4096),
            request_context_limit_tokens: (selection == Selection::Ollama).then_some(16384),
            enforceable_total_token_limit: false,
            external_subscription_quota: "unavailable",
        }
    }
}
