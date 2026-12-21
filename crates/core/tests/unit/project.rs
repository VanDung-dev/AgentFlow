use super::*;

#[test]
fn temporary_recovery_preserves_active_and_unverified_directories() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let state = root.join(".agentflow");
    private_directory(&state, true).unwrap();
    let project = Project {
        schema_version: 1,
        project_id: Uuid::new_v4(),
        invocation_directory: root.clone(),
        state_root: state,
        repository: root.clone(),
        git_common_dir: root.join(".git"),
    };
    private_directory(&project.temporary_root(), true).unwrap();
    let active = temporary_directory(Some(&project)).unwrap();
    let path = active.path().to_owned();
    let unverified = project.temporary_root().join("af-tmp-unverified");
    private_directory(&unverified, true).unwrap();
    fs::write(unverified.join("preserve"), "data").unwrap();
    assert!(
        recover_temporary(&project, true, false)
            .unwrap()
            .iter()
            .any(|entry| entry.action == "active")
    );
    assert!(path.is_dir());
    let TemporaryDirectory { directory, _lease } = active;
    let abandoned = directory.keep();
    use std::os::fd::AsRawFd;
    // Simulate a relinquished lease even if another concurrently spawned test
    // briefly inherited the file descriptor before exec.
    assert_eq!(
        unsafe { libc::flock(_lease.as_ref().unwrap().as_raw_fd(), libc::LOCK_UN) },
        0
    );
    drop(_lease);
    assert_eq!(abandoned, path);
    assert!(
        recover_temporary(&project, true, true)
            .unwrap()
            .iter()
            .any(|entry| entry.action == "retained_active_provider")
    );
    assert!(path.is_dir());
    assert!(
        recover_temporary(&project, false, false)
            .unwrap()
            .iter()
            .any(|entry| entry.action == "would_remove")
    );
    assert!(path.is_dir());
    let report = recover_temporary(&project, true, false).unwrap();
    assert!(report.iter().any(|entry| entry.action == "removed"));
    assert!(!path.exists());
    assert_eq!(
        fs::read_to_string(unverified.join("preserve")).unwrap(),
        "data"
    );
}
