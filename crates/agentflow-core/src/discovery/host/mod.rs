#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

use serde::Serialize;
use std::time::Duration;

use crate::observation::Observation;

#[derive(Debug, Serialize)]
pub struct Host {
    pub operating_system: &'static str,
    pub runtime_architecture: &'static str,
    pub architecture: Observation<String>,
    pub cpu: Cpu,
    pub memory: Memory,
}

#[derive(Debug, Serialize)]
pub struct Cpu {
    pub logical_cores: Observation<u32>,
    pub physical_cores: Observation<u32>,
    pub core_classes: Observation<Vec<CoreClass>>,
    pub utilization_percent: Observation<f64>,
    pub utilization_sample_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct CoreClass {
    pub name: String,
    pub logical_cores: u32,
    pub physical_cores: u32,
}

#[derive(Debug, Serialize)]
pub struct Memory {
    pub total_bytes: Observation<u64>,
    pub available_bytes: Observation<u64>,
    pub free_bytes: Observation<u64>,
    pub reclaimable_estimate_bytes: Observation<u64>,
    pub swap_used_bytes: Observation<u64>,
    pub pressure: Observation<Pressure>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Pressure {
    #[cfg(target_os = "macos")]
    MacOsMemoryStatus { level: String },
    #[cfg(target_os = "linux")]
    LinuxPsi {
        some_avg10_percent: f64,
        full_avg10_percent: f64,
    },
}

#[derive(Clone, Copy)]
pub(super) struct Counters {
    pub total: u64,
    pub idle: u64,
}

pub async fn discover() -> Host {
    // XNU may return cached host_statistics counters within a one-second window.
    #[cfg(target_os = "macos")]
    const SAMPLE_MS: u64 = 1_100;
    #[cfg(target_os = "linux")]
    const SAMPLE_MS: u64 = 250;
    let first = platform::cpu_ticks();
    let started = std::time::Instant::now();
    let mut cpu = platform::cpu();
    let memory = platform::memory();
    let architecture = platform::architecture();
    if let Some(remaining) = Duration::from_millis(SAMPLE_MS).checked_sub(started.elapsed()) {
        tokio::time::sleep(remaining).await;
    }
    cpu.utilization_sample_ms = started.elapsed().as_millis() as u64;
    cpu.utilization_percent = first
        .zip(platform::cpu_ticks())
        .and_then(|(first, second)| utilization(first, second))
        .map_or_else(
            || Observation::unavailable("Usable host CPU counters were not available."),
            Observation::available,
        );
    Host {
        operating_system: std::env::consts::OS,
        runtime_architecture: std::env::consts::ARCH,
        architecture,
        cpu,
        memory,
    }
}

fn utilization(start: Counters, end: Counters) -> Option<f64> {
    let total = end.total.checked_sub(start.total)?;
    let idle = end.idle.checked_sub(start.idle)?;
    (total > 0 && idle <= total).then(|| (total - idle) as f64 * 100.0 / total as f64)
}

pub(super) fn observed<T>(value: Option<T>, reason: &'static str) -> Observation<T> {
    value.map_or_else(|| Observation::unavailable(reason), Observation::available)
}

pub(super) fn online_cpus() -> Option<u32> {
    // SAFETY: sysconf requires no pointers and has no side effects for this selector.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u32::try_from(count).ok().filter(|count| *count > 0)
}

pub(super) fn uname_architecture() -> Option<String> {
    // SAFETY: uname writes to an appropriately sized writable utsname.
    let mut info = std::mem::MaybeUninit::<libc::utsname>::uninit();
    if unsafe { libc::uname(info.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: successful uname initialized the structure and NUL-terminated machine.
    let info = unsafe { info.assume_init() };
    let text = unsafe { std::ffi::CStr::from_ptr(info.machine.as_ptr()) }
        .to_str()
        .ok()?;
    Some(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utilization_uses_counter_deltas_and_rejects_invalid_samples() {
        let first = Counters {
            total: 100,
            idle: 40,
        };
        assert_eq!(
            utilization(
                first,
                Counters {
                    total: 200,
                    idle: 115
                }
            ),
            Some(25.0)
        );
        assert_eq!(utilization(first, first), None);
        assert_eq!(
            utilization(
                first,
                Counters {
                    total: 120,
                    idle: 61
                }
            ),
            None
        );
        assert_eq!(
            utilization(
                first,
                Counters {
                    total: 99,
                    idle: 55
                }
            ),
            None
        );
    }
}
