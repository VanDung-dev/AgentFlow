use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::{RunReport, registry::Registry, snapshot::sha256},
    project,
    resources::now_ms,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub max_log_kib: u32,
    pub max_artifact_mib: u32,
    pub max_run_mib: u32,
    pub require_logs: bool,
    pub retention_days: u32,
    pub allow_binary: bool,
    pub redact_literals: Vec<String>,
    pub artifacts: Vec<Artifact>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_log_kib: 256,
            max_artifact_mib: 4,
            max_run_mib: 16,
            require_logs: true,
            retention_days: 0,
            allow_binary: false,
            redact_literals: Vec::new(),
            artifacts: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactFormat {
    Text,
    TestReport,
    Binary,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub phase: String,
    pub path: String,
    pub format: ArtifactFormat,
    #[serde(default)]
    pub required: bool,
}

impl Policy {
    pub(crate) fn validate(&self) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        if !(1..=4096).contains(&self.max_log_kib)
            || !(1..=64).contains(&self.max_artifact_mib)
            || !(1..=256).contains(&self.max_run_mib)
            || self.max_artifact_mib > self.max_run_mib
            || self.retention_days > 3650
            || self.artifacts.len() > 32
            || self.redact_literals.len() > 64
            || self
                .redact_literals
                .iter()
                .any(|value| value.is_empty() || value.len() > 4096)
            || self.artifacts.iter().any(|artifact| {
                !matches!(artifact.phase.as_str(), "build" | "test")
                    || artifact.name.is_empty()
                    || artifact.name.len() > 64
                    || !artifact
                        .name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
                    || !names.insert(artifact.name.to_ascii_lowercase())
                    || !artifact_path(&artifact.path)
                    || (artifact.format == ArtifactFormat::Binary && !self.allow_binary)
            })
            || self
                .artifacts
                .iter()
                .filter(|artifact| {
                    artifact.format == ArtifactFormat::TestReport && artifact.phase == "test"
                })
                .count()
                > 1
            || self
                .artifacts
                .iter()
                .filter(|artifact| {
                    artifact.format == ArtifactFormat::TestReport && artifact.phase == "build"
                })
                .count()
                > 1
        {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                "Invalid evidence limits, artifact declaration, or redaction policy.",
            ));
        }
        Ok(())
    }
    pub(crate) fn log_limit(&self) -> u64 {
        u64::from(self.max_log_kib) * 1024
    }
    pub(crate) fn artifact_limit(&self) -> u64 {
        u64::from(self.max_artifact_mib) * 1024 * 1024
    }
    fn run_limit(&self) -> u64 {
        u64::from(self.max_run_mib) * 1024 * 1024
    }
}

fn artifact_path(path: &str) -> bool {
    path.len() <= 240
        && path.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                && !part.eq_ignore_ascii_case(".agentflow")
                && !part.eq_ignore_ascii_case(".git")
                && !part.to_ascii_lowercase().starts_with(".env")
                && !matches!(
                    part.to_ascii_lowercase().as_str(),
                    ".ssh" | ".aws" | "auth.json" | ".netrc" | ".npmrc"
                )
                && !part.to_ascii_lowercase().ends_with(".pem")
                && !part.to_ascii_lowercase().ends_with(".key")
        })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
    pub kind: String,
    pub relative_path: Option<PathBuf>,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub format: String,
    pub status: String,
    pub detail: Option<String>,
    pub required: bool,
    pub pinned: bool,
}

#[derive(Debug, Serialize)]
pub struct RunEvidence {
    pub schema_version: u32,
    pub state_root: PathBuf,
    pub run_id: Uuid,
    pub session_id: String,
    pub worker: String,
    pub revision: String,
    pub state: String,
    pub task: Option<String>,
    pub attempt: Option<u32>,
    pub branch: Option<String>,
    pub policy_digest: Option<String>,
    pub build: Option<Value>,
    pub test: Option<Value>,
    pub test_summaries: Vec<TestSummary>,
    pub manifest: Option<Value>,
    pub files: Vec<Reference>,
    pub orphaned_files: Vec<PathBuf>,
    pub historical_logs: &'static str,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TestSummary {
    pub reference: String,
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
    pub skipped: u64,
    pub errors: u64,
}

pub(crate) struct Store {
    root: PathBuf,
    directory: PathBuf,
    run: Uuid,
    policy: Policy,
    total: u64,
    started_at_ms: u64,
    branch: String,
    task: Option<String>,
    attempt: Option<u32>,
    policy_digest: String,
    session: Uuid,
    worker: String,
    references: Vec<Reference>,
}

pub(crate) struct Reservation<'a> {
    pub run: Uuid,
    pub session: Uuid,
    pub worker: &'a str,
    pub branch: &'a str,
    pub task: Option<&'a str>,
    pub attempt: Option<u32>,
}

impl Store {
    pub(crate) fn reserve(
        registry: &mut Registry,
        config: &Config,
        context: Reservation<'_>,
    ) -> Result<Option<Self>> {
        let Some(project) = &config.project else {
            return Ok(None);
        };
        config.evidence.validate()?;
        let directory = PathBuf::from("sessions")
            .join(context.session.to_string())
            .join("runs")
            .join(context.run.to_string());
        let started_at_ms = now_ms();
        let policy_digest = sha256(
            &serde_json::to_vec(&(&config.execution, &config.evidence, &config.quality))
                .map_err(|_| invalid("Could not digest evidence policy."))?,
        );
        registry
            .connection()
            .execute(
                "INSERT INTO run_contexts VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    context.run.to_string(),
                    context.task,
                    context.attempt,
                    context.branch,
                    policy_digest,
                    timestamp(started_at_ms),
                    utf8(&directory)?
                ],
            )
            .map_err(sql)?;
        create_tree(&project.state_root, &directory)?;
        create_tree(&project.state_root, &directory.join("artifacts"))?;
        Ok(Some(Self {
            root: project.state_root.clone(),
            directory,
            run: context.run,
            policy: config.evidence.clone(),
            total: 0,
            started_at_ms,
            branch: context.branch.into(),
            task: context.task.map(str::to_owned),
            attempt: context.attempt,
            policy_digest,
            session: context.session,
            worker: context.worker.into(),
            references: Vec::new(),
        }))
    }

    pub(crate) fn policy(&self) -> &Policy {
        &self.policy
    }

    pub(crate) fn log(
        &mut self,
        registry: &mut Registry,
        phase: &str,
        output: &crate::process::BoundedOutput,
    ) -> Result<()> {
        let truncated = output.stdout_truncated || output.stderr_truncated || !output.complete;
        let redact_stream = |bytes: &[u8], partial: bool| {
            let end = if partial && !bytes.ends_with(b"\n") {
                bytes
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |index| index + 1)
            } else {
                bytes.len()
            };
            let mut text = redact(&self.policy, &bytes[..end]);
            if end != bytes.len() {
                text.push_str("[partial line omitted]\n");
            }
            text
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"[stdout]\n");
        bytes.extend_from_slice(
            redact_stream(&output.stdout, output.stdout_truncated || !output.complete).as_bytes(),
        );
        bytes.extend_from_slice(b"\n[stderr]\n");
        bytes.extend_from_slice(
            redact_stream(&output.stderr, output.stderr_truncated || !output.complete).as_bytes(),
        );
        self.publish(
            registry,
            Publication {
                kind: format!("{phase}_log"),
                name: PathBuf::from(format!("{phase}.log")),
                format: "text/plain",
                bytes,
                required: self.policy.require_logs,
                truncated,
                detail: if !output.complete {
                    Some("Attached output was interrupted before EOF.")
                } else {
                    truncated.then_some("Capture reached its configured byte limit.")
                },
            },
        )
    }

    pub(crate) fn artifact(
        &mut self,
        registry: &mut Registry,
        artifact: &Artifact,
        bytes: Vec<u8>,
    ) -> Result<bool> {
        let mut recognized = true;
        let (bytes, format, name) = match artifact.format {
            ArtifactFormat::Text => (
                redact(&self.policy, &bytes).into_bytes(),
                "text/plain",
                PathBuf::from("artifacts").join(&artifact.name),
            ),
            ArtifactFormat::Binary => (
                bytes,
                "application/octet-stream",
                PathBuf::from("artifacts").join(&artifact.name),
            ),
            ArtifactFormat::TestReport => {
                let parsed = serde_json::from_slice::<TestReport>(&bytes)
                    .ok()
                    .filter(|report| {
                        !report.tests.iter().any(|case| {
                            case.name.is_empty()
                                || !matches!(
                                    case.status.as_str(),
                                    "passed" | "failed" | "skipped" | "error"
                                )
                        })
                    });
                if let Some(mut report) = parsed {
                    for case in &mut report.tests {
                        case.name = redact(&self.policy, case.name.as_bytes());
                        if let Some(message) = &mut case.message {
                            *message = redact(&self.policy, message.as_bytes());
                        }
                    }
                    let summary = json!({"total":report.tests.len(),"passed":report.tests.iter().filter(|case|case.status=="passed").count(),"failed":report.tests.iter().filter(|case|case.status=="failed").count(),"skipped":report.tests.iter().filter(|case|case.status=="skipped").count(),"errors":report.tests.iter().filter(|case|case.status=="error").count(),"tests":report.tests});
                    (
                        serde_json::to_vec_pretty(&summary)
                            .map_err(|_| invalid("Could not encode structured test evidence."))?,
                        "application/json",
                        PathBuf::from(if artifact.phase == "test" {
                            "test-report.json"
                        } else {
                            "build-test-report.json"
                        }),
                    )
                } else {
                    recognized = false;
                    (
                        redact(&self.policy, &bytes).into_bytes(),
                        "text/plain",
                        PathBuf::from("artifacts").join(&artifact.name),
                    )
                }
            }
        };
        if bytes.len() as u64 > self.policy.artifact_limit() {
            return Err(invalid(
                "Sanitized artifact exceeds the configured file bound.",
            ));
        }
        self.publish(
            registry,
            Publication {
                kind: format!("artifact:{}", artifact.name),
                name,
                format,
                bytes,
                required: artifact.required,
                truncated: false,
                detail: (!recognized).then_some(
                    "Structured test summary unavailable for the supplied report format.",
                ),
            },
        )?;
        Ok(recognized)
    }

    pub(crate) fn unavailable(
        &mut self,
        registry: &mut Registry,
        kind: String,
        format: &str,
        required: bool,
        detail: &str,
    ) -> Result<()> {
        let reference = Reference {
            kind,
            relative_path: None,
            sha256: None,
            size: None,
            format: format.into(),
            status: "unavailable".into(),
            detail: Some(detail.into()),
            required,
            pinned: false,
        };
        record(registry, self.run, &reference)?;
        self.references.push(reference);
        Ok(())
    }

    pub(crate) fn manifest(&mut self, registry: &mut Registry, report: &RunReport) -> Result<()> {
        let bytes=serde_json::to_vec_pretty(&json!({"schema_version":1,"session_id":self.session,"worker":self.worker,"branch":self.branch,"task":self.task,"attempt":self.attempt,"started_at_ms":self.started_at_ms,"finished_at_ms":now_ms(),"policy_sha256":self.policy_digest,"run":report,"files":self.references})).map_err(|_|invalid("Could not encode run manifest."))?;
        self.publish(
            registry,
            Publication {
                kind: "manifest".into(),
                name: "manifest.json".into(),
                format: "application/json",
                bytes,
                required: true,
                truncated: false,
                detail: None,
            },
        )
    }

    pub(crate) fn manifest_path(&self) -> PathBuf {
        self.directory.join("manifest.json")
    }
    pub(crate) fn files(&self) -> Vec<Reference> {
        self.references.clone()
    }

    fn publish(&mut self, registry: &mut Registry, file: Publication<'_>) -> Result<()> {
        let size = file.bytes.len() as u64;
        if self.total.saturating_add(size) > self.policy.run_limit() {
            return Err(invalid(
                "Evidence exceeds the configured per-run byte limit.",
            ));
        }
        let relative = self.directory.join(file.name);
        let digest = sha256(&file.bytes);
        atomic_file(&self.root, &relative, &file.bytes, false)?;
        let reference = Reference {
            kind: file.kind,
            relative_path: Some(relative),
            sha256: Some(digest),
            size: Some(size),
            format: file.format.into(),
            status: if file.truncated {
                "truncated"
            } else {
                "available"
            }
            .into(),
            detail: file.detail.map(str::to_owned),
            required: file.required,
            pinned: false,
        };
        record(registry, self.run, &reference)?;
        self.total += size;
        self.references.push(reference);
        Ok(())
    }
}

struct Publication<'a> {
    kind: String,
    name: PathBuf,
    format: &'a str,
    bytes: Vec<u8>,
    required: bool,
    truncated: bool,
    detail: Option<&'a str>,
}

#[derive(Deserialize)]
struct TestReport {
    tests: Vec<TestCase>,
}
#[derive(Deserialize, Serialize)]
struct TestCase {
    name: String,
    status: String,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    message: Option<String>,
}

fn redact(policy: &Policy, bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut private = false;
    text.split_inclusive('\n')
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.contains("-----begin") && lower.contains("private key") {
                private = true;
            }
            let sensitive = private
                || [
                    "password",
                    "passwd",
                    "authorization",
                    "bearer ",
                    "secret",
                    "api_key",
                    "api-key",
                    "apikey",
                    "access_token",
                    "auth_token",
                    "token=",
                    "token:",
                    "token\"",
                ]
                .iter()
                .any(|value| lower.contains(value))
                || policy
                    .redact_literals
                    .iter()
                    .any(|value| line.contains(value));
            if lower.contains("-----end") && lower.contains("private key") {
                private = false;
            }
            if sensitive {
                "[redacted]\n".to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect()
}

fn record(registry: &mut Registry, run: Uuid, reference: &Reference) -> Result<()> {
    let tx = registry.connection().transaction().map_err(sql)?;
    tx.execute("INSERT INTO evidence_files(run,kind,relative_path,sha256,size,format,status,detail,required,pinned) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![run.to_string(),reference.kind,reference.relative_path.as_ref().map(|path|utf8(path)).transpose()?,reference.sha256,reference.size.map(timestamp),reference.format,reference.status,reference.detail,reference.required,reference.pinned]).map_err(sql)?;
    crate::execution::journal::emit_run(
        &tx,
        &run.to_string(),
        crate::execution::journal::Kind::EvidenceAvailability,
        if reference.status == "unavailable" {
            crate::execution::journal::Severity::Warning
        } else {
            crate::execution::journal::Severity::Info
        },
        (reference.status == "unavailable").then_some("evidence_unavailable"),
        serde_json::to_value(reference).map_err(|_| invalid("Could not encode evidence event."))?,
    )?;
    tx.commit().map_err(sql)
}

pub(crate) fn create_tree(root: &Path, relative: &Path) -> Result<()> {
    if !relative
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(invalid("Invalid project evidence path."));
    }
    let mut current = root.to_owned();
    for part in relative {
        current.push(part);
        project::private_directory(&current, true)?;
    }
    Ok(())
}

pub(crate) fn atomic_file(root: &Path, relative: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let parent = relative
        .parent()
        .ok_or_else(|| invalid("Missing evidence parent directory."))?;
    create_tree(root, parent)?;
    if !relative
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(invalid("Invalid evidence path."));
    }
    let directory = root.join(parent);
    let destination = root.join(relative);
    if replace && fs::symlink_metadata(&destination).is_ok() {
        verify_private(&destination)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(&directory).map_err(io)?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .map_err(io)?;
    if replace {
        file.persist(destination)
            .map_err(|_| invalid("Could not publish derived report."))?;
    } else {
        file.persist_noclobber(destination).map_err(|_| {
            invalid("Evidence destination already exists or could not be published.")
        })?;
    }
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(io)
}

fn verify_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io)?;
    // SAFETY: geteuid takes no input and returns effective user ID.
    if !file.metadata().is_ok_and(|meta| {
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
    }) {
        return Err(invalid("Evidence is not a private regular file."));
    }
    Ok(file)
}

fn verify_file(root: &Path, reference: &Reference) -> Result<Vec<u8>> {
    let relative = reference
        .relative_path
        .as_ref()
        .ok_or_else(|| invalid("Evidence file is unavailable."))?;
    if relative.is_absolute()
        || !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(invalid("Unsafe evidence reference."));
    }
    let path = root.join(relative);
    if path.canonicalize().ok().as_deref() != Some(&path) {
        return Err(invalid("Evidence file is missing or redirected."));
    }
    let size = reference
        .size
        .ok_or_else(|| invalid("Evidence size is unavailable."))?;
    if size > 256 * 1024 * 1024 {
        return Err(invalid(
            "Evidence reference exceeds the maximum supported size.",
        ));
    }
    let mut bytes = Vec::new();
    verify_private(&path)?
        .take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 != size || reference.sha256.as_ref() != Some(&sha256(&bytes)) {
        return Err(invalid(
            "Evidence digest or size does not match its registry record.",
        ));
    }
    Ok(bytes)
}

pub fn show(config: &Config, run: Uuid) -> Result<RunEvidence> {
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    inspect(&mut registry, config, run)
}

pub(crate) fn save_plan(project: &project::Project, session: Uuid, bytes: &[u8]) -> Result<()> {
    let mut registry = Registry::open(Some(&project.state_root), false)?;
    let relative = PathBuf::from("sessions")
        .join(session.to_string())
        .join("plan.toml");
    if let Some((path, digest, size)) = registry
        .connection()
        .query_row(
            "SELECT relative_path,sha256,size FROM session_plans WHERE session=?1",
            [session.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?
    {
        if Path::new(&path) != relative {
            return Err(invalid(
                "Plan reference is outside its registered session directory.",
            ));
        }
        let reference = Reference {
            kind: "plan".into(),
            relative_path: Some(path.into()),
            sha256: Some(digest),
            size: Some(u64::from(size)),
            format: "application/toml".into(),
            status: "available".into(),
            detail: None,
            required: true,
            pinned: true,
        };
        verify_file(&project.state_root, &reference)?;
        return Ok(());
    }
    if project.state_root.join(&relative).exists() {
        let mut existing = Vec::new();
        verify_private(&project.state_root.join(&relative))?
            .take(128 * 1024 + 1)
            .read_to_end(&mut existing)
            .map_err(io)?;
        if existing != bytes {
            return Err(invalid(
                "Uncommitted plan snapshot differs from the bound input.",
            ));
        }
    } else {
        atomic_file(&project.state_root, &relative, bytes, false)?;
    }
    registry
        .connection()
        .execute(
            "INSERT INTO session_plans VALUES(?1,?2,?3,?4)",
            params![
                session.to_string(),
                utf8(&relative)?,
                sha256(bytes),
                timestamp(bytes.len() as u64)
            ],
        )
        .map_err(sql)?;
    Ok(())
}

pub(crate) fn required_verified(config: &Config, run: Uuid) -> Result<bool> {
    if config.project.is_none() {
        return Ok(true);
    }
    let report = show(config, run)?;
    let Some(manifest) = &report.manifest else {
        return Ok(false);
    };
    let Some(expected) = manifest
        .get("files")
        .and_then(|value| serde_json::from_value::<Vec<Reference>>(value.clone()).ok())
    else {
        return Ok(false);
    };
    Ok(report
        .files
        .iter()
        .filter(|reference| reference.required)
        .all(|reference| matches!(reference.status.as_str(), "available" | "truncated"))
        && expected
            .iter()
            .filter(|reference| reference.required)
            .all(|expected| {
                report.files.iter().any(|actual| {
                    actual.kind == expected.kind
                        && actual.relative_path == expected.relative_path
                        && actual.sha256 == expected.sha256
                        && actual.size == expected.size
                        && matches!(actual.status.as_str(), "available" | "truncated")
                })
            }))
}

#[derive(Serialize)]
pub struct TaskReport {
    pub session_id: Uuid,
    pub goal_id: Option<String>,
    pub provenance: Option<crate::git::Provenance>,
    pub task: crate::orchestration::TaskStatus,
    pub branch: Option<String>,
    pub acceptance: Option<Vec<String>>,
    pub runs: Vec<Uuid>,
    pub changed_paths: Option<Vec<String>>,
    pub changes_patch: Option<PathBuf>,
    pub patch_sha256: Option<String>,
    pub patch_redacted: bool,
    pub changes_unavailable: Option<String>,
}

#[derive(Serialize)]
pub struct SessionReport {
    pub schema_version: u32,
    pub state_root: PathBuf,
    pub session_id: Uuid,
    pub goal_id: Option<String>,
    pub provenance: Option<crate::git::Provenance>,
    pub plan_digest: Option<String>,
    pub provider: Option<String>,
    pub provider_config_digest: Option<String>,
    pub manifest: PathBuf,
    pub plan_available: bool,
    pub tasks: Vec<TaskReport>,
    pub runs: Vec<RunEvidence>,
    pub markdown: String,
    pub report_json: Option<PathBuf>,
    pub report_markdown: Option<PathBuf>,
}

pub async fn session_report(config: &Config, session: Uuid) -> Result<SessionReport> {
    use std::fmt::Write as _;
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let root = crate::execution::registry::state_path(config.execution.state_dir.as_deref())?;
    let id = session.to_string();
    let (manifest, binding, plan) = {
        let db = registry.connection();
        let manifest=db.query_row("SELECT manifest FROM orchestration_sessions WHERE id=?1 UNION SELECT manifest FROM sessions WHERE id=?1 AND manifest IS NOT NULL UNION SELECT manifest FROM quality_sessions WHERE session=?1 LIMIT 1",[&id],|row|row.get::<_,String>(0)).optional().map_err(sql)?.map(PathBuf::from).or_else(||config.project.as_ref().map(|project|project.worktree_root().join(format!("session-{}",session.simple())).join("session.json"))).ok_or_else(||invalid("Session manifest is unavailable."))?;
        let binding = db
            .query_row(
                "SELECT s.plan_digest,s.provider,s.provider_config_digest,g.goal FROM orchestration_sessions s LEFT JOIN goal_sessions g ON g.session=s.id WHERE s.id=?1",
                [&id],
                |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,row.get::<_,Option<String>>(3)?)),
            )
            .optional()
            .map_err(sql)?;
        let plan = db
            .query_row(
                "SELECT relative_path,sha256,size FROM session_plans WHERE session=?1",
                [&id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u32>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(sql)?;
        (manifest, binding, plan)
    };
    let ownership = crate::execution::snapshot::read_session(&manifest)?;
    project::validate_session(config, &ownership)?;
    if ownership.session_id != session {
        return Err(invalid(
            "Session report manifest does not match its registry identity.",
        ));
    }
    let plan = plan.and_then(|(path, digest, size)| {
        if Path::new(&path) != PathBuf::from("sessions").join(&id).join("plan.toml") {
            return None;
        }
        let reference = Reference {
            kind: "plan".into(),
            relative_path: Some(path.into()),
            sha256: Some(digest),
            size: Some(u64::from(size)),
            format: "application/toml".into(),
            status: "available".into(),
            detail: None,
            required: true,
            pinned: true,
        };
        verify_file(&root, &reference)
            .ok()
            .and_then(|bytes| toml::from_str::<toml::Value>(std::str::from_utf8(&bytes).ok()?).ok())
    });
    let ids = {
        let mut stmt=registry.connection().prepare("SELECT id FROM runs WHERE session=?1 OR session IN (SELECT id FROM integration_candidates WHERE session=?1) ORDER BY started_at,id").map_err(sql)?;
        stmt.query_map([&id], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)?
    };
    let runs = ids
        .into_iter()
        .map(|id| {
            inspect(
                &mut registry,
                config,
                Uuid::parse_str(&id).map_err(|_| invalid("Invalid run ID."))?,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let mut tasks = Vec::new();
    let mut patches = Vec::new();
    let goal_id = binding.as_ref().and_then(|binding| binding.3.clone());
    if binding.is_some() {
        for task in crate::orchestration::status(config, session)?.tasks {
            let branch = ownership
                .worktrees
                .iter()
                .find(|worker| worker.worker_id == task.worker)
                .map(|worker| worker.branch.clone());
            let acceptance = plan
                .as_ref()
                .and_then(|plan| {
                    plan.get("tasks")?
                        .as_array()?
                        .iter()
                        .find(|entry| {
                            entry.get("id").and_then(toml::Value::as_str) == Some(&task.id)
                        })?
                        .get("acceptance")?
                        .as_array()
                })
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                });
            let task_runs = runs
                .iter()
                .filter(|run| {
                    run.task.as_ref() == Some(&task.id)
                        || task.validation_run.as_deref() == Some(&run.run_id.to_string())
                })
                .map(|run| run.run_id)
                .collect();
            let mut task_report = TaskReport {
                session_id: session,
                goal_id: goal_id.clone(),
                provenance: ownership.provenance.clone(),
                task,
                branch,
                acceptance,
                runs: task_runs,
                changed_paths: None,
                changes_patch: None,
                patch_sha256: None,
                patch_redacted: false,
                changes_unavailable: None,
            };
            if let (Some(base), Some(revision)) = (
                &task_report.task.source_commit,
                &task_report.task.result_commit,
            ) {
                let valid = |id: &str| {
                    matches!(id.len(), 40 | 64)
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                };
                if valid(base) && valid(revision) {
                    let git = crate::git::Git::new(&ownership.repository, config.git_timeout())?;
                    match git.changed_paths(base, revision).await {
                        Ok(paths) => {
                            task_report.changed_paths = Some(paths);
                            if config.project.is_some() && safe_task_id(&task_report.task.id) {
                                match git
                                    .run(
                                        &[
                                            "diff",
                                            "--no-ext-diff",
                                            "--no-textconv",
                                            "--binary",
                                            base,
                                            revision,
                                            "--",
                                        ],
                                        "task change report",
                                    )
                                    .await
                                {
                                    Ok(raw) => {
                                        let text = redact(&config.evidence, &raw).into_bytes();
                                        let relative = PathBuf::from("sessions")
                                            .join(&id)
                                            .join("tasks")
                                            .join(&task_report.task.id)
                                            .join("changes.patch");
                                        task_report.patch_redacted = text != raw;
                                        task_report.patch_sha256 = Some(sha256(&text));
                                        task_report.changes_patch = Some(relative.clone());
                                        patches.push((relative, text));
                                    }
                                    Err(error) => {
                                        task_report.changes_unavailable = Some(error.message)
                                    }
                                }
                            }
                        }
                        Err(error) => task_report.changes_unavailable = Some(error.message),
                    }
                } else {
                    task_report.changes_unavailable = Some("Task revisions are invalid.".into());
                }
            } else {
                task_report.changes_unavailable = Some("Task has no committed result yet.".into());
            }
            tasks.push(task_report);
        }
    }
    let mut markdown = format!(
        "# Session {session}\n\nProject state `{}`\n\nManifest `{}`\n\n",
        root.display(),
        ownership.manifest.display()
    );
    if let Some(goal) = &goal_id {
        writeln!(markdown, "Goal `{goal}`\n").expect("string write");
    }
    if let Some(origin) = &ownership.provenance {
        writeln!(
            markdown,
            "Source branch `{}` at `{}`. Target {}.\n",
            origin.source_branch.as_deref().unwrap_or("detached HEAD"),
            origin.pinned_base,
            origin.target.as_ref().map_or_else(
                || "unset".into(),
                |target| format!("`{}` at `{}`", target.branch, target.revision)
            )
        )
        .expect("string write");
    }
    for task in &tasks {
        writeln!(markdown,"## {}\n\nState {:?}. Attempts {}. Validation attempts {}.\n\nBranch `{}`. Commit `{}`.\n\n{}\n",task.task.id,task.task.state,task.task.attempts,task.task.validation_attempts,task.branch.as_deref().unwrap_or("unavailable"),task.task.result_commit.as_deref().unwrap_or("unavailable"),task.task.detail.as_deref().unwrap_or("")).expect("string write");
        if let Some(acceptance) = &task.acceptance {
            for item in acceptance {
                writeln!(markdown, "- Acceptance: {item}").expect("string write");
            }
        }
        if let Some(paths) = &task.changed_paths {
            for path in paths {
                writeln!(markdown, "- Changed `{path}`").expect("string write");
            }
        }
        if let Some(path) = &task.changes_patch {
            writeln!(
                markdown,
                "- Patch `{}`{}",
                path.display(),
                if task.patch_redacted {
                    " (redacted for reporting)"
                } else {
                    ""
                }
            )
            .expect("string write");
        }
    }
    for run in &runs {
        writeln!(
            markdown,
            "\n## Run {}\n\nWorker `{}`. Revision `{}`. State {}.\n",
            run.run_id, run.worker, run.revision, run.state
        )
        .expect("string write");
        for (phase, evidence) in [("Build", &run.build), ("Test", &run.test)] {
            writeln!(
                markdown,
                "- {phase}: {} (exit {})",
                evidence
                    .as_ref()
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("unavailable"),
                evidence
                    .as_ref()
                    .and_then(|value| value.get("exit_code"))
                    .and_then(Value::as_i64)
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unavailable".into())
            )
            .expect("string write");
        }
        for reference in &run.files {
            writeln!(
                markdown,
                "- {}: {} {}",
                reference.kind,
                reference.status,
                reference
                    .relative_path
                    .as_ref()
                    .map(|path| format!("`{}`", path.display()))
                    .unwrap_or_default()
            )
            .expect("string write");
        }
        for summary in &run.test_summaries {
            writeln!(
                markdown,
                "- Test cases in {}: {} total, {} passed, {} failed, {} skipped, {} errors",
                summary.reference,
                summary.total,
                summary.passed,
                summary.failed,
                summary.skipped,
                summary.errors
            )
            .expect("string write");
        }
    }
    let directory = PathBuf::from("sessions").join(&id);
    let mut report = SessionReport {
        schema_version: 1,
        state_root: root,
        session_id: session,
        goal_id,
        provenance: ownership.provenance,
        plan_digest: binding.as_ref().map(|binding| binding.0.clone()),
        provider: binding.as_ref().map(|binding| binding.1.clone()),
        provider_config_digest: binding.and_then(|binding| binding.2),
        manifest: ownership.manifest,
        plan_available: plan.is_some(),
        tasks,
        runs,
        markdown,
        report_json: None,
        report_markdown: None,
    };
    if config.project.is_some() {
        report.report_json = Some(directory.join("report.json"));
        report.report_markdown = Some(directory.join("report.md"));
        for (path, bytes) in patches {
            atomic_file(&report.state_root, &path, &bytes, true)?;
        }
        for task in &report.tasks {
            if !safe_task_id(&task.task.id) {
                return Err(invalid("Invalid task identity for report publication."));
            }
            atomic_file(
                &report.state_root,
                &directory
                    .join("tasks")
                    .join(&task.task.id)
                    .join("result.json"),
                &serde_json::to_vec_pretty(task)
                    .map_err(|_| invalid("Could not encode task report."))?,
                true,
            )?;
            for run in report
                .runs
                .iter()
                .filter(|run| task.runs.contains(&run.run_id))
            {
                atomic_file(
                    &report.state_root,
                    &directory
                        .join("tasks")
                        .join(&task.task.id)
                        .join("attempts")
                        .join(run.run_id.to_string())
                        .join("result.json"),
                    &serde_json::to_vec_pretty(run)
                        .map_err(|_| invalid("Could not encode validation attempt report."))?,
                    true,
                )?;
            }
        }
        atomic_file(
            &report.state_root,
            report.report_json.as_deref().expect("report path"),
            &serde_json::to_vec_pretty(&report)
                .map_err(|_| invalid("Could not encode session report."))?,
            true,
        )?;
        atomic_file(
            &report.state_root,
            report.report_markdown.as_deref().expect("report path"),
            report.markdown.as_bytes(),
            true,
        )?;
    }
    Ok(report)
}

fn safe_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn inspect(registry: &mut Registry, config: &Config, run: Uuid) -> Result<RunEvidence> {
    let root = crate::execution::registry::state_path(config.execution.state_dir.as_deref())?;
    let db = registry.connection();
    let id = run.to_string();
    let (session, worker, revision, state) = db
        .query_row(
            "SELECT session,worker,revision,state FROM runs WHERE id=?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| invalid("Run is not registered in the selected project."))?;
    let context = db
        .query_row(
            "SELECT task,attempt,branch,policy_digest,directory FROM run_contexts WHERE run=?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<u32>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let phase = |phase: &str| -> Result<Option<Value>> {
        let result: Option<String> = db
            .query_row(
                "SELECT result FROM evidence WHERE run=?1 AND phase=?2",
                params![id, phase],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        result
            .map(|value| {
                serde_json::from_str(&value)
                    .map_err(|_| invalid("Invalid recorded validation evidence."))
            })
            .transpose()
    };
    let build = phase("build")?;
    let test = phase("test")?;
    let mut files = references(db, run)?;
    let mut manifest = None;
    let mut test_summaries = Vec::new();
    for reference in &mut files {
        if matches!(reference.status.as_str(), "available" | "truncated") {
            if !run_reference(&session, run, reference) {
                reference.status = "unavailable".into();
                reference.detail =
                    Some("Evidence path is outside its recorded run directory.".into());
                continue;
            }
            match verify_file(&root, reference) {
                Ok(bytes) if reference.kind == "manifest" => {
                    manifest = serde_json::from_slice(&bytes).ok();
                    if !manifest.as_ref().is_some_and(|value: &Value| {
                        value["session_id"].as_str() == Some(&session)
                            && value["run"]["run_id"].as_str() == Some(&run.to_string())
                            && value["run"]["source_commit"].as_str() == Some(&revision)
                    }) {
                        manifest = None;
                        reference.status = "unavailable".into();
                        reference.detail = Some("Invalid published manifest.".into());
                    }
                }
                Ok(bytes)
                    if reference
                        .relative_path
                        .as_ref()
                        .and_then(|path| path.file_name())
                        .is_some_and(|name| {
                            name == "test-report.json" || name == "build-test-report.json"
                        }) =>
                {
                    if let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) {
                        value["reference"] = Value::String(reference.kind.clone());
                        if let Ok(summary) = serde_json::from_value::<TestSummary>(value) {
                            test_summaries.push(summary);
                        } else {
                            reference.status = "unavailable".into();
                            reference.detail = Some("Invalid structured test summary.".into());
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    reference.status = "unavailable".into();
                    reference.detail = Some(error.message);
                }
            }
        }
    }
    let mut orphaned_files = Vec::new();
    if let Some((_, _, _, _, directory)) = &context {
        let directory = PathBuf::from(directory);
        if directory
            == PathBuf::from("sessions")
                .join(&session)
                .join("runs")
                .join(id)
        {
            for parent in [&directory, &directory.join("artifacts")] {
                let absolute = root.join(parent);
                if absolute.canonicalize().ok().as_ref() == Some(&absolute)
                    && let Ok(entries) = fs::read_dir(absolute)
                {
                    for entry in entries.flatten() {
                        let relative = parent.join(entry.file_name());
                        if entry.file_type().is_ok_and(|kind| !kind.is_dir())
                            && !files.iter().any(|reference| {
                                reference.relative_path.as_ref() == Some(&relative)
                            })
                        {
                            orphaned_files.push(relative);
                        }
                    }
                }
            }
        }
    }
    let (task, attempt, branch, policy_digest) = context.as_ref().map_or(
        (None, None, None, None),
        |(task, attempt, branch, digest, _)| {
            (
                task.clone(),
                *attempt,
                Some(branch.clone()),
                Some(digest.clone()),
            )
        },
    );
    Ok(RunEvidence {
        schema_version: 1,
        state_root: root,
        run_id: run,
        session_id: session,
        worker,
        revision,
        state,
        task,
        attempt,
        branch,
        policy_digest,
        build,
        test,
        test_summaries,
        manifest,
        files,
        orphaned_files,
        historical_logs: if context.is_some() {
            "see_evidence_references"
        } else {
            "unavailable_legacy_or_not_captured"
        },
    })
}

fn references(db: &rusqlite::Connection, run: Uuid) -> Result<Vec<Reference>> {
    let mut stmt=db.prepare("SELECT kind,relative_path,sha256,size,format,status,detail,required,pinned FROM evidence_files WHERE run=?1 ORDER BY kind").map_err(sql)?;
    let rows = stmt
        .query_map([run.to_string()], |row| {
            Ok(Reference {
                kind: row.get(0)?,
                relative_path: row.get::<_, Option<String>>(1)?.map(PathBuf::from),
                sha256: row.get(2)?,
                size: row
                    .get::<_, Option<i64>>(3)?
                    .and_then(|size| u64::try_from(size).ok()),
                format: row.get(4)?,
                status: row.get(5)?,
                detail: row.get(6)?,
                required: row.get(7)?,
                pinned: row.get(8)?,
            })
        })
        .map_err(sql)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(sql)
}

pub(crate) fn reconcile(registry: &mut Registry, apply: bool) -> Result<Vec<String>> {
    let mut query=registry.connection().prepare("SELECT c.run FROM run_contexts c JOIN runs r ON r.id=c.run WHERE r.state!='running' AND NOT EXISTS(SELECT 1 FROM evidence_files e WHERE e.run=c.run AND e.kind='manifest')").map_err(sql)?;
    let ids = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)?;
    drop(query);
    if apply {
        for id in &ids {
            let run = Uuid::parse_str(id).map_err(|_| invalid("Invalid run ID."))?;
            let _lease = match registry.lease(run) {
                Ok(lease) => lease,
                Err(error) if error.code == ErrorCode::Busy => continue,
                Err(error) => return Err(error),
            };
            record(
                registry,
                run,
                &Reference {
                    kind: "manifest".into(),
                    relative_path: None,
                    sha256: None,
                    size: None,
                    format: "application/json".into(),
                    status: "unavailable".into(),
                    detail: Some(
                        "Run ended before manifest publication; uncommitted files are preserved."
                            .into(),
                    ),
                    required: true,
                    pinned: false,
                },
            )?;
        }
    }
    Ok(ids)
}

pub fn pin(config: &Config, run: Uuid) -> Result<usize> {
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let _lease = registry.lease(run)?;
    let tx = registry.connection().transaction().map_err(sql)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1)",
            [run.to_string()],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !exists {
        return Err(invalid("Run is not registered in the selected project."));
    }
    let count=tx.execute("UPDATE evidence_files SET pinned=1 WHERE run=?1 AND status IN ('available','truncated')",[run.to_string()]).map_err(sql)?;
    crate::execution::journal::emit_run(
        &tx,
        &run.to_string(),
        crate::execution::journal::Kind::EvidencePinned,
        crate::execution::journal::Severity::Info,
        None,
        json!({"pinned":count}),
    )?;
    tx.commit().map_err(sql)?;
    Ok(count)
}

#[derive(Serialize)]
pub struct Retention {
    pub applied: bool,
    pub files: Vec<Reference>,
}

pub fn gc(config: &Config, apply: bool) -> Result<Retention> {
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let root = crate::execution::registry::state_path(config.execution.state_dir.as_deref())?;
    let mut eligible = Vec::new();
    let age = i64::from(config.evidence.retention_days) * 86400;
    let mut stmt=registry.connection().prepare("SELECT f.run,f.kind,r.session FROM evidence_files f JOIN runs r ON r.id=f.run WHERE f.status='purging' OR (?1>0 AND r.state='finished' AND f.created_at<=unixepoch()-?1 AND f.required=0 AND f.pinned=0 AND f.status IN ('available','truncated') AND NOT EXISTS(SELECT 1 FROM orchestration_tasks t WHERE t.validation_run=r.id) AND NOT EXISTS(SELECT 1 FROM quality_assessments q WHERE instr(coalesce(q.gates,''),r.id)>0)) ORDER BY f.run,f.kind").map_err(sql)?;
    let ids = stmt
        .query_map([age], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)?;
    drop(stmt);
    for (id, kind, session) in ids {
        let run = Uuid::parse_str(&id).map_err(|_| invalid("Invalid run ID."))?;
        let _lease = registry.lease(run)?;
        let Some(mut reference) = references(registry.connection(), run)?
            .into_iter()
            .find(|reference| reference.kind == kind)
        else {
            continue;
        };
        if reference.required
            || reference.pinned
            || !matches!(
                reference.status.as_str(),
                "available" | "truncated" | "purging"
            )
            || !run_reference(&session, run, &reference)
        {
            continue;
        }
        let path = root.join(reference.relative_path.as_ref().expect("validated path"));
        let missing = matches!(fs::symlink_metadata(&path),Err(error) if error.kind()==std::io::ErrorKind::NotFound);
        let protected:bool=registry.connection().query_row("SELECT EXISTS(SELECT 1 FROM orchestration_tasks WHERE validation_run=?1) OR EXISTS(SELECT 1 FROM quality_assessments WHERE instr(coalesce(gates,''),?1)>0)",[&id],|row|row.get(0)).map_err(sql)?;
        if protected && !missing {
            continue;
        }
        if !(reference.status == "purging" && missing) && verify_file(&root, &reference).is_err() {
            continue;
        }
        if apply {
            if reference.status != "purging" {
                let tx = registry.connection().transaction().map_err(sql)?;
                let updated=tx.execute("UPDATE evidence_files SET status='purging',detail='Explicit retention cleanup pending' WHERE run=?1 AND kind=?2 AND pinned=0 AND required=0 AND created_at<=unixepoch()-?3 AND NOT EXISTS(SELECT 1 FROM orchestration_tasks WHERE validation_run=?1) AND NOT EXISTS(SELECT 1 FROM quality_assessments WHERE instr(coalesce(gates,''),?1)>0)",params![id,kind,age]).map_err(sql)?;
                if updated != 1 {
                    continue;
                }
                crate::execution::journal::emit_run(
                    &tx,
                    &id,
                    crate::execution::journal::Kind::EvidenceRetentionIntent,
                    crate::execution::journal::Severity::Info,
                    None,
                    serde_json::to_value(&reference)
                        .map_err(|_| invalid("Could not encode retention event."))?,
                )?;
                tx.commit().map_err(sql)?;
            }
            if !missing {
                fs::remove_file(&path).map_err(io)?;
                File::open(path.parent().expect("file parent"))
                    .and_then(|file| file.sync_all())
                    .map_err(io)?;
            }
            reference.status = "purged".into();
            reference.detail = Some("Removed by explicit retention cleanup".into());
            let tx = registry.connection().transaction().map_err(sql)?;
            tx.execute("UPDATE evidence_files SET status='purged',detail=?3 WHERE run=?1 AND kind=?2 AND status='purging'",params![id,kind,reference.detail]).map_err(sql)?;
            crate::execution::journal::emit_run(
                &tx,
                &id,
                crate::execution::journal::Kind::EvidenceRetention,
                crate::execution::journal::Severity::Info,
                None,
                serde_json::to_value(&reference)
                    .map_err(|_| invalid("Could not encode retention event."))?,
            )?;
            tx.commit().map_err(sql)?;
        }
        eligible.push(reference);
    }
    Ok(Retention {
        applied: apply,
        files: eligible,
    })
}

fn run_reference(session: &str, run: Uuid, reference: &Reference) -> bool {
    if Uuid::parse_str(session).is_err() {
        return false;
    }
    let expected = PathBuf::from("sessions")
        .join(session)
        .join("runs")
        .join(run.to_string());
    reference.relative_path.as_ref().is_some_and(|path| {
        path.starts_with(&expected)
            && path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
    })
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("Evidence path must be UTF-8."))
}
fn timestamp(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::Io, message)
}
fn io(_: std::io::Error) -> Error {
    invalid("Could not read or publish private evidence.")
}
fn sql(_: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::Registry,
        "Could not read or record evidence metadata.",
    )
}

#[cfg(test)]
#[path = "../tests/unit/evidence.rs"]
mod tests;
