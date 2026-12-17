use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::error::{Error, ErrorCode, Result};

use super::{Evidence, RunIdentity, snapshot::Source};

const SCHEMA: &str = include_str!("schema.sql");

pub(super) struct Registry {
    db: Connection,
    _lock: File,
}

#[derive(Clone, Debug)]
pub(super) struct Resource {
    pub role: String,
    pub kind: String,
    pub name: String,
    pub id: Option<String>,
}

impl Registry {
    pub fn open(directory: Option<&Path>, create: bool) -> Result<Self> {
        let directory = state_path(directory)?;
        if create && !directory.exists() {
            DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .map_err(|_| registry_error("Could not create the private state directory."))?;
        }
        // SAFETY: geteuid has no inputs or side effects.
        let owner = unsafe { libc::geteuid() };
        let metadata = fs::symlink_metadata(&directory)
            .map_err(|_| registry_error("Execution state directory is inaccessible."))?;
        if !metadata.is_dir() || metadata.mode() & 0o077 != 0 || metadata.uid() != owner {
            return Err(registry_error(
                "Execution state directory must be private and owned by the current user.",
            ));
        }
        let directory = directory
            .canonicalize()
            .map_err(|_| registry_error("Invalid execution state directory."))?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join("execution.lock"))
            .map_err(|_| registry_error("Could not open the execution lock."))?;
        if !lock
            .metadata()
            .is_ok_and(|info| info.is_file() && info.uid() == owner)
        {
            return Err(registry_error("Invalid execution lock."));
        }
        // SAFETY: lock owns a valid file descriptor for the lifetime of the Registry.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Error::new(
                ErrorCode::Busy,
                "An execution or cleanup already holds the execution lock.",
            ));
        }
        let path = directory.join("registry.sqlite3");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|_| registry_error("Could not open the SQLite registry."))?;
        if !file
            .metadata()
            .is_ok_and(|info| info.is_file() && info.uid() == owner && info.mode() & 0o077 == 0)
        {
            return Err(registry_error(
                "The SQLite registry must be a private regular file.",
            ));
        }
        let db = Connection::open(path).map_err(sql_error)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(sql_error)?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;",
        )
        .map_err(sql_error)?;
        let version: u32 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sql_error)?;
        match version {
            0 if create => db.execute_batch(SCHEMA).map_err(sql_error)?,
            1 => {}
            _ => {
                return Err(registry_error(
                    "Unsupported or uninitialized execution registry schema.",
                ));
            }
        }
        Ok(Self { db, _lock: lock })
    }

    pub fn register(
        &mut self,
        source: &Source,
        mut identity: RunIdentity,
        policy: &super::ExecutionPolicy,
    ) -> Result<RunIdentity> {
        let tx = self.db.transaction().map_err(sql_error)?;
        let common = utf8(&source.session.git_common_dir)?;
        tx.execute(
            "INSERT OR IGNORE INTO projects VALUES (?1, ?2)",
            params![Uuid::new_v4().to_string(), common],
        )
        .map_err(sql_error)?;
        identity.project = tx
            .query_row(
                "SELECT id FROM projects WHERE git_common_dir=?1",
                [common],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        tx.execute(
            "INSERT OR IGNORE INTO sessions VALUES (?1, ?2, ?3, ?4)",
            params![
                identity.session,
                identity.project,
                utf8(&source.session.repository)?,
                source.session.base_commit
            ],
        )
        .map_err(sql_error)?;
        tx.execute(
            "INSERT OR IGNORE INTO workers VALUES (?1, ?2, ?3, ?4)",
            params![
                identity.session,
                identity.worker,
                utf8(&source.workspace)?,
                source.branch
            ],
        )
        .map_err(sql_error)?;
        let valid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions s JOIN workers w ON w.session=s.id
             WHERE s.id=?1 AND s.project=?2 AND s.repo=?3 AND s.base=?4 AND w.id=?5 AND w.workspace=?6 AND w.branch=?7)",
            params![identity.session, identity.project, utf8(&source.session.repository)?,
                source.session.base_commit, identity.worker, utf8(&source.workspace)?, source.branch],
            |row| row.get(0),
        ).map_err(sql_error)?;
        if !valid {
            return Err(registry_error(
                "Worktree ownership conflicts with the registered session.",
            ));
        }
        let limits = serde_json::to_string(policy)
            .map_err(|_| registry_error("Could not encode resource limits."))?;
        tx.execute(
            "INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,'running')",
            params![identity.run, identity.engine, identity.project, identity.session, identity.worker,
                source.revision, source.digest, identity.base_image, limits, identity.build_script, identity.test_script],
        ).map_err(sql_error)?;
        tx.commit().map_err(sql_error)?;
        Ok(identity)
    }

    pub fn lookup(&self, id: Uuid) -> Result<(RunIdentity, String)> {
        self.db.query_row(
            "SELECT id,engine,project,session,worker,revision,base_image,build_script,test_script,state FROM runs WHERE id=?1",
            [id.to_string()], |row| Ok((RunIdentity {
                run: row.get(0)?, engine: row.get(1)?, project: row.get(2)?,
                session: row.get(3)?, worker: row.get(4)?, revision: row.get(5)?,
                base_image: row.get(6)?, build_script: row.get(7)?, test_script: row.get(8)?,
            }, row.get(9)?)),
        ).optional().map_err(sql_error)?.ok_or_else(|| registry_error("Run was not found in the execution registry."))
    }

    pub fn plan(&self, run: &RunIdentity, role: &str, kind: &str) -> Result<Resource> {
        let name = format!("af-{}-{role}", &run.run.replace('-', "")[..16]);
        let name = if kind == "image" {
            format!("{name}:local")
        } else {
            name
        };
        self.db
            .execute(
                "INSERT INTO resources(run,role,kind,name,state) VALUES (?1,?2,?3,?4,'planned')",
                params![run.run, role, kind, name],
            )
            .map_err(sql_error)?;
        Ok(Resource {
            role: role.into(),
            kind: kind.into(),
            name,
            id: None,
        })
    }

    pub fn capture(&self, run: &RunIdentity, resource: &mut Resource, id: String) -> Result<()> {
        let updated = self.db.execute(
            "UPDATE resources SET docker_id=?3,state='created' WHERE run=?1 AND role=?2 AND state='planned'",
            params![run.run, resource.role, id],
        ).map_err(sql_error)?;
        if updated != 1 {
            return Err(registry_error(
                "Resource is not in its expected creation state.",
            ));
        }
        resource.id = Some(id);
        Ok(())
    }

    pub fn resources(&self, run: &RunIdentity) -> Result<Vec<Resource>> {
        let mut query = self.db.prepare(
            "SELECT role,kind,name,docker_id FROM resources WHERE run=?1 AND state!='removed'
             ORDER BY CASE role WHEN 'test' THEN 0 WHEN 'build' THEN 1 WHEN 'image' THEN 2 ELSE 3 END",
        ).map_err(sql_error)?;
        query
            .query_map([&run.run], |row| {
                Ok(Resource {
                    role: row.get(0)?,
                    kind: row.get(1)?,
                    name: row.get(2)?,
                    id: row.get(3)?,
                })
            })
            .map_err(sql_error)?
            .collect::<rusqlite::Result<_>>()
            .map_err(sql_error)
    }

    pub fn live_container_candidates(&self, engine: &str) -> Result<Vec<(Uuid, Resource)>> {
        let mut query = self.db.prepare(
            "SELECT r.run,r.role,r.kind,r.name,r.docker_id FROM resources r JOIN runs e ON e.id=r.run
             WHERE e.engine=?1 AND r.kind='container' AND r.state!='removed'",
        ).map_err(sql_error)?;
        let rows = query
            .query_map([engine], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Resource {
                        role: row.get(1)?,
                        kind: row.get(2)?,
                        name: row.get(3)?,
                        id: row.get(4)?,
                    },
                ))
            })
            .map_err(sql_error)?;
        rows.map(|row| {
            let (run, resource) = row.map_err(sql_error)?;
            let run = Uuid::parse_str(&run)
                .map_err(|_| registry_error("Invalid registry run identity."))?;
            Ok((run, resource))
        })
        .collect()
    }

    pub fn evidence(&self, run: &RunIdentity, phase: &str, evidence: &Evidence) -> Result<()> {
        let encoded = serde_json::to_string(evidence)
            .map_err(|_| registry_error("Could not encode validation evidence."))?;
        self.db.execute(
            "INSERT INTO evidence VALUES (?1,?2,?3) ON CONFLICT(run,phase) DO UPDATE SET result=excluded.result",
            params![run.run, phase, encoded],
        ).map_err(sql_error)?;
        Ok(())
    }

    pub fn finish(&self, run: &RunIdentity, state: &str) -> Result<()> {
        self.db
            .execute(
                "UPDATE runs SET state=?2, finished_at=unixepoch() WHERE id=?1 AND state='running'",
                params![run.run, state],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn cleanup(
        &mut self,
        run: &RunIdentity,
        resource: &Resource,
        action: &str,
        removed: bool,
    ) -> Result<()> {
        let tx = self.db.transaction().map_err(sql_error)?;
        if removed {
            tx.execute(
                "UPDATE resources SET state='removed' WHERE run=?1 AND role=?2",
                params![run.run, resource.role],
            )
            .map_err(sql_error)?;
        }
        tx.execute(
            "INSERT INTO cleanup(run,role,action) VALUES (?1,?2,?3)",
            params![run.run, resource.role, action],
        )
        .map_err(sql_error)?;
        tx.commit().map_err(sql_error)?;
        Ok(())
    }
}

pub(super) fn state_path(path: Option<&Path>) -> Result<PathBuf> {
    let path = match path {
        Some(path) => path.to_owned(),
        None => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".agentflow"))
            .ok_or_else(|| registry_error("Execution state directory is required."))?,
    };
    if !path.is_absolute() {
        return Err(registry_error("Execution state path must be absolute."));
    }
    let parent = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .ok_or_else(|| registry_error("Execution state parent directory is inaccessible."))?;
    let name = path
        .file_name()
        .ok_or_else(|| registry_error("Execution state directory name is missing."))?;
    Ok(parent.join(name))
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| registry_error("Registry paths must be UTF-8."))
}

fn sql_error(_: rusqlite::Error) -> Error {
    registry_error("SQLite could not read or update the execution registry.")
}

fn registry_error(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
