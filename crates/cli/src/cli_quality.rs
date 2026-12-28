use std::{
    io::{self, Write},
    path::PathBuf,
};

use agentflow_core::{
    config::Config,
    error::Result,
    quality::{self, CandidateState, Kind},
};
use clap::{Args, Subcommand, ValueEnum};
use uuid::Uuid;

use crate::{output_error, write_json};

#[derive(Args)]
pub struct QualityOptions {
    /// Original worker-session manifest.
    #[arg(long)]
    manifest: PathBuf,
    #[command(subcommand)]
    pub action: QualityAction,
}

#[derive(Subcommand)]
pub enum QualityAction {
    /// Bind the session to the explicitly configured quality policy.
    Init,
    /// Execute and record the configured Docker checks.
    Check {
        /// Worker ID or integration candidate UUID.
        #[arg(long)]
        subject: String,
    },
    /// Report evidence and eligibility for the current revision.
    Status {
        #[arg(long)]
        subject: String,
    },
    /// Emit an unsigned statement for an enrolled review or final approval signer.
    Statement {
        #[arg(long)]
        subject: String,
        #[arg(long)]
        signer: String,
        #[arg(long, value_enum)]
        kind: DecisionKind,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        approve_protected_changes: bool,
    },
    /// Verify and record an OpenSSH-signed statement.
    Record {
        #[arg(long)]
        statement: PathBuf,
        #[arg(long)]
        signature: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum DecisionKind {
    Review,
    Approval,
}

impl From<DecisionKind> for Kind {
    fn from(kind: DecisionKind) -> Self {
        match kind {
            DecisionKind::Review => Self::Review,
            DecisionKind::Approval => Self::Approval,
        }
    }
}

#[derive(Args)]
pub struct IntegrationOptions {
    /// Original worker-session manifest.
    #[arg(long)]
    manifest: PathBuf,
    #[command(subcommand)]
    action: IntegrationAction,
}

#[derive(Subcommand)]
enum IntegrationAction {
    /// Merge eligible workers in order into a dedicated integration checkout.
    Prepare {
        #[arg(long, required = true)]
        worker: Vec<String>,
        /// Explicitly select or refresh the local integration target for a new candidate.
        #[arg(long)]
        target_branch: Option<String>,
    },
    /// Continue after staging a conflict resolution in the integration checkout.
    Resume {
        #[arg(long)]
        candidate: Uuid,
    },
    /// Produce an approved merge proposal for the verified integration revision.
    Proposal {
        #[arg(long)]
        candidate: Uuid,
    },
    /// Verify the current proposal and fast-forward a clean target checkout.
    Apply {
        #[arg(long)]
        candidate: Uuid,
    },
}

pub async fn execute(config: &Config, options: &QualityOptions, wants_json: bool) -> Result<u8> {
    let manifest = &options.manifest;
    match &options.action {
        QualityAction::Init => {
            let result = quality::initialize(config, manifest).await?;
            let mut output = io::stdout().lock();
            if wants_json {
                write_json(&mut output, &result)
            } else {
                writeln!(
                    output,
                    "Bound quality policy {} to session {} at {}",
                    result.policy_sha256, result.session, result.base_revision
                )
            }
            .map_err(output_error)?;
            Ok(0)
        }
        QualityAction::Check { subject } => {
            let result = quality::check(config, manifest, subject).await?;
            let code = result.check_exit_code();
            show(&result, wants_json)?;
            Ok(code)
        }
        QualityAction::Status { subject } => {
            let result = quality::status(config, manifest, subject).await?;
            show(&result, wants_json)?;
            Ok(result.exit_code())
        }
        QualityAction::Statement {
            subject,
            signer,
            kind,
            reject,
            approve_protected_changes,
        } => {
            let result = quality::statement(
                config,
                manifest,
                quality::StatementRequest {
                    subject,
                    signer,
                    kind: (*kind).into(),
                    approve: !reject,
                    approve_protected_changes: *approve_protected_changes,
                },
            )
            .await?;
            write_json(&mut io::stdout().lock(), &result).map_err(output_error)?;
            Ok(0)
        }
        QualityAction::Record {
            statement,
            signature,
        } => {
            let result = quality::record(config, manifest, statement, signature).await?;
            show(&result, wants_json)?;
            Ok(0)
        }
    }
}

fn show(report: &quality::Report, wants_json: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    let result = if wants_json {
        write_json(&mut out, report)
    } else {
        quality_lines(&mut out, report)
    };
    result.map_err(output_error)
}

fn quality_lines(out: &mut impl Write, report: &quality::Report) -> io::Result<()> {
    writeln!(
        out,
        "Quality gates for {} at {}",
        report.subject, report.revision
    )?;
    for result in &report.gates {
        writeln!(
            out,
            "  {:?} {:?} ({})",
            result.gate,
            result.status,
            if result.required {
                "required"
            } else {
                "optional"
            }
        )?;
        if let Some(reason) = &result.reason {
            writeln!(out, "    {reason}")?;
        }
        if let Some(run) = &result.execution_run {
            writeln!(out, "    Execution {run}")?;
        }
    }
    writeln!(out, "  Eligible {}", report.eligible)
}

pub async fn integrate(
    config: &Config,
    options: &IntegrationOptions,
    wants_json: bool,
) -> Result<u8> {
    let manifest = &options.manifest;
    let candidate = match &options.action {
        IntegrationAction::Prepare {
            worker,
            target_branch,
        } => {
            quality::prepare_integration_for_target(
                config,
                manifest,
                worker,
                target_branch.as_deref(),
            )
            .await?
        }
        IntegrationAction::Resume { candidate } => {
            quality::resume_integration(config, manifest, *candidate).await?
        }
        IntegrationAction::Proposal { candidate } => {
            let proposal = quality::proposal(config, manifest, *candidate).await?;
            let mut out = io::stdout().lock();
            if wants_json {
                write_json(&mut out, &proposal)
            } else {
                writeln!(
                    out,
                    "Verified merge proposal {} at {} from base {}",
                    proposal.candidate.id, proposal.candidate.revision, proposal.base_revision
                )
                .and_then(|()| {
                    crate::human::target(
                        &mut out,
                        proposal
                            .candidate
                            .provenance
                            .as_ref()
                            .and_then(|origin| origin.target.as_ref()),
                    )
                })
                .and_then(|()| {
                    writeln!(
                        out,
                        "  Apply with: agentflow integrate --manifest {} apply --candidate {}",
                        manifest.display(),
                        proposal.candidate.id
                    )
                })
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        IntegrationAction::Apply { candidate } => {
            let applied = quality::apply_integration(config, manifest, *candidate).await?;
            let mut out = io::stdout().lock();
            if wants_json {
                write_json(&mut out, &applied)
            } else {
                writeln!(
                    out,
                    "Applied candidate {} to branch {} at {} (previous {})",
                    applied.candidate, applied.branch, applied.revision, applied.previous_revision
                )
            }
            .map_err(output_error)?;
            return Ok(0);
        }
    };
    let mut out = io::stdout().lock();
    if wants_json {
        write_json(&mut out, &candidate)
    } else {
        writeln!(
            out,
            "Integration candidate {} {:?} at {}",
            candidate.id, candidate.state, candidate.revision
        )
        .and_then(|()| writeln!(out, "  Worktree {:?}", candidate.worktree))
        .and_then(|()| {
            crate::human::target(
                &mut out,
                candidate
                    .provenance
                    .as_ref()
                    .and_then(|origin| origin.target.as_ref()),
            )
        })
    }
    .map_err(output_error)?;
    Ok(u8::from(candidate.state != CandidateState::Merged))
}
