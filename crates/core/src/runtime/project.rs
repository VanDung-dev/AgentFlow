use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use uuid::Uuid;

pub use crate::project_fs::{
    Project, TemporaryRecovery, contains_state, read_binding, reject_legacy_override,
};
use crate::project_fs::{STATE_NAME, owner, publish};
pub(crate) use crate::project_fs::{private_directory, recover_temporary, temporary_directory};
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidWorkspace, message)
}

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    git::Git,
    runtime::database::Registry,
};

/// Resolve the canonical invocation directory's binding. Only initialization may
/// publish a new binding or repair a missing local Git exclusion.
pub async fn resolve(
    invocation: &Path,
    selected: Option<&Path>,
    config: &Config,
    initialize: bool,
) -> Result<Project> {
    resolve_inner(invocation, selected, config, initialize, None).await
}

pub(crate) async fn resolve_migration(
    invocation: &Path,
    selected: &Path,
    config: &Config,
    id: Uuid,
) -> Result<Project> {
    resolve_inner(invocation, Some(selected), config, true, Some(id)).await
}

async fn resolve_inner(
    invocation: &Path,
    selected: Option<&Path>,
    config: &Config,
    initialize: bool,
    migration_id: Option<Uuid>,
) -> Result<Project> {
    let invocation = canonical_directory(invocation)?;
    if contains_state(&invocation) {
        return Err(invalid(
            "Cannot start an AgentFlow project inside managed state.",
        ));
    }
    let state_root = invocation.join(STATE_NAME);
    if migration_id.is_none()
        && fs::symlink_metadata(state_root.join("migration.pending.json")).is_ok()
    {
        return Err(invalid(
            "Project migration is incomplete. Resume the explicit migration before using this project.",
        ));
    }
    let existing = read_binding(&state_root)?;
    if existing.is_none() && !initialize {
        return Err(invalid(
            "No project binding at this invocation directory. Run agentflow init from the project directory.",
        ));
    }
    let selected = selected
        .or_else(|| {
            existing
                .as_ref()
                .map(|project| project.repository.as_path())
        })
        .unwrap_or(&invocation);
    let git = Git::new(selected, config.git_timeout())?;
    let repository = git.root().await?;
    let git_common_dir = git.common_dir().await?;
    if contains_state(&repository)
        || invocation.starts_with(&git_common_dir)
        || git_common_dir.starts_with(&state_root)
    {
        return Err(invalid(
            "The project cannot use managed state or Git metadata as its checkout.",
        ));
    }
    let source = Git::new(&repository, config.git_timeout())?;
    source.head().await?;
    reject_worker(&source, &repository).await?;
    let enclosing = Git::new(&invocation, config.git_timeout())?;
    match enclosing.root().await {
        Ok(root) if root != repository => {
            return Err(invalid(
                "The invocation is inside a different Git checkout. Select a directory outside that checkout.",
            ));
        }
        Ok(_) => {}
        Err(error) if error.code == ErrorCode::NotRepository => {
            match enclosing
                .run(
                    &["rev-parse", "--is-inside-git-dir"],
                    "invocation metadata check",
                )
                .await
            {
                Ok(value) if value == b"true\n" => {
                    return Err(invalid("The invocation directory is inside Git metadata."));
                }
                Ok(_) => {}
                Err(error) if error.tool_exit_code == Some(128) => {}
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }
    let project = match existing {
        Some(project) => {
            if project.invocation_directory != invocation
                || project.repository != repository
                || project.git_common_dir != git_common_dir
                || migration_id.is_some_and(|id| id != project.project_id)
            {
                return Err(invalid(
                    "Project binding differs from the selected invocation directory or Git checkout.",
                ));
            }
            project
        }
        None => Project {
            schema_version: 1,
            project_id: migration_id.unwrap_or_else(Uuid::new_v4),
            invocation_directory: invocation,
            state_root,
            repository,
            git_common_dir,
        },
    };
    if read_binding(&project.state_root)?.is_none()
        && project.state_root.exists()
        && fs::read_dir(&project.state_root)
            .map_err(|_| invalid("Could not inspect project state."))?
            .next()
            .is_some()
    {
        return Err(invalid(
            "Unbound project state is not empty. Preserve it and use an explicit legacy recovery or migration path.",
        ));
    }
    if project.state_root.starts_with(&project.repository) {
        ensure_exclusion(&source, &project, initialize).await?;
    }
    if initialize && read_binding(&project.state_root)?.is_none() {
        publish(&project)?;
    }
    if read_binding(&project.state_root)?.as_ref() != Some(&project) {
        return Err(invalid(
            "The project binding changed during initialization.",
        ));
    }
    private_directory(&project.worktree_root(), initialize)?;
    private_directory(&project.temporary_root(), initialize)?;
    if initialize {
        Registry::open(Some(&project.state_root), true)?;
    }
    Ok(project)
}

async fn reject_worker(git: &Git, repository: &Path) -> Result<()> {
    if git.worktrees().await?.iter().any(|tree| {
        tree.path == repository
            && tree
                .branch
                .as_ref()
                .is_some_and(|branch| branch.starts_with("refs/heads/agentflow/"))
    }) {
        return Err(invalid(
            "Cannot initialize a project from a managed worker checkout.",
        ));
    }
    Ok(())
}

async fn ensure_exclusion(git: &Git, project: &Project, initialize: bool) -> Result<()> {
    let relative = project
        .state_root
        .strip_prefix(&project.repository)
        .expect("checked checkout containment");
    let relative = relative
        .to_str()
        .filter(|path| !path.contains(['\n', '\r']))
        .ok_or_else(|| invalid("Project state requires a Git-compatible UTF-8 path."))?;
    let literal = format!(":(top,literal){relative}");
    if !git
        .run(
            &["ls-files", "-z", "--", &literal],
            "project state index check",
        )
        .await?
        .is_empty()
        || !git
            .run(
                &[
                    "--literal-pathspecs",
                    "ls-tree",
                    "-z",
                    "HEAD",
                    "--",
                    relative,
                ],
                "project state commit check",
            )
            .await?
            .is_empty()
    {
        return Err(invalid(
            "The project state path is tracked by Git. Select another invocation directory.",
        ));
    }
    let directory_path = format!("./{relative}/");
    if ignored(git, &directory_path).await? {
        return Ok(());
    }
    if !initialize {
        return Err(invalid(
            "Project state is no longer ignored by Git. Run agentflow init to verify the local exclusion.",
        ));
    }
    let info = project.git_common_dir.join("info");
    if !fs::symlink_metadata(&info)
        .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == owner())
    {
        return Err(invalid("Git info directory is missing or unsafe."));
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(info.join("exclude"))
        .map_err(|_| invalid("Could not open the local Git exclusion file."))?;
    if !file
        .metadata()
        .is_ok_and(|info| info.is_file() && info.uid() == owner() && info.nlink() == 1)
    {
        return Err(invalid("Local Git exclusion must be a regular owned file."));
    }
    let mut pattern = String::from("\n/");
    for character in relative.chars() {
        if matches!(character, '\\' | '*' | '?' | '[' | ']' | ' ') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push_str("/\n");
    file.write_all(pattern.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| invalid("Could not persist the local Git exclusion."))?;
    if !ignored(git, &directory_path).await? {
        return Err(invalid(
            "Git ignore configuration overrides the local project exclusion.",
        ));
    }
    Ok(())
}

async fn ignored(git: &Git, path: &str) -> Result<bool> {
    match git
        .run(
            &["check-ignore", "--no-index", "-q", "--", path],
            "project state exclusion check",
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(error) if error.tool_exit_code == Some(1) => Ok(false),
        Err(error) => Err(error),
    }
}

fn canonical_directory(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .ok()
        .filter(|path| path.is_dir() && path.to_str().is_some())
        .ok_or_else(|| invalid("Project invocation directory must be accessible and UTF-8."))
}
