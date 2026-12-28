use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{Error, ErrorCode, Result};

use super::{
    event_journal::{self as journal, Kind, Severity},
    run_record::Reference,
};

pub(crate) struct EvidenceCatalog<'a> {
    db: &'a mut Connection,
}

pub(crate) struct ContextInput<'a> {
    pub run: Uuid,
    pub session: Uuid,
    pub task: Option<&'a str>,
    pub attempt: Option<u32>,
    pub branch: &'a str,
    pub policy_digest: &'a str,
    pub started_at_ms: u64,
    pub directory: &'a Path,
}

pub(crate) struct RunContext {
    pub task: Option<String>,
    pub attempt: Option<u32>,
    pub branch: String,
    pub policy_digest: String,
    pub directory: PathBuf,
    pub provider_attempt: Option<u32>,
}

pub(crate) struct RunRecord {
    pub session: String,
    pub worker: String,
    pub revision: String,
    pub state: String,
    pub context: Option<RunContext>,
    pub build: Option<Value>,
    pub test: Option<Value>,
    pub files: Vec<Reference>,
}

pub(crate) struct PlanReference {
    pub path: String,
    pub digest: String,
    pub size: u32,
}
pub(crate) struct SessionBinding {
    pub plan_digest: String,
    pub provider: String,
    pub provider_config_digest: Option<String>,
    pub goal_id: Option<String>,
}
pub(crate) struct SessionRecord {
    pub manifest: Option<PathBuf>,
    pub binding: Option<SessionBinding>,
    pub plan: Option<PlanReference>,
}

impl<'a> EvidenceCatalog<'a> {
    pub(super) fn new(db: &'a mut Connection) -> Self {
        Self { db }
    }

    pub(crate) fn reserve(&self, context: ContextInput<'_>) -> Result<Option<u32>> {
        self.db.query_row("INSERT INTO run_contexts(run,task,attempt,branch,policy_digest,started_at_ms,directory,provider_attempt) VALUES(?1,?2,?3,?4,?5,?6,?7,(SELECT attempts FROM orchestration_tasks WHERE session=?8 AND id=?2)) RETURNING provider_attempt",params![context.run.to_string(),context.task,context.attempt,context.branch,context.policy_digest,timestamp(context.started_at_ms),utf8(context.directory)?,context.session.to_string()],|row|row.get(0)).map_err(sql)
    }

    pub(crate) fn record(&mut self, run: Uuid, reference: &Reference) -> Result<()> {
        let tx = self.db.transaction().map_err(sql)?;
        tx.execute("INSERT INTO evidence_files(run,kind,relative_path,sha256,size,format,status,detail,required,pinned) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![run.to_string(),reference.kind,reference.relative_path.as_deref().map(utf8).transpose()?,reference.sha256,reference.size.map(timestamp),reference.format,reference.status,reference.detail,reference.required,reference.pinned]).map_err(sql)?;
        journal::emit_run(
            &tx,
            &run.to_string(),
            Kind::EvidenceAvailability,
            if reference.status == "unavailable" {
                Severity::Warning
            } else {
                Severity::Info
            },
            (reference.status == "unavailable").then_some("evidence_unavailable"),
            serde_json::to_value(reference)
                .map_err(|_| invalid("Could not encode evidence event."))?,
        )?;
        tx.commit().map_err(sql)
    }

    pub(crate) fn plan(&self, session: Uuid) -> Result<Option<PlanReference>> {
        self.db
            .query_row(
                "SELECT relative_path,sha256,size FROM session_plans WHERE session=?1",
                [session.to_string()],
                |row| {
                    Ok(PlanReference {
                        path: row.get(0)?,
                        digest: row.get(1)?,
                        size: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(sql)
    }

    pub(crate) fn register_plan(
        &self,
        session: Uuid,
        path: &Path,
        digest: &str,
        size: u64,
    ) -> Result<()> {
        self.db
            .execute(
                "INSERT INTO session_plans VALUES(?1,?2,?3,?4)",
                params![session.to_string(), utf8(path)?, digest, timestamp(size)],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub(crate) fn session(&self, session: Uuid) -> Result<SessionRecord> {
        let id = session.to_string();
        let manifest=self.db.query_row("SELECT manifest FROM orchestration_sessions WHERE id=?1 UNION SELECT manifest FROM sessions WHERE id=?1 AND manifest IS NOT NULL UNION SELECT manifest FROM quality_sessions WHERE session=?1 LIMIT 1",[&id],|row|row.get::<_,String>(0)).optional().map_err(sql)?.map(PathBuf::from);
        let binding=self.db.query_row("SELECT s.plan_digest,s.provider,s.provider_config_digest,g.goal FROM orchestration_sessions s LEFT JOIN goal_sessions g ON g.session=s.id WHERE s.id=?1",[&id],|row|Ok(SessionBinding{plan_digest:row.get(0)?,provider:row.get(1)?,provider_config_digest:row.get(2)?,goal_id:row.get(3)?})).optional().map_err(sql)?;
        Ok(SessionRecord {
            manifest,
            binding,
            plan: self.plan(session)?,
        })
    }

    pub(crate) fn session_runs(&self, session: Uuid) -> Result<Vec<String>> {
        let mut query=self.db.prepare("SELECT id FROM runs WHERE session=?1 OR session IN (SELECT id FROM integration_candidates WHERE session=?1) ORDER BY started_at,id").map_err(sql)?;
        query
            .query_map([session.to_string()], |row| row.get(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)
    }

    /// Passing runs of a commit, newest first. None count while the latest run of any test
    /// script failed on it: quality gates run lint and security scripts as separate runs.
    pub(crate) fn passed_runs(&self, revision: &str) -> Result<Vec<String>> {
        let mut query = self
            .db
            .prepare(
                "WITH results AS (
                    SELECT r.rowid AS seq, r.id, r.test_script AS script,
                        json_extract(b.result,'$.status') AS build, json_extract(t.result,'$.status') AS test
                    FROM runs r JOIN evidence b ON b.run=r.id AND b.phase='build'
                        LEFT JOIN evidence t ON t.run=r.id AND t.phase='test'
                    WHERE r.revision=?1 AND r.state='finished'
                 ), verdicts AS (
                    SELECT seq, id, script, build='passed' AND coalesce(test,'')='passed' AS passed
                    FROM results WHERE build IN ('passed','failed','timed_out')
                 )
                 SELECT id FROM verdicts WHERE passed AND NOT EXISTS (
                    SELECT 1 FROM verdicts f WHERE NOT f.passed AND NOT EXISTS (
                        SELECT 1 FROM verdicts n WHERE n.passed AND n.script=f.script AND n.seq>f.seq))
                 ORDER BY seq DESC",
            )
            .map_err(sql)?;
        query
            .query_map([revision], |row| row.get(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)
    }

    pub(crate) fn run(&self, run: Uuid) -> Result<RunRecord> {
        let id = run.to_string();
        let (session, worker, revision, state) = self
            .db
            .query_row(
                "SELECT session,worker,revision,state FROM runs WHERE id=?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(sql)?
            .ok_or_else(|| invalid("Run is not registered in the selected project."))?;
        let context=self.db.query_row("SELECT task,attempt,branch,policy_digest,directory,provider_attempt FROM run_contexts WHERE run=?1",[&id],|row|Ok(RunContext{task:row.get(0)?,attempt:row.get(1)?,branch:row.get(2)?,policy_digest:row.get(3)?,directory:PathBuf::from(row.get::<_,String>(4)?),provider_attempt:row.get(5)?})).optional().map_err(sql)?;
        let phase = |phase: &str| -> Result<Option<Value>> {
            let data: Option<String> = self
                .db
                .query_row(
                    "SELECT result FROM evidence WHERE run=?1 AND phase=?2",
                    params![id, phase],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql)?;
            data.map(|raw| {
                serde_json::from_str(&raw)
                    .map_err(|_| invalid("Invalid recorded validation evidence."))
            })
            .transpose()
        };
        Ok(RunRecord {
            session,
            worker,
            revision,
            state,
            context,
            build: phase("build")?,
            test: phase("test")?,
            files: self.references(run)?,
        })
    }

    pub(crate) fn references(&self, run: Uuid) -> Result<Vec<Reference>> {
        let mut stmt=self.db.prepare("SELECT kind,relative_path,sha256,size,format,status,detail,required,pinned FROM evidence_files WHERE run=?1 ORDER BY kind").map_err(sql)?;
        stmt.query_map([run.to_string()], |row| {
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
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql)
    }

    pub(crate) fn unpublished(&self) -> Result<Vec<String>> {
        let mut stmt=self.db.prepare("SELECT c.run FROM run_contexts c JOIN runs r ON r.id=c.run WHERE r.state!='running' AND NOT EXISTS(SELECT 1 FROM evidence_files e WHERE e.run=c.run AND e.kind='manifest')").map_err(sql)?;
        stmt.query_map([], |row| row.get(0))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)
    }

    pub(crate) fn pin(&mut self, run: Uuid) -> Result<usize> {
        let tx = self.db.transaction().map_err(sql)?;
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
        journal::emit_run(
            &tx,
            &run.to_string(),
            Kind::EvidencePinned,
            Severity::Info,
            None,
            json!({"pinned":count}),
        )?;
        tx.commit().map_err(sql)?;
        Ok(count)
    }

    pub(crate) fn retention_candidates(&self, age: i64) -> Result<Vec<(String, String, String)>> {
        let mut stmt=self.db.prepare("SELECT f.run,f.kind,r.session FROM evidence_files f JOIN runs r ON r.id=f.run WHERE f.status='purging' OR (?1>0 AND r.state='finished' AND f.created_at<=unixepoch()-?1 AND f.required=0 AND f.pinned=0 AND f.status IN ('available','truncated') AND NOT EXISTS(SELECT 1 FROM orchestration_tasks t WHERE t.validation_run=r.id) AND NOT EXISTS(SELECT 1 FROM quality_assessments q WHERE instr(coalesce(q.gates,''),r.id)>0) AND NOT EXISTS(SELECT 1 FROM repair_requests p JOIN run_contexts c ON c.run=r.id AND c.task=p.task WHERE p.session=r.session)) ORDER BY f.run,f.kind").map_err(sql)?;
        stmt.query_map([age], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(sql)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)
    }

    pub(crate) fn protected(&self, id: &str) -> Result<bool> {
        self.db.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_tasks WHERE validation_run=?1) OR EXISTS(SELECT 1 FROM quality_assessments WHERE instr(coalesce(gates,''),?1)>0) OR EXISTS(SELECT 1 FROM repair_requests p JOIN run_contexts c ON c.run=?1 AND c.task=p.task JOIN runs r ON r.id=c.run WHERE p.session=r.session)",[id],|row|row.get(0)).map_err(sql)
    }

    pub(crate) fn begin_purge(
        &mut self,
        id: &str,
        kind: &str,
        age: i64,
        reference: &Reference,
    ) -> Result<bool> {
        let tx = self.db.transaction().map_err(sql)?;
        let updated=tx.execute("UPDATE evidence_files SET status='purging',detail='Explicit retention cleanup pending' WHERE run=?1 AND kind=?2 AND pinned=0 AND required=0 AND created_at<=unixepoch()-?3 AND NOT EXISTS(SELECT 1 FROM orchestration_tasks WHERE validation_run=?1) AND NOT EXISTS(SELECT 1 FROM quality_assessments WHERE instr(coalesce(gates,''),?1)>0) AND NOT EXISTS(SELECT 1 FROM repair_requests p JOIN run_contexts c ON c.run=?1 AND c.task=p.task JOIN runs r ON r.id=c.run WHERE p.session=r.session)",params![id,kind,age]).map_err(sql)?;
        if updated != 1 {
            return Ok(false);
        }
        journal::emit_run(
            &tx,
            id,
            Kind::EvidenceRetentionIntent,
            Severity::Info,
            None,
            serde_json::to_value(reference)
                .map_err(|_| invalid("Could not encode retention event."))?,
        )?;
        tx.commit().map_err(sql)?;
        Ok(true)
    }

    pub(crate) fn finish_purge(
        &mut self,
        id: &str,
        kind: &str,
        reference: &Reference,
    ) -> Result<()> {
        let tx = self.db.transaction().map_err(sql)?;
        tx.execute("UPDATE evidence_files SET status='purged',detail=?3 WHERE run=?1 AND kind=?2 AND status='purging'",params![id,kind,reference.detail]).map_err(sql)?;
        journal::emit_run(
            &tx,
            id,
            Kind::EvidenceRetention,
            Severity::Info,
            None,
            serde_json::to_value(reference)
                .map_err(|_| invalid("Could not encode retention event."))?,
        )?;
        tx.commit().map_err(sql)
    }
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
fn sql(_: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::Registry,
        "Could not read or record evidence metadata.",
    )
}
