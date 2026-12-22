use std::{
    fmt::Display,
    io::{self, Write},
};

use agentflow_core::{discovery::Report, observation::Observation, worktree::Session};

pub fn recovery(out: &mut impl Write, report: &agentflow_core::recovery::Report) -> io::Result<()> {
    writeln!(
        out,
        "Recovery {}",
        if report.applied { "applied" } else { "preview" }
    )?;
    if let Some(engine) = &report.docker.engine {
        writeln!(out, "Docker Engine {engine}")?;
    }
    if let Some(error) = &report.docker.error {
        writeln!(out, "Docker inventory: {error}")?;
    }
    for run in &report.docker.runs {
        writeln!(out, "  Run {} {}", run.id, run.state)?;
        for entry in &run.resources {
            writeln!(
                out,
                "    {} {}{}",
                entry.role,
                entry.action,
                if entry.stopped { " (stopped)" } else { "" }
            )?;
        }
    }
    for orphan in &report.docker.unclaimed {
        writeln!(
            out,
            "  Unclaimed {} {} preserved",
            orphan.kind, orphan.reference
        )?;
    }
    for session in &report.worktrees {
        writeln!(out, "Session {} {:?}", session.id, session.manifest)?;
        if let Some(error) = &session.error {
            writeln!(out, "  {error}")?;
        }
        for workspace in &session.workspaces {
            writeln!(
                out,
                "  {} {} {:?}{}",
                workspace.worker,
                workspace.state,
                workspace.path,
                if workspace.manifest_reconciled {
                    " (manifest reconciled)"
                } else {
                    ""
                }
            )?;
        }
    }
    for coordinator in &report.orchestration {
        writeln!(
            out,
            "Coordinator {} {} {:?}",
            coordinator.session,
            if coordinator.active {
                "active lease"
            } else {
                "interrupted tasks"
            },
            coordinator.interrupted_tasks
        )?;
    }
    for assessment in &report.quality {
        writeln!(
            out,
            "Assessment {} for {} {}",
            assessment.id,
            assessment.subject,
            if assessment.active {
                "active lease"
            } else {
                "interrupted"
            }
        )?;
    }
    for candidate in &report.integrations {
        writeln!(
            out,
            "Integration {} {} at {} (next input {})",
            candidate.id, candidate.state, candidate.revision, candidate.next_member
        )?;
    }
    for run in &report.unpublished_evidence {
        writeln!(
            out,
            "Run {run} has unpublished evidence; existing files are preserved."
        )?;
    }
    for temporary in &report.temporary {
        writeln!(
            out,
            "Temporary directory {} {}",
            temporary.name, temporary.action
        )?;
    }
    Ok(())
}

pub fn concurrency(
    out: &mut impl Write,
    status: &agentflow_core::orchestration::ConcurrencyStatus,
) -> io::Result<()> {
    writeln!(
        out,
        "Session {} provider turns: {} active, {} effective, {} requested, {} configured",
        status.session_id,
        status.active_provider_turns,
        status.effective_max_workers,
        status.requested_max_workers,
        status.configured_max_workers
    )?;
    writeln!(
        out,
        "Project provider turns: {} active / {}; Docker workloads: {} active / {} effective / {} configured",
        status.project_active_provider_turns,
        status.project_provider_ceiling,
        status.project_active_docker_workloads,
        status.effective_docker_workloads,
        status.configured_max_workloads
    )?;
    writeln!(
        out,
        "Admission: {} (resource sample age {:?} ms)",
        status.reason, status.resource_sample_age_ms
    )
}

pub fn orchestration(
    out: &mut impl Write,
    report: &agentflow_core::orchestration::SessionStatus,
) -> io::Result<()> {
    writeln!(out, "Orchestration session {}", report.session_id)?;
    if let Some(goal) = &report.goal_id {
        writeln!(out, "Goal {goal}")?;
    }
    if let Some(limits) = &report.concurrency {
        concurrency(out, limits)?;
    }
    writeln!(
        out,
        "Inference: {:?} measured total tokens ({}); {} provider attempts, remaining accounted total {:?}, output {:?}",
        report.inference.usage.total_tokens(),
        report.inference.usage.availability(),
        report.inference.attempts,
        report.inference.remaining_total_tokens,
        report.inference.remaining_output_tokens
    )?;
    for task in &report.tasks {
        writeln!(out, "  {} ({}) {:?}", task.id, task.worker, task.state)?;
        if let Some(detail) = &task.detail {
            writeln!(out, "    {detail}")?;
        }
        if let Some(run) = &task.validation_run {
            writeln!(out, "    Validation run {run}")?;
        }
    }
    Ok(())
}

pub fn resource_status(
    out: &mut impl Write,
    status: &agentflow_core::execution::ResourceStatus,
) -> io::Result<()> {
    let held = status.reserved;
    line(out, "State root", status.state_root.display())?;
    if let Some(id) = status.project_id {
        line(out, "Project", id)?;
    }
    writeln!(
        out,
        "Reserved {} workload(s), {} millicores, {} memory bytes, {} estimated disk bytes",
        held.workloads, held.cpu_millis, held.memory_bytes, held.storage_bytes
    )?;
    if status.unknown_reservations != 0 {
        writeln!(
            out,
            "  Unknown legacy reservations {}",
            status.unknown_reservations
        )?;
    }
    for limits in &status.concurrency {
        concurrency(out, limits)?;
    }
    for engine in &status.engines {
        let view = &engine.report;
        writeln!(
            out,
            "Engine {} {:?} (sample Unix ms {})",
            engine.engine_id, view.state, view.sample.measured_at_ms
        )?;
        writeln!(
            out,
            "  CPU {:?}, memory {:?}, storage {:?}, telemetry {:?}",
            view.pressure.cpu, view.pressure.memory, view.pressure.storage, view.pressure.telemetry
        )?;
    }
    Ok(())
}

pub fn stored_evidence(
    out: &mut impl Write,
    report: &agentflow_core::evidence::RunEvidence,
) -> io::Result<()> {
    writeln!(
        out,
        "Run {} · {} · {}",
        report.run_id, report.revision, report.state
    )?;
    writeln!(out, "State root {}", report.state_root.display())?;
    for phase in [("Build", &report.build), ("Test", &report.test)] {
        writeln!(
            out,
            "{}: {}",
            phase.0,
            phase
                .1
                .as_ref()
                .and_then(|value| value.get("status"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unavailable")
        )?;
    }
    for file in &report.files {
        writeln!(
            out,
            "  {} {} {}",
            file.kind,
            file.status,
            file.relative_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        )?;
    }
    if report.files.is_empty() {
        writeln!(out, "{}", report.historical_logs)?;
    }
    Ok(())
}

pub fn execution(
    out: &mut impl Write,
    report: &agentflow_core::execution::RunReport,
) -> io::Result<()> {
    writeln!(out, "Run {} at {}", report.run_id, report.source_commit)?;
    writeln!(
        out,
        "  Docker Engine {} ({})",
        report.engine_version, report.engine_architecture
    )?;
    for (label, evidence) in [("Build", &report.build), ("Test", &report.test)] {
        writeln!(
            out,
            "  {label} {:?}, exit {:?}",
            evidence.status, evidence.exit_code
        )?;
    }
    if let Some(error) = &report.failure {
        writeln!(out, "  {error}")?;
    }
    for entry in &report.cleanup {
        writeln!(out, "  Cleanup {} {}", entry.role, entry.action)?;
    }
    Ok(())
}

pub fn cleanup(
    out: &mut impl Write,
    report: &agentflow_core::execution::CleanupReport,
) -> io::Result<()> {
    let mode = if report.dry_run { "preview" } else { "apply" };
    writeln!(out, "Cleanup {mode} for run {}", report.run_id)?;
    for entry in &report.entries {
        writeln!(out, "  {} {}", entry.role, entry.action)?;
    }
    Ok(())
}

fn show<T>(
    out: &mut impl Write,
    label: &str,
    observation: &Observation<T>,
    value: impl FnOnce(&mut dyn Write, &T) -> io::Result<()>,
) -> io::Result<()> {
    match observation {
        Observation::Available { value: observed } => value(out, observed),
        Observation::Unavailable { reason } => writeln!(out, "  {label} unavailable ({reason})"),
        Observation::Unsupported { reason } => writeln!(out, "  {label} unsupported ({reason})"),
    }
}

fn line(out: &mut impl Write, label: &str, value: impl Display) -> io::Result<()> {
    writeln!(out, "  {label} {value}")
}

pub fn doctor(out: &mut impl Write, report: &Report) -> io::Result<()> {
    if let Some(state) = &report.state_root {
        line(out, "State root", state.display())?;
    }
    if let Some(id) = report.project_id {
        line(out, "Project", id)?;
    }
    let host = &report.host;
    writeln!(out, "Host")?;
    line(out, "Operating system", host.operating_system)?;
    line(out, "Host architecture", &host.architecture)?;
    line(out, "Runtime architecture", host.runtime_architecture)?;
    line(out, "Logical cores", &host.cpu.logical_cores)?;
    line(out, "Physical cores", &host.cpu.physical_cores)?;
    show(
        out,
        "Core classes",
        &host.cpu.core_classes,
        |out, classes| {
            for class in classes {
                writeln!(
                    out,
                    "  {} cores (logical/physical) {}/{}",
                    class.name, class.logical_cores, class.physical_cores
                )?;
            }
            Ok(())
        },
    )?;
    show(
        out,
        "CPU utilization",
        &host.cpu.utilization_percent,
        |out, value| {
            writeln!(
                out,
                "  CPU utilization {value:.1}% over {} ms",
                host.cpu.utilization_sample_ms
            )
        },
    )?;
    line(out, "Physical memory (bytes)", &host.memory.total_bytes)?;
    line(
        out,
        "Available memory (bytes)",
        &host.memory.available_bytes,
    )?;
    line(out, "Free memory (bytes)", &host.memory.free_bytes)?;
    line(out, "Swap used (bytes)", &host.memory.swap_used_bytes)?;
    show(
        out,
        "Memory pressure",
        &host.memory.pressure,
        |out, value| writeln!(out, "  Memory pressure {}", serde_json::to_string(value)?),
    )?;

    writeln!(out, "\nStorage")?;
    for (label, observation) in [
        ("Selected filesystem", &report.storage.selected_filesystem),
        (
            "Configured workspace filesystem",
            &report.storage.configured_workspace_filesystem,
        ),
    ] {
        show(out, label, observation, |out, fs| {
            writeln!(
                out,
                "  {label} {} bytes total, {} bytes available, {:.1}% used",
                fs.capacity_bytes, fs.available_bytes, fs.used_percent
            )
        })?;
    }
    show(
        out,
        "Workspace usage",
        &report.storage.workspace_usage,
        |out, usage| {
            writeln!(
                out,
                "  Workspace usage {} bytes across {} entries in {:?} ({} other filesystem entries skipped)",
                usage.allocated_bytes,
                usage.scanned_entries,
                usage.path,
                usage.skipped_other_filesystems
            )
        },
    )?;

    let docker = &report.docker;
    writeln!(out, "\nDocker")?;
    line(out, "Client", &docker.client_version)?;
    line(out, "Context", &docker.context)?;
    line(out, "Endpoint transport", &docker.endpoint_transport)?;
    line(out, "Engine", &docker.engine_version)?;
    line(out, "Buildx", &docker.buildx_version)?;
    line(out, "Engine BuildKit", &docker.buildkit_version)?;
    show(out, "Engine capacity", &docker.capacity, |out, capacity| {
        writeln!(
            out,
            "  Engine capacity {}/{} with {} CPUs and {} bytes of memory",
            capacity.operating_system,
            capacity.architecture,
            capacity.logical_cpus,
            capacity.memory_bytes
        )
    })?;
    show(out, "Engine storage", &docker.storage, |out, rows| {
        for row in rows {
            writeln!(
                out,
                "  Docker {} {} ({} reclaimable)",
                row.resource_type, row.size, row.reclaimable
            )?;
        }
        Ok(())
    })?;

    writeln!(out, "\nGit")?;
    line(out, "Installation", &report.git.installation)?;
    show(
        out,
        "Repository",
        &report.git.repository,
        |mut out, repo| {
            writeln!(out, "  Repository {:?}", repo.root)?;
            line(&mut out, "HEAD", &repo.head)?;
            show(&mut out, "Status", &repo.status, |out, status| {
                writeln!(
                    out,
                    "  Superproject status {}",
                    if status.has_changes { "dirty" } else { "clean" }
                )?;
                writeln!(out, "  Submodule contents {}", status.submodule_contents)
            })?;
            show(&mut out, "Worktrees", &repo.worktrees, |out, trees| {
                for tree in trees {
                    let state = if tree.bare {
                        "bare"
                    } else if tree.detached {
                        "detached"
                    } else {
                        tree.branch.as_deref().unwrap_or("branch unavailable")
                    };
                    writeln!(
                        out,
                        "  Worktree {:?} ({state}{}, {})",
                        tree.path,
                        if tree.locked {
                            ", locked"
                        } else if tree.prunable {
                            ", prunable"
                        } else {
                            ""
                        },
                        tree.head.as_deref().unwrap_or("HEAD unavailable")
                    )?;
                }
                Ok(())
            })
        },
    )?;

    writeln!(out, "\nCoding agent executables")?;
    for provider in &report.providers {
        let availability = if provider.executable_on_path {
            "found on PATH"
        } else {
            "unavailable on PATH"
        };
        writeln!(
            out,
            "  {} {availability}. Managed sessions {} Sandbox {}",
            provider.name, provider.managed_sessions, provider.sandbox_capabilities
        )?;
    }
    Ok(())
}

pub fn worktrees(out: &mut impl Write, session: &Session) -> io::Result<()> {
    if let Some(project) = &session.project {
        writeln!(
            out,
            "Project {} at {}",
            project.project_id,
            project.state_root.display()
        )?;
    }
    writeln!(
        out,
        "Created {} worktree(s) at {}",
        session.worktrees.len(),
        session.base_commit
    )?;
    if let Some(origin) = &session.provenance {
        writeln!(
            out,
            "Source {}",
            origin.source_branch.as_deref().unwrap_or("detached HEAD")
        )?;
        target(out, origin.target.as_ref())?;
    }
    line(
        out,
        "Ownership manifest",
        format_args!("{:?}", session.manifest),
    )?;
    if session.parent_had_changes {
        writeln!(
            out,
            "  Used committed HEAD under the configured dirty checkout policy."
        )?;
    }
    writeln!(
        out,
        "  External checkout filters are disabled. Submodules are uninitialized."
    )?;
    for workspace in &session.worktrees {
        writeln!(out, "  {} {:?}", workspace.branch, workspace.path)?;
    }
    Ok(())
}

pub fn target(
    out: &mut impl Write,
    target: Option<&agentflow_core::git::Target>,
) -> io::Result<()> {
    match target {
        Some(target) => writeln!(
            out,
            "  Integration target {} at {}",
            target.branch, target.revision
        ),
        None => writeln!(
            out,
            "  Integration target unset. Select a target before final application."
        ),
    }
}
