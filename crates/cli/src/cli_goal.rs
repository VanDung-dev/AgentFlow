use std::io::{self, Write};

use agentflow_core::{config::Config, error::Result, orchestration::goals};
use clap::Subcommand;

use crate::{output_error, write_json};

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
    } = action
    {
        let goal = goals::create(
            config,
            goals::Definition {
                external_id: external_id.as_deref(),
                objective,
                acceptance,
                deadline_unix_seconds: *deadline_unix_seconds,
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
    let (report, code) = match action {
        GoalAction::Status { id } | GoalAction::Report { id } => {
            (goals::report(config, id).await?, 0)
        }
        GoalAction::Complete { id, accept } => {
            let report = goals::complete(config, id, accept).await?;
            let code = u8::from(!report.completed());
            (report, code)
        }
        GoalAction::Create { .. } => unreachable!(),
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
