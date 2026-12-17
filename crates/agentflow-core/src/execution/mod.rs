mod docker;
mod registry;
mod snapshot;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::{Config, ExecutionNetwork, ExecutionPolicy},
    error::{Error, ErrorCode, Result},
};

use self::{
    docker::{ContainerPlan, Docker},
    registry::Registry,
    snapshot::Source,
};

#[derive(Debug, Serialize)]
pub struct RunReport {
    pub schema_version: u32,
    pub run_id: String,
    pub engine_version: String,
    pub engine_architecture: String,
    pub source_commit: String,
    pub snapshot_sha256: String,
    pub base_image_id: String,
    pub output_image_id: Option<String>,
    pub limits: ExecutionPolicy,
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
}

pub struct RunRequest<'a> {
    pub manifest: &'a Path,
    pub worker: &'a str,
    pub base_image: &'a str,
    pub build_script: &'a str,
    pub test_script: &'a str,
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
    config.execution.validate()?;
    let scripts = [request.build_script, request.test_script];
    if scripts.iter().any(|script| {
        !snapshot::safe_path(Path::new(script)) || script.contains(['\n', '\r', '\0'])
    }) {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Scripts must be relative paths within the committed snapshot.",
        ));
    }
    let docker = Docker::connect(config).await?;
    docker.validate_limits(&config.execution)?;
    docker.base(request.base_image).await?;
    let source = snapshot::prepare(
        request.manifest,
        request.worker,
        scripts,
        config.git_timeout(),
        u64::from(config.execution.snapshot_mib) * 1024 * 1024,
    )
    .await?;

    let state = registry::state_path(config.execution.state_dir.as_deref())?;
    if state.starts_with(&source.session.repository)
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
    for (run, resource) in registry.live_container_candidates(&docker.engine.id)? {
        if let Some(object) = docker.inspect_optional(&resource).await? {
            let (record, _) = registry.lookup(run)?;
            object.owned(&record, &resource)?;
            if !object.inactive()? {
                return Err(Error::new(
                    ErrorCode::Busy,
                    "A previous run still owns an active container on this Engine.",
                ));
            }
        }
    }
    let identity = registry.register(
        &source,
        RunIdentity {
            run: Uuid::new_v4().to_string(),
            engine: docker.engine.id.clone(),
            project: String::new(),
            session: source.session.session_id.to_string(),
            worker: request.worker.to_owned(),
            revision: source.revision.clone(),
            base_image: request.base_image.to_owned(),
            build_script: request.build_script.to_owned(),
            test_script: request.test_script.to_owned(),
        },
        &config.execution,
    )?;
    let mut report = RunReport {
        schema_version: 1,
        run_id: identity.run.clone(),
        engine_version: docker.engine.server_version.clone(),
        engine_architecture: docker.engine.architecture.clone(),
        source_commit: source.revision.clone(),
        snapshot_sha256: source.digest.clone(),
        base_image_id: identity.base_image.clone(),
        output_image_id: None,
        limits: config.execution.clone(),
        build: Evidence::pending(),
        test: Evidence::pending(),
        failure: None,
        cleanup: Vec::new(),
    };
    let runtime = Runtime {
        docker: &docker,
        registry: &registry,
        policy: &config.execution,
        run: &identity,
    };
    let result = tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => Err(if signal.is_ok() {
            Error::new(ErrorCode::Cancelled, "Managed execution was interrupted.")
        } else {
            Error::new(ErrorCode::Io, "Could not install the managed execution interrupt handler.")
        }),
        result = runtime.execute(source, &mut report) => result,
    };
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
    let updates = (|| {
        registry.evidence(&identity, "build", &report.build)?;
        registry.evidence(&identity, "test", &report.test)?;
        registry.finish(
            &identity,
            if report
                .failure
                .as_ref()
                .is_some_and(|error| error.code == ErrorCode::Cancelled)
            {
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
        true,
        report.failure.is_some(),
    )
    .await;
    if let Err(error) = updates {
        report.failure.get_or_insert(error);
    }
    match cleanup {
        Ok(entries) => report.cleanup = entries,
        Err(error) => {
            report.failure.get_or_insert(error);
        }
    }
    Ok(report)
}

struct Runtime<'a> {
    docker: &'a Docker,
    registry: &'a Registry,
    policy: &'a ExecutionPolicy,
    run: &'a RunIdentity,
}

impl Runtime<'_> {
    async fn execute(&self, source: Source, report: &mut RunReport) -> Result<()> {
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
        self.validate(&build, &mut report.build).await?;
        self.registry.evidence(self.run, "build", &report.build)?;
        if report.build.status != Status::Passed {
            return Ok(());
        }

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
        let mut resource = self.registry.plan(self.run, role, "container")?;
        let mut plan = ContainerPlan {
            run: self.run,
            resource: &resource,
            image,
            directory,
            script,
            policy: self.policy,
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
            policy: self.policy,
            network,
            read_only,
        };
        let object = self.docker.inspect("container", &id).await?;
        object.owned(self.run, &resource)?;
        object.controls(&plan)?;
        Ok(id)
    }

    async fn validate(&self, id: &str, evidence: &mut Evidence) -> Result<()> {
        let started = Instant::now();
        let exit = self
            .docker
            .execute(id, Duration::from_secs(self.policy.timeout_seconds))
            .await;
        evidence.elapsed_ms = Some(started.elapsed().as_millis().try_into().unwrap_or(u64::MAX));
        let exit = exit?;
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
        ErrorCode::Cancelled => Status::Cancelled,
        _ => Status::Unavailable,
    }
}

pub async fn gc(config: &Config, run_id: Uuid, apply: bool) -> Result<CleanupReport> {
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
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
    let entries = cleanup_resources(&docker, &mut registry, &run, apply, false).await?;
    Ok(CleanupReport {
        schema_version: 1,
        run_id: run.run,
        dry_run: !apply,
        entries,
    })
}

async fn cleanup_resources(
    docker: &Docker,
    registry: &mut Registry,
    run: &RunIdentity,
    apply: bool,
    stop_active: bool,
) -> Result<Vec<CleanupEntry>> {
    if run.engine != docker.engine.id {
        return Err(docker::unsafe_resource(
            "Docker Engine does not match the registered execution.",
        ));
    }
    let mut entries = Vec::new();
    for mut resource in registry.resources(run)? {
        let action = match docker.inspect_optional(&resource).await {
            Ok(Some(mut object)) if object.owned(run, &resource).is_ok() => {
                if apply && resource.id.is_none() {
                    registry.capture(run, &mut resource, object.id.clone())?;
                }
                if apply
                    && stop_active
                    && resource.kind == "container"
                    && object.container_state().is_ok_and(|state| state.running)
                    && docker
                        .run(&["container", "stop", "--timeout", "2", "--", &object.id])
                        .await
                        .is_ok()
                    && let Ok(updated) = docker.inspect("container", &object.id).await
                {
                    object = updated;
                }
                if object.owned(run, &resource).is_err() || object.removable(&resource).is_err() {
                    "retained"
                } else if !apply {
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
        if apply {
            registry.cleanup(
                run,
                &resource,
                action,
                matches!(action, "removed" | "absent"),
            )?;
        }
        entries.push(CleanupEntry {
            role: resource.role,
            resource_id: resource.id,
            action,
        });
    }
    Ok(entries)
}
