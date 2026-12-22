use std::io::{self, Write};

use agentflow_core::{
    config::{
        Config,
        inference::{BudgetMode, BudgetPolicy},
    },
    error::Result,
    orchestration::goals,
};
use clap::{Subcommand, ValueEnum};

use crate::{output_error, write_json};

#[derive(Clone, Copy, ValueEnum)]
pub enum InferenceBudgetMode {
    Strict,
    BestEffort,
}

#[derive(Subcommand)]
pub enum GoalAction {
    /// Create a project-local Goal with explicit acceptance criteria.
    Create {
        #[arg(long)]
        external_id: Option<String>,
        #[arg(long)]
        objective: String,
        #[arg(long, required = true)]
        acceptance: Vec<String>,
        #[arg(long)]
        deadline_unix_seconds: Option<u64>,
        #[arg(long)]
        max_total_tokens: Option<u64>,
        #[arg(long)]
        max_output_tokens: Option<u64>,
        #[arg(long)]
        max_repair_attempts: Option<u32>,
        #[arg(long, value_enum, default_value = "strict")]
        budget_mode: InferenceBudgetMode,
    },
    /// Retrieve the compact inference budget and usage summary.
    Budget {
        #[arg(long)]
        id: String,
    },
    /// Retrieve the Goal and its current verification status.
    Status {
        #[arg(long)]
        id: String,
    },
    /// Retrieve session, task, evidence and proposal details.
    Report {
        #[arg(long)]
        id: String,
    },
    /// Confirm every criterion and verify current integration proposals.
    Complete {
        #[arg(long)]
        id: String,
        /// One-based acceptance criterion number. Repeat for each confirmed criterion.
        #[arg(long)]
        accept: Vec<usize>,
    },
}

pub async fn execute(config: &Config, action: &GoalAction, json: bool) -> Result<u8> {
    if let GoalAction::Create {
        external_id,
        objective,
        acceptance,
        deadline_unix_seconds,
        max_total_tokens,
        max_output_tokens,
        max_repair_attempts,
        budget_mode,
    } = action
    {
        let inference_budget = (max_total_tokens.is_some()
            || max_output_tokens.is_some()
            || max_repair_attempts.is_some())
        .then_some(BudgetPolicy {
            mode: match budget_mode {
                InferenceBudgetMode::Strict => BudgetMode::Strict,
                InferenceBudgetMode::BestEffort => BudgetMode::BestEffort,
            },
            max_total_tokens: *max_total_tokens,
            max_output_tokens: *max_output_tokens,
            max_repair_attempts: *max_repair_attempts,
            deadline_unix_seconds: None,
        });
        let goal = goals::create(
            config,
            goals::Definition {
                external_id: external_id.as_deref(),
                objective,
                acceptance,
                deadline_unix_seconds: *deadline_unix_seconds,
                inference_budget,
            },
        )?;
        let mut out = io::stdout().lock();
        if json {
            write_json(&mut out, &goal)
        } else {
            writeln!(out, "Created Goal {}\n{}", goal.id, goal.objective)
        }
        .map_err(output_error)?;
        return Ok(0);
    }
    if let GoalAction::Budget { id } = action {
        let budget = goals::budget(config, id)?;
        let mut out = io::stdout().lock();
        if json {
            write_json(&mut out, &budget)
        } else {
            writeln!(out, "Goal {} inference: {:?} total tokens ({}); {} provider attempts. Remaining accounted total {:?}, output {:?}.",
                id, budget.usage.total_tokens(), budget.usage.availability(), budget.attempts, budget.remaining_total_tokens, budget.remaining_output_tokens)
        }.map_err(output_error)?;
        return Ok(0);
    }
    let (report, code) = match action {
        GoalAction::Status { id } | GoalAction::Report { id } => {
            (goals::report(config, id).await?, 0)
        }
        GoalAction::Complete { id, accept } => {
            let report = goals::complete(config, id, accept).await?;
            let code = u8::from(!report.completed());
            (report, code)
        }
        GoalAction::Create { .. } | GoalAction::Budget { .. } => unreachable!(),
    };
    let mut out = io::stdout().lock();
    if json {
        write_json(&mut out, &report)
    } else {
        writeln!(out, "{}", report.summary())
    }
    .map_err(output_error)?;
    Ok(code)
}
