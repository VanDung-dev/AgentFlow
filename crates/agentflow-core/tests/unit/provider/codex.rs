use super::*;

#[test]
fn child_lease_blocks_recovery_until_child_exits() {
    use crate::execution::registry::exclusive_lock;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session.lock");
    let lease = exclusive_lock(&path).unwrap();
    let fd = lease.as_raw_fd();
    let mut child = std::process::Command::new("/bin/cat");
    child.stdin(Stdio::piped()).stdout(Stdio::null());
    // SAFETY: the hook only changes the inherited descriptor's exec flag.
    unsafe {
        child.pre_exec(move || retain_lease_for_exec(fd));
    }
    let mut child = child.spawn().unwrap();
    drop(lease);
    let blocked = exclusive_lock(&path).unwrap_err();
    assert_eq!(blocked.code, ErrorCode::Busy);
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert!(exclusive_lock(&path).is_ok());
}

#[test]
fn accepts_completed_events_and_rejects_failed_or_incomplete_turns() {
    let open = "{\"type\":\"thread.started\",\"thread_id\":\"a5e79f9e-cede-4a3f-8ab8-a16049ecf062\"}\n{\"type\":\"turn.started\"}\n";
    let item = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"{\\\"edits\\\":[]}\"}}\n";
    assert!(
        parse_events(format!("{open}{item}{{\"type\":\"turn.completed\"}}\n").as_bytes())
            .is_ok()
    );
    assert!(parse_events(format!("{open}{item}").as_bytes()).is_err());
    assert!(
        parse_events(format!("{open}{item}{{\"type\":\"turn.failed\"}}\n").as_bytes()).is_err()
    );
    assert!(
        parse_events(
            format!("{open}{item}{{\"type\":\"turn.completed\"}}\n{{\"type\":\"error\"}}\n")
                .as_bytes()
        )
        .is_err()
    );
}
