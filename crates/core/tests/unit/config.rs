use super::*;

#[test]
fn defaults_are_conservative_and_overrides_load() {
    let config =
        Config::parse("[git]\ndirty_policy = 'committed_head'\n[docker]\nenabled = false").unwrap();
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

fn quality_policy(extra: &str) -> String {
    let base = "a".repeat(64);
    format!(
        "[quality]\nbase_image='sha256:{base}'\nbuild_script='ci/build.sh'\nunit_script='ci/test.sh'\n{extra}\
         [quality.reviewers.reviewer]\npublic_key='ssh-ed25519 {}'\n\
         [quality.approvers.approver]\npublic_key='ssh-ed25519 {}'\n",
        "A".repeat(68),
        "B".repeat(68)
    )
}

#[test]
fn quality_scripts_default_to_the_unit_script_and_keep_the_same_digest() {
    let implicit = Config::parse(&quality_policy("")).unwrap();
    let explicit = Config::parse(&quality_policy(
        "integration_script='ci/test.sh'\nregression_script='ci/test.sh'\n",
    ))
    .unwrap();
    let implicit_policy = implicit.quality.as_ref().unwrap();
    assert_eq!(implicit_policy.integration_script, "ci/test.sh");
    assert_eq!(implicit_policy.regression_script, "ci/test.sh");
    assert_eq!(
        implicit_policy.digest(&implicit.execution).unwrap(),
        explicit
            .quality
            .as_ref()
            .unwrap()
            .digest(&explicit.execution)
            .unwrap()
    );
    let custom = Config::parse(&quality_policy(
        "integration_script='ci/integration.sh'\nregression_script='ci/regression.sh'\n",
    ))
    .unwrap();
    let policy = custom.quality.as_ref().unwrap();
    assert_eq!(policy.integration_script, "ci/integration.sh");
    assert_eq!(policy.regression_script, "ci/regression.sh");
}

#[test]
fn local_policy_is_discovered_only_without_an_explicit_path() {
    let root = tempfile::tempdir().unwrap();
    let local = root.path().join(LOCAL_POLICY_FILE);
    assert_eq!(
        Config::load_local(None, root.path())
            .unwrap()
            .git
            .dirty_policy,
        DirtyPolicy::Reject
    );
    std::fs::write(
        &local,
        "[git]\ndirty_policy='committed_head'\n[docker]\nenabled=false\n",
    )
    .unwrap();
    let discovered = Config::load_local(None, root.path()).unwrap();
    assert_eq!(discovered.git.dirty_policy, DirtyPolicy::CommittedHead);
    assert!(!discovered.docker.enabled);

    let explicit = root.path().join("explicit.toml");
    std::fs::write(&explicit, "[docker]\nenabled=true\n").unwrap();
    let selected = Config::load_local(Some(&explicit), root.path()).unwrap();
    assert_eq!(selected.git.dirty_policy, DirtyPolicy::Reject);
    assert!(selected.docker.enabled);

    std::fs::remove_file(&local).unwrap();
    std::os::unix::fs::symlink(&explicit, &local).unwrap();
    assert_eq!(
        Config::load_local(None, root.path()).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
}
