use super::*;

#[test]
fn child_lease_blocks_recovery_until_child_exits() {
    use crate::runtime::database::exclusive_lock;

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
        parse_fixture_events(format!("{open}{item}{{\"type\":\"turn.completed\"}}\n").as_bytes())
            .is_ok()
    );
    assert!(parse_fixture_events(format!("{open}{item}").as_bytes()).is_err());
    assert!(
        parse_fixture_events(format!("{open}{item}{{\"type\":\"turn.failed\"}}\n").as_bytes())
            .is_err()
    );
    assert!(
        parse_fixture_events(
            format!("{open}{item}{{\"type\":\"turn.completed\"}}\n{{\"type\":\"error\"}}\n")
                .as_bytes()
        )
        .is_err()
    );
}

fn parse_fixture_events(bytes: &[u8]) -> Result<Output> {
    parse_events(bytes, &mut Usage::default())
}

#[test]
fn completed_usage_is_measured_even_when_edits_are_invalid() {
    let open = "{\"type\":\"thread.started\",\"thread_id\":\"a5e79f9e-cede-4a3f-8ab8-a16049ecf062\"}\n{\"type\":\"turn.started\"}\n";
    let completed = "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":80,\"cached_input_tokens\":20,\"output_tokens\":12}}\n";
    let mut usage = Usage::default();
    assert!(parse_events(format!("{open}{completed}").as_bytes(), &mut usage).is_err());
    assert_eq!(usage.total_tokens(), Some(92));
    assert_eq!(usage.cached_input_tokens, Some(20));
    let mut unknown = Usage::default();
    assert!(
        parse_events(
            format!("{open}{completed}{completed}").as_bytes(),
            &mut unknown
        )
        .is_err()
    );
    assert_eq!(unknown.total_tokens(), None);
    let invalid = serde_json::json!({"input_tokens":4,"cached_input_tokens":5,"output_tokens":1});
    assert_eq!(
        Usage::normalize(Selection::Codex, &invalid),
        Usage::default()
    );
}
