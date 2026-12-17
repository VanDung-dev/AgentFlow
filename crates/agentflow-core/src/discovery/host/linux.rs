use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader},
};

use super::{
    Counters, Cpu, Memory, Observation, Pressure, observed, online_cpus, uname_architecture,
};

pub(super) fn architecture() -> Observation<String> {
    observed(
        uname_architecture(),
        "Kernel architecture could not be queried.",
    )
}

pub(super) fn cpu() -> Cpu {
    Cpu {
        logical_cores: observed(online_cpus(), "Online CPU count could not be queried."),
        physical_cores: observed(
            physical_cores(),
            "Online CPU topology was not exposed by sysfs.",
        ),
        core_classes: Observation::unsupported(
            "Linux performance and efficiency core classification is unavailable.",
        ),
        utilization_percent: Observation::unavailable("CPU sample pending."),
        utilization_sample_ms: 0,
    }
}

fn physical_cores() -> Option<u32> {
    let online = fs::read_to_string("/sys/devices/system/cpu/online").ok()?;
    let mut cores = HashSet::new();
    let mut logical = 0;
    for range in online.trim().split(',') {
        let (start, end) = range.split_once('-').unwrap_or((range, range));
        let (start, end) = (start.parse::<u32>().ok()?, end.parse::<u32>().ok()?);
        if start > end || end > 65_535 {
            return None;
        }
        for cpu in start..=end {
            let siblings = fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
            ))
            .ok()?;
            cores.insert(siblings.trim().to_owned());
            logical += 1;
        }
    }
    // Linux exposes placeholder singleton sibling masks on some architectures.
    // Count the topology sysfs actually exposes and reject a changing online set.
    (logical == online_cpus()? && !cores.contains("") && !cores.is_empty())
        .then_some(cores.len() as u32)
}

pub(super) fn cpu_ticks() -> Option<Counters> {
    let mut first = String::new();
    BufReader::new(fs::File::open("/proc/stat").ok()?)
        .read_line(&mut first)
        .ok()?;
    parse_cpu(&first)
}

fn parse_cpu(line: &str) -> Option<Counters> {
    let mut columns = line.split_ascii_whitespace();
    if columns.next()? != "cpu" {
        return None;
    }
    // guest and guest_nice are already included in user and nice.
    let values: Vec<u64> = columns
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let total = values
        .iter()
        .try_fold(0_u64, |sum, value| sum.checked_add(*value))?;
    let idle = values
        .get(3)?
        .checked_add(values.get(4).copied().unwrap_or_default())?;
    Some(Counters { total, idle })
}

pub(super) fn memory() -> Memory {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let fields: HashMap<_, _> = meminfo
        .lines()
        .filter_map(|line| line.split_once(':'))
        .collect();
    let bytes = |name| {
        let (number, unit) = fields.get(name)?.trim().split_once(' ')?;
        (unit.trim() == "kB").then_some(())?;
        number.parse::<u64>().ok()?.checked_mul(1024)
    };
    let pressure = fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|data| parse_pressure(&data));
    Memory {
        total_bytes: observed(bytes("MemTotal"), "MemTotal is unavailable."),
        available_bytes: observed(bytes("MemAvailable"), "MemAvailable is unavailable."),
        free_bytes: observed(bytes("MemFree"), "MemFree is unavailable."),
        reclaimable_estimate_bytes: Observation::unsupported(
            "Linux provides MemAvailable directly.",
        ),
        swap_used_bytes: observed(
            bytes("SwapTotal")
                .zip(bytes("SwapFree"))
                .and_then(|(total, free)| total.checked_sub(free)),
            "SwapTotal or SwapFree is unavailable.",
        ),
        pressure: observed(
            pressure,
            "Kernel memory pressure stall information is unavailable.",
        ),
    }
}

fn parse_pressure(data: &str) -> Option<Pressure> {
    fn avg10(data: &str, category: &str) -> Option<f64> {
        let line = data
            .lines()
            .find(|line| line.split_ascii_whitespace().next() == Some(category))?;
        let value = line
            .split_ascii_whitespace()
            .find_map(|word| word.strip_prefix("avg10="))?
            .parse::<f64>()
            .ok()?;
        (0.0..=100.0).contains(&value).then_some(value)
    }
    Some(Pressure::LinuxPsi {
        some_avg10_percent: avg10(data, "some")?,
        full_avg10_percent: avg10(data, "full")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_samples_without_counting_guest_twice() {
        let cpu = parse_cpu("cpu 100 20 30 40 50 60 70 80 90 100").unwrap();
        assert_eq!(cpu.total, 450);
        assert_eq!(cpu.idle, 90);
        assert!(parse_cpu("cpu0 1 2 3 4").is_none());
        assert!(parse_pressure("some avg10=0.00 avg60=0.00\nfull avg10=100.00").is_some());
        assert!(parse_pressure("some avg10=0.00").is_none());
    }
}
