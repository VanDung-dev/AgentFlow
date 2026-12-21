use super::event_journal::{self as journal, Kind, Severity, Subject};
use crate::error::{Error, ErrorCode, Result};
use rusqlite::Connection;
use std::{collections::BTreeMap, path::PathBuf};
use uuid::Uuid;

pub(crate) struct RecoveryCatalog<'a> {
    db: &'a mut Connection,
}

#[derive(serde::Serialize)]
pub struct Integration {
    pub id: Uuid,
    pub session: Uuid,
    pub state: String,
    pub revision: String,
    pub next_member: u32,
}

pub(crate) struct PendingAssessment {
    pub session: Uuid,
    pub id: Uuid,
    pub subject: String,
}

impl<'a> RecoveryCatalog<'a> {
    pub(super) fn new(db: &'a mut Connection) -> Self {
        Self { db }
    }
    pub(crate) fn manifests(&self) -> Result<BTreeMap<PathBuf, Uuid>> {
        let mut result = BTreeMap::new();
        let mut query=self.db.prepare("SELECT id,manifest,0 FROM sessions WHERE manifest IS NOT NULL UNION SELECT session,manifest,0 FROM quality_sessions UNION SELECT id,manifest,0 FROM orchestration_sessions UNION SELECT id,manifest,0 FROM integration_candidates UNION SELECT s.id,w.workspace,1 FROM sessions s JOIN workers w ON s.id=w.session WHERE s.manifest IS NULL").map_err(sql)?;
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
            let id = uuid(&id)?;
            let path = if legacy {
                path.with_file_name("session.json")
            } else {
                path
            };
            if result.insert(path, id).is_some_and(|old| old != id) {
                return Err(Error::new(
                    ErrorCode::Registry,
                    "One recovery manifest is registered to different sessions.",
                ));
            }
        }
        Ok(result)
    }
    pub(crate) fn interrupted_coordinators(&self) -> Result<Vec<Uuid>> {
        let mut query=self.db.prepare("SELECT DISTINCT session FROM orchestration_tasks WHERE state IN ('running','applying','building','testing','crashed','recovering') OR (cancel_requested=1 AND state NOT IN ('passed','failed','cancelled','blocked')) ORDER BY session").map_err(sql)?;
        query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .map(|id| uuid(&id.map_err(sql)?))
            .collect()
    }
    pub(crate) fn assessment_projects(&self) -> Result<Vec<String>> {
        let mut query=self.db.prepare("SELECT DISTINCT s.common_dir FROM quality_sessions s JOIN quality_assessments a ON a.session=s.session WHERE a.finished_at IS NULL AND a.interrupted_at IS NULL ORDER BY s.common_dir").map_err(sql)?;
        query
            .query_map([], |row| row.get(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)
    }
    pub(crate) fn pending_assessments(&self, project: &str) -> Result<Vec<PendingAssessment>> {
        let mut query=self.db.prepare("SELECT a.session,a.id,a.subject FROM quality_sessions s JOIN quality_assessments a ON a.session=s.session WHERE s.common_dir=?1 AND a.finished_at IS NULL AND a.interrupted_at IS NULL ORDER BY a.seq").map_err(sql)?;
        query
            .query_map([project], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                ))
            })
            .map_err(sql)?
            .map(|row| {
                let (session, id, subject) = row.map_err(sql)?;
                Ok(PendingAssessment {
                    session: uuid(&session)?,
                    id: uuid(&id)?,
                    subject,
                })
            })
            .collect()
    }
    pub(crate) fn interrupt_assessment(&mut self, session: Uuid, id: Uuid) -> Result<()> {
        let tx = self.db.transaction().map_err(sql)?;
        let changed=tx.execute("UPDATE quality_assessments SET interrupted_at=unixepoch() WHERE id=?1 AND finished_at IS NULL AND interrupted_at IS NULL",[id.to_string()]).map_err(sql)?;
        if changed != 0 {
            journal::emit(
                &tx,
                Kind::SessionRecovered,
                Severity::Warning,
                Subject {
                    session: Some(&session.to_string()),
                    ..Default::default()
                },
                Some("quality_assessment_interrupted"),
                serde_json::json!({"assessment_id":id,"report":{"session_id":session}}),
            )?;
        }
        tx.commit().map_err(sql)
    }
    pub(crate) fn integrations(&self) -> Result<Vec<Integration>> {
        let mut query=self.db.prepare("SELECT id,session,state,revision,next_member FROM integration_candidates WHERE state!='merged' ORDER BY updated_at,id").map_err(sql)?;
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
