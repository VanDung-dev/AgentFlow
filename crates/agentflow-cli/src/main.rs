mod human;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use agentflow_core::{
    config::Config,
    discovery,
    error::{Error, ErrorCode, Result},
    worktree,
};
use clap::{Parser, Subcommand, error::ErrorKind};
use serde::Serialize;

#[derive(Parser)]
#[command(
    name = "agentflow",
    version,
    about = "Inspect local capabilities and prepare isolated Git workspaces."
)]
struct Cli {
    /// Emit versioned JSON. Errors are written to stderr.
    #[arg(long, global = true)]
    json: bool,
    /// Load an explicit TOML policy file.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Inspect or use the Git checkout at this directory.
    #[arg(long, global = true, default_value = ".")]
    repo: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Inspect host, Docker, Git, and installed provider executables.
    Doctor,
    /// Manage dedicated Git worktrees.
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
}

#[derive(Subcommand)]
enum WorktreeAction {
    /// Create a session and dedicated branches and worktrees at committed HEAD.
    Create {
        /// Existing external directory for the new session, or git.workspace_root.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Number of independent worktrees to create.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=i64::from(worktree::MAX_WORKTREES_PER_REQUEST)))]
        count: u16,
    },
}

#[derive(Serialize)]
struct ErrorReport<'a> {
    schema_version: u32,
    error: &'a Error,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            return if error.print().is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        Err(error) => {
            if std::env::args_os().any(|argument| argument == "--json") {
                return report_error(
                    true,
                    &Error::new(
                        ErrorCode::InvalidArguments,
                        "Invalid command arguments. See agentflow --help.",
                    ),
                );
            }
            let _ = error.print();
            return ExitCode::from(2);
        }
    };
    let json = cli.json;
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => Err(if signal.is_ok() {
            Error::new(ErrorCode::Cancelled, "Operation interrupted. Any started worktree session is preserved under its workspace root.")
        } else {
            Error::new(ErrorCode::Io, "Could not install the interrupt handler.")
        }),
        output = execute(cli) => output,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => report_error(json, &error),
    }
}

async fn execute(cli: Cli) -> Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    let directory = cli
        .repo
        .canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidPath,
                "The selected repository path must be an accessible directory.",
            )
        })?;
    match cli.command {
        Action::Doctor => {
            let report = discovery::discover(&directory, &config).await;
            let mut output = io::stdout().lock();
            if cli.json {
                write_json(&mut output, &report)
            } else {
                human::doctor(&mut output, &report)
            }
        }
        Action::Worktree {
            action: WorktreeAction::Create { root, count },
        } => {
            let session = worktree::create(&directory, &config, root.as_deref(), count).await?;
            let mut output = io::stdout().lock();
            if cli.json {
                write_json(&mut output, &session)
            } else {
                human::worktrees(&mut output, &session)
            }
        }
    }
    .map_err(|_| Error::new(ErrorCode::Io, "Could not write command output."))
}

fn report_error(json: bool, error: &Error) -> ExitCode {
    let mut output = io::stderr().lock();
    if json {
        let _ = write_json(
            &mut output,
            &ErrorReport {
                schema_version: 1,
                error,
            },
        );
    } else {
        let _ = writeln!(output, "{error}");
    }
    ExitCode::from(match error.code {
        ErrorCode::InvalidArguments | ErrorCode::InvalidConfig | ErrorCode::InvalidPath => 2,
        ErrorCode::Cancelled => 130,
        _ => 1,
    })
}

fn write_json(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer_pretty(&mut *writer, value)?;
    writeln!(writer)
}
