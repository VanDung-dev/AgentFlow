use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{
    config::{Config, ExecutionPolicy},
    discovery::storage::Filesystem,
    error::{Error, ErrorCode, Result},
};

pub(crate) const MIB: u64 = 1024 * 1024;
const GB: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    #[default]
    Normal,
    Pressure,
    Throttled,
    Critical,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Normal,
    Pressure,
    Throttled,
    Critical,
    Recovery,
}

impl From<Level> for State {
    fn from(level: Level) -> Self {
        match level {
            Level::Normal => Self::Normal,
            Level::Pressure => Self::Pressure,
            Level::Throttled => Self::Throttled,
            Level::Critical => Self::Critical,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Pressure {
    pub cpu: Level,
    pub memory: Level,
    pub storage: Level,
    pub telemetry: Level,
}

impl Pressure {
    pub(crate) fn level(self) -> Level {
        self.cpu
            .max(self.memory)
            .max(self.storage)
            .max(self.telemetry)
    }

    pub(crate) fn critical_axis(self) -> &'static str {
        if self.storage == Level::Critical {
            "storage"
        } else if self.memory == Level::Critical {
            "memory"
        } else if self.cpu == Level::Critical {
            "cpu"
        } else {
            "telemetry"
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryMeasure {
    LinuxAvailable,
    MacFreePlusInactiveEstimate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Sample {
    pub measured_at_ms: u64,
    pub workspace: std::path::PathBuf,
    pub host_cpu_millis: Option<u64>,
    pub host_cpu_used_percent: Option<f64>,
    pub host_memory_bytes: Option<u64>,
    pub host_memory_headroom_bytes: Option<u64>,
    pub(crate) host_memory_measure: Option<MemoryMeasure>,
    pub host_swap_used_bytes: Option<u64>,
    pub kernel_memory_pressure: Option<Level>,
    pub engine_cpu_millis: u64,
    pub engine_memory_bytes: u64,
    pub engine_container_cpu_millis: Option<u64>,
    pub engine_container_memory_bytes: Option<u64>,
    pub engine_load_sampled_at_ms: Option<u64>,
    pub workspace_filesystem: Option<Filesystem>,
    pub state_filesystem: Option<Filesystem>,
    pub temp_filesystem: Option<Filesystem>,
    pub docker_backing_filesystem: Option<Filesystem>,
    pub workspace_allocated_bytes: Option<u64>,
    pub docker_storage_bytes: Option<u64>,
    pub docker_storage_rows: Option<Vec<StorageRow>>,
    pub docker_storage_measured_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StorageRow {
    pub category: String,
    pub approximate_bytes: Option<u64>,
    pub reclaimable: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Report {
    pub sample: Sample,
    pub pressure: Pressure,
    pub state: State,
    pub capacity: Budget,
    pub since_ms: u64,
    pub(crate) clear_since_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Budget {
    pub workloads: u32,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub storage_bytes: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Reservation {
    pub priority: u8,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub storage_bytes: u64,
}

impl Reservation {
    pub(crate) fn new(config: &Config, priority: u8) -> Self {
        let ExecutionPolicy {
            cpu_millis,
            memory_mib,
            snapshot_mib,
            ..
        } = config.execution;
        Self {
            priority,
            cpu_millis: u64::from(cpu_millis),
            // Includes both archive buffers and packaging overhead in the invoking process.
            memory_bytes: (u64::from(memory_mib) + 4 * u64::from(snapshot_mib)) * MIB,
            storage_bytes: (u64::from(config.storage.estimated_workload_mib)
                + u64::from(snapshot_mib))
                * MIB,
        }
    }
}

impl Sample {
    fn filesystems(&self, config: &Config) -> Option<impl Iterator<Item = &Filesystem>> {
        let backing = if config.storage.docker_backing_path.is_some() {
            Some(self.docker_backing_filesystem.as_ref()?)
        } else {
            None
        };
        Some(
            [
                self.workspace_filesystem.as_ref()?,
                self.state_filesystem.as_ref()?,
                self.temp_filesystem.as_ref()?,
            ]
            .into_iter()
            .chain(backing),
        )
    }

    fn storage_pressure(&self, config: &Config) -> Level {
        let policy = &config.storage;
        let floor = u64::from(policy.minimum_free_space_gb) * GB;
        let mut level = if self.filesystems(config).is_some() {
            Level::Normal
        } else {
            Level::Pressure
        };
        for disk in [
            self.workspace_filesystem.as_ref(),
            self.state_filesystem.as_ref(),
            self.temp_filesystem.as_ref(),
            self.docker_backing_filesystem.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            level = level.max(storage_level(
                disk.used_percent,
                disk.available_bytes,
                floor,
                policy.soft_limit_percent,
                policy.hard_limit_percent,
            ));
        }
        if let Some(max) = policy.docker_budget_gb {
            let Some(used) = self.docker_storage_bytes else {
                return level.max(Level::Pressure);
            };
            let max = u64::from(max) * GB;
            let percent = 100.0 * used as f64 / max as f64;
            level = level.max(storage_level(
                percent,
                max.saturating_sub(used),
                0,
                policy.soft_limit_percent,
                policy.hard_limit_percent,
            ));
        }
        level
    }

    fn decisions(&self, config: &Config) -> (Pressure, bool) {
        let r = &config.resources;
        let mut result = Pressure {
            storage: self.storage_pressure(config),
            ..Pressure::default()
        };
        let engine_cpu = self
            .engine_container_cpu_millis
            .filter(|_| self.engine_cpu_millis > 0)
            .map(|used| 100.0 * used as f64 / self.engine_cpu_millis as f64);
        let cpu = self
            .host_cpu_used_percent
            .map(|host| host.max(engine_cpu.unwrap_or_default()));
        result.cpu = cpu.map_or(Level::Normal, |value| {
            upper(
                value,
                [
                    r.cpu_soft_percent,
                    r.cpu_throttle_percent,
                    r.cpu_critical_percent,
                ],
            )
        });
        let available = self
            .host_memory_headroom_bytes
            .zip(self.host_memory_bytes)
            .filter(|(_, total)| *total > 0)
            .map(|(available, total)| 100.0 * available as f64 / total as f64);
        result.memory = self.kernel_memory_pressure.unwrap_or_default();
        let engine_available = self
            .engine_container_memory_bytes
            .filter(|_| self.engine_memory_bytes > 0)
            .map(|used| {
                100.0 * self.engine_memory_bytes.saturating_sub(used) as f64
                    / self.engine_memory_bytes as f64
            });
        if let Some(available) = available.map(|host| host.min(engine_available.unwrap_or(100.0))) {
            result.memory = result.memory.max(upper(
                100.0 - available,
                [
                    100 - r.memory_soft_percent,
                    100 - r.memory_throttle_percent,
                    100 - r.memory_critical_percent,
                ],
            ));
        }
        if cpu.is_none()
            || available.is_none()
            || self.host_cpu_millis.is_none()
            || self.filesystems(config).is_none()
            || (config.storage.docker_budget_gb.is_some() && self.docker_storage_bytes.is_none())
        {
            result.telemetry = Level::Pressure;
        }
        let clear = result.level() == Level::Normal
            && cpu.is_some_and(|value| value <= f64::from(r.cpu_soft_percent.saturating_sub(4)))
            && available.is_some_and(|mem| mem >= f64::from(r.memory_soft_percent) + 3.0)
            && self.filesystems(config).is_some_and(|mut filesystems| {
                filesystems.all(|disk| {
                    disk.used_percent
                        <= f64::from(config.storage.soft_limit_percent.saturating_sub(3))
                        && disk.available_bytes
                            >= u64::from(config.storage.minimum_free_space_gb) * GB * 2
                })
            });
        (result, clear)
    }

    fn capacity(&self, config: &Config) -> Budget {
        let r = &config.resources;
        let host_cpu = self.host_cpu_millis.unwrap_or_default();
        let host_mem = self.host_memory_bytes.unwrap_or_default();
        let observed_idle = self.host_cpu_used_percent.map_or(0, |used| {
            (host_cpu as f64 * (100.0 - used.clamp(0.0, 100.0)) / 100.0) as u64
        });
        let host_cpu_cap = host_cpu * u64::from(100 - r.host_reserve_percent) / 100;
        let engine_cpu_cap =
            self.engine_cpu_millis * u64::from(100 - r.engine_reserve_percent) / 100;
        let host_memory_cap = host_mem * u64::from(100 - r.host_reserve_percent) / 100;
        let engine_memory_cap =
            self.engine_memory_bytes * u64::from(100 - r.engine_reserve_percent) / 100;
        let memory_floor = host_mem * u64::from(r.memory_critical_percent) / 100;
        let floor = u64::from(config.storage.minimum_free_space_gb) * GB;
        let host_storage = self.filesystems(config).map_or(0, |filesystems| {
            filesystems
                .map(|disk| disk.available_bytes.saturating_sub(floor))
                .min()
                .unwrap_or_default()
        });
        let engine_storage = config.storage.docker_budget_gb.map_or(u64::MAX, |max| {
            self.docker_storage_bytes
                .map_or(0, |used| (u64::from(max) * GB).saturating_sub(used))
        });
        Budget {
            workloads: r.max_workloads,
            cpu_millis: host_cpu_cap
                .min(engine_cpu_cap)
                .min(engine_cpu_cap.saturating_sub(self.engine_container_cpu_millis.unwrap_or(0)))
                .min(observed_idle)
                .min(r.cpu_budget_millis.map_or(u64::MAX, u64::from)),
            memory_bytes: host_memory_cap
                .min(engine_memory_cap)
                .min(
                    engine_memory_cap
                        .saturating_sub(self.engine_container_memory_bytes.unwrap_or(0)),
                )
                .min(
                    self.host_memory_headroom_bytes
                        .unwrap_or_default()
                        .saturating_sub(memory_floor),
                )
                .min(
                    r.memory_budget_mib
                        .map_or(u64::MAX, |mib| u64::from(mib) * MIB),
                ),
            storage_bytes: host_storage.min(engine_storage),
        }
    }
}

fn upper(value: f64, [soft, throttle, hard]: [u32; 3]) -> Level {
    if value >= f64::from(hard) {
        Level::Critical
    } else if value >= f64::from(throttle) {
        Level::Throttled
    } else if value >= f64::from(soft) {
        Level::Pressure
    } else {
        Level::Normal
    }
}

fn storage_level(percent: f64, available: u64, floor: u64, soft: u32, hard: u32) -> Level {
    if percent >= f64::from(hard) || available <= floor {
        Level::Critical
    } else if percent >= f64::from(soft) || available < floor.saturating_mul(3) / 2 {
        Level::Pressure
    } else {
        Level::Normal
    }
}

impl Report {
    pub(crate) fn evaluate(sample: Sample, previous: Option<&Self>, config: &Config) -> Self {
        let (pressure, clear) = sample.decisions(config);
        let now = sample.measured_at_ms;
        let cooldown = config.resources.cooldown_seconds * 1000;
        let mut capacity = sample.capacity(config);
        let previous = previous.filter(|old| old.sample.measured_at_ms <= now);
        let (state, since_ms, clear_since_ms) = match previous {
            None => (pressure.level().into(), now, None),
            Some(old) => {
                let previous_level = match old.state {
                    State::Critical => Level::Critical,
                    State::Throttled => Level::Throttled,
                    State::Pressure => Level::Pressure,
                    State::Normal | State::Recovery => Level::Normal,
                };
                if pressure.level() != Level::Normal {
                    let next: State = previous_level.max(pressure.level()).into();
                    (
                        next,
                        if next == old.state { old.since_ms } else { now },
                        None,
                    )
                } else if old.state == State::Normal {
                    (State::Normal, old.since_ms, None)
                } else {
                    let timing_gap = now.saturating_sub(old.sample.measured_at_ms)
                        > config.resources.monitor_interval_seconds * 3000;
                    let clear_since = clear.then(|| {
                        if timing_gap {
                            now
                        } else {
                            old.clear_since_ms.unwrap_or(now)
                        }
                    });
                    let stable =
                        clear_since.is_some_and(|since| now.saturating_sub(since) >= cooldown);
                    match (old.state, stable) {
                        (State::Recovery, true) if now.saturating_sub(old.since_ms) >= cooldown => {
                            (State::Normal, now, None)
                        }
                        (State::Recovery, _) => (State::Recovery, old.since_ms, clear_since),
                        (_, true) => (State::Recovery, now, Some(now)),
                        _ => (old.state, old.since_ms, clear_since),
                    }
                }
            }
        };
        if state == State::Recovery {
            // Admit a small cohort first. The next stable window restores the full budget.
            let step = clear_since_ms.map_or(0, |clear| {
                (now.saturating_sub(since_ms.max(clear)) / (cooldown / 2).max(1)).min(1) as u32
            });
            capacity.workloads = capacity.workloads.min(1 + step);
        } else if state != State::Normal {
            capacity.workloads = 0;
        }
        Self {
            sample,
            pressure,
            state,
            capacity,
            since_ms,
            clear_since_ms,
        }
    }

    pub(crate) fn admit(&self, used: Budget, request: Reservation) -> Result<()> {
        let cap = self.capacity;
        if cap.workloads == 0 {
            return Err(deferred(format!(
                "Execution deferred under {:?} resource pressure.",
                self.state
            )));
        }
        if used.workloads >= cap.workloads
            || used.cpu_millis.saturating_add(request.cpu_millis) > cap.cpu_millis
            || used.memory_bytes.saturating_add(request.memory_bytes) > cap.memory_bytes
            || used.storage_bytes.saturating_add(request.storage_bytes) > cap.storage_bytes
        {
            return Err(deferred(
                "Execution deferred because the current CPU, memory, storage, or concurrency budget is reserved or unavailable.",
            ));
        }
        Ok(())
    }
}

pub(crate) fn deferred(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::ResourceDeferred, message)
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn docker_bytes(input: &str) -> Option<u64> {
    let boundary = input.find(|ch: char| !ch.is_ascii_digit() && ch != '.')?;
    let amount = input[..boundary].parse::<f64>().ok()?;
    let multiplier = match input[boundary..].trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1048576.0,
        "gib" => 1073741824.0,
        "tib" => 1099511627776.0,
        _ => return None,
    };
    let bytes = amount * multiplier;
    (bytes.is_finite() && (0.0..u64::MAX as f64).contains(&bytes)).then(|| bytes.ceil() as u64)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn healthy(at: u64) -> Sample {
        let fs = Filesystem {
            capacity_bytes: 200 * GB,
            available_bytes: 100 * GB,
            used_percent: 50.0,
        };
        Sample {
            measured_at_ms: at,
            workspace: "/test/workspace".into(),
            host_cpu_millis: Some(8_000),
            host_cpu_used_percent: Some(25.0),
            host_memory_bytes: Some(32_768 * MIB),
            host_memory_headroom_bytes: Some(16_384 * MIB),
            host_memory_measure: Some(MemoryMeasure::LinuxAvailable),
            host_swap_used_bytes: None,
            kernel_memory_pressure: None,
            engine_cpu_millis: 4_000,
            engine_memory_bytes: 8_192 * MIB,
            engine_container_cpu_millis: Some(0),
            engine_container_memory_bytes: Some(0),
            engine_load_sampled_at_ms: Some(at),
            workspace_filesystem: Some(fs.clone()),
            state_filesystem: Some(fs.clone()),
            temp_filesystem: Some(fs),
            docker_backing_filesystem: None,
            workspace_allocated_bytes: None,
            docker_storage_bytes: None,
            docker_storage_rows: None,
            docker_storage_measured_at_ms: None,
        }
    }

    #[test]
    fn separates_cpu_memory_storage_and_missing_observations() {
        let config = Config::default();
        let mut sample = healthy(0);
        sample.host_cpu_used_percent = Some(82.0);
        assert_eq!(sample.decisions(&config).0.cpu, Level::Pressure);
        sample.host_cpu_used_percent = None;
        sample.kernel_memory_pressure = Some(Level::Critical);
        let (pressure, _) = sample.decisions(&config);
        assert_eq!(pressure.memory, Level::Critical);
        assert_eq!(pressure.telemetry, Level::Pressure);
        assert_eq!(pressure.critical_axis(), "memory");
        sample.kernel_memory_pressure = None;
        sample.host_cpu_used_percent = Some(5.0);
        sample
            .workspace_filesystem
            .as_mut()
            .unwrap()
            .available_bytes = 19 * GB;
        assert_eq!(sample.decisions(&config).0.critical_axis(), "storage");
        sample.workspace_filesystem = healthy(0).workspace_filesystem;
        sample.engine_container_cpu_millis = Some(3_800);
        assert_eq!(sample.decisions(&config).0.cpu, Level::Throttled);
    }

    #[test]
    fn requires_clear_samples_and_limits_recovery_slots() {
        let config = Config::default();
        let mut sample = healthy(1_000);
        sample.host_cpu_used_percent = Some(98.0);
        let mut view = Report::evaluate(sample, None, &config);
        assert_eq!(view.state, State::Critical);
        let mut borderline = healthy(4_000);
        borderline.host_cpu_used_percent = Some(79.0);
        view = Report::evaluate(borderline, Some(&view), &config);
        assert_eq!(view.state, State::Critical);
        for at in [7_000, 10_000, 13_000, 16_000, 19_000] {
            view = Report::evaluate(healthy(at), Some(&view), &config);
        }
        assert_eq!(view.state, State::Recovery);
        assert_eq!(view.capacity.workloads, 1);
        for at in [22_000, 25_000] {
            view = Report::evaluate(healthy(at), Some(&view), &config);
        }
        assert_eq!(view.capacity.workloads, 2);
        for at in [28_000, 31_000] {
            view = Report::evaluate(healthy(at), Some(&view), &config);
        }
        assert_eq!(view.state, State::Normal);
        assert_eq!(view.capacity.workloads, config.resources.max_workloads);
    }

    #[test]
    fn admission_uses_engine_host_disk_and_existing_reservations() {
        let config = Config::default();
        let request = Reservation::new(&config, 50);
        let view = Report::evaluate(healthy(0), None, &config);
        assert_eq!(view.capacity.cpu_millis, 3_000);
        assert!(view.admit(Budget::default(), request).is_ok());
        for used in [
            Budget {
                workloads: 4,
                ..Budget::default()
            },
            Budget {
                cpu_millis: 2_500,
                ..Budget::default()
            },
            Budget {
                memory_bytes: 6_000 * MIB,
                ..Budget::default()
            },
            Budget {
                storage_bytes: 80 * GB,
                ..Budget::default()
            },
        ] {
            assert_eq!(
                view.admit(used, request).unwrap_err().code,
                ErrorCode::ResourceDeferred
            );
        }
        let mut policy = config;
        policy.storage.docker_budget_gb = Some(50);
        assert_eq!(
            Report::evaluate(healthy(0), None, &policy).state,
            State::Pressure
        );
        let mut sample = healthy(0);
        sample.docker_storage_bytes = Some(46 * GB);
        assert_eq!(
            Report::evaluate(sample, None, &policy).pressure.storage,
            Level::Critical
        );
        assert_eq!(docker_bytes("3.5GB"), Some(3_500_000_000));
        assert_eq!(docker_bytes("2 MiB"), Some(2 * MIB));
        assert_eq!(docker_bytes("unknown"), None);
    }
}
