use super::*;

#[test]
fn allocation_walk_does_not_follow_symlinks_or_count_hard_links_twice() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), vec![b'x'; 8192]).unwrap();
    fs::hard_link(root.join("file"), root.join("hard")).unwrap();
    let outside = temporary.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("big"), vec![b'x'; 32_768]).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let result = walk(&root, Duration::from_secs(1)).unwrap();
    let blocks = [&root, &root.join("file"), &root.join("link")]
        .into_iter()
        .map(|path| fs::symlink_metadata(path).unwrap().blocks())
        .sum::<u64>();
    assert_eq!(result.scanned_entries, 4);
    assert_eq!(result.allocated_bytes, blocks * 512);
    assert!(walk(&root, Duration::ZERO).is_err());
}
