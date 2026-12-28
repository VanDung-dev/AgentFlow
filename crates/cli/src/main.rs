mod cli_goal;
mod cli_quality;
mod guard;
mod human;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use agentflow_core::{
    config::Config,
    discovery,
    error::{Error, ErrorCode, Result},
    evidence, execution, migration, orchestration, project, provider, recovery, worktree,
};
use clap::{Parser, Subcommand, ValueEnum, error::ErrorKind};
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
    /// Load an explicit TOML policy file. Defaults to ./.agentflow.toml when present.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Inspect or use the Git checkout at this directory.
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Initialize or verify the private project state at the invocation directory.
    Init,
    /// Preview or apply migration from an explicit legacy registry.
    Migrate {
        #[arg(long)]
        from_state: PathBuf,
        /// Include legacy worktree-only sessions from this directory.
        #[arg(long)]
        from_worktrees: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
    },
    /// Inspect host, Docker, Git, and installed provider executables.
    Doctor,
    /// Build and test the committed source of a managed worker in Docker.
    Run {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        worker: String,
        /// Full immutable ID of a preloaded Linux image with /bin/sh. Defaults to validation.base_image.
        #[arg(long)]
        base_image: Option<String>,
        /// Defaults to validation.build_script.
        #[arg(long)]
        build_script: Option<String>,
        /// Defaults to validation.test_script.
        #[arg(long)]
        test_script: Option<String>,
        /// Priority used to choose which workload to stop under pressure.
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u8).range(0..=100))]
        priority: u8,
        /// Keep retrying for this long while resource pressure defers the run.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=3600))]
        wait_seconds: u64,
    },
    /// Read the last resource report and active reservations from the local registry.
    Status,
    /// Inspect or manage durable validation evidence.
    Evidence {
        #[command(subcommand)]
        action: EvidenceAction,
    },
    /// Require validated worker commits before Git moves an ordinary branch.
    Guard {
        #[command(subcommand)]
        action: GuardAction,
    },
    /// Run quality gates and record independent review or final approval.
    Quality(cli_quality::QualityOptions),
    /// Prepare and verify an integration proposal.
    Integrate(cli_quality::IntegrationOptions),
    /// Create, inspect or explicitly complete a Goal.
    Goal {
        #[command(subcommand)]
        action: cli_goal::GoalAction,
    },
    /// Coordinate the tasks of an AgentFlow worktree session.
    Orchestrate {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        plan: PathBuf,
        /// Authorize sending task context and accessible source to the selected provider.
        #[arg(long)]
        allow_remote_inference: bool,
        /// Supervise recoverable resource deferrals until progress or external action is required.
        #[arg(long)]
        wait: bool,
        /// Bind this immutable session plan to a local or external Goal ID.
        #[arg(long)]
        goal: Option<String>,
        /// Replace an earlier terminal session of this Goal while preserving its history.
        #[arg(long, requires = "goal")]
        supersedes: Option<uuid::Uuid>,
    },
    /// Read or control one orchestration session.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Inspect the selected provider's capabilities without starting inference.
    Provider {
        #[arg(long)]
        verify_sandbox: bool,
    },
    /// Preview or apply cleanup for one registered run.
    Gc {
        #[arg(long)]
        run: uuid::Uuid,
        #[arg(long)]
        apply: bool,
    },
    /// Inspect interrupted operations or apply verified recovery actions.
    Recover {
        /// Include a worktree session even if it has never used the registry.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Reconcile the registry and clean eligible Docker objects according to policy.
        #[arg(long)]
        apply: bool,
    },
    /// Manage dedicated Git worktrees.
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
}

#[derive(Subcommand)]
enum SessionAction {
    /// Read lifecycle states and validation references.
    Status {
        #[arg(long)]
        id: uuid::Uuid,
    },
    /// Retrieve the durable session report and verified evidence references.
    Report {
        #[arg(long)]
        id: uuid::Uuid,
    },
    /// Replay committed events as JSON Lines, optionally following new records.
    Watch {
        #[arg(long)]
        id: uuid::Uuid,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long)]
        follow: bool,
        /// Output complete JSON Lines (also the default format for watch).
        #[arg(long)]
        jsonl: bool,
    },
    /// Wait for terminal completion or a condition requiring external action.
    Wait {
        #[arg(long)]
        id: uuid::Uuid,
        #[arg(long, value_enum, default_value = "terminal")]
        until: WaitCondition,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long)]
        timeout_seconds: Option<u64>,
    },
    /// Set the session's ceiling for new provider turns (zero pauses admission).
    Concurrency {
        #[arg(long)]
        id: uuid::Uuid,
        #[arg(long)]
        max_workers: u32,
    },
    /// Request cancellation of a session or one explicitly selected task.
    Cancel {
        #[arg(long)]
        id: uuid::Uuid,
        #[arg(long)]
        task: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum WaitCondition {
    Terminal,
    ActionRequired,
}

#[derive(Subcommand)]
enum GuardAction {
    /// Install or refresh the repository's reference-transaction hook.
    Install,
}

#[derive(Subcommand)]
enum EvidenceAction {
    /// Find a passing run with intact evidence for one exact commit. Fails if there is none.
    Verify {
        /// Full commit ID.
        #[arg(long)]
        revision: String,
    },
    Show {
        #[arg(long)]
        run: uuid::Uuid,
    },
    Pin {
        #[arg(long)]
        run: uuid::Uuid,
    },
    Gc {
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum WorktreeAction {
    /// Create a session and dedicated branches and worktrees at committed HEAD.
    Create {
        /// Explicit legacy external workspace root. New projects use local state.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Number of independent worktrees to create.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=i64::from(worktree::MAX_WORKTREES_PER_REQUEST)))]
        count: u16,
        /// Local branch intended for integration. Defaults to the source branch if attached.
        #[arg(long)]
        target_branch: Option<String>,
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
    let result = if matches!(
        cli.command,
        Action::Run { .. }
            | Action::Orchestrate { .. }
            | Action::Session {
                action: SessionAction::Watch { .. } | SessionAction::Wait { .. }
            }
            | Action::Quality(cli_quality::QualityOptions {
                action: cli_quality::QualityAction::Check { .. },
                ..
            })
    ) {
        execute(cli).await
    } else {
        tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => Err(if signal.is_ok() {
            Error::new(ErrorCode::Cancelled, "Operation interrupted. Any started worktree session is preserved under its workspace root.")
        } else {
            Error::new(ErrorCode::Io, "Could not install the interrupt handler.")
        }),
            output = execute(cli) => output,
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => report_error(json, &error),
    }
}

async fn execute(cli: Cli) -> Result<u8> {
    let invocation = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|_| {
            Error::new(
                ErrorCode::InvalidPath,
                "The invocation directory is inaccessible.",
            )
        })?;
    let mut config = Config::load_local(cli.config.as_deref(), &invocation)?;
    if matches!(
        cli.command,
        Action::Orchestrate {
            allow_remote_inference: false,
            ..
        }
    ) {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Use --allow-remote-inference to authorize sending the task and accessible source to the selected provider.",
        ));
    }
    if config.quality.is_none() && matches!(cli.command, Action::Quality(_) | Action::Integrate(_))
    {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "An explicit trusted [quality] policy is required. Pass --config or place .agentflow.toml in the invocation directory.",
        ));
    }
    if let Action::Migrate {
        from_state,
        from_worktrees,
        apply,
    } = &cli.command
    {
        let report = migration::run(
            &invocation,
            cli.repo.as_deref().unwrap_or(&invocation),
            &config,
            from_state,
            from_worktrees.as_deref(),
            *apply,
        )
        .await?;
        let mut output = io::stdout().lock();
        if cli.json {
            write_json(&mut output, &report)
        } else {
            (|| -> io::Result<()> {
                writeln!(
                    output,
                    "Migration {}: {}",
                    if report.applied { "applied" } else { "preview" },
                    report.destination.display()
                )?;
                for session in &report.sessions {
                    writeln!(
                        output,
                        "  {} {} {}",
                        session.session_id,
                        session.state,
                        session.reason.as_deref().unwrap_or("")
                    )?;
                }
                Ok(())
            })()
        }
        .map_err(output_error)?;
        return Ok(0);
    }
    let root = match &cli.command {
        Action::Worktree {
            action: WorktreeAction::Create { root, .. },
        } => root.as_deref(),
        _ => None,
    };
    let legacy = config.execution.state_dir.is_some()
        || config.git.workspace_root.is_some()
        || root.is_some();
    let selected = cli.repo.as_deref();
    if legacy {
        if matches!(cli.command, Action::Init) {
            return Err(Error::new(
                ErrorCode::InvalidArguments,
                "Project initialization requires the local layout. Remove explicit legacy state and workspace overrides.",
            ));
        }
        if matches!(cli.command, Action::Worktree { .. }) {
            if project::contains_state(&invocation) {
                return Err(Error::new(
                    ErrorCode::InvalidWorkspace,
                    "Cannot create a worktree session from managed state.",
                ));
            }
            project::reject_legacy_override(&invocation)?;
        }
        for path in [
            config.execution.state_dir.as_deref(),
            config.git.workspace_root.as_deref(),
            root,
        ]
        .into_iter()
        .flatten()
        {
            project::reject_legacy_override(path)?;
        }
        if config.execution.state_dir.is_none()
            && !matches!(
                cli.command,
                Action::Worktree { .. } | Action::Doctor | Action::Provider { .. }
            )
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Legacy registry operations require an explicit execution.state_dir.",
            ));
        }
    } else {
        let initialize = matches!(
            cli.command,
            Action::Init
                | Action::Worktree { .. }
                | Action::Goal {
                    action: cli_goal::GoalAction::Create { .. }
                }
        );
        let state = invocation.join(".agentflow");
        let observational = matches!(cli.command, Action::Doctor | Action::Provider { .. });
        if !observational || project::read_binding(&state)?.is_some() {
            let context = project::resolve(&invocation, selected, &config, initialize).await?;
            config.bind_project(&context);
        } else if matches!(cli.command, Action::Doctor) {
            config.execution.state_dir = Some(state);
        }
    }
    match &cli.command {
        Action::Init => {
            let context = config
                .project
                .as_ref()
                .expect("initialized project context");
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, context)
            } else {
                writeln!(
                    out,
                    "Project {}\nState root {}\nRepository {}",
                    context.project_id,
                    context.state_root.display(),
                    context.repository.display()
                )
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Recover { manifest, apply } => {
            let result = recovery::run(&config, manifest.as_deref(), *apply).await?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &result)
            } else {
                human::recovery(&mut out, &result)
            }
            .map_err(output_error)?;
            return Ok(result.exit_code());
        }
        Action::Guard {
            action: GuardAction::Install,
        } => {
            let project = config.project.as_ref().ok_or_else(|| {
                Error::new(
                    ErrorCode::InvalidConfig,
                    "The merge guard requires project-local state.",
                )
            })?;
            let hook = guard::install(project)?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &serde_json::json!({"hook":hook}))
            } else {
                writeln!(out, "Installed {}", hook.display())
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Quality(options) => return cli_quality::execute(&config, options, cli.json).await,
        Action::Integrate(options) => {
            return cli_quality::integrate(&config, options, cli.json).await;
        }
        Action::Goal { action } => return cli_goal::execute(&config, action, cli.json).await,
        Action::Orchestrate {
            manifest,
            plan,
            allow_remote_inference,
            wait,
            goal,
            supersedes,
        } => {
            let binding = goal
                .as_deref()
                .map(|goal| orchestration::goals::BindingRequest {
                    goal,
                    supersedes: *supersedes,
                });
            let result = orchestration::run_with_goal(
                &config,
                plan,
                manifest,
                *allow_remote_inference,
                *wait,
                binding,
            )
            .await?;
            report_session(cli.json, &result)?;
            return Ok(result.exit_code());
        }
        Action::Session {
            action: SessionAction::Status { id },
        } => {
            let result = orchestration::status(&config, *id)?;
            report_session(cli.json, &result)?;
            return Ok(0);
        }
        Action::Session {
            action: SessionAction::Report { id },
        } => {
            let report = orchestration::session_report(&config, *id).await?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &report)
            } else {
                writeln!(out, "{}", report.markdown)
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Session {
            action:
                SessionAction::Watch {
                    id,
                    after,
                    follow,
                    jsonl: _,
                },
        } => return watch_session(&config, *id, *after, *follow).await,
        Action::Session {
            action:
                SessionAction::Wait {
                    id,
                    until,
                    after,
                    timeout_seconds,
                },
        } => {
            let report = orchestration::events::wait(
                &config,
                *id,
                *after,
                match until {
                    WaitCondition::Terminal => orchestration::events::Until::Terminal,
                    WaitCondition::ActionRequired => orchestration::events::Until::ActionRequired,
                },
                timeout_seconds.map(Duration::from_secs),
            )
            .await?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &report)
            } else {
                writeln!(
                    out,
                    "Session {} {:?}, cursor {}, underlying exit {:?}",
                    report.session_id, report.status, report.next_cursor, report.session_exit_code
                )
            }
            .map_err(output_error)?;
            return Ok(report.exit_code());
        }
        Action::Evidence { action } => {
            let mut out = io::stdout().lock();
            match action {
                EvidenceAction::Verify { revision } => {
                    let run = evidence::verified_run(&config, revision)?;
                    if cli.json {
                        write_json(
                            &mut out,
                            &serde_json::json!({"revision":revision,"run_id":run}),
                        )
                    } else {
                        writeln!(out, "Commit {revision} passed in run {run}.")
                    }
                }
                EvidenceAction::Show { run } => {
                    let report = evidence::show(&config, *run)?;
                    if cli.json {
                        write_json(&mut out, &report)
                    } else {
                        human::stored_evidence(&mut out, &report)
                    }
                }
                EvidenceAction::Pin { run } => {
                    let count = evidence::pin(&config, *run)?;
                    if cli.json {
                        write_json(&mut out, &serde_json::json!({"run_id":run,"pinned":count}))
                    } else {
                        writeln!(out, "Pinned {count} evidence file(s).")
                    }
                }
                EvidenceAction::Gc { apply } => {
                    let report = evidence::gc(&config, *apply)?;
                    if cli.json {
                        write_json(&mut out, &report)
                    } else {
                        writeln!(
                            out,
                            "{} {} evidence file(s).",
                            if *apply { "Removed" } else { "Eligible" },
                            report.files.len()
                        )
                    }
                }
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Session {
            action: SessionAction::Concurrency { id, max_workers },
        } => {
            let result = orchestration::set_concurrency(&config, *id, *max_workers)?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &result)
            } else {
                human::concurrency(&mut out, &result)
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Session {
            action: SessionAction::Cancel { id, task },
        } => {
            let result = orchestration::cancel(&config, *id, task.as_deref())?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &result)
            } else {
                writeln!(
                    out,
                    "Requested cancellation for {} task(s).",
                    result.cancellation_requests
                )
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Provider { verify_sandbox } => {
            let report = provider::inspect(&config, *verify_sandbox).await?;
            let mut out = io::stdout().lock();
            if cli.json {
                write_json(&mut out, &report)
            } else {
                writeln!(
                    out,
                    "{} using independent sessions. Sandbox {}.",
                    report.provider, report.sandbox_probe
                )
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Run {
            manifest,
            worker,
            base_image,
            build_script,
            test_script,
            priority,
            wait_seconds,
        } => {
            let defaults = &config.validation;
            let result = run_when_admitted(
                &config,
                Duration::from_secs(*wait_seconds),
                execution::RunRequest {
                    manifest,
                    worker,
                    base_image: setting(base_image, &defaults.base_image, "base_image")?,
                    build_script: setting(build_script, &defaults.build_script, "build_script")?,
                    test_script: setting(test_script, &defaults.test_script, "test_script")?,
                    priority: *priority,
                    expected_revision: None,
                    task: None,
                    attempt: None,
                },
            )
            .await?;
            let mut output = io::stdout().lock();
            let formatted = if cli.json {
                write_json(&mut output, &result)
            } else {
                human::execution(&mut output, &result)
            };
            formatted.map_err(output_error)?;
            return Ok(result.exit_code());
        }
        Action::Status => {
            let result = execution::status(&config)?;
            let mut output = io::stdout().lock();
            if cli.json {
                write_json(&mut output, &result)
            } else {
                human::resource_status(&mut output, &result)
            }
            .map_err(output_error)?;
            return Ok(0);
        }
        Action::Gc { run, apply } => {
            let result = execution::gc(&config, *run, *apply).await?;
            let mut output = io::stdout().lock();
            let formatted = if cli.json {
                write_json(&mut output, &result)
            } else {
                human::cleanup(&mut output, &result)
            };
            formatted.map_err(output_error)?;
            return Ok(result.exit_code());
        }
        _ => {}
    }
    let directory = config
        .project
        .as_ref()
        .map(|context| context.repository.as_path())
        .or(selected)
        .unwrap_or(invocation.as_path())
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
            action:
                WorktreeAction::Create {
                    root,
                    count,
                    target_branch,
                },
        } => {
            let session = worktree::create_with_target(
                &directory,
                &config,
                root.as_deref(),
                count,
                target_branch.as_deref(),
            )
            .await?;
            let mut output = io::stdout().lock();
            if cli.json {
                write_json(&mut output, &session)
            } else {
                human::worktrees(&mut output, &session)
            }
        }
        _ => unreachable!(),
    }
    .map(|()| 0)
    .map_err(output_error)
}

fn report_session(json: bool, report: &orchestration::SessionStatus) -> Result<()> {
    let mut out = io::stdout().lock();
    if json {
        write_json(&mut out, report)
    } else {
        human::orchestration(&mut out, report)
    }
    .map_err(output_error)
}

async fn watch_session(config: &Config, id: uuid::Uuid, after: u64, follow: bool) -> Result<u8> {
    let mut stream = orchestration::events::EventStream::open(config, id, after)?;
    let mut output = io::stdout().lock();
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        tokio::select! {biased;signal=&mut interrupt=>{signal.map_err(|_|Error::new(ErrorCode::Io,"Could not install the event-watch interrupt handler."))?;return Ok(130);},()=std::future::ready(())=>{}}
        let events = stream.next_batch()?;
        if events.is_empty() {
            if !follow {
                return Ok(0);
            }
            tokio::select! {
                biased;
                signal=&mut interrupt=>{signal.map_err(|_|Error::new(ErrorCode::Io,"Could not install the event-watch interrupt handler."))?;return Ok(130);}
                ()=orchestration::events::EventStream::sleep_for_events()=>{}
            }
        } else {
            for event in events {
                serde_json::to_writer(&mut output, &event)
                    .map_err(|_| output_error(io::Error::other("Could not write event")))?;
                writeln!(output)
                    .and_then(|()| output.flush())
                    .map_err(output_error)?;
            }
        }
    }
}

/// Only a deferral is retried: it means nothing was started.
async fn run_when_admitted(
    config: &Config,
    wait: Duration,
    request: execution::RunRequest<'_>,
) -> Result<execution::RunReport> {
    let started = Instant::now();
    // One listener for the whole wait: Tokio keeps the signal, so an interrupt during an attempt is not lost.
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        match execution::run(config, request).await {
            Err(error) if error.code == ErrorCode::ResourceDeferred && started.elapsed() < wait => {
            }
            result => return result,
        }
        tokio::select! {
            _ = &mut interrupt => {
                return Err(Error::new(ErrorCode::Cancelled, "Stopped waiting for resources."));
            }
            () = tokio::time::sleep(Duration::from_secs(config.resources.monitor_interval_seconds)) => {}
        }
    }
}

fn setting<'a>(
    argument: &'a Option<String>,
    default: &'a Option<String>,
    name: &str,
) -> Result<&'a str> {
    argument.as_deref().or(default.as_deref()).ok_or_else(|| {
        Error::new(
            ErrorCode::InvalidArguments,
            format!(
                "Pass --{} or set validation.{name} in .agentflow.toml.",
                name.replace('_', "-")
            ),
        )
    })
}

fn output_error(_: io::Error) -> Error {
    Error::new(ErrorCode::Io, "Could not write command output.")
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
        ErrorCode::ResourceDeferred => 75,
        _ => 1,
    })
}

fn write_json(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer_pretty(&mut *writer, value)?;
    writeln!(writer)
}
