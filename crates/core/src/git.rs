use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

pub(crate) use crate::foundation::digest::valid_revision;
use crate::{
    error::{Error, ErrorCode, Result},
    observation::Observation,
    process::{self, Failure},
};

#[derive(Debug, Serialize)]
pub struct GitDiscovery {
    pub installation: Observation<String>,
    pub repository: Observation<RepositoryReport>,
}

#[derive(Debug, Serialize)]
pub struct RepositoryReport {
    pub root: PathBuf,
    pub common_dir: PathBuf,
    pub head: Observation<String>,
    pub status: Observation<CheckoutStatus>,
    pub worktrees: Observation<Vec<Worktree>>,
}

#[derive(Debug, Serialize)]
pub struct CheckoutStatus {
    pub has_changes: bool,
    pub submodule_contents: Observation<bool>,
    pub external_filters_enabled: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: bool,
    pub prunable: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Target {
    pub branch: String,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Provenance {
    pub source_checkout: PathBuf,
    pub source_branch: Option<String>,
    pub pinned_base: String,
    pub target: Option<Target>,
}

impl Provenance {
    pub(crate) fn integration_base(&self) -> &str {
        self.target
            .as_ref()
            .map_or(&self.pinned_base, |target| &target.revision)
    }

    pub(crate) fn valid(&self) -> bool {
        self.source_checkout.is_absolute()
            && valid_revision(&self.pinned_base)
            && self.source_branch.as_deref().is_none_or(valid_branch)
            && self.target.as_ref().is_none_or(|target| {
                valid_branch(&target.branch) && valid_revision(&target.revision)
            })
    }
}

fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.starts_with("refs/")
        && !branch.starts_with("agentflow/")
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch.ends_with('.')
        && !branch.ends_with('/')
        && !branch
            .bytes()
            .any(|b| b <= b' ' || b == 127 || b"~^:?*[\\".contains(&b))
        && branch
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

pub(crate) struct Git {
    executable: PathBuf,
    directory: PathBuf,
    deadline: Duration,
}

impl Git {
    pub(crate) async fn archive_to(
        &self,
        commit: &str,
        limit: u64,
        file: std::fs::File,
    ) -> Result<std::fs::File> {
        let mut command = self.command();
        command.args(["archive", "--format=tar", commit, "--"]);
        process::output_to_file(&mut command, self.deadline, limit, file)
            .await
            .map_err(|error| Error::new(ErrorCode::GitFailed, error.reason()))
    }
    pub(crate) fn new(directory: &Path, deadline: Duration) -> Result<Self> {
        let executable = process::executable("git").ok_or_else(|| {
            Error::new(
                ErrorCode::GitUnavailable,
                "Git is not installed on the trusted absolute PATH.",
            )
        })?;
        Ok(Self {
            executable,
            directory: directory.to_owned(),
            deadline,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        for (key, _) in std::env::vars_os().filter(|(key, _)| process::git_environment(key)) {
            command.env_remove(key);
        }
        command
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&self.directory)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.sparseCheckout=false",
                "-c",
                "index.sparse=false",
                "-c",
                "submodule.recurse=false",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
            ]);
        command
    }

    pub(crate) async fn run(&self, args: &[&str], operation: &str) -> Result<Vec<u8>> {
        let mut command = self.command();
        command.args(args);
        self.capture(command, operation).await
    }

    pub(crate) async fn commit_scoped(
        &self,
        paths: &[&str],
        task: &str,
        branch: &str,
        revision: &str,
        record_intent: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<String> {
        if paths
            .iter()
            .any(|path| crate::project_fs::contains_state(Path::new(path)))
        {
            return Err(Error::new(
                ErrorCode::ScopeViolation,
                "Managed project state cannot be staged.",
            ));
        }
        self.require_worker_head(branch, revision).await?;
        let mut add = self.without_filters().await?;
        add.env("GIT_LITERAL_PATHSPECS", "1")
            .args(["add", "-A", "--"])
            .args(paths);
        self.capture(add, "scoped staging").await?;
        let staged = self
            .run(
                &[
                    "diff",
                    "--cached",
                    "--name-only",
                    "--no-renames",
                    "-z",
                    "--",
                ],
                "staged scope verification",
            )
            .await?;
        if staged.is_empty() {
            self.require_worker_head(branch, revision).await?;
            record_intent(revision)?;
            return Ok(revision.into());
        }
        if staged
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .any(|entry| !paths.iter().any(|path| path.as_bytes() == entry))
        {
            return Err(Error::new(
                ErrorCode::ScopeViolation,
                "The index contains changes outside the provider edit set.",
            ));
        }
        self.require_worker_head(branch, revision).await?;
        let tree = self.run(&["write-tree"], "scoped commit tree").await?;
        let tree = process::single_line(&tree)
            .map_err(|_| unsupported("Git returned an invalid staged tree."))?;
        let message = format!("AgentFlow task {task}");
        let commit = self
            .run(
                &[
                    "-c",
                    "user.name=AgentFlow",
                    "-c",
                    "user.email=agentflow@example.invalid",
                    "commit-tree",
                    tree,
                    "-p",
                    revision,
                    "--no-gpg-sign",
                    "-m",
                    &message,
                ],
                "worker commit object",
            )
            .await?;
        let commit = process::single_line(&commit)
            .map_err(|_| unsupported("Git returned an invalid commit object."))?;
        if !valid_revision(commit) {
            return Err(unsupported("Git returned an invalid commit object."));
        }
        record_intent(commit)?;
        self.require_worker_head(branch, revision).await?;
        let current_tree = self
            .run(&["write-tree"], "commit publication tree verification")
            .await?;
        if process::single_line(&current_tree).ok() != Some(tree) {
            return Err(Error::new(
                ErrorCode::ScopeViolation,
                "The worker index changed before publishing its recorded commit.",
            ));
        }
        self.run(
            &[
                "update-ref",
                "-m",
                &message,
                &format!("refs/heads/{branch}"),
                commit,
                revision,
            ],
            "publish recorded worker commit",
        )
        .await?;
        self.require_worker_head(branch, commit).await?;
        Ok(commit.into())
    }

    pub(crate) async fn require_worker_head(&self, branch: &str, revision: &str) -> Result<()> {
        let current = self
            .run(
                &["symbolic-ref", "--quiet", "HEAD"],
                "assigned branch verification",
            )
            .await?;
        if !branch.starts_with("agentflow/")
            || process::single_line(&current).ok() != Some(&format!("refs/heads/{branch}"))
            || self.head().await? != revision
        {
            return Err(Error::new(
                ErrorCode::ScopeViolation,
                "The assigned worker branch or revision changed before commit.",
            ));
        }
        Ok(())
    }

    pub(crate) async fn is_ancestor(&self, ancestor: &str, revision: &str) -> Result<bool> {
        match self
            .run(
                &["merge-base", "--is-ancestor", ancestor, revision],
                "ancestry verification",
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if error.tool_exit_code == Some(1) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn changed_paths(&self, base: &str, revision: &str) -> Result<Vec<String>> {
        let result = self
            .run(
                &[
                    "diff",
                    "--name-only",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "-z",
                    base,
                    revision,
                    "--",
                ],
                "revision path comparison",
            )
            .await?;
        result
            .split(|b| *b == 0)
            .filter(|path| !path.is_empty())
            .map(|path| {
                let path = std::str::from_utf8(path)
                    .map(str::to_owned)
                    .map_err(|_| unsupported("Integration requires UTF-8 changed paths."))?;
                if crate::project_fs::contains_state(Path::new(&path)) {
                    return Err(Error::new(
                        ErrorCode::ScopeViolation,
                        "Integration changes include a managed project state path.",
                    ));
                }
                Ok(path)
            })
            .collect()
    }

    pub(crate) async fn merge_head(&self) -> Result<Option<String>> {
        match self
            .run(
                &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"],
                "merge state",
            )
            .await
        {
            Ok(value) => process::single_line(&value)
                .map(|value| Some(value.to_owned()))
                .map_err(|_| {
                    unsupported("The integration checkout contains an unsupported merge state.")
                }),
            Err(error) if error.tool_exit_code == Some(1) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn has_conflicts(&self) -> Result<bool> {
        Ok(!self
            .run(
                &["ls-files", "--unmerged", "-z"],
                "integration conflict inventory",
            )
            .await?
            .is_empty())
    }

    pub(crate) async fn has_recovery_markers(&self) -> Result<bool> {
        let value = self
            .run(
                &["rev-parse", "--absolute-git-dir"],
                "worktree metadata path",
            )
            .await?;
        let root = process::single_line(&value)
            .map(Path::new)
            .map_err(|_| unsupported("Git did not return a usable worktree metadata path."))?;
        if !root.is_absolute() {
            return Err(unsupported(
                "Git returned a relative worktree metadata path.",
            ));
        }
        for marker in [
            "index.lock",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
            "BISECT_START",
        ] {
            match std::fs::symlink_metadata(root.join(marker)) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(unsupported("Git operation markers could not be inspected.")),
            }
        }
        Ok(false)
    }

    pub(crate) async fn begin_merge(&self, branch: &str, base: &str, input: &str) -> Result<()> {
        self.require_worker_head(branch, base).await?;
        if self.merge_head().await?.is_some() || self.status().await?.has_changes {
            return Err(Error::new(
                ErrorCode::DirtyRepository,
                "The integration checkout has pending changes or a merge in progress.",
            ));
        }
        let names = self
            .run(
                &["config", "--includes", "--null", "--name-only", "--list"],
                "merge configuration inspection",
            )
            .await?;
        if names
            .split(|byte| *byte == 0)
            .any(|key| key.starts_with(b"merge.") && key.ends_with(b".driver"))
        {
            return Err(unsupported(
                "Custom executable merge drivers are unsupported during controlled integration.",
            ));
        }
        let mut command = self.without_filters().await?;
        command.args([
            "-c",
            "user.name=AgentFlow",
            "-c",
            "user.email=agentflow@example.invalid",
            "-c",
            "rerere.enabled=false",
            "-c",
            "merge.renormalize=false",
            "merge",
            "--strategy=ort",
            "--no-ff",
            "--no-commit",
            "--no-edit",
            "--no-autostash",
            "--no-gpg-sign",
            "--no-verify-signatures",
            "--",
            input,
        ]);
        match self.capture(command, "controlled merge").await {
            Ok(_) => Ok(()),
            Err(_)
                if self.merge_head().await?.as_deref() == Some(input)
                    && self.has_conflicts().await? =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn finish_merge(
        &self,
        branch: &str,
        base: &str,
        input: &str,
    ) -> Result<String> {
        self.require_worker_head(branch, base).await?;
        if self.merge_head().await?.as_deref() != Some(input) || self.has_conflicts().await? {
            return Err(Error::new(
                ErrorCode::IntegrationConflict,
                "The recorded merge has unresolved paths or a different merge input.",
            ));
        }
        let mut command = self.without_filters().await?;
        command.args([
            "status",
            "--porcelain=v1",
            "--no-renames",
            "--untracked-files=all",
            "-z",
        ]);
        let status = self
            .capture(command, "integration staged resolution verification")
            .await?;
        if status
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .any(|entry| entry.get(1) != Some(&b' ') || entry.first() == Some(&b'?'))
        {
            return Err(Error::new(
                ErrorCode::IntegrationConflict,
                "The integration checkout contains unstaged or untracked changes. Preserve and stage the intended resolution before continuing.",
            ));
        }
        let mut command = self.without_filters().await?;
        command.args([
            "-c",
            "user.name=AgentFlow",
            "-c",
            "user.email=agentflow@example.invalid",
            "-c",
            "rerere.enabled=false",
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "--message",
            "AgentFlow controlled integration",
        ]);
        self.capture(command, "integration commit").await?;
        self.head().await
    }

    pub(crate) async fn merge_parents_match(
        &self,
        revision: &str,
        base: &str,
        input: &str,
    ) -> Result<bool> {
        let value = self
            .run(
                &["rev-list", "--parents", "-n", "1", revision, "--"],
                "integration parent verification",
            )
            .await?;
        Ok(process::single_line(&value)
            .ok()
            .is_some_and(|line| line.split_ascii_whitespace().eq([revision, base, input])))
    }

    async fn capture(&self, command: Command, operation: &str) -> Result<Vec<u8>> {
        process::capture(command, self.deadline)
            .await
            .map_err(|failure| {
                let mut error = Error::new(
                    if matches!(failure, Failure::Timeout) {
                        ErrorCode::Timeout
                    } else {
                        ErrorCode::GitFailed
                    },
                    format!("Git {operation}: {}", failure.reason()),
                );
                if let Failure::Exit(code) = failure {
                    error.tool_exit_code = code;
                }
                error
            })
    }

    async fn without_filters(&self) -> Result<Command> {
        let names = self
            .run(
                &["config", "--includes", "--null", "--name-only", "--list"],
                "filter configuration inspection",
            )
            .await?;
        let mut command = self.command();
        for key in names.split(|byte| *byte == 0) {
            let Some(key) = key.strip_prefix(b"filter.") else {
                continue;
            };
            let Some(index) = key.iter().rposition(|byte| *byte == b'.') else {
                continue;
            };
            let property = &key[index + 1..];
            if matches!(property, b"clean" | b"smudge" | b"process" | b"required") {
                let key = std::str::from_utf8(key)
                    .map_err(|_| unsupported("Git filter configuration keys must be UTF-8."))?;
                if index == 0 || key.contains('=') {
                    return Err(unsupported("Invalid Git filter configuration."));
                }
                let value = if property == b"required" { "false" } else { "" };
                command.arg("-c").arg(format!("filter.{key}={value}"));
            }
        }
        Ok(command)
    }

    pub(crate) async fn root(&self) -> Result<PathBuf> {
        let output = self
            .run(
                &["rev-parse", "--is-inside-work-tree"],
                "repository detection",
            )
            .await;
        match output {
            Ok(output) if output == b"true\n" => {}
            Ok(_) => {
                return Err(Error::new(
                    ErrorCode::NotRepository,
                    "An existing non-bare Git checkout is required.",
                ));
            }
            Err(error) => {
                return Err(Error::new(
                    if error.tool_exit_code == Some(128) {
                        ErrorCode::NotRepository
                    } else {
                        error.code
                    },
                    "Git could not access a working tree at the selected path.",
                ));
            }
        }
        let output = self
            .run(&["rev-parse", "--show-toplevel"], "worktree root detection")
            .await?;
        canonical_git_path(utf8_path(&output)?)
    }

    pub(crate) async fn common_dir(&self) -> Result<PathBuf> {
        let output = self
            .run(
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                "metadata path detection",
            )
            .await?;
        canonical_git_path(utf8_path(&output)?)
    }

    pub(crate) async fn head(&self) -> Result<String> {
        let output = self
            .run(
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                "HEAD resolution",
            )
            .await;
        match output {
            Ok(output) => {
                let hash = process::single_line(&output)
                    .map_err(|_| unsupported("Git returned an invalid HEAD."))?;
                if !matches!(hash.len(), 40 | 64)
                    || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(unsupported(
                        "Git returned an unsupported commit identifier.",
                    ));
                }
                Ok(hash.to_owned())
            }
            Err(error) if error.tool_exit_code == Some(1) => Err(Error::new(
                ErrorCode::NoCommit,
                "The selected checkout has no committed HEAD.",
            )),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn target(&self, branch: &str) -> Result<Target> {
        if !valid_branch(branch) {
            return Err(Error::new(
                ErrorCode::InvalidArguments,
                "Select a local target branch by its short name.",
            ));
        }
        let reference = format!("refs/heads/{branch}^{{commit}}");
        let result = self
            .run(
                &["rev-parse", "--verify", "--end-of-options", &reference],
                "target branch resolution",
            )
            .await?;
        let revision = process::single_line(&result)
            .map_err(|_| unsupported("Git returned an invalid target revision."))?;
        if !valid_revision(revision) {
            return Err(unsupported("Git returned an invalid target revision."));
        }
        Ok(Target {
            branch: branch.into(),
            revision: revision.into(),
        })
    }

    pub(crate) async fn verify_target(&self, selected: &Target) -> Result<()> {
        if self.target(&selected.branch).await.ok().as_ref() != Some(selected) {
            return Err(Error::new(
                ErrorCode::GateBlocked,
                "The intended target branch moved or is unavailable. Prepare a new integration candidate with an explicitly selected target and revalidate it.",
            ));
        }
        Ok(())
    }

    /// Accept a target that already contains the verified revision, as it does after `integrate apply`.
    pub(crate) async fn verify_target_or_applied(
        &self,
        selected: &Target,
        revision: &str,
    ) -> Result<()> {
        if let Ok(current) = self.target(&selected.branch).await
            && self.is_ancestor(revision, &current.revision).await?
        {
            return Ok(());
        }
        self.verify_target(selected).await
    }

    pub(crate) async fn current_branch(&self) -> Result<Option<String>> {
        match self
            .run(
                &["symbolic-ref", "--quiet", "HEAD"],
                "attached branch verification",
            )
            .await
        {
            Ok(output) => {
                let reference = process::single_line(&output)
                    .map_err(|_| unsupported("Git returned an invalid branch reference."))?;
                Ok(reference.strip_prefix("refs/heads/").map(str::to_owned))
            }
            Err(error) if error.tool_exit_code == Some(1) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn fast_forward(
        &self,
        branch: &str,
        expected: &str,
        revision: &str,
    ) -> Result<()> {
        if !valid_branch(branch) || !valid_revision(expected) || !valid_revision(revision) {
            return Err(Error::new(
                ErrorCode::InvalidArguments,
                "Fast-forward requires a local branch and full source revisions.",
            ));
        }
        if self.current_branch().await?.as_deref() != Some(branch)
            || self.head().await? != expected
            || self.target(branch).await?
                != (Target {
                    branch: branch.into(),
                    revision: expected.into(),
                })
        {
            return Err(Error::new(
                ErrorCode::GateBlocked,
                "The target checkout is not attached to the recorded target branch and revision.",
            ));
        }
        if self.status().await?.has_changes
            || self.merge_head().await?.is_some()
            || self.has_recovery_markers().await?
        {
            return Err(Error::new(
                ErrorCode::DirtyRepository,
                "The target checkout must be clean with no pending Git operation before applying.",
            ));
        }
        if !self.is_ancestor(expected, revision).await? {
            return Err(Error::new(
                ErrorCode::GateBlocked,
                "The verified candidate cannot be fast-forwarded onto the target branch.",
            ));
        }
        let mut command = self.without_filters().await?;
        // Status hides ignored files, and Git would otherwise replace them silently.
        command.args([
            "merge",
            "--ff-only",
            "--no-overwrite-ignore",
            "--no-edit",
            "--no-stat",
            revision,
        ]);
        self.capture(command, "target fast-forward").await?;
        if self.head().await? != revision
            || self.current_branch().await?.as_deref() != Some(branch)
            || self.status().await?.has_changes
        {
            return Err(Error::new(
                ErrorCode::GitFailed,
                "The target fast-forward did not finish cleanly.",
            ));
        }
        Ok(())
    }

    pub(crate) async fn status(&self) -> Result<CheckoutStatus> {
        let mut command = self.without_filters().await?;
        command.args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ]);
        let output = self.capture(command, "status").await?;
        Ok(CheckoutStatus {
            has_changes: !output.is_empty(),
            submodule_contents: Observation::unsupported(
                "Status covers the superproject and submodule revisions only.",
            ),
            external_filters_enabled: false,
        })
    }

    pub(crate) async fn worktrees(&self) -> Result<Vec<Worktree>> {
        let output = self
            .run(
                &["worktree", "list", "--porcelain", "-z"],
                "worktree inventory",
            )
            .await?;
        parse_worktrees(&output)
    }

    pub(crate) async fn materialize(&self, path: &str, commit: &str) -> Result<()> {
        let mut command = self.without_filters().await?;
        command
            .arg(format!("--work-tree={path}"))
            .args(["read-tree", "-m", "-u", commit]);
        self.capture(command, "workspace checkout").await?;
        Ok(())
    }
}

fn canonical_git_path(path: PathBuf) -> Result<PathBuf> {
    path.canonicalize()
        .map_err(|_| unsupported("Git returned an inaccessible repository path."))
}

fn utf8_path(data: &[u8]) -> Result<PathBuf> {
    std::str::from_utf8(data.strip_suffix(b"\n").unwrap_or(data))
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| unsupported("Only Git paths encoded as UTF-8 are supported."))
}

fn unsupported(message: &'static str) -> Error {
    Error::new(ErrorCode::UnsupportedRepository, message)
}

fn parse_worktrees(data: &[u8]) -> Result<Vec<Worktree>> {
    let mut list = Vec::new();
    let mut current: Option<Worktree> = None;
    for field in data.split(|byte| *byte == 0) {
        let field = std::str::from_utf8(field)
            .map_err(|_| unsupported("Only worktree inventory encoded as UTF-8 is supported."))?;
        let (attribute, value) = field.split_once(' ').unwrap_or((field, ""));
        match (attribute, &mut current) {
            ("", Some(_)) => list.extend(current.take()),
            ("", None) => {}
            ("worktree", None) if Path::new(value).is_absolute() => {
                current = Some(Worktree {
                    path: value.into(),
                    ..Worktree::default()
                });
            }
            ("HEAD", Some(worktree)) => worktree.head = Some(value.to_owned()),
            ("branch", Some(worktree)) => worktree.branch = Some(value.to_owned()),
            ("bare", Some(worktree)) => worktree.bare = true,
            ("detached", Some(worktree)) => worktree.detached = true,
            ("locked", Some(worktree)) => worktree.locked = true,
            ("prunable", Some(worktree)) => worktree.prunable = true,
            ("worktree", _) | (_, None) => {
                return Err(unsupported("Git returned an invalid worktree inventory."));
            }
            _ => {} // Future fields in Git's porcelain format.
        }
    }
    if current.is_some() || list.is_empty() {
        return Err(unsupported(
            "Git returned an incomplete worktree inventory.",
        ));
    }
    Ok(list)
}

pub(crate) fn observe<T>(result: Result<T>) -> Observation<T> {
    match result {
        Ok(value) => Observation::available(value),
        Err(error) if error.code == ErrorCode::UnsupportedRepository => {
            Observation::unsupported(error.message)
        }
        Err(error) => Observation::unavailable(error.message),
    }
}

pub async fn discover(directory: &Path, deadline: Duration) -> GitDiscovery {
    let git = match Git::new(directory, deadline) {
        Ok(git) => git,
        Err(error) => {
            return GitDiscovery {
                installation: Observation::unavailable(&error.message),
                repository: Observation::unavailable(error.message),
            };
        }
    };
    let installation = observe(git.run(&["--version"], "version").await.and_then(|data| {
        process::single_line(&data)
            .map(str::to_owned)
            .map_err(|_| unsupported("Git returned an invalid version."))
    }));
    let repository = match git.root().await {
        Ok(root) => match git.common_dir().await {
            Ok(common_dir) => {
                let (head, status, worktrees) =
                    tokio::join!(git.head(), git.status(), git.worktrees());
                Observation::available(RepositoryReport {
                    root,
                    common_dir,
                    head: observe(head),
                    status: observe(status),
                    worktrees: observe(worktrees),
                })
            }
            Err(error) => observe(Err(error)),
        },
        Err(error) => observe(Err(error)),
    };
    GitDiscovery {
        installation,
        repository,
    }
}

#[cfg(test)]
#[path = "../tests/unit/git.rs"]
mod tests;
