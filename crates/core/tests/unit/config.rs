use super::*;

#[test]
fn defaults_are_conservative_and_overrides_load() {
    let config =
        Config::parse("[git]\ndirty_policy = 'committed_head'\n[docker]\nenabled = false")
            .unwrap();
    assert_eq!(config.git.dirty_policy, DirtyPolicy::CommittedHead);
    assert_eq!(config.git_timeout(), Duration::from_secs(60));
    assert!(!config.docker.enabled);
    assert_eq!(Config::default().git.dirty_policy, DirtyPolicy::Reject);
}

#[test]
fn policy_rejects_unknown_fields_and_invalid_values() {
    for input in [
        "[docker]\nprivileged = true",
        "[git]\nworkspace_root = 'relative'",
        "[git]\noperation_timeout_seconds = 901",
        "[discovery]\nprobe_timeout_seconds = 0",
        "[git]\ndirty_policy = 'force'",
    ] {
        assert_eq!(
            Config::parse(input).unwrap_err().code,
            ErrorCode::InvalidConfig
        );
    }
}
