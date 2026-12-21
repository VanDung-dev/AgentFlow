use crate::{
    error::{Error, ErrorCode, Result},
    project::Project,
    worktree::Session,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(crate) struct LegacyInventory {
    pub paths: BTreeMap<Uuid, BTreeSet<PathBuf>>,
    pub orchestrated: Vec<(Uuid, Option<PathBuf>)>,
    pub integrations: Vec<(Uuid, Uuid, PathBuf)>,
}

pub(crate) struct ImportSession {
    pub id: Uuid,
    pub manifest: PathBuf,
    pub workers: Vec<(String, PathBuf)>,
}

pub(crate) struct MigrationCatalog<'a> {
    db: &'a mut Connection,
}

impl<'a> MigrationCatalog<'a> {
    pub(super) fn new(db: &'a mut Connection) -> Self {
        Self { db }
    }

    pub(crate) fn project_id(&self, common: &Path) -> Result<Option<Uuid>> {
        self.db
            .query_row(
                "SELECT id FROM projects WHERE git_common_dir=?1",
                [utf8(common)?],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sql)?
            .map(|id| Uuid::parse_str(&id).map_err(|_| invalid("Invalid legacy project ID.")))
            .transpose()
    }

    pub(crate) fn is_empty(&self) -> Result<bool> {
        self.db.query_row("SELECT (SELECT count(*) FROM sessions)+(SELECT count(*) FROM orchestration_sessions)+(SELECT count(*) FROM quality_sessions)=0", [], |row| row.get(0)).map_err(sql)
    }

    pub(crate) fn inventory(&self, common: &Path) -> Result<LegacyInventory> {
        let mut paths: BTreeMap<Uuid, BTreeSet<PathBuf>> = BTreeMap::new();
        let common = utf8(common)?;
        let db = &*self.db;
        for (id, path) in rows(
            db,
            "SELECT s.id,s.manifest FROM sessions s JOIN projects p ON p.id=s.project WHERE p.git_common_dir=?1",
            [common],
        )? {
            let entry = paths.entry(id).or_default();
            if let Some(path) = path {
                entry.insert(path);
            } else {
                for (_, worker) in rows(
                    db,
                    "SELECT session,workspace FROM workers WHERE session=?1",
                    [id.to_string().as_str()],
                )? {
                    if let Some(worker) = worker {
                        entry.insert(worker.with_file_name("session.json"));
                    }
                }
            }
        }
        for (id, path) in rows(
            db,
            "SELECT session,manifest FROM quality_sessions WHERE common_dir=?1",
            [common],
        )? {
            paths.entry(id).or_default().extend(path);
        }
        let orchestrated = rows(
            db,
            "SELECT id,manifest FROM orchestration_sessions WHERE ?1 IS NOT NULL",
            [common],
        )?;
        let mut stmt = db.prepare("SELECT c.id,c.session,c.manifest FROM integration_candidates c JOIN quality_sessions q ON q.session=c.session WHERE q.common_dir=?1").map_err(sql)?;
        let rows = stmt
            .query_map([common], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql)?;
        let mut integrations = Vec::new();
        for row in rows {
            let (id, parent, path) = row.map_err(sql)?;
            let id = parse_id(&id)?;
            let parent = parse_id(&parent)?;
            integrations.push((id, parent, PathBuf::from(path)));
        }
        Ok(LegacyInventory {
            paths,
            orchestrated,
            integrations,
        })
    }
    pub(crate) fn active(&self, id: Uuid) -> Result<bool> {
        self.db.query_row("SELECT EXISTS(SELECT 1 FROM runs r WHERE r.session=?1 AND (r.state='running' OR EXISTS(SELECT 1 FROM resources o WHERE o.run=r.id AND o.state!='removed') OR EXISTS(SELECT 1 FROM reservations a WHERE a.run=r.id AND a.released_at IS NULL))) OR EXISTS(SELECT 1 FROM orchestration_tasks WHERE session=?1 AND state NOT IN ('passed','failed','cancelled','blocked')) OR EXISTS(SELECT 1 FROM quality_assessments WHERE session=?1 AND finished_at IS NULL AND interrupted_at IS NULL) OR EXISTS(SELECT 1 FROM integration_candidates WHERE id=?1 AND state IN ('provisioning','merging'))", [id.to_string()], |row| row.get(0)).map_err(sql)
    }

    pub(crate) fn verify_session(&self, session: &Session, project: &Project) -> Result<()> {
        let db = &*self.db;
        let id = session.session_id.to_string();
        let mismatch: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND (project!=?2 OR repo!=?3 OR base!=?4)) OR EXISTS(SELECT 1 FROM quality_sessions WHERE session=?1 AND (common_dir!=?5 OR base_revision!=?4))", params![id, project.project_id.to_string(), utf8(&session.repository)?, session.base_commit, utf8(&session.git_common_dir)?], |row| row.get(0)).map_err(sql)?;
        if mismatch {
            return Err(invalid(
                "Legacy registry identity differs from the worktree manifest.",
            ));
        }
        let mut query = db
            .prepare("SELECT id,workspace,branch FROM workers WHERE session=?1")
            .map_err(sql)?;
        let rows = query
            .query_map([&id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql)?;
        for row in rows {
            let (id, path, branch) = row.map_err(sql)?;
            if !session.worktrees.iter().any(|worker| {
                worker.worker_id == id && worker.path == Path::new(&path) && worker.branch == branch
            }) {
                return Err(invalid("Legacy worker registry differs from its manifest."));
            }
        }
        Ok(())
    }

    pub(crate) fn import(
        &mut self,
        source: &Path,
        journal_id: &str,
        sessions: &[ImportSession],
    ) -> Result<()> {
        let db = &mut *self.db;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS migration_imports (id TEXT PRIMARY KEY) STRICT;",
        )
        .map_err(sql)?;
        if db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM migration_imports WHERE id=?1)",
                [journal_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(sql)?
        {
            return Ok(());
        }
        db.execute("ATTACH DATABASE ?1 AS legacy", [utf8(source)?])
            .map_err(sql)?;
        let result = (|| -> Result<()> {
            let tx = db.transaction().map_err(sql)?;
            tx.execute_batch("CREATE TEMP TABLE migration_sessions(id TEXT PRIMARY KEY, manifest TEXT NOT NULL); CREATE TEMP TABLE migration_workers(session TEXT, id TEXT, workspace TEXT NOT NULL, PRIMARY KEY(session,id));").map_err(sql)?;
            for session in sessions {
                let id = session.id.to_string();
                tx.execute(
                    "INSERT INTO migration_sessions VALUES(?1,?2)",
                    params![id, utf8(&session.manifest)?],
                )
                .map_err(sql)?;
                for (worker, workspace) in &session.workers {
                    tx.execute(
                        "INSERT INTO migration_workers VALUES(?1,?2,?3)",
                        params![id, worker, utf8(workspace)?],
                    )
                    .map_err(sql)?;
                }
            }
            tx.execute_batch(include_str!("database/migration.sql"))
                .map_err(sql)?;
            let violation = tx
                .prepare("PRAGMA foreign_key_check")
                .map_err(sql)?
                .exists([])
                .map_err(sql)?;
            let counts_match:bool=tx.query_row("SELECT (SELECT count(*) FROM sessions s JOIN migration_sessions m ON m.id=s.id)=(SELECT count(*) FROM legacy.sessions s JOIN migration_sessions m ON m.id=s.id) AND (SELECT count(*) FROM workers w JOIN migration_workers m ON m.session=w.session AND m.id=w.id)=(SELECT count(*) FROM legacy.workers w JOIN migration_workers m ON m.session=w.session AND m.id=w.id) AND (SELECT count(*) FROM runs r JOIN migration_sessions m ON m.id=r.session)=(SELECT count(*) FROM legacy.runs r JOIN migration_sessions m ON m.id=r.session) AND (SELECT count(*) FROM evidence e JOIN runs r ON r.id=e.run JOIN migration_sessions m ON m.id=r.session)=(SELECT count(*) FROM legacy.evidence e JOIN legacy.runs r ON r.id=e.run JOIN migration_sessions m ON m.id=r.session)",[],|row|row.get(0)).map_err(sql)?;
            if violation || !counts_match {
                return Err(invalid(
                    "Imported registry relationships or counts did not verify.",
                ));
            }
            tx.execute("INSERT INTO migration_imports VALUES(?1)", [journal_id])
                .map_err(sql)?;
            tx.execute_batch("DROP TABLE migration_workers; DROP TABLE migration_sessions;")
                .map_err(sql)?;
            tx.commit().map_err(sql)
        })();
        let detach = db.execute_batch("DETACH DATABASE legacy").map_err(sql);
        result.and(detach)
    }
}

fn rows(
    db: &rusqlite::Connection,
    query: &str,
    args: [&str; 1],
) -> Result<Vec<(Uuid, Option<PathBuf>)>> {
    let mut stmt = db.prepare(query).map_err(sql)?;
    let rows = stmt
        .query_map(args, |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(sql)?;
    rows.map(|row| {
        let (id, path) = row.map_err(sql)?;
        Ok((parse_id(&id)?, path.map(PathBuf::from)))
    })
    .collect()
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("Migration requires UTF-8 registry paths."))
}
fn parse_id(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|_| invalid("Invalid legacy session ID."))
}
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidWorkspace, message)
}
fn sql(_: rusqlite::Error) -> Error {
    Error::new(
        ErrorCode::Registry,
        "Could not inspect or import the selected legacy registry records.",
    )
}
