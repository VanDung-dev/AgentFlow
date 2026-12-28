use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    config::Config,
    discovery::{
        host::{self, Pressure as KernelPressure},
        storage,
    },
    error::{Error, ErrorCode, Result},
    resources::{Level, MemoryMeasure, Report, Sample, State, now_ms},
};

use super::{CleanupMode, RunIdentity, cleanup_resources, docker::Docker, registry::Registry};

/// The last detailed workspace scan. Its owner may outlive a monitor and reuse the result.
#[derive(Default)]
pub(super) struct WorkspaceScan {
    taken_at: Option<Instant>,
    allocated_bytes: Option<u64>,
}

pub(super) struct Monitor<'a> {
    config: &'a Config,
    docker: &'a Docker,
    state: PathBuf,
    workspace: PathBuf,
    temporary: PathBuf,
    scan: &'a mut WorkspaceScan,
}

impl<'a> Monitor<'a> {
    pub fn new(
        config: &'a Config,
        docker: &'a Docker,
        state: &Path,
        workspace: &Path,
        scan: &'a mut WorkspaceScan,
    ) -> Self {
        Self {
            config,
            docker,
            state: state.to_owned(),
            workspace: workspace.to_owned(),
            temporary: config
                .project
                .as_ref()
                .map_or_else(std::env::temp_dir, crate::project::Project::temporary_root),
            scan,
        }
    }

    pub async fn sample(&mut self, registry: &Registry) -> Result<Sample> {
        let report_interval = Duration::from_secs(self.config.resources.report_interval_seconds);
        // The summary is refreshed less often than cheap filesystem headroom.
        let detailed = self
            .scan
            .taken_at
            .is_none_or(|at| at.elapsed() >= report_interval);
        let paths = [
            self.workspace.clone(),
            self.state.clone(),
            self.temporary.clone(),
        ];
        let scan = if self.config.project.is_some() {
            self.state.clone()
        } else {
            self.workspace.clone()
        };
        let docker_backing = self.config.storage.docker_backing_path.clone();
        let cached = registry
            .latest(self.docker.engine_id())?
            .map(|report| report.sample);
        let now = now_ms();
        let docker_storage_interval = if self.config.storage.docker_budget_gb.is_some() {
            self.config.resources.monitor_interval_seconds
        } else {
            self.config.resources.report_interval_seconds
        };
        let need_load = cached
            .as_ref()
            .and_then(|sample| sample.engine_load_sampled_at_ms)
            .is_none_or(|at| {
                now.saturating_sub(at) >= self.config.resources.monitor_interval_seconds * 1000
            });
        let need_storage = cached
            .as_ref()
            .and_then(|sample| sample.docker_storage_measured_at_ms)
            .is_none_or(|at| now.saturating_sub(at) >= docker_storage_interval * 1000);
        let telemetry_lease = if need_load || need_storage {
            match registry.telemetry_lease() {
                Ok(lease) => Some(lease),
                Err(error) if error.code == ErrorCode::Busy => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let refresh_load = need_load && telemetry_lease.is_some();
        let refresh_storage = need_storage && telemetry_lease.is_some();
        let (host, disks, docker_rows, load) = tokio::join!(
            host::discover(),
            tokio::task::spawn_blocking(move || {
                let capacity = paths.each_ref().map(|path| storage::fs_measurement(path));
                let workspace = detailed
                    .then(|| storage::walk(&scan, Duration::from_millis(250)).ok())
                    .flatten()
                    .map(|report| report.allocated_bytes);
                let backing = docker_backing.as_deref().and_then(storage::fs_measurement);
                (capacity, workspace, backing)
            }),
            async {
                if refresh_storage {
                    self.docker.storage_accounting().await
                } else {
                    cached
                        .as_ref()
                        .and_then(|prior| prior.docker_storage_rows.clone())
                }
            },
            async {
                if refresh_load {
                    self.docker.container_load().await
                } else {
                    cached.as_ref().and_then(|sample| {
                        sample
                            .engine_container_cpu_millis
                            .zip(sample.engine_container_memory_bytes)
                    })
                }
            },
        );
        let (
            [workspace_filesystem, state_filesystem, temp_filesystem],
            allocated,
            docker_backing_filesystem,
        ) = disks.unwrap_or_default();
        let docker_storage_bytes = docker_rows.as_ref().and_then(|rows| {
            rows.iter()
                .try_fold(0_u64, |sum, row| sum.checked_add(row.approximate_bytes?))
        });
        let (headroom, measure) = if let Some(bytes) = host.memory.available_bytes.as_value() {
            (Some(*bytes), Some(MemoryMeasure::LinuxAvailable))
        } else if let Some(bytes) = host.memory.reclaimable_estimate_bytes.as_value() {
            (
                Some(*bytes),
                Some(MemoryMeasure::MacFreePlusInactiveEstimate),
            )
        } else {
            (None, None)
        };
        let sample = Sample {
            measured_at_ms: now_ms(),
            workspace: self.workspace.clone(),
            host_cpu_millis: host
                .cpu
                .logical_cores
                .as_value()
                .map(|count| u64::from(*count) * 1000),
            host_cpu_used_percent: host.cpu.utilization_percent.as_value().copied(),
            host_memory_bytes: host.memory.total_bytes.as_value().copied(),
            host_memory_headroom_bytes: headroom,
            host_memory_measure: measure,
            host_swap_used_bytes: host.memory.swap_used_bytes.as_value().copied(),
            kernel_memory_pressure: host.memory.pressure.as_value().map(memory_level),
            engine_cpu_millis: self.docker.engine_cpu_millis(),
            engine_memory_bytes: self.docker.engine_memory_bytes(),
            engine_container_cpu_millis: load.map(|(cpu, _)| cpu),
            engine_container_memory_bytes: load.map(|(_, memory)| memory),
            engine_load_sampled_at_ms: if refresh_load {
                Some(now_ms())
            } else {
                cached
                    .as_ref()
                    .and_then(|sample| sample.engine_load_sampled_at_ms)
            },
            workspace_filesystem,
            state_filesystem,
            temp_filesystem,
            docker_backing_filesystem,
            workspace_allocated_bytes: if detailed {
                allocated
            } else {
                self.scan.allocated_bytes
            },
            docker_storage_bytes,
            docker_storage_measured_at_ms: if refresh_storage {
                Some(now_ms())
            } else {
                cached
                    .as_ref()
                    .and_then(|prior| prior.docker_storage_measured_at_ms)
            },
            docker_storage_rows: docker_rows,
        };
        if detailed {
            *self.scan = WorkspaceScan {
                taken_at: Some(Instant::now()),
                allocated_bytes: allocated,
            };
        }
        Ok(sample)
    }

    async fn observe(&mut self, registry: &mut Registry) -> Result<Report> {
        let sample = self.sample(registry).await?;
        registry.observe(self.docker.engine_id(), sample, self.config)
    }

    pub async fn admission_sample(&mut self, registry: &mut Registry) -> Result<Report> {
        let report = self.observe(registry).await?;
        if report.pressure.level() == Level::Critical {
            self.enforce_victim(registry).await?;
        }
        if report.pressure.storage >= Level::Pressure && self.config.storage.auto_cleanup {
            self.sweep(registry).await?;
        }
        Ok(report)
    }

    /// Sample through a cooldown. A command that samples once and exits would restart it on every retry.
    pub async fn settled_admission_sample(&mut self, registry: &mut Registry) -> Result<Report> {
        let period = Duration::from_secs(self.config.resources.monitor_interval_seconds);
        let limit = Duration::from_secs(self.config.resources.cooldown_seconds) + period * 2;
        let started = Instant::now();
        let mut report = self.admission_sample(registry).await?;
        while report.cooling_down() && started.elapsed() < limit {
            tokio::time::sleep(period).await;
            report = self.admission_sample(registry).await?;
        }
        Ok(report)
    }

    pub async fn supervise(
        &mut self,
        registry: &mut Registry,
        run: &RunIdentity,
        initial: Report,
    ) -> Result<()> {
        let period = Duration::from_secs(self.config.resources.monitor_interval_seconds);
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut report = initial;
        let mut reduced = false;
        let mut sweep_at: Option<Instant> = None;
        let mut unobserved_at: Option<Instant> = None;
        loop {
            check_cancel(registry, run)?;
            let limit = self.config.execution.cpu_millis;
            let quota = cpu_quota(report.state, limit);
            let reduce = quota < limit;
            if reduce || reduced {
                self.resize(registry, run, quota).await?;
                reduced = reduce;
                check_cancel(registry, run)?;
            }
            if self.config.storage.auto_cleanup
                && report.pressure.storage >= Level::Pressure
                && sweep_at.is_none_or(|at| {
                    at.elapsed()
                        >= Duration::from_secs(self.config.resources.report_interval_seconds)
                })
            {
                self.sweep(registry).await?;
                sweep_at = Some(Instant::now());
            }
            interval.tick().await;
            report = self.observe(registry).await?;
            if report.pressure.telemetry == Level::Normal {
                unobserved_at = None;
            } else if unobserved_at.get_or_insert_with(Instant::now).elapsed()
                >= Duration::from_secs(self.config.resources.cooldown_seconds)
            {
                return Err(pressure_error("telemetry"));
            }
            check_cancel(registry, run)?;
            self.enforce_victim(registry).await?;
        }
    }

    pub async fn enforce_victim(&self, registry: &Registry) -> Result<()> {
        if let Some((victim, _)) = registry.pressure_victim(self.docker.engine_id())? {
            self.stop_victim(registry, &victim).await?;
        }
        Ok(())
    }

    async fn resize(&self, registry: &Registry, run: &RunIdentity, milli: u32) -> Result<()> {
        for resource in registry
            .resources(run)?
            .iter()
            .filter(|r| r.kind == "container" && r.id.is_some())
        {
            let Some(object) = self.docker.inspect_optional(resource).await? else {
                continue;
            };
            object.owned(run, resource)?;
            if object.container_state()?.running && object.cpu_millis() != Some(u64::from(milli)) {
                self.docker.update_cpu(&object.id, milli).await?;
                let updated = self.docker.inspect("container", &object.id).await?;
                updated.owned(run, resource)?;
                if updated.container_state()?.running
                    && updated.cpu_millis() != Some(u64::from(milli))
                {
                    return Err(pressure_error("cpu control"));
                }
                registry.record_control(run, &resource.role, "cpu_millis", milli)?;
            }
        }
        Ok(())
    }

    async fn stop_victim(&self, registry: &Registry, run: &RunIdentity) -> Result<()> {
        for resource in registry
            .resources(run)?
            .iter()
            .filter(|r| r.kind == "container" && r.id.is_some())
        {
            let attempt = async {
                let Some(object) = self.docker.inspect_optional(resource).await? else {
                    return Ok(false);
                };
                object.owned(run, resource)?;
                if !object.container_state()?.running {
                    return Ok(false);
                }
                self.docker
                    .run(&["container", "stop", "--timeout", "2", "--", &object.id])
                    .await?;
                let Some(updated) = self.docker.inspect_optional(resource).await? else {
                    return Ok(true);
                };
                updated.owned(run, resource)?;
                updated.inactive()
            }
            .await;
            match attempt {
                Ok(true) => registry.record_control(run, &resource.role, "pressure_stop", 1)?,
                Ok(false) => {}
                Err(_) => {
                    registry.record_control(run, &resource.role, "pressure_stop_failed", 1)?
                }
            }
        }
        Ok(())
    }

    pub async fn sweep(&self, registry: &mut Registry) -> Result<()> {
        for id in registry.completed_for_cleanup(self.docker.engine_id())? {
            let _lease = match registry.lease(id) {
                Ok(lease) => lease,
                Err(error) if error.code == ErrorCode::Busy => continue,
                Err(error) => return Err(error),
            };
            let (run, state) = registry.lookup(id)?;
            if state != "running" {
                cleanup_resources(self.docker, registry, &run, CleanupMode::Remove, false).await?;
                registry.release(&run)?;
            }
        }
        Ok(())
    }
}

pub(super) fn check_cancel(registry: &Registry, run: &RunIdentity) -> Result<()> {
    if let Some(axis) = registry.cancel_axis(run)? {
        return Err(pressure_error(&axis));
    }
    Ok(())
}

pub(super) fn cpu_quota(state: State, limit: u32) -> u32 {
    if matches!(state, State::Throttled | State::Critical | State::Recovery) {
        (limit / 2).max(50)
    } else {
        limit
    }
}

fn pressure_error(axis: &str) -> Error {
    Error::new(
        ErrorCode::ResourcePressure,
        format!("Execution cancelled by {axis} backpressure. The source revision is preserved."),
    )
}

fn memory_level(pressure: &KernelPressure) -> Level {
    match pressure {
        #[cfg(target_os = "macos")]
        KernelPressure::MacOsMemoryStatus { level } => match level.as_str() {
            "critical" => Level::Critical,
            "warning" => Level::Throttled,
            _ => Level::Normal,
        },
        #[cfg(target_os = "linux")]
        KernelPressure::LinuxPsi {
            some_avg10_percent,
            full_avg10_percent,
        } => {
            if *full_avg10_percent >= 10.0 {
                Level::Critical
            } else if *full_avg10_percent >= 2.0 || *some_avg10_percent >= 15.0 {
                Level::Throttled
            } else if *some_avg10_percent >= 5.0 {
                Level::Pressure
            } else {
                Level::Normal
            }
        }
    }
}
