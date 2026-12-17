use std::{
    fs::{DirBuilder, File},
    io::Write,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::{Config, DirtyPolicy},
    error::{Error, ErrorCode, Result},
    git::Git,
};

pub const MAX_WORKTREES_PER_REQUEST: u16 = 32;

#[derive(Debug, Deserialize, Serialize)]
pub struct Session {
    pub schema_version: u32,
    pub session_id: Uuid,
    pub repository: PathBuf,
    pub git_common_dir: PathBuf,
    pub base_commit: String,
    pub dirty_policy: DirtyPolicy,
    pub parent_had_changes: bool,
    pub external_checkout_filters_enabled: bool,
    pub submodules_initialized: bool,
    pub manifest: PathBuf,
    pub worktrees: Vec<Workspace>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Workspace {
    pub worker_id: String,
    pub branch: String,
    pub path: PathBuf,
    pub state: WorkspaceState,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceState {
    Planned,
    Created,
}

pub async fn create(
    directory: &Path,
    config: &Config,
    workspace_root: Option<&Path>,
    count: u16,
) -> Result<Session> {
    if !(1..=MAX_WORKTREES_PER_REQUEST).contains(&count) {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            format!("Worktree count must be 1 to {MAX_WORKTREES_PER_REQUEST}."),
        ));
    }
    let root = validate_root(workspace_root.or(config.git.workspace_root.as_deref()))?;
    let git = Git::new(directory, config.git_timeout())?;
    let repository = git.root().await?;
    let git_common_dir = git.common_dir().await?;
    let base_commit = git.head().await?;
    let status = git.status().await?;
    if status.has_changes && config.git.dirty_policy == DirtyPolicy::Reject {
        return Err(Error::new(
            ErrorCode::DirtyRepository,
            "The parent checkout has changes. Set git.dirty_policy to committed_head to explicitly use only the committed source.",
        ));
    }

    let known_worktrees = git.worktrees().await?;
    if root.starts_with(&git_common_dir)
        || known_worktrees.iter().any(|tree| {
            let path = tree
                .path
                .canonicalize()
                .unwrap_or_else(|_| tree.path.clone());
            root.starts_with(path)
        })
    {
        return Err(unsafe_root(
            "Workspace root must be outside Git metadata and all registered worktrees.",
        ));
    }

    let session_id = Uuid::new_v4();
    let directory = root.join(format!("session-{}", session_id.simple()));
    let mut session = Session {
        schema_version: 1,
        session_id,
        repository,
        git_common_dir,
        base_commit,
        dirty_policy: config.git.dirty_policy,
        parent_had_changes: status.has_changes,
        external_checkout_filters_enabled: false,
        submodules_initialized: false,
        manifest: directory.join("session.json"),
        worktrees: (1..=count)
            .map(|index| {
                let worker_id = format!("worker-{index:02}");
                Workspace {
                    branch: format!("agentflow/{}/{worker_id}", session_id.simple()),
                    path: directory.join(&worker_id),
                    worker_id,
                    state: WorkspaceState::Planned,
                }
            })
            .collect(),
    };

    DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|_| {
            Error::new(
                ErrorCode::Io,
                "Could not create a new private worktree session directory.",
            )
        })?;
    persist(&directory, &session)?;
    for index in 0..session.worktrees.len() {
        prepare(&git, &session, &session.worktrees[index], config)
            .await
            .map_err(|error| error.with_manifest(session.manifest.clone()))?;
        session.worktrees[index].state = WorkspaceState::Created;
        persist(&directory, &session)
            .map_err(|error| error.with_manifest(session.manifest.clone()))?;
    }
    Ok(session)
}

fn validate_root(root: Option<&Path>) -> Result<PathBuf> {
    let root = root.ok_or_else(|| {
        unsafe_root("Supply an existing workspace root using --root or git.workspace_root.")
    })?;
    if !root.is_absolute() {
        return Err(unsafe_root("Workspace root must be an absolute path."));
    }
    let root = root
        .canonicalize()
        .map_err(|_| unsafe_root("Workspace root does not exist or cannot be accessed."))?;
    if !root.is_dir() || root.to_str().is_none() || root.parent().is_none() {
        return Err(unsafe_root(
            "Workspace root must be a dedicated directory with a UTF-8 path.",
        ));
    }
    Ok(root)
}

fn unsafe_root(message: &'static str) -> Error {
    Error::new(ErrorCode::UnsafeWorkspaceRoot, message)
}

async fn prepare(
    git: &Git,
    session: &Session,
    workspace: &Workspace,
    config: &Config,
) -> Result<()> {
    let path = workspace
        .path
        .to_str()
        .ok_or_else(|| unsafe_root("Workspace path must be UTF-8."))?;
    git.run(
        &[
            "worktree",
            "add",
            "--no-checkout",
            "--no-guess-remote",
            "--no-track",
            "-b",
            &workspace.branch,
            "--",
            path,
            &session.base_commit,
        ],
        "worktree registration",
    )
    .await?;
    let linked = Git::new(&workspace.path, config.git_timeout())?;
    if linked.root().await? != workspace.path
        || linked.common_dir().await? != session.git_common_dir
    {
        return Err(Error::new(
            ErrorCode::GitFailed,
            "The destination did not resolve to the newly registered linked checkout.",
        ));
    }
    let full_branch = format!("refs/heads/{}", workspace.branch);
    let verify_registration = |list: Vec<crate::git::Worktree>| {
        list.iter().any(|entry| {
            entry.path == workspace.path
                && entry.branch.as_deref() == Some(&full_branch)
                && entry.head.as_deref() == Some(&session.base_commit)
                && !entry.prunable
        })
    };
    if !verify_registration(git.worktrees().await?) {
        return Err(Error::new(
            ErrorCode::GitFailed,
            "Git did not register the requested checkout, branch, and base commit.",
        ));
    }
    linked.materialize(path, &session.base_commit).await?;
    if linked.head().await? != session.base_commit {
        return Err(Error::new(
            ErrorCode::GitFailed,
            "The linked checkout HEAD changed during materialization.",
        ));
    }
    Ok(())
}

fn persist(directory: &Path, session: &Session) -> Result<()> {
    let save = || -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(file.as_file_mut(), session)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(&session.manifest)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    };
    save().map_err(|_| {
        Error::new(
            ErrorCode::Io,
            "Could not persist the worktree ownership manifest.",
        )
    })
}
