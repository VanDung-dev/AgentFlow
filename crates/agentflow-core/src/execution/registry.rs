use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    resources::{Budget, Level, Report, Reservation, Sample, deferred},
};

use super::{Evidence, RunIdentity, snapshot::Source};

const SCHEMA: &str = include_str!("schema.sql");

pub(crate) struct Registry {
    db: Connection,
    _lock: File,
    directory: PathBuf,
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
        private_directory(&directory, create)?;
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
        let lock = private_file(&directory.join("execution.lock"))?;
        lock_file(&lock, libc::LOCK_SH)?;
        let path = directory.join("registry.sqlite3");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|_| registry_error("Could not open the SQLite registry."))?;
        if !file.metadata().is_ok_and(|info| {
            info.is_file() && info.uid() == owner && info.mode() & 0o077 == 0 && info.nlink() == 1
        }) {
            return Err(registry_error(
                "The SQLite registry must be a private regular file.",
            ));
        }
        for name in [
            "registry.sqlite3-journal",
            "registry.sqlite3-wal",
            "registry.sqlite3-shm",
        ] {
            match fs::symlink_metadata(directory.join(name)) {
                Ok(info)
                    if !(info.is_file()
                        && info.uid() == owner
                        && info.mode() & 0o077 == 0
                        && info.nlink() == 1) =>
                {
                    return Err(registry_error(
                        "An SQLite sidecar is not a private regular file.",
                    ));
                }
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(lock_io(error));
                }
                _ => {}
            }
        }
        let mut db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql_error)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(sql_error)?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;",
        )
        .map_err(sql_error)?;
        let migration = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let version: u32 = migration
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sql_error)?;
        match version {
            0 if create => {
                let schema = SCHEMA
                    .trim()
                    .strip_prefix("BEGIN IMMEDIATE;")
                    .and_then(|sql| sql.strip_suffix("COMMIT;"))
                    .ok_or_else(|| registry_error("Invalid registry initialization schema."))?;
                migration.execute_batch(schema).map_err(sql_error)?;
                migration
                    .execute_batch(include_str!("resources.sql"))
                    .map_err(sql_error)?;
                migration
                    .execute_batch(include_str!("../orchestration/schema.sql"))
                    .map_err(sql_error)?;
            }
            1 => {
                migration
                    .execute_batch(include_str!("resources.sql"))
                    .map_err(sql_error)?;
                migration
                    .execute_batch(include_str!("../orchestration/schema.sql"))
                    .map_err(sql_error)?;
            }
            2 => migration
                .execute_batch(include_str!("../orchestration/schema.sql"))
                .map_err(sql_error)?,
            3..=5 => {}
            _ => {
                return Err(registry_error(
                    "Unsupported or uninitialized execution registry schema.",
                ));
            }
        }
        if version < 4 {
            migration
                .execute_batch(include_str!("../quality/schema.sql"))
                .map_err(sql_error)?;
        }
        if version < 5 {
            migration
                .execute_batch(include_str!("../recovery/schema.sql"))
                .map_err(sql_error)?;
        }
        migration.commit().map_err(sql_error)?;
        Ok(Self {
            db,
            _lock: lock,
            directory,
        })
    }

    pub(crate) fn connection(&mut self) -> &mut Connection {
        &mut self.db
    }

    pub(crate) fn orchestration_lease(&self, id: Uuid) -> Result<File> {
        exclusive_lock(&self.directory.join(format!("session-{id}.lock")))
    }

    pub(crate) fn quality_lease(&self, common_dir: &Path) -> Result<File> {
        let id = super::snapshot::sha256(utf8(common_dir)?.as_bytes());
        let file = private_file(&self.directory.join(format!("quality-{id}.lock")))?;
        lock_file(&file, libc::LOCK_EX)?;
        Ok(file)
    }

    pub fn register(
        &mut self,
        source: &Source,
        mut identity: RunIdentity,
        config: &Config,
        reservation: Reservation,
        sampled: &Report,
    ) -> Result<RunIdentity> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let policy = active_policy(&tx, config)?;
        let (used, unknown) = totals(&tx)?;
        if unknown != 0 {
            return Err(deferred(
                "Execution deferred until legacy or interrupted allocations with unknown limits are reconciled.",
            ));
        }
        let current = current_report(&tx, &identity.engine)?.ok_or_else(|| {
            deferred("Execution deferred because no resource sample is available.")
        })?;
        let max_age = config.resources.monitor_interval_seconds * 3000;
        if crate::resources::now_ms().saturating_sub(sampled.sample.measured_at_ms) > max_age
            || crate::resources::now_ms().saturating_sub(current.sample.measured_at_ms) > max_age
        {
            return Err(deferred(
                "Execution deferred because the resource sample is stale.",
            ));
        }
        current.admit(used, reservation)?;
        sampled.admit(used, reservation)?;
        let worker_reserved: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runs r JOIN reservations a ON a.run=r.id
             WHERE r.session=?1 AND r.worker=?2 AND a.released_at IS NULL)",
                params![identity.session, identity.worker],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if worker_reserved {
            return Err(deferred(
                "This worker already holds a resource reservation.",
            ));
        }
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
            "INSERT INTO sessions(id,project,repo,base,manifest) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(id) DO UPDATE SET manifest=excluded.manifest WHERE sessions.manifest IS NULL",
            params![
                identity.session,
                identity.project,
                utf8(&source.session.repository)?,
                source.session.base_commit,
                utf8(&source.session.manifest)?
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
             WHERE s.id=?1 AND s.project=?2 AND s.repo=?3 AND s.base=?4 AND w.id=?5 AND w.workspace=?6 AND w.branch=?7 AND s.manifest=?8)",
            params![identity.session, identity.project, utf8(&source.session.repository)?,
                source.session.base_commit, identity.worker, utf8(&source.workspace)?, source.branch, utf8(&source.session.manifest)?],
            |row| row.get(0),
        ).map_err(sql_error)?;
        if !valid {
            return Err(registry_error(
                "Worktree ownership conflicts with the registered session.",
            ));
        }
        let limits = serde_json::to_string(&config.execution)
            .map_err(|_| registry_error("Could not encode resource limits."))?;
        tx.execute(
            "INSERT INTO runs(id,engine,project,session,worker,revision,snapshot,base_image,limits,build_script,test_script,state)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,'running')",
            params![identity.run, identity.engine, identity.project, identity.session, identity.worker,
                source.revision, "", identity.base_image, limits, identity.build_script, identity.test_script],
        ).map_err(sql_error)?;
        tx.execute("INSERT INTO reservations(run,priority,cpu_millis,memory_bytes,storage_bytes,policy) VALUES (?1,?2,?3,?4,?5,?6)",
            params![identity.run, reservation.priority, sql_i64(reservation.cpu_millis)?, sql_i64(reservation.memory_bytes)?, sql_i64(reservation.storage_bytes)?, policy])
            .map_err(sql_error)?;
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

    pub fn lease(&self, id: Uuid) -> Result<File> {
        exclusive_lock(&self.directory.join(format!("run-{id}.lock")))
    }

    pub async fn host_domain(&self) -> Result<File> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                registry_error("An absolute home directory is required for host admission.")
            })?;
        let path = home.join(".agentflow-admission");
        private_directory(&path, true)?;
        let gate = private_file(&path.join("gate.lock"))?;
        tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                match lock_file(&gate, libc::LOCK_EX) {
                    Err(error) if error.code == ErrorCode::Busy => {
                        tokio::time::sleep(Duration::from_millis(5)).await
                    }
                    result => return result,
                }
            }
        })
        .await
        .map_err(|_| deferred("Host admission coordination is busy."))??;
        let mut domain = private_file(&path.join("domain.lock"))?;
        let state = utf8(&self.directory)?;
        if lock_file(&domain, libc::LOCK_EX).is_ok() {
            domain
                .set_len(0)
                .and_then(|()| domain.write_all(state.as_bytes()))
                .map_err(lock_io)?;
            lock_file(&domain, libc::LOCK_SH)?;
        } else {
            lock_file(&domain, libc::LOCK_SH)?;
            let mut registered = String::new();
            (&domain)
                .take(16 * 1024)
                .read_to_string(&mut registered)
                .map_err(lock_io)?;
            if registered != state {
                return Err(deferred(
                    "Another AgentFlow state directory already holds the host admission domain.",
                ));
            }
        }
        Ok(domain)
    }

    pub fn set_snapshot(&self, run: &RunIdentity, digest: &str) -> Result<()> {
        self.db
            .execute(
                "UPDATE runs SET snapshot=?2 WHERE id=?1",
                params![run.run, digest],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn observe(&mut self, engine: &str, sample: Sample, config: &Config) -> Result<Report> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        active_policy(&tx, config)?;
        let previous = current_report(&tx, engine)?;
        let mut sample = sample;
        if let Some(old) = previous.as_ref().map(|report| &report.sample) {
            if old.engine_load_sampled_at_ms > sample.engine_load_sampled_at_ms {
                sample.engine_load_sampled_at_ms = old.engine_load_sampled_at_ms;
                sample.engine_container_cpu_millis = old.engine_container_cpu_millis;
                sample.engine_container_memory_bytes = old.engine_container_memory_bytes;
            }
            if old.docker_storage_measured_at_ms > sample.docker_storage_measured_at_ms {
                sample.docker_storage_measured_at_ms = old.docker_storage_measured_at_ms;
                sample
                    .docker_storage_rows
                    .clone_from(&old.docker_storage_rows);
                sample.docker_storage_bytes = old.docker_storage_bytes;
            }
        }
        let report = Report::evaluate(sample, previous.as_ref(), config);
        let json = serde_json::to_string(&report).map_err(json_error)?;
        tx.execute(
            "INSERT INTO resource_status VALUES (?1,?2,?2,?3)
             ON CONFLICT(engine) DO UPDATE SET current_json=excluded.current_json,
               published_json=CASE WHEN excluded.published_at_ms>=published_at_ms+?4 OR ?5
                                   THEN excluded.current_json ELSE published_json END,
               published_at_ms=CASE WHEN excluded.published_at_ms>=published_at_ms+?4 OR ?5
                                    THEN excluded.published_at_ms ELSE published_at_ms END",
            params![
                engine,
                json,
                sql_i64(report.sample.measured_at_ms)?,
                sql_i64(config.resources.report_interval_seconds * 1000)?,
                previous
                    .as_ref()
                    .is_none_or(|old| old.state != report.state)
            ],
        )
        .map_err(sql_error)?;
        if report.pressure.level() == Level::Critical {
            let axis = report.pressure.critical_axis();
            tx.execute(
                "UPDATE reservations SET cancel_axis=?2 WHERE run=(
                   SELECT a.run FROM reservations a JOIN runs r ON r.id=a.run
                   WHERE a.released_at IS NULL AND r.state='running' AND r.engine=?1 AND a.cancel_axis IS NULL
                   AND NOT EXISTS(SELECT 1 FROM reservations z JOIN runs t ON t.id=z.run
                       WHERE t.engine=?1 AND t.state='running' AND z.released_at IS NULL AND z.cancel_axis IS NOT NULL)
                   ORDER BY a.priority, CASE ?2 WHEN 'storage' THEN a.storage_bytes
                       WHEN 'memory' THEN a.memory_bytes ELSE a.cpu_millis END DESC, r.started_at DESC, a.run
                   LIMIT 1)",
                params![engine, axis],
            ).map_err(sql_error)?;
        }
        tx.commit().map_err(sql_error)?;
        Ok(report)
    }

    pub fn latest(&self, engine: &str) -> Result<Option<Report>> {
        current_report(&self.db, engine)
    }

    pub fn telemetry_lease(&self) -> Result<File> {
        let file = private_file(&self.directory.join("telemetry.lock"))?;
        lock_file(&file, libc::LOCK_EX)?;
        Ok(file)
    }

    pub fn cancel_axis(&self, run: &RunIdentity) -> Result<Option<String>> {
        self.db
            .query_row(
                "SELECT cancel_axis FROM reservations WHERE run=?1",
                [&run.run],
                |row| row.get(0),
            )
            .map_err(sql_error)
    }

    pub fn pressure_victim(&self, engine: &str) -> Result<Option<(RunIdentity, String)>> {
        let id: Option<String> = self.db.query_row(
            "SELECT a.run FROM reservations a JOIN runs r ON r.id=a.run
             WHERE r.engine=?1 AND r.state='running' AND a.released_at IS NULL AND a.cancel_axis IS NOT NULL LIMIT 1",
            [engine], |row| row.get(0),
        ).optional().map_err(sql_error)?;
        id.map(|id| {
            self.lookup(
                Uuid::parse_str(&id).map_err(|_| registry_error("Invalid victim run identity."))?,
            )
        })
        .transpose()
    }

    pub fn release(&self, run: &RunIdentity) -> Result<()> {
        self.db.execute(
            "UPDATE reservations SET released_at=unixepoch() WHERE run=?1 AND released_at IS NULL
             AND NOT EXISTS(SELECT 1 FROM resources WHERE run=?1 AND state!='removed')",
            [&run.run],
        ).map_err(sql_error)?;
        Ok(())
    }

    pub fn record_control(
        &self,
        run: &RunIdentity,
        role: &str,
        action: &str,
        value: u32,
    ) -> Result<()> {
        self.db
            .execute(
                "INSERT INTO control_events(run,role,action,value) VALUES (?1,?2,?3,?4)",
                params![run.run, role, action, value],
            )
            .map_err(sql_error)?;
        Ok(())
    }

    pub fn completed_for_cleanup(&self, engine: &str) -> Result<Vec<Uuid>> {
        let mut query = self
            .db
            .prepare(
                "SELECT r.id FROM runs r WHERE r.engine=?1 AND r.state!='running'
             AND EXISTS(SELECT 1 FROM resources x WHERE x.run=r.id AND x.state!='removed')
             ORDER BY coalesce((SELECT max(c.timestamp) FROM cleanup c WHERE c.run=r.id),0),
                      r.finished_at,r.id LIMIT 4",
            )
            .map_err(sql_error)?;
        query
            .query_map([engine], |row| row.get::<_, String>(0))
            .map_err(sql_error)?
            .map(|id| {
                Uuid::parse_str(&id.map_err(sql_error)?)
                    .map_err(|_| registry_error("Invalid cleanup run identity."))
            })
            .collect()
    }

    pub(super) fn recovery_runs(&self, engine: Option<&str>) -> Result<Vec<Uuid>> {
        let mut query = self
            .db
            .prepare(
                "SELECT r.id FROM runs r WHERE (?1 IS NULL OR r.engine=?1) AND (state='running'
             OR EXISTS(SELECT 1 FROM resources x WHERE x.run=r.id AND x.state!='removed')
             OR EXISTS(SELECT 1 FROM reservations a WHERE a.run=r.id AND a.released_at IS NULL))
             ORDER BY r.started_at,r.id",
            )
            .map_err(sql_error)?;
        query
            .query_map([engine], |row| row.get::<_, String>(0))
            .map_err(sql_error)?
            .map(|id| {
                Uuid::parse_str(&id.map_err(sql_error)?)
                    .map_err(|_| registry_error("Invalid recovery run identity."))
            })
            .collect()
    }

    pub(super) fn owns_id(&self, engine: &str, kind: &str, id: &str) -> Result<bool> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM resources x JOIN runs r ON r.id=x.run
             WHERE r.engine=?1 AND x.kind=?2 AND x.docker_id=?3 AND x.state!='removed')",
                params![engine, kind, id],
                |row| row.get(0),
            )
            .map_err(sql_error)
    }

    pub fn status(&self) -> Result<super::ResourceStatus> {
        let mut query = self
            .db
            .prepare("SELECT engine,published_json FROM resource_status ORDER BY engine")
            .map_err(sql_error)?;
        let engines = query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sql_error)?
            .map(|row| {
                let (engine_id, value) = row.map_err(sql_error)?;
                let report: Report = serde_json::from_str(&value).map_err(json_error)?;
                Ok(super::EngineStatus {
                    engine_id,
                    sample_age_ms: crate::resources::now_ms()
                        .saturating_sub(report.sample.measured_at_ms),
                    report,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let (reserved, unknown) = totals(&self.db)?;
        Ok(super::ResourceStatus {
            schema_version: 1,
            reserved,
            unknown_reservations: unknown,
            engines,
        })
    }

    pub(super) fn plan(&self, run: &RunIdentity, role: &str, kind: &str) -> Result<Resource> {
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

    pub(super) fn capture(
        &self,
        run: &RunIdentity,
        resource: &mut Resource,
        id: String,
    ) -> Result<()> {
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

    pub(super) fn resources(&self, run: &RunIdentity) -> Result<Vec<Resource>> {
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

    pub(super) fn live_container_candidates(&self, engine: &str) -> Result<Vec<(Uuid, Resource)>> {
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

    pub(super) fn cleanup(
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

fn totals(db: &Connection) -> Result<(Budget, u32)> {
    db.query_row(
        "SELECT count(*),coalesce(sum(cpu_millis),0),coalesce(sum(memory_bytes),0),
                coalesce(sum(storage_bytes),0),coalesce(sum(unknown),0)
         FROM reservations WHERE released_at IS NULL",
        [],
        |row| {
            Ok((
                Budget {
                    workloads: row.get(0)?,
                    cpu_millis: sqlite_counter(row, 1)?,
                    memory_bytes: sqlite_counter(row, 2)?,
                    storage_bytes: sqlite_counter(row, 3)?,
                },
                row.get(4)?,
            ))
        },
    )
    .map_err(sql_error)
}

fn active_policy(db: &Connection, config: &Config) -> Result<String> {
    let policy =
        serde_json::to_string(&(&config.resources, &config.storage)).map_err(json_error)?;
    let different: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reservations WHERE released_at IS NULL AND unknown=0 AND policy!=?1)",
        [&policy], |row| row.get(0),
    ).map_err(sql_error)?;
    if different {
        return Err(deferred(
            "Active workloads use different host resource or storage settings. Use the same scheduling policy.",
        ));
    }
    Ok(policy)
}

fn sql_i64(value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| registry_error("Resource counter exceeds SQLite integer range."))
}

fn sqlite_counter(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn current_report(db: &Connection, engine: &str) -> Result<Option<Report>> {
    let value: Option<String> = db
        .query_row(
            "SELECT current_json FROM resource_status WHERE engine=?1",
            [engine],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    value
        .map(|value| serde_json::from_str(&value).map_err(json_error))
        .transpose()
}

fn private_directory(path: &Path, create: bool) -> Result<()> {
    if create {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(lock_io(error)),
        }
    }
    // SAFETY: geteuid has no input and returns the invoking process's effective user ID.
    let user = unsafe { libc::geteuid() };
    if !fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_dir() && info.mode() & 0o077 == 0 && info.uid() == user)
    {
        return Err(registry_error(
            "The execution directory must be private and owned by the current user.",
        ));
    }
    Ok(())
}

pub(crate) fn exclusive_lock(path: &Path) -> Result<File> {
    let file = private_file(path)?;
    lock_file(&file, libc::LOCK_EX)?;
    Ok(file)
}

fn private_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(lock_io)?;
    // SAFETY: geteuid has no input and returns the invoking process's effective user ID.
    let user = unsafe { libc::geteuid() };
    if !file.metadata().is_ok_and(|info| {
        info.is_file() && info.uid() == user && info.mode() & 0o077 == 0 && info.nlink() == 1
    }) {
        return Err(registry_error("Invalid private lock file."));
    }
    Ok(file)
}

fn lock_file(file: &File, operation: libc::c_int) -> Result<()> {
    // SAFETY: file owns a valid open descriptor for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Err(Error::new(
            ErrorCode::Busy,
            "AgentFlow execution or cleanup already holds the requested lock.",
        ))
    } else {
        Err(lock_io(error))
    }
}

fn lock_io(_: std::io::Error) -> Error {
    registry_error("Could not open or use private execution state.")
}

fn json_error(_: serde_json::Error) -> Error {
    registry_error("Could not encode or decode resource telemetry.")
}

pub(crate) fn state_path(path: Option<&Path>) -> Result<PathBuf> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        resources::{State, now_ms, tests::healthy},
        worktree::Session,
    };

    fn source() -> Source {
        Source {
            session: Session {
                schema_version: 1,
                session_id: Uuid::new_v4(),
                repository: "/fixture".into(),
                git_common_dir: "/fixture/.git".into(),
                base_commit: "fixture-base".into(),
                dirty_policy: Default::default(),
                parent_had_changes: false,
                external_checkout_filters_enabled: false,
                submodules_initialized: false,
                manifest: "/fixture-session/session.json".into(),
                worktrees: Vec::new(),
            },
            workspace: "/fixture-session/worker-01".into(),
            branch: "fixture/worker-01".into(),
            revision: "fixture-revision".into(),
        }
    }

    fn identity(source: &Source, worker: usize) -> RunIdentity {
        RunIdentity {
            run: Uuid::new_v4().to_string(),
            engine: "test-engine".into(),
            project: String::new(),
            session: source.session.session_id.to_string(),
            worker: format!("worker-{worker}"),
            revision: source.revision.clone(),
            base_image: "test-image".into(),
            build_script: "build.sh".into(),
            test_script: "test.sh".into(),
        }
    }

    #[test]
    fn concurrent_admission_respects_budget_and_critical_pressure_targets_low_priority() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path().join("state");
        let source = source();
        let config =
            Config::parse("[resources]\nmax_workloads=8\ncpu_budget_millis=2000\n").unwrap();
        let mut registry = Registry::open(Some(&state), true).unwrap();
        let report = registry
            .observe("test-engine", healthy(now_ms()), &config)
            .unwrap();
        let barrier = std::sync::Barrier::new(5);
        let requests = std::thread::scope(|scope| {
            (0..5)
                .map(|index| {
                    let (state, source, config, report, barrier) =
                        (&state, &source, &config, &report, &barrier);
                    scope.spawn(move || {
                        let mut registry = Registry::open(Some(state), false).unwrap();
                        let priority = (index * 10) as u8;
                        let request = Reservation::new(config, priority);
                        barrier.wait();
                        registry
                            .register(source, identity(source, index), config, request, report)
                            .map(|run| (priority, run))
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut admitted = Vec::new();
        for request in requests {
            match request {
                Ok(run) => admitted.push(run),
                Err(error) => assert_eq!(error.code, ErrorCode::ResourceDeferred, "{error}"),
            }
        }
        assert_eq!(admitted.len(), 2);
        assert_eq!(registry.status().unwrap().reserved.workloads, 2);
        assert_eq!(registry.status().unwrap().reserved.cpu_millis, 2000);
        admitted.sort_by_key(|(priority, _)| *priority);
        let [(_, lower), (_, higher)] = admitted.as_slice() else {
            unreachable!()
        };
        let mut sample = healthy(now_ms());
        sample.kernel_memory_pressure = Some(Level::Critical);
        let view = registry
            .observe("test-engine", sample.clone(), &config)
            .unwrap();
        assert_eq!(view.state, State::Critical);
        assert_eq!(
            registry.cancel_axis(lower).unwrap().as_deref(),
            Some("memory")
        );
        assert_eq!(registry.cancel_axis(higher).unwrap(), None);
        registry
            .observe("test-engine", sample.clone(), &config)
            .unwrap();
        assert_eq!(registry.cancel_axis(higher).unwrap(), None);
        registry.finish(lower, "interrupted").unwrap();
        registry.release(lower).unwrap();
        registry.observe("test-engine", sample, &config).unwrap();
        assert_eq!(
            registry.cancel_axis(higher).unwrap().as_deref(),
            Some("memory")
        );
    }

    #[tokio::test]
    async fn contention_preserves_reservations_and_applies_each_pressure_limit() {
        const WRITERS: usize = 24;
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path().join("state");
        let source = source();
        let config = Config::parse(
            "[resources]\nmax_workloads=8\ncpu_budget_millis=2000\nmonitor_interval_seconds=10\n",
        )
        .unwrap();
        let mut registry = Registry::open(Some(&state), true).unwrap();
        for axis in ["healthy", "cpu", "memory", "storage"] {
            let mut sample = healthy(now_ms());
            match axis {
                "cpu" => sample.host_cpu_used_percent = Some(99.0),
                "memory" => sample.kernel_memory_pressure = Some(Level::Critical),
                "storage" => sample.state_filesystem.as_mut().unwrap().available_bytes = 1024,
                _ => {}
            }
            let report = registry.observe(axis, sample, &config).unwrap();
            if axis != "healthy" {
                assert_eq!(report.state, State::Critical);
                assert_eq!(report.pressure.critical_axis(), axis);
            }
            let barrier = std::sync::Barrier::new(WRITERS);
            let admitted = std::thread::scope(|scope| {
                let threads = (0..WRITERS)
                    .map(|index| {
                        let (state, source, config, report, barrier) =
                            (&state, &source, &config, &report, &barrier);
                        scope.spawn(move || {
                            barrier.wait();
                            let mut registry = Registry::open(Some(state), false).unwrap();
                            let mut run = identity(source, index);
                            run.engine = axis.to_owned();
                            registry.register(
                                source,
                                run,
                                config,
                                Reservation::new(config, 50),
                                report,
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                threads
                    .into_iter()
                    .filter_map(|thread| match thread.join().unwrap() {
                        Ok(run) => Some(run),
                        Err(error) => {
                            assert_eq!(error.code, ErrorCode::ResourceDeferred, "{error}");
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            });
            if axis != "healthy" {
                assert!(admitted.is_empty());
                assert_eq!(registry.status().unwrap().reserved.workloads, 0);
                continue;
            }
            let [healthy, crashed] = admitted.as_slice() else {
                panic!("expected two admitted requests")
            };
            let healthy_id = Uuid::parse_str(&healthy.run).unwrap();
            let crashed_id = Uuid::parse_str(&crashed.run).unwrap();
            let lease = registry.lease(healthy_id).unwrap();
            let pending = registry.plan(crashed, "build", "container").unwrap();
            let view =
                super::super::recovery::reconcile_runs(&mut registry, None, true, true, false)
                    .await
                    .unwrap();
            assert!(
                view.iter()
                    .any(|run| run.id == healthy_id && run.state == "active")
            );
            assert_eq!(registry.lookup(healthy_id).unwrap().1, "running");
            assert_eq!(registry.lookup(crashed_id).unwrap().1, "interrupted");
            assert_eq!(registry.status().unwrap().reserved.workloads, 2);
            drop(lease);
            registry
                .cleanup(crashed, &pending, "fixture_confirmed_removal", true)
                .unwrap();
            super::super::recovery::reconcile_runs(&mut registry, None, true, true, false)
                .await
                .unwrap();
            assert_eq!(registry.status().unwrap().reserved.workloads, 0);
        }
    }

    #[test]
    fn failed_cleanup_audit_rolls_back_resource_state_and_holds_reservation() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path().join("state");
        let source = source();
        let config = Config::default();
        let mut registry = Registry::open(Some(&state), true).unwrap();
        let report = registry
            .observe("test-engine", healthy(now_ms()), &config)
            .unwrap();
        let run = registry
            .register(
                &source,
                identity(&source, 0),
                &config,
                Reservation::new(&config, 50),
                &report,
            )
            .unwrap();
        let mut resource = registry.plan(&run, "build", "container").unwrap();
        registry
            .capture(&run, &mut resource, "a".repeat(64))
            .unwrap();
        registry.finish(&run, "interrupted").unwrap();
        registry
            .connection()
            .execute_batch(
                "CREATE TRIGGER reject_audit BEFORE INSERT ON cleanup
             BEGIN SELECT RAISE(ABORT, 'fixture audit failure'); END;",
            )
            .unwrap();

        let failure = registry
            .cleanup(&run, &resource, "removed", true)
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Registry);
        drop(registry);

        let mut registry = Registry::open(Some(&state), false).unwrap();
        let pending = registry.resources(&run).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, resource.id);
        registry.release(&run).unwrap();
        assert_eq!(registry.status().unwrap().reserved.workloads, 1);
        registry
            .connection()
            .execute_batch("DROP TRIGGER reject_audit")
            .unwrap();

        registry.cleanup(&run, &resource, "absent", true).unwrap();
        registry.release(&run).unwrap();
        assert!(registry.resources(&run).unwrap().is_empty());
        assert_eq!(registry.status().unwrap().reserved.workloads, 0);
        let audit: String = registry
            .connection()
            .query_row(
                "SELECT action FROM cleanup WHERE run=?1 AND role='build'",
                [&run.run],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audit, "absent");
    }

    #[test]
    fn live_run_lease_excludes_cleanup_and_migrates_legacy_registry() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path().join("state");
        private_directory(&state, true).unwrap();
        let path = state.join("registry.sqlite3");
        private_file(&path).unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy.execute_batch(SCHEMA).unwrap();
        drop(legacy);
        let first = Registry::open(Some(&state), true).unwrap();
        let second = Registry::open(Some(&state), false).unwrap();
        let id = Uuid::new_v4();
        let lease = first.lease(id).unwrap();
        assert_eq!(second.lease(id).unwrap_err().code, ErrorCode::Busy);
        drop(lease);
        assert!(second.lease(id).is_ok());
        assert_eq!(second.status().unwrap().reserved.workloads, 0);
    }
}
