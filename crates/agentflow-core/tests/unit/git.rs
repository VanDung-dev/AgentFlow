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
