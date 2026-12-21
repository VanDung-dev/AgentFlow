use super::{MAX_WORKTREES_PER_REQUEST, Session, WorkspaceState, validate_session};
use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    git::Git,
};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
pub(crate) struct Source {
    pub session: Session,
    pub workspace: PathBuf,
    pub branch: String,
    pub revision: String,
}

pub(crate) fn read_session(manifest: &Path, config: Option<&Config>) -> Result<Session> {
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
        || !(1..=usize::from(MAX_WORKTREES_PER_REQUEST)).contains(&session.worktrees.len())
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
    if let Some(config) = config {
        validate_session(config, &session)?;
    }
    Ok(session)
}

fn worker_id(value: &str) -> bool {
    crate::project_fs::worker_id(value) && value != "worker-00"
}

pub(crate) async fn inspect(manifest: &Path, worker: &str, config: &Config) -> Result<Source> {
    let session = read_session(manifest, Some(config))?;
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
    let git = Git::new(&workspace, config.git_timeout())?;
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

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidWorkspace, message)
}
