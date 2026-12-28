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
fn engine_pressure_remains_visible_when_host_measurements_are_missing() {
    let config = Config::default();
    let mut sample = healthy(0);
    sample.host_cpu_used_percent = None;
    sample.host_memory_headroom_bytes = None;
    sample.engine_container_cpu_millis = Some(4_000);
    sample.engine_container_memory_bytes = Some(8_192 * MIB);

    let (pressure, clear) = sample.decisions(&config);
    assert_eq!(pressure.cpu, Level::Critical);
    assert_eq!(pressure.memory, Level::Critical);
    assert_eq!(pressure.telemetry, Level::Pressure);
    assert!(!clear);
}

#[test]
fn recovery_requires_memory_headroom_on_both_host_and_engine() {
    let config = Config::default();
    let mut sample = healthy(0);
    sample.engine_container_memory_bytes = Some(6_400 * MIB);

    let (pressure, clear) = sample.decisions(&config);
    assert_eq!(pressure.memory, Level::Normal);
    assert!(!clear);

    sample.engine_container_memory_bytes = Some(6_000 * MIB);
    assert!(sample.decisions(&config).1);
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

#[test]
fn provider_recovery_ramps_independently_of_docker_capacity() {
    let mut config = Config::default();
    config.agents.max_workers = 4;
    config.resources.max_workloads = 1;
    let ceiling = |report: &Report| {
        report.provider_ceiling(
            config.agents.max_workers,
            config.agents.adaptive_concurrency,
            config.resources.cooldown_seconds * 1000,
        )
    };
    let mut report = Report::evaluate(healthy(0), None, &config);
    assert_eq!(ceiling(&report), 4);
    assert_eq!(report.capacity.workloads, 1);
    for (at, cpu, state) in [
        (3_000, 85.0, State::Pressure),
        (6_000, 92.0, State::Throttled),
        (9_000, 99.0, State::Critical),
    ] {
        let mut sample = healthy(at);
        sample.host_cpu_used_percent = Some(cpu);
        report = Report::evaluate(sample, Some(&report), &config);
        assert_eq!(report.state, state);
        assert_eq!(ceiling(&report), 0);
        assert_eq!(report.capacity.workloads, 0);
    }
    for at in [12_000, 15_000, 18_000, 21_000, 24_000] {
        report = Report::evaluate(healthy(at), Some(&report), &config);
    }
    assert_eq!(report.state, State::Recovery);
    assert_eq!(ceiling(&report), 1);
    for at in [27_000, 30_000] {
        report = Report::evaluate(healthy(at), Some(&report), &config);
    }
    assert_eq!(ceiling(&report), 2);
    assert_eq!(report.capacity.workloads, 1);
    for at in [33_000, 36_000] {
        report = Report::evaluate(healthy(at), Some(&report), &config);
    }
    assert_eq!(report.state, State::Normal);
    assert_eq!(ceiling(&report), 4);
}

#[test]
fn a_late_retry_waits_through_one_cooldown_and_is_admitted() {
    let config = Config::default();
    let request = Reservation::new(&config, 50);
    let mut sample = healthy(1_000);
    sample.host_cpu_used_percent = Some(85.0);
    let pressured = Report::evaluate(sample, None, &config);
    assert!(!pressured.cooling_down());

    // The retry arrives long after the previous sample, so the cooldown starts over.
    let retry = 3_600_000;
    let mut view = Report::evaluate(healthy(retry), Some(&pressured), &config);
    assert!(view.cooling_down());
    assert!(view.admit(Budget::default(), request).is_err());
    let mut elapsed = 0;
    while view.cooling_down() {
        elapsed += config.resources.monitor_interval_seconds * 1000;
        view = Report::evaluate(healthy(retry + elapsed), Some(&view), &config);
    }
    assert_eq!(elapsed, config.resources.cooldown_seconds * 1000);
    assert!(view.admit(Budget::default(), request).is_ok());
}

#[test]
fn storage_percentages_apply_only_when_free_space_is_scarce() {
    let config = Config::default();
    let disk = |capacity: u64, free: u64| {
        let mut sample = healthy(0);
        sample.workspace_filesystem = Some(Filesystem {
            capacity_bytes: capacity * GB,
            available_bytes: free * GB,
            used_percent: 100.0 * (capacity - free) as f64 / capacity as f64,
        });
        let (pressure, clear) = sample.decisions(&config);
        (pressure.storage, clear)
    };
    // 80% and 91% used, with far more room than the 20 GB floor.
    assert_eq!(disk(460, 91), (Level::Normal, true));
    assert_eq!(disk(1000, 90), (Level::Normal, true));
    // Large disks pass through pressure before anything critical stops running work.
    assert_eq!(disk(1000, 42), (Level::Normal, false));
    assert_eq!(disk(1000, 39), (Level::Pressure, false));
    assert_eq!(disk(1000, 29), (Level::Critical, false));
    // Smaller disks keep their previous limits.
    assert_eq!(disk(200, 39), (Level::Pressure, false));
    assert_eq!(disk(100, 40), (Level::Normal, true));
    assert_eq!(disk(100, 29), (Level::Pressure, false));
    assert_eq!(disk(100, 20), (Level::Critical, false));
}

#[test]
fn deferrals_name_the_resource_without_volatile_measurements() {
    let config = Config::default();
    let request = Reservation::new(&config, 50);
    let message = |view: &Report, used: Budget| view.admit(used, request).unwrap_err().message;
    let pressured = |cpu: f64, free: u64| {
        let mut sample = healthy(0);
        sample.host_cpu_used_percent = Some(cpu);
        sample.state_filesystem.as_mut().unwrap().available_bytes = free;
        Report::evaluate(sample, None, &config)
    };
    let view = pressured(92.0, 25 * GB);
    let first = message(&view, Budget::default());
    assert!(
        first.contains("CPU (throttled), storage (pressure)."),
        "{first}"
    );
    assert!(!first.contains("memory"));
    assert_eq!(first, message(&pressured(93.0, 24 * GB), Budget::default()));

    let cooling = Report::evaluate(healthy(3_000), Some(&view), &config);
    assert!(message(&cooling, Budget::default()).contains("cooldown"));

    let used = Budget {
        workloads: 4,
        memory_bytes: 6_000 * MIB,
        ..Budget::default()
    };
    let full = message(&Report::evaluate(healthy(0), None, &config), used);
    assert!(
        full.contains("available: workload slots, memory."),
        "{full}"
    );
}
