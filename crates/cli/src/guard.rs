use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

use agentflow_core::{
    error::{Error, ErrorCode, Result},
    project::Project,
};

const HOOK: &str = include_str!("reference-transaction.sh");
const MARKER: &str = "# agentflow guard:";

/// Install or refresh the Git hook that keeps unvalidated worker commits out of ordinary branches.
pub fn install(project: &Project) -> Result<PathBuf> {
    let hooks = hooks_directory(project)?;
    let path = hooks.join("reference-transaction");
    if fs::symlink_metadata(&path).is_ok()
        && !fs::read_to_string(&path).is_ok_and(|hook| hook.contains(MARKER))
    {
        return Err(failed(
            "Another reference-transaction hook already exists. It was left unchanged.",
        ));
    }
    let executable = std::env::current_exe()
        .map_err(|_| failed("The agentflow executable path is unavailable."))?;
    let hook = HOOK
        .replacen("@PROJECT@", &quoted(&project.invocation_directory)?, 1)
        .replacen("@AGENTFLOW@", &quoted(&executable)?, 1);
    let unwritable = |_| failed("Could not write the Git hook.");
    fs::create_dir_all(&hooks).map_err(unwritable)?;
    // Rename into place so a concurrent Git command never runs a partial hook.
    let staged = hooks.join("reference-transaction.agentflow-new");
    fs::write(&staged, hook).map_err(unwritable)?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).map_err(unwritable)?;
    fs::rename(&staged, &path).map_err(unwritable)?;
    Ok(path)
}

fn hooks_directory(project: &Project) -> Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(&project.repository)
        .args(["rev-parse", "--path-format=absolute", "--git-path", "hooks"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .ok_or_else(|| failed("Could not locate the Git hooks directory."))?;
    let hooks = PathBuf::from(output.trim_end_matches('\n'));
    if !hooks.starts_with(&project.git_common_dir) {
        return Err(failed(
            "core.hooksPath points outside this repository. Its shared hooks were left unchanged.",
        ));
    }
    Ok(hooks)
}

fn quoted(path: &std::path::Path) -> Result<String> {
    path.to_str()
        .map(|path| format!("'{}'", path.replace('\'', r"'\''")))
        .ok_or_else(|| failed("The Git hook requires UTF-8 paths."))
}

fn failed(message: &str) -> Error {
    Error::new(ErrorCode::GitFailed, message)
}
