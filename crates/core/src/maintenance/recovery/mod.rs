use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    orchestration,
    runtime::database::Registry,
    worktree::read_session,
    worktree::{self, WorkspaceRecovery},
};

pub use crate::execution::recovery::{Inventory, Orphan, Run};

#[derive(Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub applied: bool,
    pub docker: Inventory,
    pub worktrees: Vec<Session>,
    pub orchestration: Vec<Coordinator>,
    pub quality: Vec<Assessment>,
    pub integrations: Vec<Integration>,
    pub unpublished_evidence: Vec<String>,
    pub temporary: Vec<crate::project::TemporaryRecovery>,
}

impl Report {
    pub fn exit_code(&self) -> u8 {
        u8::from(
            (self.docker.enabled && self.docker.error.is_some())
                || !self.docker.unclaimed.is_empty()
                || self
                    .docker
                    .runs
                    .iter()
                    .flat_map(|run| &run.resources)
                    .any(|entry| {
                        matches!(
                            entry.action,
                            "deferred" | "retained" | "unverified" | "engine_unavailable"
                        )
                    })
                || self.worktrees.iter().any(|session| {
                    session
                        .error
                        .as_ref()
                        .is_some_and(|error| error.code != ErrorCode::Busy)
                        || session.workspaces.iter().any(|workspace| {
                            matches!(
                                workspace.state,
                                "missing_checkout"
                                    | "missing_registration"
                                    | "unverified"
                                    | "conflicted"
                                    | "operation_pending"
                            )
                        })
                }),
        )
    }
}

#[derive(Serialize)]
pub struct Session {
    pub id: Uuid,
    pub manifest: PathBuf,
    pub workspaces: Vec<WorkspaceRecovery>,
    pub error: Option<Error>,
}

#[derive(Serialize)]
pub struct Coordinator {
    pub session: Uuid,
    pub active: bool,
    pub interrupted_tasks: Vec<String>,
}

#[derive(Serialize)]
pub struct Assessment {
    pub session: Uuid,
    pub id: Uuid,
    pub subject: String,
    pub active: bool,
}

pub use crate::runtime::recovery_catalog::Integration;

pub async fn run(config: &Config, manifest: Option<&Path>, apply: bool) -> Result<Report> {
    if apply && !config.recovery.enabled {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "Applied recovery is disabled by policy.",
        ));
    }
    let explicit = manifest
        .map(|path| read_session(path, Some(config)))
        .transpose()?;
    let state = crate::runtime::database::state_path(config.execution.state_dir.as_deref())?;
    if explicit.as_ref().is_some_and(|session| {
        (config.project.is_none() && state.starts_with(&session.repository))
            || state.starts_with(&session.git_common_dir)
            || state.starts_with(
                session
                    .manifest
                    .parent()
                    .expect("validated session directory"),
            )
    }) {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "Recovery state must be outside the repository and its managed workspaces.",
        ));
    }
    let mut registry = Registry::open(Some(&state), true)?;
    let mut manifests = manifests(&mut registry)?;
    if let Some(session) = explicit {
        insert_manifest(&mut manifests, session.session_id, session.manifest)?;
    }
    if let Some(root) = &config.git.workspace_root {
        discover_manifests(root, &mut manifests)?;
    }
    let docker = crate::execution::recovery::inspect(config, &mut registry, apply).await?;
    let coordinators = coordinators(config, &mut registry, apply)?;
    let quality = assessments(&mut registry, apply)?;
    let integrations = integrations(&mut registry)?;
    let unpublished_evidence = crate::evidence::reconcile(&mut registry, apply)?;
    let temporary = if let Some(project) = &config.project {
        crate::project::recover_temporary(
            project,
            apply,
            coordinators.iter().any(|session| session.active),
        )?
    } else {
        Vec::new()
    };
    let mut worktrees = Vec::new();
    for (path, id) in manifests {
        let status = match read_session(&path, None) {
            Ok(session) if session.session_id == id => {
                worktree::reconcile(config, &path, apply).await
            }
            Ok(_) => Err(Error::new(
                ErrorCode::InvalidWorkspace,
                "Manifest session differs from its registry identity.",
            )),
            Err(error) => Err(error),
        };
        let (workspaces, error) = match status {
            Ok(workspaces) => (workspaces, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        worktrees.push(Session {
            id,
            manifest: path,
            workspaces,
            error,
        });
    }
    Ok(Report {
        schema_version: 1,
        applied: apply,
        docker,
        worktrees,
        orchestration: coordinators,
        quality,
        integrations,
        unpublished_evidence,
        temporary,
    })
}

fn discover_manifests(root: &Path, manifests: &mut BTreeMap<PathBuf, Uuid>) -> Result<()> {
    let fail = |_| {
        Error::new(
            ErrorCode::InvalidWorkspace,
            "The configured workspace root could not be inventoried.",
        )
    };
    let root = root.canonicalize().map_err(fail)?;
    for (index, entry) in fs::read_dir(root).map_err(fail)?.enumerate() {
        if index >= 4096 {
            return Err(Error::new(
                ErrorCode::InvalidWorkspace,
                "The configured workspace root exceeds the recovery inventory limit.",
            ));
        }
        let entry = entry.map_err(fail)?;
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("session-"))
            .filter(|suffix| suffix.len() == 32)
            .and_then(|suffix| Uuid::parse_str(suffix).ok())
        {
            insert_manifest(manifests, id, entry.path().join("session.json"))?;
        }
    }
    Ok(())
}

fn manifests(registry: &mut Registry) -> Result<BTreeMap<PathBuf, Uuid>> {
    registry.recovery_catalog().manifests()
}

fn insert_manifest(manifests: &mut BTreeMap<PathBuf, Uuid>, id: Uuid, path: PathBuf) -> Result<()> {
    if manifests
        .insert(path, id)
        .is_some_and(|previous| previous != id)
    {
        return Err(Error::new(
            ErrorCode::Registry,
            "One recovery manifest is registered to different sessions.",
        ));
    }
    Ok(())
}

fn coordinators(config: &Config, registry: &mut Registry, apply: bool) -> Result<Vec<Coordinator>> {
    let ids = registry.recovery_catalog().interrupted_coordinators()?;
    ids.into_iter()
        .map(|session| match registry.orchestration_lease(session) {
            Ok(_lease) => Ok(Coordinator {
                session,
                active: false,
                interrupted_tasks: orchestration::reconcile_interrupted(config, session, apply)?,
            }),
            Err(error) if error.code == ErrorCode::Busy => Ok(Coordinator {
                session,
                active: true,
                interrupted_tasks: Vec::new(),
            }),
            Err(error) => Err(error),
        })
        .collect()
}

fn assessments(registry: &mut Registry, apply: bool) -> Result<Vec<Assessment>> {
    let projects = registry.recovery_catalog().assessment_projects()?;
    let mut reports = Vec::new();
    for project in projects {
        let lease = match registry.quality_lease(Path::new(&project)) {
            Ok(lease) => Some(lease),
            Err(error) if error.code == ErrorCode::Busy => None,
            Err(error) => return Err(error),
        };
        for row in registry.recovery_catalog().pending_assessments(&project)? {
            reports.push(Assessment {
                session: row.session,
                id: row.id,
                subject: row.subject,
                active: lease.is_none(),
            });
            if apply && lease.is_some() {
                registry
                    .recovery_catalog()
                    .interrupt_assessment(row.session, row.id)?;
            }
        }
    }
    Ok(reports)
}

fn integrations(registry: &mut Registry) -> Result<Vec<Integration>> {
    registry.recovery_catalog().integrations()
}
