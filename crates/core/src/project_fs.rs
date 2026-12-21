use crate::error::{Error, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use uuid::Uuid;
pub(crate) const STATE_NAME: &str = ".agentflow";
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
    let lease = exclusive_lock(&directory.path().join("temp.lock"))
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
                match exclusive_lock(&path.join("temp.lock")) {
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

pub(crate) fn publish(project: &Project) -> Result<()> {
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

pub(crate) fn owner() -> u32 {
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

pub(crate) fn exclusive_lock(path: &Path) -> Result<File> {
    let file = private_file(path)?;
    lock_file(&file, libc::LOCK_EX)?;
    Ok(file)
}

pub(crate) fn private_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(lock_io)?;
    // SAFETY: geteuid has no input and returns the invoking process's effective user ID.
    let user = unsafe { libc::geteuid() };
    if !file.metadata().is_ok_and(|info| {
        info.is_file() && info.uid() == user && info.mode() & 0o077 == 0 && info.nlink() == 1
    }) {
        return Err(registry_error("Invalid private lock file."));
    }
    Ok(file)
}

pub(crate) fn lock_file(file: &File, operation: libc::c_int) -> Result<()> {
    // SAFETY: file owns a valid open descriptor for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Err(Error::new(
            ErrorCode::Busy,
            "AgentFlow execution or cleanup already holds the requested lock.",
        ))
    } else {
        Err(lock_io(error))
    }
}

pub(crate) fn lock_io(_: std::io::Error) -> Error {
    registry_error("Could not open or use private execution state.")
}

fn registry_error(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
pub(crate) fn worker_id(value: &str) -> bool {
    value
        .strip_prefix("worker-")
        .is_some_and(|tail| tail.len() == 2 && tail.bytes().all(|b| b.is_ascii_digit()))
}
