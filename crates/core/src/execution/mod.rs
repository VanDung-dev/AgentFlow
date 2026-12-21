mod docker;
pub(crate) mod journal;
mod monitor;
pub(crate) mod recovery;
pub(crate) mod registry;
pub(crate) mod snapshot;

use std::{
    collections::HashSet,
    path::Path,
    time::{Duration, Instant},
};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::{Config, ExecutionNetwork, ExecutionPolicy},
    error::{Error, ErrorCode, Result},
    resources::{Budget, Report, Reservation, deferred},
};

use self::{
    docker::{ContainerPlan, Docker},
    registry::Registry,
    snapshot::Payload,
};

#[derive(Debug, Serialize)]
pub struct RunReport {
    pub schema_version: u32,
    pub run_id: String,
    pub state_root: std::path::PathBuf,
    pub project_id: String,
    pub evidence_manifest: Option<std::path::PathBuf>,
    pub evidence_files: Vec<crate::evidence::Reference>,
    pub engine_version: String,
    pub engine_architecture: String,
    pub source_commit: String,
    pub snapshot_sha256: String,
    pub base_image_id: String,
    pub output_image_id: Option<String>,
    pub limits: ExecutionPolicy,
    pub reservation: Reservation,
    pub build: Evidence,
    pub test: Evidence,
    pub failure: Option<Error>,
    pub cleanup: Vec<CleanupEntry>,
}

impl RunReport {
    pub fn exit_code(&self) -> u8 {
        if self
            .failure
            .as_ref()
            .is_some_and(|failure| failure.code == ErrorCode::Cancelled)
        {
            130
        } else if self.failure.is_none()
            && self.build.status == Status::Passed
            && self.test.status == Status::Passed
            && self
                .cleanup
                .iter()
                .all(|entry| matches!(entry.action, "removed" | "absent"))
        {
            0
        } else {
            1
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    Skipped,
    Unavailable,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub status: Status,
    pub exit_code: Option<i32>,
    pub oom_killed: Option<bool>,
    pub elapsed_ms: Option<u64>,
    pub container_id: Option<String>,
    pub image_id: Option<String>,
    pub script_sha256: Option<String>,
    pub logs: &'static str,
    #[serde(skip)]
    capture: Option<crate::process::BoundedOutput>,
}

impl Evidence {
    fn pending() -> Self {
        Self {
            status: Status::Skipped,
            exit_code: None,
            oom_killed: None,
            elapsed_ms: None,
            container_id: None,
            image_id: None,
            script_sha256: None,
            logs: "discarded_by_policy",
            capture: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CleanupReport {
    pub schema_version: u32,
    pub run_id: String,
    pub dry_run: bool,
    pub entries: Vec<CleanupEntry>,
}

impl CleanupReport {
    pub fn exit_code(&self) -> u8 {
        u8::from(
            self.entries
                .iter()
                .any(|entry| matches!(entry.action, "retained" | "unverified" | "deferred")),
        )
    }
}

#[derive(Debug, Serialize)]
pub struct CleanupEntry {
    pub role: String,
    pub resource_id: Option<String>,
    pub action: &'static str,
    pub stopped: bool,
}

pub struct RunRequest<'a> {
    pub manifest: &'a Path,
    pub worker: &'a str,
    pub base_image: &'a str,
    pub build_script: &'a str,
    pub test_script: &'a str,
    pub priority: u8,
    pub expected_revision: Option<&'a str>,
    pub task: Option<&'a str>,
    pub attempt: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct ResourceStatus {
    pub schema_version: u32,
    pub state_root: std::path::PathBuf,
    pub project_id: Option<Uuid>,
    pub reserved: Budget,
    pub unknown_reservations: u32,
    pub engines: Vec<EngineStatus>,
}

#[derive(Debug, Serialize)]
pub struct EngineStatus {
    pub engine_id: String,
    pub sample_age_ms: u64,
    pub report: Report,
}

pub fn status(config: &Config) -> Result<ResourceStatus> {
    Registry::open(config.execution.state_dir.as_deref(), false)?.status()
}

pub(crate) fn provider_admission_allowed(config: &Config) -> Result<bool> {
    Registry::open(config.execution.state_dir.as_deref(), false)?.provider_admission_allowed(config)
}

pub(crate) async fn check_environment(config: &Config, base_image: &str) -> Result<()> {
    let docker = Docker::connect(config).await?;
    docker.validate_limits(&config.execution)?;
    docker.base(base_image).await
}

/// Refresh the same admission state when an orchestration session has no
/// active validation container. The coordinator still holds the host domain.
pub(crate) async fn observe_idle(config: &Config, workspace: &Path) -> Result<()> {
    let state = registry::state_path(config.execution.state_dir.as_deref())?;
    let docker = Docker::connect(config).await?;
    let mut registry = Registry::open(Some(&state), false)?;
    let mut monitor = monitor::Monitor::new(config, &docker, &state, workspace);
    monitor.admission_sample(&mut registry).await?;
    Ok(())
}

#[derive(Debug)]
pub(super) struct RunIdentity {
    run: String,
    engine: String,
    project: String,
    session: String,
    worker: String,
    revision: String,
    base_image: String,
    build_script: String,
    test_script: String,
}

impl RunIdentity {
    fn labels<'a>(&'a self, role: &'a str) -> [(&'static str, &'a str); 7] {
        [
            ("io.agentflow.managed", "true"),
            ("io.agentflow.project", &self.project),
            ("io.agentflow.session", &self.session),
            ("io.agentflow.agent", &self.worker),
            ("io.agentflow.run", &self.run),
            ("io.agentflow.role", role),
            ("io.agentflow.revision", &self.revision),
        ]
    }
}

pub async fn run(config: &Config, request: RunRequest<'_>) -> Result<RunReport> {
    run_controlled(config, request, std::future::pending(), &|_| Ok(())).await
}

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Build,
    Test,
}

pub(crate) async fn run_controlled(
    config: &Config,
    request: RunRequest<'_>,
    cancelled: impl std::future::Future<Output = ()>,
    stage: &dyn Fn(Phase) -> Result<()>,
) -> Result<RunReport> {
    config.execution.validate()?;
    config.validate_resources()?;
    config.evidence.validate()?;
    if config.project.is_none() && !config.evidence.artifacts.is_empty() {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "Declared durable artifacts require a project-local state context.",
        ));
    }
    if request.priority > 100 {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Priority must be between 0 and 100.",
        ));
    }
    let scripts = [request.build_script, request.test_script];
    if scripts.iter().any(|script| {
        !snapshot::safe_path(Path::new(script)) || script.contains(['\n', '\r', '\0'])
    }) {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Scripts must be relative paths within the committed snapshot.",
        ));
    }
    if config.project.is_some() {
        crate::project::validate_session(config, &snapshot::read_session(request.manifest)?)?;
    }
    let docker = Docker::connect(config).await?;
    docker.validate_limits(&config.execution)?;
    docker.base(request.base_image).await?;
    let source = snapshot::inspect(request.manifest, request.worker, config.git_timeout()).await?;
    crate::project::validate_session(config, &source.session)?;
    if request
        .expected_revision
        .is_some_and(|revision| revision != source.revision)
    {
        return Err(Error::new(
            ErrorCode::InvalidWorkspace,
            "Worker HEAD changed before managed validation.",
        ));
    }

    let state = registry::state_path(config.execution.state_dir.as_deref())?;
    if (config.project.is_none() && state.starts_with(&source.session.repository))
        || state.starts_with(&source.session.git_common_dir)
        || source
            .session
            .worktrees
            .iter()
            .any(|tree| state.starts_with(&tree.path))
    {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "Execution state must be outside the source checkout, Git metadata, and worker worktrees.",
        ));
    }
    let mut registry = Registry::open(Some(&state), true)?;
    let _domain = registry.host_domain().await?;
    if config.recovery.enabled {
        recovery::reconcile_runs(
            &mut registry,
            Some(&docker),
            true,
            config.recovery.cleanup_orphans,
            true,
        )
        .await?;
    }
    let mut monitor = monitor::Monitor::new(config, &docker, &state, &source.workspace);
    let initial = monitor.admission_sample(&mut registry).await?;
    let running: HashSet<_> = docker.running_managed().await?.into_iter().collect();
    let candidates = registry.live_container_candidates(&docker.engine.id)?;
    let known: HashSet<_> = candidates
        .iter()
        .filter_map(|(_, resource)| resource.id.clone())
        .collect();
    if !running.is_subset(&known) {
        return Err(deferred(
            "An active AgentFlow container is outside this registry. Reconcile its owning run before starting work.",
        ));
    }
    for (run, resource) in candidates
        .iter()
        .filter(|(_, resource)| resource.id.as_ref().is_some_and(|id| running.contains(id)))
    {
        if let Some(object) = docker.inspect_optional(resource).await? {
            object.owned(&registry.lookup(*run)?.0, resource)?;
            if !object.disposable_container() {
                return Err(deferred(
                    "An active managed container has unexpected mounts or isolation metadata. Reconcile it before starting work.",
                ));
            }
        }
    }
    let id = Uuid::new_v4();
    let _lease = registry.lease(id)?;
    let mut supervisor = Registry::open(Some(&state), false)?;
    let reservation = Reservation::new(config, request.priority);
    let identity = registry.register(
        &source,
        RunIdentity {
            run: id.to_string(),
            engine: docker.engine.id.clone(),
            project: String::new(),
            session: source.session.session_id.to_string(),
            worker: request.worker.to_owned(),
            revision: source.revision.clone(),
            base_image: request.base_image.to_owned(),
            build_script: request.build_script.to_owned(),
            test_script: request.test_script.to_owned(),
        },
        config,
        reservation,
        &initial,
    )?;
    let mut report = RunReport {
        schema_version: 1,
        run_id: identity.run.clone(),
        state_root: state.clone(),
        project_id: identity.project.clone(),
        evidence_manifest: None,
        evidence_files: Vec::new(),
        engine_version: docker.engine.server_version.clone(),
        engine_architecture: docker.engine.architecture.clone(),
        source_commit: source.revision.clone(),
        snapshot_sha256: String::new(),
        base_image_id: identity.base_image.clone(),
        output_image_id: None,
        limits: config.execution.clone(),
        reservation,
        build: Evidence::pending(),
        test: Evidence::pending(),
        failure: None,
        cleanup: Vec::new(),
    };
    let (mut stored, reserve_failure) = match crate::evidence::Store::reserve(
        &mut registry,
        config,
        crate::evidence::Reservation {
            run: id,
            session: source.session.session_id,
            worker: request.worker,
            branch: &source.branch,
            task: request.task,
            attempt: request.attempt,
        },
    ) {
        Ok(store) => (store, None),
        Err(error) => (None, Some(error)),
    };
    let mut source_directory = None;
    let runtime = Runtime {
        docker: &docker,
        registry: &registry,
        policy: &config.execution,
        run: &identity,
        stage,
        capture_limit: stored.as_ref().map(|store| store.policy().log_limit()),
    };
    let result = if let Some(error) = reserve_failure {
        Err(error)
    } else {
        tokio::select! {
            biased;
            signal = tokio::signal::ctrl_c() => Err(if signal.is_ok() {
                Error::new(ErrorCode::Cancelled, "Managed execution was interrupted.")
            } else {
                Error::new(ErrorCode::Io, "Could not install the managed execution interrupt handler.")
            }),
            () = cancelled => Err(Error::new(ErrorCode::Cancelled, "Managed execution was cancelled.")),
            result = monitor.supervise(&mut supervisor, &identity, initial) => result,
            result = async {
                let payload = snapshot::prepare(&source, scripts, config.git_timeout(),
                    u64::from(config.execution.snapshot_mib) * 1024 * 1024).await?;
                source_directory=Some(payload.directory.clone());
                report.build.script_sha256=Some(payload.build_script_digest.clone());
                registry.set_snapshot(&identity, &payload.digest)?;
                report.snapshot_sha256.clone_from(&payload.digest);
                runtime.execute(payload, &mut report).await
            } => result,
        }
    };
    let result = result.and_then(|()| monitor::check_cancel(&registry, &identity));
    if let Err(error) = result {
        let evidence = if report.output_image_id.is_some() {
            &mut report.test
        } else {
            &mut report.build
        };
        if matches!(evidence.status, Status::Skipped | Status::Passed) {
            evidence.status = failure_status(&error);
        }
        report.failure = Some(error);
    }
    let mut stopped = HashSet::new();
    if let Some(store) = &mut stored {
        for (phase, evidence) in [("build", &mut report.build), ("test", &mut report.test)] {
            if let Err(error) = capture_phase(
                &docker,
                &mut registry,
                &identity,
                store,
                (phase, evidence),
                source_directory.as_deref(),
                &mut stopped,
            )
            .await
            {
                if evidence.status == Status::Passed {
                    evidence.status = Status::Unavailable;
                }
                report.failure.get_or_insert(error);
            }
        }
    }
    let updates = (|| {
        registry.evidence(&identity, "build", &report.build)?;
        registry.evidence(&identity, "test", &report.test)?;
        registry.finish(
            &identity,
            if report.failure.as_ref().is_some_and(|error| {
                matches!(
                    error.code,
                    ErrorCode::Cancelled | ErrorCode::ResourcePressure
                )
            }) {
                "interrupted"
            } else {
                "finished"
            },
        )
    })();
    let cleanup = cleanup_resources(
        &docker,
        &mut registry,
        &identity,
        CleanupMode::Remove,
        report.failure.is_some(),
    )
    .await;
    if let Err(error) = updates {
        report.failure.get_or_insert(error);
    }
    match cleanup {
        Ok(mut entries) => {
            for entry in &mut entries {
                if entry
                    .resource_id
                    .as_ref()
                    .is_some_and(|id| stopped.contains(id))
                {
                    entry.stopped = true;
                }
            }
            report.cleanup = entries;
        }
        Err(error) => {
            report.failure.get_or_insert(error);
        }
    }
    if let Err(error) = registry.release(&identity) {
        report.failure.get_or_insert(error);
    }
    if let Some(store) = &mut stored {
        report.evidence_manifest = Some(store.manifest_path());
        if let Err(error) = store.manifest(&mut registry, &report) {
            report.evidence_manifest = None;
            report.failure.get_or_insert(error);
            for (phase, evidence) in [("build", &mut report.build), ("test", &mut report.test)] {
                if evidence.status == Status::Passed {
                    evidence.status = Status::Unavailable;
                }
                let _ = registry.evidence(&identity, phase, evidence);
            }
            let _ = store.unavailable(
                &mut registry,
                "manifest".into(),
                "application/json",
                true,
                "Run manifest could not be published or recorded.",
            );
        }
        report.evidence_files = store.files();
    }
    Ok(report)
}

async fn capture_phase(
    docker: &Docker,
    registry: &mut Registry,
    run: &RunIdentity,
    store: &mut crate::evidence::Store,
    phase_evidence: (&str, &mut Evidence),
    directory: Option<&str>,
    stopped: &mut HashSet<String>,
) -> Result<()> {
    let (phase, evidence) = phase_evidence;
    let policy = store.policy().clone();
    let capture = async {
        let id = evidence
            .container_id
            .as_ref()
            .ok_or_else(|| Error::new(ErrorCode::Io, "Phase did not create a container."))?;
        let resource = registry
            .resources(run)?
            .into_iter()
            .find(|resource| {
                resource.kind == "container"
                    && resource.role == phase
                    && resource.id.as_ref() == Some(id)
            })
            .ok_or_else(|| {
                docker::unsafe_resource("Container has no matching evidence ownership record.")
            })?;
        let object = docker.inspect("container", id).await?;
        object.owned(run, &resource)?;
        if !object.disposable_container() {
            return Err(docker::unsafe_resource(
                "Cannot capture output from a container with unexpected isolation metadata.",
            ));
        }
        if object.container_state()?.running {
            docker
                .run(&["container", "stop", "--timeout", "2", "--", id])
                .await?;
            let object = docker.inspect("container", id).await?;
            object.owned(run, &resource)?;
            if !object.inactive()? {
                return Err(docker::unsafe_resource(
                    "Evidence container could not be stopped safely.",
                ));
            }
            registry.cleanup(run, &resource, "stopped", false)?;
            stopped.insert(id.clone());
        }
        Ok(id.clone())
    }
    .await;
    let mut failure = None;
    let executed = evidence.status != Status::Skipped && evidence.container_id.is_some();
    match (&capture, evidence.capture.take()) {
        (Ok(_), Some(output))
            if output.started
                && (output.complete
                    || matches!(evidence.status, Status::Cancelled | Status::TimedOut)) =>
        {
            let truncated = output.stdout_truncated || output.stderr_truncated || !output.complete;
            if let Err(error) = store.log(registry, phase, &output) {
                evidence.logs = "unavailable";
                store.unavailable(
                    registry,
                    format!("{phase}_log"),
                    "text/plain",
                    policy.require_logs,
                    "Captured log could not be published.",
                )?;
                if policy.require_logs && executed {
                    failure = Some(error);
                }
            } else {
                evidence.logs = if truncated { "truncated" } else { "available" };
            }
        }
        (Ok(_), _) => {
            evidence.logs = "unavailable";
            store.unavailable(
                registry,
                format!("{phase}_log"),
                "text/plain",
                policy.require_logs,
                "Attached container output was not available.",
            )?;
            if policy.require_logs && executed {
                failure = Some(Error::new(
                    ErrorCode::Io,
                    "Required container log capture was unavailable.",
                ));
            }
        }
        (Err(error), _) => {
            evidence.logs = "unavailable";
            store.unavailable(
                registry,
                format!("{phase}_log"),
                "text/plain",
                policy.require_logs,
                &error.message,
            )?;
            if policy.require_logs && executed {
                failure = Some(Error::new(
                    ErrorCode::Io,
                    "Required container log capture was unavailable.",
                ));
            }
        }
    }
    for artifact in policy
        .artifacts
        .iter()
        .filter(|artifact| artifact.phase == phase)
    {
        let result = if let (Ok(id), Some(directory)) = (&capture, directory) {
            match docker
                .artifact(id, directory, &artifact.path, policy.artifact_limit())
                .await
            {
                Ok(bytes) => store.artifact(registry, artifact, bytes),
                Err(error) => Err(error),
            }
        } else {
            Err(Error::new(
                ErrorCode::Io,
                "Artifact phase did not supply a verified container.",
            ))
        };
        if let Err(error) = result {
            store.unavailable(
                registry,
                format!("artifact:{}", artifact.name),
                "unavailable",
                artifact.required,
                &error.message,
            )?;
            if artifact.required && executed {
                failure.get_or_insert(error);
            }
        } else if matches!(result, Ok(false)) && artifact.required && executed {
            failure.get_or_insert_with(|| {
                Error::new(
                    ErrorCode::Io,
                    "Required structured test report format is unavailable.",
                )
            });
        }
    }
    failure.map_or(Ok(()), Err)
}

struct Runtime<'a> {
    docker: &'a Docker,
    registry: &'a Registry,
    policy: &'a ExecutionPolicy,
    run: &'a RunIdentity,
    stage: &'a dyn Fn(Phase) -> Result<()>,
    capture_limit: Option<u64>,
}

impl Runtime<'_> {
    async fn execute(&self, source: Payload, report: &mut RunReport) -> Result<()> {
        let network = match self.policy.network {
            ExecutionNetwork::None => "none".to_owned(),
            ExecutionNetwork::Internal => {
                let mut resource = self.registry.plan(self.run, "network", "network")?;
                let id = self.docker.network(self.run, &resource).await?;
                self.registry.capture(self.run, &mut resource, id.clone())?;
                let object = self.docker.inspect("network", &id).await?;
                object.owned(self.run, &resource)?;
                object.internal_network()?;
                resource.name
            }
        };

        let build = self
            .container(
                "build",
                &self.run.base_image,
                &source.directory,
                &format!("./{}", self.run.build_script),
                &network,
                false,
            )
            .await?;
        report.build.container_id = Some(build.clone());
        report.build.image_id = Some(self.run.base_image.clone());
        self.docker.copy(&build, source.tar).await?;
        (self.stage)(Phase::Build)?;
        self.validate(&build, &mut report.build).await?;
        self.registry.evidence(self.run, "build", &report.build)?;
        if report.build.status != Status::Passed {
            return Ok(());
        }

        monitor::check_cancel(self.registry, self.run)?;
        let mut image = self.registry.plan(self.run, "image", "image")?;
        let id = self
            .docker
            .commit(
                self.run,
                &image,
                &build,
                Duration::from_secs(self.policy.timeout_seconds),
            )
            .await?;
        self.registry.capture(self.run, &mut image, id.clone())?;
        self.docker
            .inspect("image", &id)
            .await?
            .owned(self.run, &image)?;
        report.output_image_id = Some(id.clone());

        let test = self
            .container(
                "test",
                &id,
                &source.directory,
                &source.test_script_path,
                &network,
                docker::test_read_only(self.policy),
            )
            .await?;
        report.test.container_id = Some(test.clone());
        report.test.image_id = Some(id);
        let script = self
            .docker
            .copy_test_script(&test, &source.test_script_path)
            .await?;
        snapshot::verify_test_script(&script, &source.test_script_digest)?;
        report.test.script_sha256 = Some(source.test_script_digest);
        (self.stage)(Phase::Test)?;
        self.validate(&test, &mut report.test).await?;
        self.registry.evidence(self.run, "test", &report.test)?;
        Ok(())
    }

    async fn container(
        &self,
        role: &str,
        image: &str,
        directory: &str,
        script: &str,
        network: &str,
        read_only: bool,
    ) -> Result<String> {
        monitor::check_cancel(self.registry, self.run)?;
        let mut effective = self.policy.clone();
        if let Some(report) = self.registry.latest(&self.run.engine)? {
            effective.cpu_millis = monitor::cpu_quota(report.state, self.policy.cpu_millis);
        }
        let mut resource = self.registry.plan(self.run, role, "container")?;
        let mut plan = ContainerPlan {
            run: self.run,
            resource: &resource,
            image,
            directory,
            script,
            policy: &effective,
            network,
            read_only,
        };
        let id = self.docker.container(plan).await?;
        self.registry.capture(self.run, &mut resource, id.clone())?;
        plan = ContainerPlan {
            run: self.run,
            resource: &resource,
            image,
            directory,
            script,
            policy: &effective,
            network,
            read_only,
        };
        let object = self.docker.inspect("container", &id).await?;
        object.owned(self.run, &resource)?;
        object.controls(&plan)?;
        Ok(id)
    }

    async fn validate(&self, id: &str, evidence: &mut Evidence) -> Result<()> {
        monitor::check_cancel(self.registry, self.run)?;
        let started = Instant::now();
        let deadline = Duration::from_secs(self.policy.timeout_seconds);
        let exit = if let Some(limit) = self.capture_limit {
            let captured = evidence
                .capture
                .insert(crate::process::BoundedOutput::default());
            self.docker
                .execute_captured(id, deadline, limit, captured)
                .await
        } else {
            self.docker.execute(id, deadline).await
        };
        evidence.elapsed_ms = Some(started.elapsed().as_millis().try_into().unwrap_or(u64::MAX));
        let exit = exit?;
        monitor::check_cancel(self.registry, self.run)?;
        let observed = self.docker.inspect("container", id).await?;
        let state = observed.container_state()?;
        if state.running || state.exit_code != exit {
            return Err(docker::unsafe_resource(
                "Docker wait and inspected exit state did not agree.",
            ));
        }
        evidence.exit_code = Some(exit);
        evidence.oom_killed = Some(state.oom_killed);
        evidence.status = if exit == 0 && !state.oom_killed {
            Status::Passed
        } else {
            Status::Failed
        };
        Ok(())
    }
}

fn failure_status(error: &Error) -> Status {
    match error.code {
        ErrorCode::Timeout => Status::TimedOut,
        ErrorCode::Cancelled | ErrorCode::ResourcePressure => Status::Cancelled,
        _ => Status::Unavailable,
    }
}

pub async fn gc(config: &Config, run_id: Uuid, apply: bool) -> Result<CleanupReport> {
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let _domain = registry.host_domain().await?;
    let _lease = registry.lease(run_id)?;
    let (run, state) = registry.lookup(run_id)?;
    let docker = Docker::connect(config).await?;
    if run.engine != docker.engine.id {
        return Err(docker::unsafe_resource(
            "The current Docker Engine differs from the Engine recorded for this run.",
        ));
    }
    if apply && state == "running" {
        registry.finish(&run, "interrupted")?;
    }
    let mode = if apply {
        CleanupMode::Remove
    } else {
        CleanupMode::Preview
    };
    let entries = cleanup_resources(&docker, &mut registry, &run, mode, false).await?;
    if apply {
        registry.release(&run)?;
    }
    Ok(CleanupReport {
        schema_version: 1,
        run_id: run.run,
        dry_run: !apply,
        entries,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupMode {
    Preview,
    Reconcile,
    Remove,
}

async fn cleanup_resources(
    docker: &Docker,
    registry: &mut Registry,
    run: &RunIdentity,
    mode: CleanupMode,
    stop_active: bool,
) -> Result<Vec<CleanupEntry>> {
    if run.engine != docker.engine.id {
        return Err(docker::unsafe_resource(
            "Docker Engine does not match the registered execution.",
        ));
    }
    let mut entries = Vec::new();
    for mut resource in registry.resources(run)? {
        let mut stopped = false;
        let mut observed = None;
        let action = match docker.inspect_optional(&resource).await {
            Ok(Some(mut object)) if object.owned(run, &resource).is_ok() => {
                observed = Some(object.id.clone());
                if mode != CleanupMode::Preview && resource.id.is_none() {
                    registry.capture(run, &mut resource, object.id.clone())?;
                }
                let can_stop = stop_active
                    && resource.kind == "container"
                    && object.disposable_container()
                    && object.container_state().is_ok_and(|state| state.running);
                if mode == CleanupMode::Remove
                    && can_stop
                    && docker
                        .run(&["container", "stop", "--timeout", "2", "--", &object.id])
                        .await
                        .is_ok()
                    && let Ok(updated) = docker.inspect("container", &object.id).await
                {
                    if updated.owned(run, &resource).is_ok() && updated.inactive().unwrap_or(false)
                    {
                        registry.cleanup(run, &resource, "stopped", false)?;
                        stopped = true;
                    }
                    object = updated;
                }
                if mode == CleanupMode::Reconcile {
                    "retained"
                } else if mode == CleanupMode::Preview && can_stop {
                    "would_stop"
                } else if object.owned(run, &resource).is_err()
                    || object.removable(&resource).is_err()
                {
                    "retained"
                } else if mode == CleanupMode::Preview {
                    "would_remove"
                } else {
                    let mut arguments = vec![resource.kind.as_str(), "rm"];
                    if resource.kind == "image" {
                        arguments.push("--no-prune");
                    }
                    arguments.extend(["--", &object.id]);
                    if docker.run(&arguments).await.is_ok() {
                        "removed"
                    } else {
                        "retained"
                    }
                }
            }
            Ok(None) if resource.id.is_some() => "absent",
            Ok(None) => "deferred",
            _ => "unverified",
        };
        if mode != CleanupMode::Preview {
            registry.cleanup(
                run,
                &resource,
                action,
                matches!(action, "removed" | "absent"),
            )?;
        }
        entries.push(CleanupEntry {
            role: resource.role,
            resource_id: resource.id.or(observed),
            action,
            stopped,
        });
    }
    Ok(entries)
}
