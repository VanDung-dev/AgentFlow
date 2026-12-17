use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::snapshot::{self, Source},
    git::Git,
    provider::Edit,
};

use super::plan::{Task, safe_path, within};

pub(super) struct View {
    _temporary: tempfile::TempDir,
    pub root: PathBuf,
}

impl View {
    pub async fn create(source: &Source, config: &Config) -> Result<Self> {
        let git = Git::new(&source.workspace, config.git_timeout())?;
        let limit = u64::from(config.execution.snapshot_mib.min(16)) * 1024 * 1024;
        let bytes = git.archive(&source.revision, limit).await?;
        let temporary = tempfile::tempdir().map_err(io_error)?;
        let root = temporary
            .path()
            .canonicalize()
            .map_err(io_error)?
            .join("source");
        fs::create_dir(&root).map_err(io_error)?;
        let mut seen = BTreeSet::new();
        for entry in tar::Archive::new(bytes.as_slice())
            .entries()
            .map_err(io_error)?
        {
            let mut entry = entry.map_err(io_error)?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry.path().map_err(io_error)?;
            let Some(name) = path.to_str().filter(|name| safe_path(name)) else {
                continue;
            };
            if name == ".agentflow-probe" || !seen.insert(name.to_ascii_lowercase()) {
                return Err(scope_error(
                    "The Codex source view contains a reserved or case-colliding filename.",
                ));
            }
            if entry.size() > 2 * 1024 * 1024 {
                continue;
            }
            let destination = root.join(name);
            let parent = destination
                .parent()
                .ok_or_else(|| scope_error("Invalid source view path."))?;
            fs::create_dir_all(parent).map_err(io_error)?;
            let mut body = Vec::new();
            entry.read_to_end(&mut body).map_err(io_error)?;
            if std::str::from_utf8(&body).is_ok() && !body.contains(&0) {
                fs::write(destination, body).map_err(io_error)?;
            }
        }
        Ok(Self {
            _temporary: temporary,
            root,
        })
    }
}

pub(super) async fn includes(source: &Source, prerequisite: &str, config: &Config) -> Result<bool> {
    if !matches!(prerequisite.len(), 40 | 64)
        || !prerequisite.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(scope_error("Prerequisite revision is invalid."));
    }
    let git = Git::new(&source.workspace, config.git_timeout())?;
    match git
        .run(
            &[
                "merge-base",
                "--is-ancestor",
                prerequisite,
                &source.revision,
            ],
            "source prerequisite verification",
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(error) if error.tool_exit_code == Some(1) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) async fn apply(
    config: &Config,
    manifest: &Path,
    source: &Source,
    task: &Task,
    edits: Vec<Edit>,
) -> Result<String> {
    let checked = snapshot::inspect(manifest, &task.worker, config.git_timeout()).await?;
    if checked.revision != source.revision
        || checked.workspace != source.workspace
        || checked.branch != source.branch
    {
        return Err(scope_error(
            "The worker changed while the provider was active. Its files were preserved.",
        ));
    }
    let mut touched = BTreeSet::new();
    for edit in &edits {
        if !safe_path(&edit.path)
            || !task.scope.iter().any(|prefix| within(&edit.path, prefix))
            || !touched.insert(edit.path.to_ascii_lowercase())
            || edit
                .content
                .as_ref()
                .is_some_and(|content| content.contains('\0') || content.len() > 256 * 1024)
        {
            return Err(scope_error(
                "Provider edits contain an invalid, duplicate, oversized, or out-of-scope path.",
            ));
        }
        let target = checked_path(&source.workspace, &edit.path)?;
        if edit.content.is_none() && !target.is_file() {
            return Err(scope_error(
                "Provider requested deletion of an absent or unsupported file.",
            ));
        }
    }
    if touched.iter().any(|left| {
        touched
            .iter()
            .any(|right| left != right && within(right, left))
    }) {
        return Err(scope_error(
            "Provider edit paths overlap as file and directory.",
        ));
    }
    if edits.is_empty() {
        return Ok(checked.revision);
    }
    // All edits have passed preflight. Preserve any applied files if staging or a
    // subsequent filesystem write fails so the operator can inspect the work.
    for edit in &edits {
        let target = checked_path(&source.workspace, &edit.path)?;
        match &edit.content {
            Some(content) => {
                let parent = target
                    .parent()
                    .ok_or_else(|| scope_error("Invalid edit destination."))?;
                fs::create_dir_all(parent).map_err(io_error)?;
                let mode = target
                    .metadata()
                    .map_or(0o644, |metadata| metadata.permissions().mode() & 0o777);
                let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
                temp.write_all(content.as_bytes()).map_err(io_error)?;
                temp.as_file()
                    .set_permissions(fs::Permissions::from_mode(mode))
                    .map_err(io_error)?;
                temp.persist(target)
                    .map_err(|_| scope_error("Could not install a scoped provider edit."))?;
            }
            None => fs::remove_file(target).map_err(io_error)?,
        }
    }
    let git = Git::new(&source.workspace, config.git_timeout())?;
    let paths: Vec<_> = edits.iter().map(|edit| edit.path.as_str()).collect();
    git.commit_scoped(&paths, &task.id, &source.branch, &source.revision)
        .await
}

fn checked_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut target = root.to_owned();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        target.push(part);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if parts.peek().is_some() && metadata.is_dir() => {}
            Ok(metadata) if parts.peek().is_none() && metadata.is_file() => {}
            Ok(_) => {
                return Err(scope_error(
                    "A scoped edit traverses a symbolic link or a nonregular file.",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(target)
}

fn scope_error(message: &'static str) -> Error {
    Error::new(ErrorCode::ScopeViolation, message)
}
fn io_error(_: std::io::Error) -> Error {
    Error::new(
        ErrorCode::Io,
        "Could not read or write the private provider workspace.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edit_checks_reject_intermediate_and_final_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(checked_path(root.path(), "escape/source").is_err());
        assert!(checked_path(root.path(), "escape").is_err());
        assert!(checked_path(root.path(), "new/source").is_ok());
    }
}
