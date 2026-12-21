use super::*;

#[tokio::test]
async fn integration_uses_the_same_bound_nested_worktree_root() {
    let fixture = tempfile::tempdir().unwrap();
    let checkout = fixture.path().canonicalize().unwrap();
    let mut config = Config::default();
    let git = Git::new(&checkout, config.git_timeout()).unwrap();
    git.run(&["init", "-q", "-b", "primary"], "test init")
        .await
        .unwrap();
    fs::write(checkout.join("payload"), "committed\n").unwrap();
    git.run(&["add", "--", "payload"], "test add")
        .await
        .unwrap();
    git.run(
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "seed",
        ],
        "test commit",
    )
    .await
    .unwrap();
    let project = crate::project::resolve(&checkout, None, &config, true)
        .await
        .unwrap();
    project.configure(&mut config);
    let source = create(&checkout, &config, None, 1).await.unwrap();
    let candidate = Uuid::new_v4();
    let integration = create_integration(&source, candidate, &config, source.provenance.clone())
        .await
        .unwrap();
    assert_eq!(integration.project.as_ref(), Some(&project));
    assert_eq!(
        integration.manifest,
        project
            .worktree_root()
            .join(format!("session-{}", candidate.simple()))
            .join("session.json")
    );
    assert_eq!(integration.worktrees[0].worker_id, "integration");
    assert_eq!(integration.worktrees[0].state, WorkspaceState::Created);
    assert_eq!(
        Git::new(&integration.worktrees[0].path, config.git_timeout())
            .unwrap()
            .head()
            .await
            .unwrap(),
        source.base_commit
    );
    assert!(!git.status().await.unwrap().has_changes);
}
