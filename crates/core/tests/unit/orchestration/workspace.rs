use super::*;
#[test]
fn edit_checks_reject_intermediate_and_final_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    assert!(checked_path(root.path(), "escape/source").is_err());
    assert!(checked_path(root.path(), "escape").is_err());
    assert!(checked_path(root.path(), "new/source").is_ok());
}
