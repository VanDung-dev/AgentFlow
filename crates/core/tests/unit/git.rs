use super::*;

#[test]
fn parses_nul_delimited_paths_without_losing_whitespace() {
    let result = parse_worktrees(b"worktree /my space\nline \0HEAD abc\0branch refs/heads/main\0locked reason\0\0worktree /worker\0HEAD abc\0detached\0prunable reason\0\0").unwrap();
    assert_eq!(result[0].path, Path::new("/my space\nline "));
    assert_eq!(result[0].branch.as_deref(), Some("refs/heads/main"));
    assert!(result[0].locked);
    assert!(result[1].prunable && result[1].detached);
    assert!(parse_worktrees(b"branch refs/heads/main\0").is_err());
}

#[tokio::test]
async fn worker_ref_is_published_only_after_exact_commit_intent() {
    let root = tempfile::tempdir().unwrap();
    let git = Git::new(root.path(), Duration::from_secs(10)).unwrap();
    git.run(
        &["init", "-qb", "agentflow/fixture/worker-01"],
        "fixture init",
    )
    .await
    .unwrap();
    std::fs::write(root.path().join("payload"), "base\n").unwrap();
    git.run(&["add", "payload"], "seed add").await.unwrap();
    git.run(
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "seed",
        ],
        "seed commit",
    )
    .await
    .unwrap();
    let base = git.head().await.unwrap();
    std::fs::write(root.path().join("payload"), "corrected\n").unwrap();
    let mut intended = String::new();
    let cancelled = git
        .commit_scoped(
            &["payload"],
            "fixture",
            "agentflow/fixture/worker-01",
            &base,
            &mut |revision| {
                intended = revision.to_owned();
                Err(Error::new(
                    ErrorCode::Registry,
                    "fixture intent write failed",
                ))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(cancelled.code, ErrorCode::Registry);
    assert_ne!(intended, base);
    assert_eq!(git.head().await.unwrap(), base);
    assert!(git.status().await.unwrap().has_changes);
    let mut published = String::new();
    let revision = git
        .commit_scoped(
            &["payload"],
            "fixture",
            "agentflow/fixture/worker-01",
            &base,
            &mut |revision| {
                published = revision.into();
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(revision, published);
    assert_eq!(git.head().await.unwrap(), published);
    assert!(git.is_ancestor(&base, &published).await.unwrap());
    assert!(!git.status().await.unwrap().has_changes);
}
