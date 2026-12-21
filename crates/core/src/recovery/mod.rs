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
    execution::{registry::Registry, snapshot::read_session},
    orchestration,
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

#[derive(Serialize)]
pub struct Integration {
    pub id: Uuid,
    pub session: Uuid,
    pub state: String,
    pub revision: String,
    pub next_member: u32,
}

pub async fn run(config: &Config, manifest: Option<&Path>, apply: bool) -> Result<Report> {
    if apply && !config.recovery.enabled {
        return Err(Error::new(
            ErrorCode::InvalidConfig,
            "Applied recovery is disabled by policy.",
        ));
    }
    let explicit = manifest.map(read_session).transpose()?;
    if let Some(session) = &explicit {
        crate::project::validate_session(config, session)?;
    }
    let state = crate::execution::registry::state_path(config.execution.state_dir.as_deref())?;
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
        let status = match read_session(&path) {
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
    let mut result = BTreeMap::new();
    let mut query = registry.connection().prepare(
        "SELECT id,manifest,0 FROM sessions WHERE manifest IS NOT NULL
         UNION SELECT session,manifest,0 FROM quality_sessions
         UNION SELECT id,manifest,0 FROM orchestration_sessions
         UNION SELECT id,manifest,0 FROM integration_candidates
         UNION SELECT s.id,w.workspace,1 FROM sessions s JOIN workers w ON s.id=w.session WHERE s.manifest IS NULL",
    ).map_err(sql)?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get::<_, bool>(2)?,
            ))
        })
        .map_err(sql)?;
    for row in rows {
        let (id, path, legacy) = row.map_err(sql)?;
        let path = if legacy {
            path.with_file_name("session.json")
        } else {
            path
        };
        insert_manifest(&mut result, uuid(&id)?, path)?;
    }
    Ok(result)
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
    let ids = {
        let mut query = registry.connection().prepare(
            "SELECT DISTINCT session FROM orchestration_tasks WHERE state IN
             ('running','applying','building','testing','crashed','recovering') OR
             (cancel_requested=1 AND state NOT IN ('passed','failed','cancelled','blocked')) ORDER BY session",
        ).map_err(sql)?;
        query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)?
    };
    ids.into_iter()
        .map(|id| {
            let session = uuid(&id)?;
            match registry.orchestration_lease(session) {
                Ok(_lease) => Ok(Coordinator {
                    session,
                    active: false,
                    interrupted_tasks: orchestration::reconcile_interrupted(
                        config, session, apply,
                    )?,
                }),
                Err(error) if error.code == ErrorCode::Busy => Ok(Coordinator {
                    session,
                    active: true,
                    interrupted_tasks: Vec::new(),
                }),
                Err(error) => Err(error),
            }
        })
        .collect()
}

fn assessments(registry: &mut Registry, apply: bool) -> Result<Vec<Assessment>> {
    let projects = {
        let mut query = registry.connection().prepare(
            "SELECT DISTINCT s.common_dir FROM quality_sessions s JOIN quality_assessments a ON a.session=s.session
             WHERE a.finished_at IS NULL AND a.interrupted_at IS NULL ORDER BY s.common_dir",
        ).map_err(sql)?;
        query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)?
    };
    let mut reports = Vec::new();
    for project in projects {
        let lease = match registry.quality_lease(Path::new(&project)) {
            Ok(lease) => Some(lease),
            Err(error) if error.code == ErrorCode::Busy => None,
            Err(error) => return Err(error),
        };
        let rows = {
            let mut query = registry.connection().prepare(
                "SELECT a.session,a.id,a.subject FROM quality_sessions s JOIN quality_assessments a ON a.session=s.session
                 WHERE s.common_dir=?1 AND a.finished_at IS NULL AND a.interrupted_at IS NULL ORDER BY a.seq",
            ).map_err(sql)?;
            query
                .query_map([&project], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get(2)?,
                    ))
                })
                .map_err(sql)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(sql)?
        };
        for (session, id, subject) in rows {
            reports.push(Assessment {
                session: uuid(&session)?,
                id: uuid(&id)?,
                subject,
                active: lease.is_none(),
            });
            if apply && lease.is_some() {
                let tx = registry.connection().transaction().map_err(sql)?;
                let changed=tx.execute(
                    "UPDATE quality_assessments SET interrupted_at=unixepoch() WHERE id=?1 AND finished_at IS NULL AND interrupted_at IS NULL",
                    [&id],
                ).map_err(sql)?;
                if changed != 0 {
                    crate::execution::journal::emit(
                        &tx,
                        crate::execution::journal::Kind::SessionRecovered,
                        crate::execution::journal::Severity::Warning,
                        crate::execution::journal::Subject {
                            session: Some(&session),
                            ..Default::default()
                        },
                        Some("quality_assessment_interrupted"),
                        serde_json::json!({"assessment_id":id,"report":{"session_id":session}}),
                    )?;
                }
                tx.commit().map_err(sql)?;
            }
        }
    }
    Ok(reports)
}

fn integrations(registry: &mut Registry) -> Result<Vec<Integration>> {
    let mut query = registry.connection().prepare(
        "SELECT id,session,state,revision,next_member FROM integration_candidates WHERE state!='merged' ORDER BY updated_at,id",
    ).map_err(sql)?;
    query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(sql)?
        .map(|row| {
            let (id, session, state, revision, next_member) = row.map_err(sql)?;
            Ok(Integration {
                id: uuid(&id)?,
                session: uuid(&session)?,
                state,
                revision,
                next_member,
            })
        })
        .collect()
}

fn uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value)
        .map_err(|_| Error::new(ErrorCode::Registry, "Invalid recovery registry identity."))
}

fn sql(_: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::Registry,
        "SQLite could not read or update recovery state.",
    )
}
