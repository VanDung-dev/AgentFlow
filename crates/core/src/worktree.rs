use std::{
    fs::{self, DirBuilder, File},
    io::Write,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::{Config, DirtyPolicy},
    error::{Error, ErrorCode, Result},
    git::{Git, Provenance},
    project_fs::{Project, exclusive_lock, reject_legacy_override},
};

mod manifest;
pub(crate) use manifest::{Source, inspect, read_session};

pub const MAX_WORKTREES_PER_REQUEST: u16 = 32;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Session {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Project>,
    pub session_id: Uuid,
    pub repository: PathBuf,
    pub git_common_dir: PathBuf,
    pub base_commit: String,
    #[serde(default)]
    pub provenance: Option<Provenance>,
    pub dirty_policy: DirtyPolicy,
    pub parent_had_changes: bool,
    pub external_checkout_filters_enabled: bool,
    pub submodules_initialized: bool,
    pub manifest: PathBuf,
    pub worktrees: Vec<Workspace>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Workspace {
    pub worker_id: String,
    pub branch: String,
    pub path: PathBuf,
    pub state: WorkspaceState,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceState {
    Planned,
    Created,
}

#[derive(Serialize)]
pub struct WorkspaceRecovery {
    pub worker: String,
    pub path: PathBuf,
    pub state: &'static str,
    pub revision: Option<String>,
    pub manifest_reconciled: bool,
}

pub(crate) async fn reconcile(
    config: &Config,
    manifest: &Path,
    apply: bool,
) -> Result<Vec<WorkspaceRecovery>> {
    let session = read_session(manifest, Some(config))?;
    let directory = session
        .manifest
        .parent()
        .expect("validated session directory");
    let _lease = exclusive_lock(&directory.join("worktree.lock"))?;
    let mut session = read_session(&session.manifest, Some(config))?;
    let git = Git::new(&session.repository, config.git_timeout())?;
    if git.root().await? != session.repository || git.common_dir().await? != session.git_common_dir
    {
        return Err(unsafe_root(
            "The manifest repository no longer matches its original Git directory.",
        ));
    }
    let known = git.worktrees().await?;
    let mut result = Vec::with_capacity(session.worktrees.len());
    for worker in &session.worktrees {
        let mut row = WorkspaceRecovery {
            worker: worker.worker_id.clone(),
            path: worker.path.clone(),
            state: "unverified",
            revision: None,
            manifest_reconciled: false,
        };
        let registration = known.iter().find(|entry| entry.path == worker.path);
        match fs::symlink_metadata(&worker.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                row.state = if registration.is_some() {
                    "missing_checkout"
                } else {
                    "missing_registration"
                };
            }
            Ok(info)
                if info.is_dir()
                    && worker.path.canonicalize().ok().as_ref() == Some(&worker.path) =>
            {
                if let Some(entry) = registration.filter(|entry| {
                    !entry.prunable
                        && !entry.bare
                        && entry.branch.as_deref() == Some(&format!("refs/heads/{}", worker.branch))
                }) {
                    let linked = Git::new(&worker.path, config.git_timeout())?;
                    if linked.root().await? == worker.path
                        && linked.common_dir().await? == session.git_common_dir
                    {
                        let revision = linked.head().await?;
                        if entry.head.as_ref() == Some(&revision) {
                            row.state = if linked.has_conflicts().await? {
                                "conflicted"
                            } else if linked.merge_head().await?.is_some()
                                || linked.has_recovery_markers().await?
                            {
                                "operation_pending"
                            } else if linked.status().await?.has_changes {
                                "changes_preserved"
                            } else if revision != session.base_commit {
                                "commits_preserved"
                            } else if worker.state == WorkspaceState::Planned {
                                "ready_to_adopt"
                            } else {
                                "verified"
                            };
                            row.revision = Some(revision);
                        }
                    }
                }
            }
            _ => {}
        }
        result.push(row);
    }
    if apply && result.iter().any(|row| row.state == "ready_to_adopt") {
        for (worker, row) in session.worktrees.iter_mut().zip(&mut result) {
            if row.state == "ready_to_adopt" {
                worker.state = WorkspaceState::Created;
                row.state = "verified";
                row.manifest_reconciled = true;
            }
        }
        persist(directory, &session)?;
    }
    Ok(result)
}

pub async fn create(
    directory: &Path,
    config: &Config,
    workspace_root: Option<&Path>,
    count: u16,
) -> Result<Session> {
    create_with_target(directory, config, workspace_root, count, None).await
}

pub async fn create_with_target(
    directory: &Path,
    config: &Config,
    workspace_root: Option<&Path>,
    count: u16,
    target: Option<&str>,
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
    let checkout = known_worktrees
        .iter()
        .find(|tree| {
            tree.path == repository && tree.head.as_ref() == Some(&base_commit) && !tree.prunable
        })
        .ok_or_else(|| unsafe_root("The source checkout changed during session initialization."))?;
    let source_branch = checkout
        .branch
        .as_deref()
        .and_then(|branch| branch.strip_prefix("refs/heads/"))
        .map(str::to_owned);
    let target = match target.or(source_branch.as_deref()) {
        Some(branch) => Some(git.target(branch).await?),
        None => None,
    };
    let provenance = Provenance {
        source_checkout: repository.clone(),
        source_branch,
        pinned_base: base_commit.clone(),
        target,
    };
    if known_worktrees.iter().any(|tree| {
        tree.path == repository
            && tree
                .branch
                .as_ref()
                .is_some_and(|branch| branch.starts_with("refs/heads/agentflow/"))
    }) {
        return Err(unsafe_root(
            "A managed worker checkout cannot create another worktree session.",
        ));
    }
    let local = config.project.as_ref().is_some_and(|project| {
        project.repository == repository
            && project.git_common_dir == git_common_dir
            && project.worktree_root() == root
    });
    if config.project.is_some() && !local {
        return Err(unsafe_root(
            "Workspace root differs from the verified project context.",
        ));
    }
    if root.starts_with(&git_common_dir)
        || known_worktrees.iter().any(|tree| {
            let path = tree
                .path
                .canonicalize()
                .unwrap_or_else(|_| tree.path.clone());
            root.starts_with(&path) && !(local && path == repository)
        })
    {
        return Err(unsafe_root(
            "Workspace root must be outside Git metadata and all registered worktrees.",
        ));
    }

    let session_id = Uuid::new_v4();
    let directory = root.join(format!("session-{}", session_id.simple()));
    let session = Session {
        schema_version: 1,
        project: config.project.clone(),
        session_id,
        repository,
        git_common_dir,
        base_commit,
        provenance: Some(provenance),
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

    provision(&git, session, config).await
}

pub(crate) fn integration_manifest(session: &Session, candidate: Uuid) -> Result<PathBuf> {
    let root = session
        .manifest
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| unsafe_root("Could not resolve the managed workspace root."))?;
    Ok(root
        .join(format!("session-{}", candidate.simple()))
        .join("session.json"))
}

pub(crate) async fn create_integration(
    source: &Session,
    candidate: Uuid,
    config: &Config,
    provenance: Option<Provenance>,
) -> Result<Session> {
    validate_session(config, source)?;
    let manifest = integration_manifest(source, candidate)?;
    let directory = manifest
        .parent()
        .expect("managed candidate directory")
        .to_owned();
    let root = validate_root(directory.parent())?;
    let git = Git::new(&source.repository, config.git_timeout())?;
    let local = config
        .project
        .as_ref()
        .is_some_and(|project| project.worktree_root() == root);
    if git.root().await? != source.repository
        || git.common_dir().await? != source.git_common_dir
        || root.starts_with(&source.git_common_dir)
        || git.worktrees().await?.iter().any(|tree| {
            let path = tree
                .path
                .canonicalize()
                .unwrap_or_else(|_| tree.path.clone());
            root.starts_with(&path) && !(local && path == source.repository)
        })
    {
        return Err(unsafe_root(
            "Integration workspace overlaps Git metadata, an existing checkout, or a different repository.",
        ));
    }
    let session = Session {
        schema_version: 1,
        project: source.project.clone(),
        session_id: candidate,
        repository: source.repository.clone(),
        git_common_dir: source.git_common_dir.clone(),
        base_commit: provenance.as_ref().map_or_else(
            || source.base_commit.clone(),
            |origin| origin.integration_base().to_owned(),
        ),
        provenance,
        dirty_policy: DirtyPolicy::CommittedHead,
        parent_had_changes: git.status().await?.has_changes,
        external_checkout_filters_enabled: false,
        submodules_initialized: false,
        manifest,
        worktrees: vec![Workspace {
            worker_id: "integration".into(),
            branch: format!("agentflow/{}/integration", candidate.simple()),
            path: directory.join("integration"),
            state: WorkspaceState::Planned,
        }],
    };
    provision(&git, session, config).await
}

async fn provision(git: &Git, mut session: Session, config: &Config) -> Result<Session> {
    let directory = session
        .manifest
        .parent()
        .expect("managed session directory")
        .to_owned();
    DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|_| {
            Error::new(
                ErrorCode::Io,
                "Could not create a new private worktree session directory.",
            )
        })?;
    let _lease = exclusive_lock(&directory.join("worktree.lock"))?;
    persist(&directory, &session)?;
    for index in 0..session.worktrees.len() {
        prepare(git, &session, &session.worktrees[index], config)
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

pub(crate) fn persist(directory: &Path, session: &Session) -> Result<()> {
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

#[cfg(test)]
#[path = "../tests/unit/worktree.rs"]
mod tests;

fn validate_session(config: &Config, session: &Session) -> Result<()> {
    if let Some(project) = &config.project {
        if session.project.as_ref() != Some(project)
            || session.repository != project.repository
            || session.git_common_dir != project.git_common_dir
            || session.manifest.parent().and_then(Path::parent)
                != Some(project.worktree_root().as_path())
        {
            return Err(Error::new(
                ErrorCode::InvalidWorkspace,
                "Session belongs to a different project context. Invoke AgentFlow from the original project directory.",
            ));
        }
    } else {
        if session.project.is_some() {
            return Err(Error::new(
                ErrorCode::InvalidWorkspace,
                "A project-local session requires its original project context.",
            ));
        }
        reject_legacy_override(&session.manifest)?;
    }
    Ok(())
}
