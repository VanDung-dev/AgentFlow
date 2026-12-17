use std::{
    collections::HashSet,
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::Serialize;

use crate::observation::Observation;

const ENTRY_LIMIT: usize = 100_000;

#[derive(Debug, Serialize)]
pub struct Storage {
    pub selected_filesystem: Observation<Filesystem>,
    pub configured_workspace_filesystem: Observation<Filesystem>,
    pub workspace_usage: Observation<WorkspaceUsage>,
}

#[derive(Clone, Debug, serde::Deserialize, Serialize)]
pub struct Filesystem {
    pub capacity_bytes: u64,
    pub available_bytes: u64,
    pub used_percent: f64,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceUsage {
    pub path: PathBuf,
    pub allocated_bytes: u64,
    pub scanned_entries: usize,
    pub skipped_other_filesystems: usize,
}

impl Storage {
    pub(super) fn unavailable(reason: &'static str) -> Self {
        Self {
            selected_filesystem: Observation::unavailable(reason),
            configured_workspace_filesystem: Observation::unavailable(reason),
            workspace_usage: Observation::unavailable(reason),
        }
    }
}

pub(super) fn discover(
    selected: &Path,
    repo: Option<&Path>,
    workspace_root: Option<&Path>,
    deadline: Duration,
) -> Storage {
    Storage {
        selected_filesystem: filesystem(selected),
        configured_workspace_filesystem: workspace_root.map_or_else(
            || Observation::unavailable("No workspace root is configured."),
            filesystem,
        ),
        workspace_usage: repo.map_or_else(
            || Observation::unavailable("A Git workspace was not detected."),
            |path| match walk(path, deadline) {
                Ok(usage) => Observation::available(usage),
                Err(reason) => Observation::unavailable(reason),
            },
        ),
    }
}

fn filesystem(path: &Path) -> Observation<Filesystem> {
    fs_measurement(path).map_or_else(
        || Observation::unavailable("Filesystem capacity and free blocks could not be queried."),
        Observation::available,
    )
}

pub(crate) fn fs_measurement(path: &Path) -> Option<Filesystem> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs receives a NUL-terminated path and writable output storage.
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: successful statvfs initialized the output structure.
    let info = unsafe { info.assume_init() };
    let unit = u128::from(info.f_frsize);
    let bytes = |blocks| u64::try_from(u128::from(blocks) * unit).ok();
    let capacity_bytes = bytes(info.f_blocks)?;
    let available_bytes = bytes(info.f_bavail)?;
    let used_bytes = capacity_bytes.checked_sub(bytes(info.f_bfree)?)?;
    (capacity_bytes > 0 && available_bytes <= capacity_bytes).then(|| Filesystem {
        capacity_bytes,
        available_bytes,
        used_percent: used_bytes as f64 * 100.0 / capacity_bytes as f64,
    })
}

pub(crate) fn walk(path: &Path, deadline: Duration) -> Result<WorkspaceUsage, &'static str> {
    const READ_ERROR: &str = "An entry could not be inspected during the bounded workspace scan.";
    const SIZE_ERROR: &str = "Workspace allocation counters exceeded the supported range.";
    let device = fs::symlink_metadata(path).map_err(|_| READ_ERROR)?.dev();
    let started = Instant::now();
    let mut included = HashSet::new();
    let mut pending = vec![path.to_owned()];
    let mut usage = WorkspaceUsage {
        path: path.to_owned(),
        allocated_bytes: 0,
        scanned_entries: 0,
        skipped_other_filesystems: 0,
    };
    while let Some(entry) = pending.pop() {
        if started.elapsed() >= deadline {
            return Err("Workspace scan reached its time limit.");
        }
        usage.scanned_entries += 1;
        let metadata = fs::symlink_metadata(&entry).map_err(|_| READ_ERROR)?;
        if metadata.dev() != device {
            usage.skipped_other_filesystems += 1;
            continue;
        }
        if included.insert(metadata.ino()) {
            usage.allocated_bytes = usage
                .allocated_bytes
                .checked_add(metadata.blocks().checked_mul(512).ok_or(SIZE_ERROR)?)
                .ok_or(SIZE_ERROR)?;
        }
        if metadata.is_dir() {
            for child in fs::read_dir(&entry).map_err(|_| READ_ERROR)? {
                if pending.len() + usage.scanned_entries >= ENTRY_LIMIT {
                    return Err("Workspace scan reached its entry limit.");
                }
                if started.elapsed() >= deadline {
                    return Err("Workspace scan reached its time limit.");
                }
                pending.push(child.map_err(|_| READ_ERROR)?.path());
            }
        }
    }
    Ok(usage)
}

#[cfg(test)]
mod tests {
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
}
