use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::registry::Registry,
    git::Git,
    worktree::Session,
};

const STATE_NAME: &str = ".agentflow";
const BINDING_LIMIT: u64 = 16 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub invocation_directory: PathBuf,
    pub state_root: PathBuf,
    pub repository: PathBuf,
    pub git_common_dir: PathBuf,
}

impl Project {
    pub fn worktree_root(&self) -> PathBuf {
        self.state_root.join("worktrees")
    }

    pub fn configure(&self, config: &mut Config) {
        config.execution.state_dir = Some(self.state_root.clone());
        config.git.workspace_root = Some(self.worktree_root());
        config.project = Some(self.clone());
    }

    pub(crate) fn temporary_root(&self) -> PathBuf {
        self.state_root.join("tmp")
    }
}

pub(crate) struct TemporaryDirectory {
    directory: tempfile::TempDir,
    _lease: Option<File>,
}

impl TemporaryDirectory {
    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

#[derive(Serialize, Deserialize)]
struct TemporaryOwner {
    project_id: Uuid,
    name: String,
}

pub(crate) fn temporary_directory(
    project: Option<&Project>,
) -> std::io::Result<TemporaryDirectory> {
    let Some(project) = project else {
        return Ok(TemporaryDirectory {
            directory: tempfile::tempdir()?,
            _lease: None,
        });
    };
    let directory = tempfile::Builder::new()
        .prefix("af-tmp-")
        .tempdir_in(project.temporary_root())?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
    let lease = crate::execution::registry::exclusive_lock(&directory.path().join("temp.lock"))
        .map_err(|_| std::io::Error::other("Could not acquire private temporary lease"))?;
    let name = directory
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::other("Invalid temporary directory"))?
        .to_owned();
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.path().join("owner.json"))?;
    serde_json::to_writer(
        &mut marker,
        &TemporaryOwner {
            project_id: project.project_id,
            name,
        },
    )?;
    marker.sync_all()?;
    File::open(directory.path())?.sync_all()?;
    Ok(TemporaryDirectory {
        directory,
        _lease: Some(lease),
    })
}

#[derive(Serialize)]
pub struct TemporaryRecovery {
    pub name: String,
    pub action: &'static str,
}

pub(crate) fn recover_temporary(
    project: &Project,
    apply: bool,
    active_provider: bool,
) -> Result<Vec<TemporaryRecovery>> {
    let root = project.temporary_root();
    private_directory(&root, false)?;
    let mut result = Vec::new();
    for entry in fs::read_dir(&root)
        .map_err(|_| invalid("Cannot inventory private temporary directories."))?
    {
        let entry = entry.map_err(|_| invalid("Cannot inspect project temporary entry."))?;
        let Some(name) = entry
            .file_name()
            .to_str()
            .filter(|name| name.starts_with("af-tmp-"))
            .map(str::to_owned)
        else {
            continue;
        };
        let path = entry.path();
        let action = if private_directory(&path, false).is_err() {
            "unverified"
        } else if active_provider {
            "retained_active_provider"
        } else {
            let marker = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path.join("owner.json"))
                .ok()
                .filter(|file| {
                    file.metadata().is_ok_and(|info| {
                        info.is_file()
                            && info.uid() == owner()
                            && info.mode() & 0o077 == 0
                            && info.nlink() == 1
                            && info.len() <= 4096
                    })
                })
                .and_then(|file| {
                    serde_json::from_reader::<_, TemporaryOwner>(file.take(4097)).ok()
                });
            if !marker.is_some_and(|marker| {
                marker.project_id == project.project_id && marker.name == name
            }) {
                "unverified"
            } else {
                match crate::execution::registry::exclusive_lock(&path.join("temp.lock")) {
                    Ok(_lease) if apply => {
                        if fs::remove_dir_all(&path).is_ok() {
                            "removed"
                        } else {
                            "retained"
                        }
                    }
                    Ok(_lease) => "would_remove",
                    Err(error) if error.code == ErrorCode::Busy => "active",
                    Err(_) => "unverified",
                }
            }
        };
        result.push(TemporaryRecovery { name, action });
    }
    Ok(result)
}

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

pub fn contains_state(path: &Path) -> bool {
    path.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|value| value.eq_ignore_ascii_case(STATE_NAME))
    })
}

pub fn read_binding(root: &Path) -> Result<Option<Project>> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid("Project state directory is inaccessible.")),
        Ok(_) => private_directory(root, false)?,
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("project.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid("Project binding is inaccessible or unsafe.")),
    };
    if !file.metadata().is_ok_and(|info| {
        info.is_file()
            && info.uid() == owner()
            && info.mode() & 0o077 == 0
            && info.nlink() == 1
            && info.len() <= BINDING_LIMIT
    }) {
        return Err(invalid("Project binding must be a private regular file."));
    }
    let mut bytes = Vec::new();
    file.take(BINDING_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid("Could not read project binding."))?;
    let project: Project =
        serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid project binding."))?;
    if bytes.len() as u64 > BINDING_LIMIT
        || project.schema_version != 1
        || project.project_id.is_nil()
        || project.state_root != root
        || project.invocation_directory.join(STATE_NAME) != root
        || !project.repository.is_absolute()
        || !project.git_common_dir.is_absolute()
    {
        return Err(invalid(
            "Project binding does not match its state directory.",
        ));
    }
    Ok(Some(project))
}

fn publish(project: &Project) -> Result<()> {
    private_directory(&project.state_root, true)?;
    if fs::read_dir(&project.state_root)
        .map_err(|_| invalid("Could not inspect project state."))?
        .next()
        .is_some()
    {
        return Err(invalid(
            "Unbound project state is not empty. Preserve it and use an explicit legacy recovery or migration path.",
        ));
    }
    let mut file = tempfile::NamedTempFile::new_in(&project.state_root)
        .map_err(|_| invalid("Could not stage project binding."))?;
    serde_json::to_writer_pretty(file.as_file_mut(), project)
        .map_err(|_| invalid("Could not encode project binding."))?;
    file.write_all(b"\n")
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| invalid("Could not persist project binding."))?;
    file.persist_noclobber(project.state_root.join("project.json"))
        .map_err(|_| {
            invalid(
                "Project binding already exists or could not be published. Retry initialization.",
            )
        })?;
    File::open(&project.state_root)
        .and_then(|file| file.sync_all())
        .map_err(|_| invalid("Could not sync the project directory."))?;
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

pub(crate) fn validate_session(config: &Config, session: &Session) -> Result<()> {
    if let Some(project) = &config.project {
        if session.project.as_ref() != Some(project)
            || session.repository != project.repository
            || session.git_common_dir != project.git_common_dir
            || session.manifest.parent().and_then(Path::parent)
                != Some(project.worktree_root().as_path())
        {
            return Err(invalid(
                "Session belongs to a different project context. Invoke AgentFlow from the original project directory.",
            ));
        }
    } else {
        if session.project.is_some() {
            return Err(invalid(
                "A project-local session requires its original project context.",
            ));
        }
        reject_legacy_override(&session.manifest)?;
    }
    Ok(())
}

pub fn reject_legacy_override(path: &Path) -> Result<()> {
    let canonical = path.canonicalize().ok().or_else(|| {
        path.parent()?
            .canonicalize()
            .ok()
            .map(|parent| parent.join(path.file_name().unwrap_or_default()))
    });
    if let Some(path) = canonical {
        for ancestor in path.ancestors() {
            if ancestor.file_name().is_some_and(|name| name == STATE_NAME)
                && fs::symlink_metadata(ancestor.join("project.json")).is_ok()
            {
                return Err(invalid(
                    "Explicit legacy paths cannot select project-local state. Invoke AgentFlow from the bound project directory.",
                ));
            }
        }
    }
    Ok(())
}

fn canonical_directory(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .ok()
        .filter(|path| path.is_dir() && path.to_str().is_some())
        .ok_or_else(|| invalid("Project invocation directory must be accessible and UTF-8."))
}

fn owner() -> u32 {
    // SAFETY: geteuid has no inputs or side effects.
    unsafe { libc::geteuid() }
}

pub(crate) fn private_directory(path: &Path, create: bool) -> Result<()> {
    if create {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(invalid("Could not create the private project directory.")),
        }
    }
    if !fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_dir() && info.uid() == owner() && info.mode() & 0o077 == 0)
        || path.canonicalize().ok().as_deref() != Some(path)
    {
        return Err(invalid(
            "Project directories must be private, owned, and free of symlink redirection.",
        ));
    }
    Ok(())
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidWorkspace, message)
}

#[cfg(test)]
#[path = "../tests/unit/project.rs"]
mod tests;
