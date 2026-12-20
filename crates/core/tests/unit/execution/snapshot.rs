use super::*;
#[test]
fn snapshot_paths_and_symlinks_must_stay_within_the_tree() {
    assert!(safe_path(Path::new("scripts/test.sh")));
    assert!(!safe_path(Path::new("scripts/../test.sh")));
    assert!(!safe_path(Path::new("/tmp/test.sh")));
    assert!(!safe_path(Path::new(".agentflow/registry.sqlite3")));
    assert!(!safe_path(Path::new("nested/.AgentFlow/project.json")));
    assert!(scoped_link(Path::new("scripts/tool"), Path::new("../tool")));
    assert!(!scoped_link(
        Path::new("scripts/tool"),
        Path::new("../../tool")
    ));
    assert!(!scoped_link(Path::new("scripts/tool"), Path::new("/etc")));
}

#[test]
fn test_script_verifier_requires_the_committed_bytes() {
    let mut tar = tar::Builder::new(Vec::new());
    let body = b"exit 0\n";
    let mut header = tar::Header::new_gnu();
    header.set_size(body.len() as u64);
    header.set_mode(0o444);
    tar.append_data(&mut header, "test.sh", &body[..]).unwrap();
    let archive = tar.into_inner().unwrap();
    assert!(verify_test_script(&archive, &sha256(body)).is_ok());
    assert!(verify_test_script(&archive, &sha256(b"exit 1\n")).is_err());
}
