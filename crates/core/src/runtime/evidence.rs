use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[cfg(test)]
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    foundation::digest::{sha256, valid_revision},
    project,
    resources::now_ms,
    runtime::{database::Registry, run_record::RunReport},
};

pub use crate::config::evidence::{Artifact, ArtifactFormat, Policy};

pub use crate::runtime::run_record::Reference;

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
    pub provider_attempt: Option<u32>,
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

pub(crate) struct CapturePlan {
    pub require_logs: bool,
    pub artifact_limit: u64,
    pub artifacts: Vec<Artifact>,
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
    provider_attempt: Option<u32>,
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
        let provider_attempt = registry.evidence_catalog().reserve(
            crate::runtime::evidence_catalog::ContextInput {
                run: context.run,
                session: context.session,
                task: context.task,
                attempt: context.attempt,
                branch: context.branch,
                policy_digest: &policy_digest,
                started_at_ms,
                directory: &directory,
            },
        )?;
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
            provider_attempt,
            policy_digest,
            session: context.session,
            worker: context.worker.into(),
            references: Vec::new(),
        }))
    }

    pub(crate) fn log_limit(&self) -> u64 {
        self.policy.log_limit()
    }
    pub(crate) fn capture_plan(&self, phase: &str) -> CapturePlan {
        CapturePlan {
            require_logs: self.policy.require_logs,
            artifact_limit: self.policy.artifact_limit(),
            artifacts: self
                .policy
                .artifacts
                .iter()
                .filter(|artifact| artifact.phase == phase)
                .cloned()
                .collect(),
        }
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
        let bytes=serde_json::to_vec_pretty(&json!({"schema_version":1,"session_id":self.session,"worker":self.worker,"branch":self.branch,"task":self.task,"attempt":self.attempt,"provider_attempt":self.provider_attempt,"started_at_ms":self.started_at_ms,"finished_at_ms":now_ms(),"policy_sha256":self.policy_digest,"run":report,"files":self.references})).map_err(|_|invalid("Could not encode run manifest."))?;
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

pub(crate) fn redact(policy: &Policy, bytes: &[u8]) -> String {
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
    registry.evidence_catalog().record(run, reference)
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

pub(crate) fn verify_file(root: &Path, reference: &Reference) -> Result<Vec<u8>> {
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
    if let Some(crate::runtime::evidence_catalog::PlanReference { path, digest, size }) =
        registry.evidence_catalog().plan(session)?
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
    registry.evidence_catalog().register_plan(
        session,
        &relative,
        &sha256(bytes),
        bytes.len() as u64,
    )?;
    Ok(())
}

/// The newest finished run that built and tested exactly this commit with intact evidence,
/// provided no test script still fails on it.
pub fn verified_run(config: &Config, revision: &str) -> Result<Uuid> {
    if !valid_revision(revision) {
        return Err(Error::new(
            ErrorCode::InvalidArguments,
            "Pass the full commit ID, for example from git rev-parse.",
        ));
    }
    let runs = Registry::open(config.execution.state_dir.as_deref(), false)?
        .evidence_catalog()
        .passed_runs(revision)?;
    for run in runs {
        let run = Uuid::parse_str(&run).map_err(|_| invalid("Invalid recorded run ID."))?;
        if required_verified(config, run)? {
            return Ok(run);
        }
    }
    Err(Error::new(
        ErrorCode::GateBlocked,
        format!(
            "No passing run with intact evidence is recorded for commit {revision}, or a test script still fails on it."
        ),
    ))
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

impl RunEvidence {
    /// Read only sanitized, digest-verified output from the failed phase.
    pub(crate) fn repair_excerpt(&self, config: &Config, phase: &str) -> Result<String> {
        let expected: Vec<Reference> = self
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.get("files"))
            .and_then(|files| serde_json::from_value(files.clone()).ok())
            .ok_or_else(|| invalid("The failed run has no verified evidence manifest."))?;
        let skipped = |kind: &str| {
            phase == "build"
                && (kind == "test_log"
                    || config.evidence.artifacts.iter().any(|artifact| {
                        artifact.phase == "test" && kind == format!("artifact:{}", artifact.name)
                    }))
        };
        let verified = |reference: &Reference| {
            self.files.iter().find(|actual| {
                actual.kind == reference.kind
                    && matches!(actual.status.as_str(), "available" | "truncated")
                    && actual.relative_path == reference.relative_path
                    && actual.sha256 == reference.sha256
                    && actual.size == reference.size
            })
        };
        if expected
            .iter()
            .filter(|reference| reference.required && !skipped(&reference.kind))
            .any(|reference| verified(reference).is_none())
        {
            return Err(invalid(
                "A required file from an executed validation phase is unavailable.",
            ));
        }
        let log = expected
            .iter()
            .find(|reference| reference.kind == format!("{phase}_log"))
            .and_then(verified);
        let mut diagnostic = String::new();
        if let Some(log) = log {
            let bytes = verify_file(&self.state_root, log)?;
            let text = redact(&config.evidence, &bytes);
            if text.lines().any(|line| {
                !matches!(
                    line.trim(),
                    "" | "[stdout]" | "[stderr]" | "[partial line omitted]"
                )
            }) {
                diagnostic.push_str(&bounded_excerpt(&text, 8192));
            }
        }
        for report in expected
            .iter()
            .filter(|reference| {
                config.evidence.artifacts.iter().any(|artifact| {
                    artifact.phase == phase
                        && artifact.format == ArtifactFormat::TestReport
                        && reference.kind == format!("artifact:{}", artifact.name)
                })
            })
            .filter_map(verified)
        {
            if report.format != "application/json" {
                continue;
            }
            let bytes = verify_file(&self.state_root, report)?;
            let parsed: Value = serde_json::from_slice(&bytes)
                .map_err(|_| invalid("Stored test report is invalid."))?;
            if let Some(cases) = parsed.get("tests").and_then(Value::as_array) {
                let failures = cases
                    .iter()
                    .filter(|case| {
                        matches!(
                            case.get("status").and_then(Value::as_str),
                            Some("failed" | "error")
                        )
                    })
                    .take(8)
                    .collect::<Vec<_>>();
                if !failures.is_empty() {
                    diagnostic.push_str("\nRecorded failing test cases:\n");
                    diagnostic.push_str(&bounded_excerpt(
                        &redact(
                            &config.evidence,
                            serde_json::to_string(&failures)
                                .map_err(|_| invalid("Could not encode failure cases."))?
                                .as_bytes(),
                        ),
                        2048,
                    ));
                }
            }
        }
        if diagnostic.trim().is_empty() {
            return Err(invalid(
                "The failed phase has no actionable stored diagnostics.",
            ));
        }
        Ok(bounded_excerpt(&diagnostic, 10240))
    }
}

fn bounded_excerpt(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let start = text.floor_char_boundary(limit / 2 - 32);
    let end = text.ceil_char_boundary(text.len() - limit / 2 + 32);
    format!("{}\n[excerpt omitted]\n{}", &text[..start], &text[end..])
}

pub use crate::orchestration::reporting::{SessionReport, TaskReport, session_report};

pub(crate) fn inspect(registry: &mut Registry, config: &Config, run: Uuid) -> Result<RunEvidence> {
    let root = crate::runtime::database::state_path(config.execution.state_dir.as_deref())?;
    let id = run.to_string();
    let crate::runtime::evidence_catalog::RunRecord {
        session,
        worker,
        revision,
        state,
        context,
        build,
        test,
        mut files,
    } = registry.evidence_catalog().run(run)?;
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
    if let Some(context) = &context {
        let directory = context.directory.clone();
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
    let (task, attempt, branch, policy_digest, provider_attempt) =
        context
            .as_ref()
            .map_or((None, None, None, None, None), |context| {
                (
                    context.task.clone(),
                    context.attempt,
                    Some(context.branch.clone()),
                    Some(context.policy_digest.clone()),
                    context.provider_attempt,
                )
            });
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
        provider_attempt,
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

pub(crate) fn reconcile(registry: &mut Registry, apply: bool) -> Result<Vec<String>> {
    let ids = registry.evidence_catalog().unpublished()?;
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
    registry.evidence_catalog().pin(run)
}

#[derive(Serialize)]
pub struct Retention {
    pub applied: bool,
    pub files: Vec<Reference>,
}

pub fn gc(config: &Config, apply: bool) -> Result<Retention> {
    let mut registry = Registry::open(config.execution.state_dir.as_deref(), false)?;
    let root = crate::runtime::database::state_path(config.execution.state_dir.as_deref())?;
    let mut eligible = Vec::new();
    let age = i64::from(config.evidence.retention_days) * 86400;
    let ids = registry.evidence_catalog().retention_candidates(age)?;
    for (id, kind, session) in ids {
        let run = Uuid::parse_str(&id).map_err(|_| invalid("Invalid run ID."))?;
        let _lease = registry.lease(run)?;
        let Some(mut reference) = registry
            .evidence_catalog()
            .references(run)?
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
        let protected = registry.evidence_catalog().protected(&id)?;
        if protected && !missing {
            continue;
        }
        if !(reference.status == "purging" && missing) && verify_file(&root, &reference).is_err() {
            continue;
        }
        if apply {
            if reference.status != "purging"
                && !registry
                    .evidence_catalog()
                    .begin_purge(&id, &kind, age, &reference)?
            {
                continue;
            }
            if !missing {
                fs::remove_file(&path).map_err(io)?;
                File::open(path.parent().expect("file parent"))
                    .and_then(|file| file.sync_all())
                    .map_err(io)?;
            }
            reference.status = "purged".into();
            reference.detail = Some("Removed by explicit retention cleanup".into());
            registry
                .evidence_catalog()
                .finish_purge(&id, &kind, &reference)?;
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

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::Io, message)
}
fn io(_: std::io::Error) -> Error {
    invalid("Could not read or publish private evidence.")
}
#[cfg(test)]
#[path = "../../tests/unit/evidence.rs"]
mod tests;
