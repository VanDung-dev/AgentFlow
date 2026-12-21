use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use sha2::{Digest, Sha256};

use crate::{
    error::{Error, ErrorCode, Result},
    git::Git,
    worktree::{Session, WorkspaceState},
};

pub(super) const UID: u64 = 65_532;

pub(crate) struct Source {
    pub session: Session,
    pub workspace: PathBuf,
    pub branch: String,
    pub revision: String,
}

pub(super) struct Payload {
    pub digest: String,
    pub directory: String,
    pub test_script_path: String,
    pub test_script_digest: String,
    pub build_script_digest: String,
    pub tar: File,
}

pub(crate) fn read_session(manifest: &Path) -> Result<Session> {
    const LIMIT: u64 = 256 * 1024;
    if manifest.file_name().and_then(|name| name.to_str()) != Some("session.json") {
        return Err(invalid("Expected the managed session.json manifest."));
    }
    let directory = manifest
        .parent()
        .ok_or_else(|| invalid("Worktree manifest has no directory."))?;
    // SAFETY: geteuid takes no arguments and returns the effective user ID.
    let user = unsafe { libc::geteuid() };
    if !fs::symlink_metadata(directory)
        .is_ok_and(|info| info.is_dir() && info.uid() == user && info.mode() & 0o077 == 0)
    {
        return Err(invalid(
            "Worktree manifests require a private session directory.",
        ));
    }
    let directory = directory
        .canonicalize()
        .map_err(|_| invalid("Worktree session directory is inaccessible."))?;
    let path = directory.join("session.json");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| invalid("Worktree manifest is inaccessible."))?;
    if !file.metadata().is_ok_and(|info| {
        info.is_file()
            && info.uid() == user
            && info.mode() & 0o077 == 0
            && info.nlink() == 1
            && info.len() <= LIMIT
    }) {
        return Err(invalid(
            "Worktree manifest must be a private regular file up to 256 KiB.",
        ));
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut data)
        .map_err(|_| invalid("Worktree manifest is inaccessible."))?;
    if data.len() as u64 > LIMIT {
        return Err(invalid("Worktree manifest exceeds the size bound."));
    }
    let session: Session =
        serde_json::from_slice(&data).map_err(|_| invalid("Invalid worktree manifest."))?;
    let mut workers = HashSet::new();
    if session.schema_version != 1
        || session.manifest != path
        || directory.file_name().and_then(|name| name.to_str())
            != Some(&format!("session-{}", session.session_id.simple()))
        || !session.repository.is_absolute()
        || !session.git_common_dir.is_absolute()
        || session.provenance.as_ref().is_some_and(|origin| {
            !origin.valid()
                || origin.source_checkout != session.repository
                || if session
                    .worktrees
                    .iter()
                    .any(|worker| worker.worker_id == "integration")
                {
                    origin.integration_base() != session.base_commit
                } else {
                    origin.pinned_base != session.base_commit
                }
        })
        || !matches!(session.base_commit.len(), 40 | 64)
        || !session
            .base_commit
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || !(1..=usize::from(crate::worktree::MAX_WORKTREES_PER_REQUEST))
            .contains(&session.worktrees.len())
        || session.worktrees.iter().any(|worker| {
            !(worker_id(&worker.worker_id)
                || (worker.worker_id == "integration" && session.worktrees.len() == 1))
                || !workers.insert(&worker.worker_id)
                || worker.path != directory.join(&worker.worker_id)
                || worker.branch
                    != format!(
                        "agentflow/{}/{}",
                        session.session_id.simple(),
                        worker.worker_id
                    )
        })
    {
        return Err(invalid(
            "Manifest location did not match the worktree session.",
        ));
    }
    Ok(session)
}

fn worker_id(value: &str) -> bool {
    value
        .strip_prefix("worker-")
        .is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_digit()) && n != "00")
}

pub(crate) async fn inspect(
    manifest: &Path,
    worker: &str,
    git_timeout: Duration,
) -> Result<Source> {
    let session = read_session(manifest)?;
    if worker != "integration" && !worker_id(worker) {
        return Err(invalid(
            "Worker identity did not match the worktree session.",
        ));
    }
    let directory = session
        .manifest
        .parent()
        .ok_or_else(|| invalid("Worktree manifest has no directory."))?;
    let worktree = session
        .worktrees
        .iter()
        .find(|entry| entry.worker_id == worker)
        .ok_or_else(|| invalid("The worker is absent from the worktree manifest."))?;
    let workspace = directory.join(worker);
    if worktree.state != WorkspaceState::Created
        || workspace != worktree.path
        || workspace.canonicalize().ok().as_deref() != Some(&workspace)
        || worktree.branch != format!("agentflow/{}/{worker}", session.session_id.simple())
    {
        return Err(invalid(
            "The worker's recorded path and branch did not match a created worktree.",
        ));
    }
    let git = Git::new(&workspace, git_timeout)?;
    if git.root().await? != workspace || git.common_dir().await? != session.git_common_dir {
        return Err(invalid(
            "The workspace did not resolve to the recorded Git repository.",
        ));
    }
    let revision = git.head().await?;
    let branch = worktree.branch.clone();
    if !git.worktrees().await?.iter().any(|entry| {
        entry.path == workspace
            && entry.branch.as_deref() == Some(&format!("refs/heads/{branch}"))
            && entry.head.as_deref() == Some(&revision)
            && !entry.prunable
    }) {
        return Err(invalid(
            "The worker must still be attached to its recorded branch.",
        ));
    }
    if git.status().await?.has_changes
        || git.merge_head().await?.is_some()
        || git.has_recovery_markers().await?
    {
        return Err(Error::new(
            ErrorCode::DirtyRepository,
            "Commit worker changes before requesting isolated execution.",
        ));
    }
    let tree = git
        .run(
            &["ls-tree", "-r", "-z", &revision],
            "snapshot tree inspection",
        )
        .await?;
    if tree.split(|b| *b == 0).any(|entry| {
        entry
            .splitn(2, |byte| *byte == b'\t')
            .nth(1)
            .is_some_and(|path| {
                path.split(|byte| *byte == b'/')
                    .any(|part| part.eq_ignore_ascii_case(b".agentflow"))
            })
    }) {
        return Err(invalid(
            "Committed source contains a managed project state path.",
        ));
    }
    if tree
        .split(|b| *b == 0)
        .any(|entry| entry.starts_with(b"160000 "))
    {
        return Err(invalid(
            "Source snapshots containing Git submodules are unsupported.",
        ));
    }
    Ok(Source {
        session,
        workspace,
        branch,
        revision,
    })
}

pub(super) async fn prepare(
    source: &Source,
    script_paths: [&str; 2],
    git_timeout: Duration,
    limit: u64,
) -> Result<Payload> {
    let git = Git::new(&source.workspace, git_timeout)?;
    let raw = git.archive(&source.revision, limit).await?;
    let directory = format!("af-src-{}", uuid::Uuid::new_v4().simple());
    let test_script_path = format!("/{directory}-test.sh");
    let (tar, digest, test_script_digest, build_script_digest) = package(
        raw,
        &directory,
        &test_script_path,
        script_paths,
        limit,
        source.session.project.as_ref(),
    )?;
    Ok(Payload {
        digest,
        directory,
        test_script_path,
        test_script_digest,
        build_script_digest,
        tar,
    })
}

fn package(
    raw: Vec<u8>,
    directory: &str,
    test_script_path: &str,
    scripts: [&str; 2],
    limit: u64,
    project: Option<&crate::project::Project>,
) -> Result<(File, String, String, String)> {
    let fail = |_| invalid("Could not package the committed source snapshot.");
    let mut input = tar::Archive::new(Cursor::new(raw));
    let mut output = tar::Builder::new(Vec::new());
    let mut root = tar::Header::new_gnu();
    root.set_entry_type(tar::EntryType::Directory);
    root.set_size(0);
    permissions(&mut root, 0o755);
    output
        .append_data(&mut root, directory, std::io::empty())
        .map_err(fail)?;

    let mut seen = HashSet::new();
    let remaining = scripts.map(PathBuf::from);
    let mut wanted = [false; 2];
    let mut test_script = Vec::new();
    let mut build_digest = String::new();
    for entry in input.entries().map_err(fail)? {
        let mut entry = entry.map_err(fail)?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            // Git records the commit ID in a global PAX header. It is metadata, not a source file.
            continue;
        }
        let path = entry.path().map_err(fail)?.into_owned();
        if !safe_path(&path) || !seen.insert(path.clone()) {
            return Err(invalid(
                "Source snapshot contains an unsafe or duplicate path.",
            ));
        }
        let destination = Path::new(directory).join(&path);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(entry.size());
        if kind.is_file() {
            let mode = 0o644 | (entry.header().mode().map_err(fail)? & 0o111);
            permissions(&mut header, mode);
            for (index, script) in remaining.iter().enumerate() {
                if *script == path {
                    wanted[index] = true;
                }
            }
            if path == remaining[1] {
                if entry.size() > 1024 * 1024 {
                    return Err(invalid("The committed test script exceeds one MiB."));
                }
                entry.read_to_end(&mut test_script).map_err(fail)?;
                if path == remaining[0] {
                    build_digest = sha256(&test_script);
                }
                output
                    .append_data(&mut header, &destination, test_script.as_slice())
                    .map_err(fail)?;
            } else if path == remaining[0] {
                let mut build_script = Vec::new();
                entry.read_to_end(&mut build_script).map_err(fail)?;
                build_digest = sha256(&build_script);
                output
                    .append_data(&mut header, &destination, build_script.as_slice())
                    .map_err(fail)?;
            } else {
                output
                    .append_data(&mut header, &destination, entry)
                    .map_err(fail)?;
            }
        } else if kind.is_dir() {
            permissions(&mut header, 0o755);
            output
                .append_data(&mut header, &destination, entry)
                .map_err(fail)?;
        } else if kind.is_symlink() {
            let target = entry
                .link_name()
                .map_err(fail)?
                .ok_or_else(|| invalid("Missing symbolic link target."))?;
            if !scoped_link(&path, &target) {
                return Err(invalid(
                    "Source snapshot contains a symbolic link outside its root.",
                ));
            }
            permissions(&mut header, 0o777);
            output
                .append_link(&mut header, &destination, &*target)
                .map_err(fail)?;
        } else {
            return Err(invalid(
                "Source snapshot contains an unsupported tar entry.",
            ));
        }
    }
    if !wanted.into_iter().all(|found| found) {
        return Err(invalid(
            "Build and test scripts must be regular files in the committed Git archive.",
        ));
    }
    // Keep the selected test script separate from the build's writable source directory.
    let mut script = tar::Header::new_gnu();
    script.set_entry_type(tar::EntryType::Regular);
    script.set_size(test_script.len() as u64);
    script.set_mode(0o444);
    script.set_uid(0);
    script.set_gid(0);
    script.set_mtime(0);
    output
        .append_data(
            &mut script,
            test_script_path.trim_start_matches('/'),
            test_script.as_slice(),
        )
        .map_err(fail)?;
    let archive = output.into_inner().map_err(fail)?;
    if archive.len() as u64 > limit {
        return Err(invalid(
            "Packaged source snapshot exceeds the configured size limit.",
        ));
    }
    let mut file = match project {
        Some(project) => tempfile::tempfile_in(project.temporary_root()),
        None => tempfile::tempfile(),
    }
    .map_err(fail)?;
    file.write_all(&archive).map_err(fail)?;
    file.rewind().map_err(fail)?;
    Ok((file, sha256(&archive), sha256(&test_script), build_digest))
}

pub(super) fn verify_test_script(archive: &[u8], expected_digest: &str) -> Result<()> {
    let invalid_script =
        |_| invalid("The generated image does not contain the committed test script.");
    let mut archive = tar::Archive::new(archive);
    let mut entries = archive.entries().map_err(invalid_script)?;
    let mut entry = entries
        .next()
        .ok_or_else(|| invalid("The generated image has no test script."))?
        .map_err(invalid_script)?;
    if !entry.header().entry_type().is_file() || entry.size() > 1024 * 1024 {
        return Err(invalid(
            "The generated image test script is not a supported regular file.",
        ));
    }
    let mut contents = Vec::new();
    entry.read_to_end(&mut contents).map_err(invalid_script)?;
    if entries.next().is_some() || sha256(&contents) != expected_digest {
        return Err(invalid(
            "The test script in the generated image does not match the committed source.",
        ));
    }
    Ok(())
}

pub(crate) fn sha256(content: &[u8]) -> String {
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(content) {
        write!(digest, "{byte:02x}").expect("writing to a String is infallible");
    }
    digest
}

pub(super) fn safe_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !crate::project::contains_state(path)
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn scoped_link(path: &Path, target: &Path) -> bool {
    let mut depth = path.components().count() - 1;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::ParentDir if depth > 0 => depth -= 1,
            Component::CurDir => {}
            _ => return false,
        }
    }
    true
}

fn permissions(header: &mut tar::Header, mode: u32) {
    header.set_mode(mode);
    header.set_uid(UID);
    header.set_gid(UID);
    header.set_mtime(0);
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidWorkspace, message)
}

#[cfg(test)]
#[path = "../../tests/unit/execution/snapshot.rs"]
mod tests;
