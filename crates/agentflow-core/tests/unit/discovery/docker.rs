use super::*;

#[test]
fn only_absolute_unix_endpoints_are_probed() {
    for endpoint in [
        "",
        "unix://relative",
        "ssh://localhost",
        "tcp://127.0.0.1:2375",
    ] {
        assert!(!local_socket(endpoint), "{endpoint}");
    }
    assert!(local_socket("unix:///var/run/docker.sock"));
}

#[test]
fn buildkit_requires_local_driver_running_and_version() {
    assert_eq!(
        parse_buildkit(b"Driver: docker\n  Status: running\n  BuildKit version: v0.25.0\n")
            .as_deref(),
        Some("v0.25.0")
    );
    assert!(
        parse_buildkit(b"Driver: remote\n  Status: running\n  BuildKit version: v0.25.0\n")
            .is_none()
    );
    assert!(parse_buildkit(b"Driver: docker\n  Status: stopped\n").is_none());
}

#[test]
fn parses_docker_disk_usage_as_separate_rows() {
    let rows = parse_disk_usage(b"{\"Type\":\"Images\",\"Size\":\"2GB\",\"Reclaimable\":\"1GB (50%)\"}\n{\"Type\":\"Build Cache\",\"Size\":\"6MB\",\"Reclaimable\":\"6MB\"}\n").unwrap();
    assert_eq!(rows[1].resource_type, "Build Cache");
    assert!(parse_disk_usage(b"").is_none());
}
