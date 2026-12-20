use std::{ffi::CString, mem::size_of, ptr};

use super::{
    CoreClass, Counters, Cpu, Memory, Observation, Pressure, observed, online_cpus,
    uname_architecture,
};

use mach2::{mach_init::mach_host_self, mach_port::mach_port_deallocate, traps::mach_task_self};

pub(super) fn architecture() -> Observation<String> {
    let arch = if sysctl_number::<u32>("hw.optional.arm64") == Some(1) {
        Some("arm64".to_owned())
    } else {
        uname_architecture()
    };
    observed(arch, "Hardware architecture could not be queried.")
}

pub(super) fn cpu() -> Cpu {
    Cpu {
        logical_cores: observed(
            sysctl_number("hw.logicalcpu").or_else(online_cpus),
            "Online CPU count could not be queried.",
        ),
        physical_cores: observed(
            sysctl_number("hw.physicalcpu"),
            "Physical core count was not exposed by sysctl.",
        ),
        core_classes: observed(
            core_classes(),
            "Performance level topology was not exposed by sysctl.",
        ),
        utilization_percent: Observation::unavailable("CPU sample pending."),
        utilization_sample_ms: 0,
    }
}

fn core_classes() -> Option<Vec<CoreClass>> {
    let levels = sysctl_number::<u32>("hw.nperflevels")?;
    if !(1..=16).contains(&levels) {
        return None;
    }
    (0..levels)
        .map(|level| {
            let prefix = format!("hw.perflevel{level}");
            let mut buffer = [0_u8; 128];
            let size = sysctl(
                &format!("{prefix}.name"),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )?;
            let name = std::str::from_utf8(buffer.get(..size)?.strip_suffix(&[0])?)
                .ok()?
                .to_owned();
            Some(CoreClass {
                name,
                logical_cores: sysctl_number(&format!("{prefix}.logicalcpu"))?,
                physical_cores: sysctl_number(&format!("{prefix}.physicalcpu"))?,
            })
        })
        .collect()
}

pub(super) fn cpu_ticks() -> Option<Counters> {
    let mut ticks = [0_u32; libc::HOST_CPU_LOAD_INFO_COUNT as usize];
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: the typed buffer and count match HOST_CPU_LOAD_INFO. The host send right is released below.
    let result = unsafe {
        let host = mach_host_self();
        let result = libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr().cast(),
            &mut count,
        );
        mach_port_deallocate(mach_task_self(), host);
        result
    };
    (result == libc::KERN_SUCCESS && count == libc::HOST_CPU_LOAD_INFO_COUNT).then(|| Counters {
        total: ticks.into_iter().map(u64::from).sum(),
        idle: u64::from(ticks[libc::CPU_STATE_IDLE as usize]),
    })
}

pub(super) fn memory() -> Memory {
    let swap = sysctl_number::<libc::xsw_usage>("vm.swapusage").map(|swap| swap.xsu_used);
    let pressure = sysctl_number::<u32>("kern.memorystatus_vm_pressure_level").and_then(|value| {
        let level = match value {
            1 => "normal",
            2 => "warning",
            4 => "critical",
            _ => return None,
        };
        Some(Pressure::MacOsMemoryStatus {
            level: level.to_owned(),
        })
    });
    let pages = memory_pages();
    Memory {
        total_bytes: observed(
            sysctl_number("hw.memsize"),
            "Physical memory was not exposed by sysctl.",
        ),
        available_bytes: Observation::unsupported(
            "macOS has no equivalent to Linux MemAvailable in this adapter.",
        ),
        free_bytes: observed(
            pages.map(|(free, _)| free),
            "Mach VM free-page counters could not be queried.",
        ),
        reclaimable_estimate_bytes: observed(
            pages.map(|(_, estimate)| estimate),
            "Mach VM free and inactive page counters could not be queried.",
        ),
        swap_used_bytes: observed(swap, "Swap usage was not exposed by sysctl."),
        pressure: observed(
            pressure,
            "A known kernel memory-pressure level was not exposed by sysctl.",
        ),
    }
}

fn memory_pages() -> Option<(u64, u64)> {
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: zero is valid for the integer fields of vm_statistics64. Older kernels
    // can return shorter structures and free_count is the first field.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let result = unsafe {
        let host = mach_host_self();
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        );
        mach_port_deallocate(mach_task_self(), host);
        result
    };
    if result != libc::KERN_SUCCESS || count < 3 {
        return None;
    }
    // SAFETY: sysconf requires no pointers and has no side effects for this selector.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size).ok()?;
    let free = page_size.checked_mul(u64::from(stats.free_count))?;
    let inactive = page_size.checked_mul(u64::from(stats.inactive_count))?;
    Some((free, free.checked_add(inactive)?))
}

fn sysctl_number<T: Copy>(name: &str) -> Option<T> {
    // Used for integer types and xsw_usage (a C struct containing only integers).
    let mut output = std::mem::MaybeUninit::<T>::uninit();
    let size = sysctl(name, output.as_mut_ptr().cast(), size_of::<T>())?;
    // SAFETY: every byte was initialized by the successful size-checked syscall.
    (size == size_of::<T>()).then(|| unsafe { output.assume_init() })
}

fn sysctl(name: &str, buffer: *mut libc::c_void, capacity: usize) -> Option<usize> {
    let name = CString::new(name).ok()?;
    let mut size = capacity;
    // SAFETY: all callers pass a valid buffer of capacity bytes. No new value is supplied.
    let code = unsafe { libc::sysctlbyname(name.as_ptr(), buffer, &mut size, ptr::null_mut(), 0) };
    (code == 0 && size <= capacity).then_some(size)
}
