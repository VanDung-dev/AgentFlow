use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::{
        registry::{Registry, exclusive_lock},
        snapshot::{read_session, sha256},
    },
    git::Git,
    project::{self, Project},
    worktree::{self, Session, WorkspaceState},
};

const PENDING: &str = "migration.pending.json";
const COMPLETE: &str = "migration.complete.json";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Entry {
    pub session_id: Uuid,
    pub manifest: Option<PathBuf>,
    pub state: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Fingerprint {
    revision: String,
    index: String,
    contents: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MoveSession {
    old: Session,
    fingerprints: Vec<Fingerprint>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Journal {
    source: PathBuf,
    project: Project,
    moves: Vec<MoveSession>,
    entries: Vec<Entry>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub source: PathBuf,
    pub destination: PathBuf,
    pub project_id: Option<Uuid>,
    pub applied: bool,
    pub sessions: Vec<Entry>,
    pub historical_logs: &'static str,
}

impl Journal {
    fn report(&self, applied: bool) -> Report {
        let mut sessions = self.entries.clone();
        if applied {
            for entry in &mut sessions {
                if entry.state == "eligible" {
                    entry.state = "migrated".into();
                    entry.manifest = Some(destination_manifest(&self.project, entry.session_id));
                }
            }
        }
        Report {
            schema_version: 1,
            source: self.source.clone(),
            destination: self.project.state_root.clone(),
            project_id: Some(self.project.project_id),
            applied,
            sessions,
            historical_logs: "unavailable_when_discarded_by_legacy_runtime",
        }
    }
}

/// Explicit project-filtered migration. The source registry and manifests remain
/// available as historical records; the journal is the authority during relocation.
pub async fn run(
    invocation: &Path,
    selected: &Path,
    config: &Config,
    source: &Path,
    workspace_root: Option<&Path>,
    apply: bool,
) -> Result<Report> {
    let source = source
        .canonicalize()
        .map_err(|_| invalid("Legacy state directory is inaccessible."))?;
    project::reject_legacy_override(&source)?;
    let destination = invocation.join(".agentflow");
    if source == destination || destination.starts_with(&source) || source.starts_with(&destination)
    {
        return Err(invalid(
            "Migration source and destination must be independent state directories.",
        ));
    }
    let git = Git::new(selected, config.git_timeout())?;
    let repository = git.root().await?;
    let common = git.common_dir().await?;
    let mut legacy = Registry::open(Some(&source), false)?;
    if apply {
        legacy.exclusive()?;
    }
    let existing = project::read_binding(&destination)?;
    let legacy_id = legacy
        .connection()
        .query_row(
            "SELECT id FROM projects WHERE git_common_dir=?1",
            [utf8(&common)?],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?
        .map(|id| Uuid::parse_str(&id).map_err(|_| invalid("Invalid legacy project ID.")))
        .transpose()?;
    let id = legacy_id
        .or_else(|| existing.as_ref().map(|project| project.project_id))
        .unwrap_or_else(Uuid::new_v4);
    let target = Project {
        schema_version: 1,
        project_id: id,
        invocation_directory: invocation.to_owned(),
        state_root: destination.clone(),
        repository,
        git_common_dir: common,
    };
    if existing.as_ref().is_some_and(|project| project != &target) {
        return Err(invalid(
            "The destination project binding differs from the legacy project. Select an unused invocation directory.",
        ));
    }
    if let Some(journal) = load(&destination.join(COMPLETE))? {
        verify_journal(&journal, &source, &target)?;
        return Ok(journal.report(true));
    }
    let pending = load(&destination.join(PENDING))?;
    let journal = if let Some(journal) = pending {
        verify_journal(&journal, &source, &target)?;
        journal
    } else {
        let (moves, entries) = plan(&mut legacy, &target, workspace_root, config).await?;
        Journal {
            source: source.clone(),
            project: target,
            moves,
            entries,
        }
    };
    if !apply || journal.moves.is_empty() {
        return Ok(journal.report(false));
    }
    let target =
        project::resolve_migration(invocation, selected, config, journal.project.project_id)
            .await?;
    let mut destination_db = Registry::open(Some(&target.state_root), false)?;
    destination_db.exclusive()?;
    let mut leases = Vec::new();
    leases.push(legacy.quality_lease(&target.git_common_dir)?);
    for movement in &journal.moves {
        let current = read_session(&movement.old.manifest)?;
        if serde_json::to_vec(&current).ok() != serde_json::to_vec(&movement.old).ok()
            || movement.fingerprints.len() != movement.old.worktrees.len()
            || current.repository != target.repository
            || current.git_common_dir != target.git_common_dir
        {
            return Err(invalid(
                "Legacy ownership records changed after the migration preview.",
            ));
        }
        verify_registry_session(legacy.connection(), &current, &target)?;
        if active(legacy.connection(), movement.old.session_id)? {
            return Err(invalid(
                "A selected session became active or ambiguous; its migration is preserved for retry.",
            ));
        }
        leases.push(legacy.orchestration_lease(movement.old.session_id)?);
        leases.push(exclusive_lock(
            &movement
                .old
                .manifest
                .parent()
                .expect("validated session directory")
                .join("worktree.lock"),
        )?);
    }
    let journal_path = target.state_root.join(PENDING);
    if !journal_path.exists() {
        let count: i64 = destination_db.connection().query_row("SELECT (SELECT count(*) FROM sessions)+(SELECT count(*) FROM orchestration_sessions)+(SELECT count(*) FROM quality_sessions)", [], |row| row.get(0)).map_err(sql)?;
        if count != 0
            || fs::read_dir(target.worktree_root())
                .map_err(io)?
                .next()
                .is_some()
        {
            return Err(invalid(
                "Migration requires a destination without existing sessions.",
            ));
        }
        save(&journal_path, &journal)?;
    }
    for movement in &journal.moves {
        relocate(&git, &target, movement, config).await?;
    }
    import(&mut destination_db, &journal)?;
    fs::rename(&journal_path, target.state_root.join(COMPLETE)).map_err(io)?;
    File::open(&target.state_root)
        .and_then(|file| file.sync_all())
        .map_err(io)?;
    Ok(journal.report(true))
}

fn verify_journal(journal: &Journal, source: &Path, target: &Project) -> Result<()> {
    if journal.source != source || journal.project != *target {
        return Err(invalid(
            "Migration journal belongs to another source or destination.",
        ));
    }
    Ok(())
}

async fn plan(
    legacy: &mut Registry,
    project: &Project,
    workspace_root: Option<&Path>,
    config: &Config,
) -> Result<(Vec<MoveSession>, Vec<Entry>)> {
    let mut paths: BTreeMap<Uuid, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut selected = BTreeSet::new();
    let mut parents = BTreeMap::new();
    let mut unknown = BTreeMap::new();
    let common = utf8(&project.git_common_dir)?;
    let db = legacy.connection();
    for (id, path) in rows(
        db,
        "SELECT s.id,s.manifest FROM sessions s JOIN projects p ON p.id=s.project WHERE p.git_common_dir=?1",
        [common],
    )? {
        selected.insert(id);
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
        selected.insert(id);
        paths.entry(id).or_default().extend(path);
    }
    for (id, path) in rows(
        db,
        "SELECT id,manifest FROM orchestration_sessions WHERE ?1 IS NOT NULL",
        [common],
    )? {
        let manifest = path.as_ref().and_then(|path| read_session(path).ok());
        if selected.contains(&id)
            || manifest
                .as_ref()
                .is_some_and(|session| session.git_common_dir == project.git_common_dir)
        {
            selected.insert(id);
            paths.entry(id).or_default().extend(path);
        } else if manifest.is_none() {
            unknown.insert(id,Entry{session_id:id,manifest:path,state:"retained".into(),reason:Some("Legacy orchestration manifest is unavailable; its repository association cannot be verified.".into())});
        }
    }
    {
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
        for row in rows {
            let (id, parent, path) = row.map_err(sql)?;
            let id = parse_id(&id)?;
            let parent = parse_id(&parent)?;
            parents.insert(id, parent);
            selected.insert(id);
            paths.entry(id).or_default().insert(path.into());
        }
    }
    if let Some(root) = workspace_root {
        let root = root.canonicalize().map_err(io)?;
        project::reject_legacy_override(&root)?;
        for entry in fs::read_dir(root).map_err(io)? {
            let path = entry.map_err(io)?.path().join("session.json");
            if let Ok(session) = read_session(&path)
                && session.git_common_dir == project.git_common_dir
            {
                selected.insert(session.session_id);
                paths
                    .entry(session.session_id)
                    .or_default()
                    .insert(session.manifest);
            }
        }
    }
    let git = Git::new(&project.repository, config.git_timeout())?;
    for registration in git.worktrees().await? {
        let Some(id) = registration
            .branch
            .as_deref()
            .and_then(|branch| branch.strip_prefix("refs/heads/agentflow/"))
            .and_then(|rest| rest.split_once('/'))
            .and_then(|(id, _)| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        if selected.contains(&id) || project::reject_legacy_override(&registration.path).is_err() {
            continue;
        }
        unknown.entry(id).or_insert(Entry{session_id:id,manifest:Some(registration.path.with_file_name("session.json")),state:"retained".into(),reason:Some("Registered worktree lacks a selected registry record. Supply its verified legacy workspace root to include it.".into())});
    }
    let mut moves = Vec::new();
    let mut entries: Vec<_> = unknown
        .into_iter()
        .filter(|(id, _)| !selected.contains(id))
        .map(|(_, entry)| entry)
        .collect();
    for id in selected {
        let candidates = paths.remove(&id).unwrap_or_default();
        let path = candidates.iter().next().cloned();
        let mut entry = Entry {
            session_id: id,
            manifest: path.clone(),
            state: "retained".into(),
            reason: None,
        };
        let result = async {
            if candidates.len() != 1 {
                return Err(invalid("Missing or conflicting manifest references."));
            }
            if active(legacy.connection(), id)? {
                return Err(invalid(
                    "Session has live or unresolved execution, tasks, or quality state.",
                ));
            }
            let _lease = legacy.orchestration_lease(id)?;
            let old = read_session(path.as_ref().expect("one manifest"))?;
            let _worktree = exclusive_lock(
                &old.manifest
                    .parent()
                    .expect("session directory")
                    .join("worktree.lock"),
            )?;
            if old.session_id != id
                || old.project.is_some()
                || old.git_common_dir != project.git_common_dir
                || old.repository != project.repository
            {
                return Err(invalid(
                    "Legacy manifest does not match the selected checkout and session.",
                ));
            }
            if old
                .worktrees
                .iter()
                .any(|worker| worker.state != WorkspaceState::Created)
            {
                return Err(invalid("Legacy session has incomplete worktrees."));
            }
            verify_registry_session(legacy.connection(), &old, project)?;
            let mut fingerprints = Vec::new();
            for worker in &old.worktrees {
                fingerprints
                    .push(fingerprint(&worker.path, &worker.branch, project, config).await?);
            }
            Ok(MoveSession { old, fingerprints })
        }
        .await;
        match result {
            Ok(movement) => {
                entry.state = "eligible".into();
                moves.push(movement);
            }
            Err(error) => entry.reason = Some(error.message),
        }
        entries.push(entry);
    }
    let mut retained: BTreeSet<_> = entries
        .iter()
        .filter(|entry| entry.state != "eligible")
        .map(|entry| entry.session_id)
        .collect();
    for (child, parent) in &parents {
        if retained.contains(child) {
            retained.insert(*parent);
        }
    }
    for (child, parent) in &parents {
        if retained.contains(parent) {
            retained.insert(*child);
        }
    }
    moves.retain(|movement| !retained.contains(&movement.old.session_id));
    for entry in &mut entries {
        if entry.state == "eligible" && retained.contains(&entry.session_id) {
            entry.state = "retained".into();
            entry.reason =
                Some("Related source session or integration candidate is unresolved.".into());
        }
    }
    Ok((moves, entries))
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

fn active(db: &rusqlite::Connection, id: Uuid) -> Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM runs r WHERE r.session=?1 AND (r.state='running' OR EXISTS(SELECT 1 FROM resources o WHERE o.run=r.id AND o.state!='removed') OR EXISTS(SELECT 1 FROM reservations a WHERE a.run=r.id AND a.released_at IS NULL))) OR EXISTS(SELECT 1 FROM orchestration_tasks WHERE session=?1 AND state NOT IN ('passed','failed','cancelled','blocked')) OR EXISTS(SELECT 1 FROM quality_assessments WHERE session=?1 AND finished_at IS NULL AND interrupted_at IS NULL) OR EXISTS(SELECT 1 FROM integration_candidates WHERE id=?1 AND state IN ('provisioning','merging'))", [id.to_string()], |row| row.get(0)).map_err(sql)
}

fn verify_registry_session(
    db: &rusqlite::Connection,
    session: &Session,
    project: &Project,
) -> Result<()> {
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

async fn fingerprint(
    path: &Path,
    branch: &str,
    project: &Project,
    config: &Config,
) -> Result<Fingerprint> {
    if path.canonicalize().ok().as_deref() != Some(path) {
        return Err(invalid("Worktree path is missing or redirected."));
    }
    let git = Git::new(path, config.git_timeout())?;
    let revision = git.head().await?;
    if git.root().await? != path
        || git.common_dir().await? != project.git_common_dir
        || !git.worktrees().await?.iter().any(|tree| {
            tree.path == path
                && tree.head.as_ref() == Some(&revision)
                && tree.branch.as_deref() == Some(&format!("refs/heads/{branch}"))
                && !tree.prunable
                && !tree.locked
                && !tree.bare
        })
    {
        return Err(invalid(
            "Worktree registration, branch, or revision cannot be verified.",
        ));
    }
    let output = git
        .run(
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            "migration index path",
        )
        .await?;
    let index = std::str::from_utf8(&output)
        .map_err(|_| invalid("Invalid Git index path."))?
        .trim_end_matches('\n');
    let index = file_hash(Path::new(index))?;
    let contents = tree_hash(path)?;
    Ok(Fingerprint {
        revision,
        index,
        contents,
    })
}

fn file_hash(path: &Path) -> Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(invalid("Migration requires regular files."));
    }
    let mut digest = Sha256::new();
    let mut bytes = [0; 65536];
    loop {
        let count = file.read(&mut bytes).map_err(io)?;
        if count == 0 {
            break;
        }
        digest.update(&bytes[..count]);
    }
    Ok(hex_digest(digest))
}

fn tree_hash(path: &Path) -> Result<String> {
    fn visit(root: &Path, path: &Path, digest: &mut Sha256) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(path)
            .map_err(io)?
            .collect::<std::io::Result<_>>()
            .map_err(io)?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if path == root.join(".git") {
                continue;
            }
            let meta = fs::symlink_metadata(&path).map_err(io)?;
            let name = path
                .strip_prefix(root)
                .expect("walked tree")
                .as_os_str()
                .as_bytes();
            digest.update((name.len() as u64).to_le_bytes());
            digest.update(name);
            digest.update(meta.mode().to_le_bytes());
            if meta.is_dir() {
                visit(root, &path, digest)?;
            } else if meta.is_file() {
                digest.update(file_hash(&path)?.as_bytes());
            } else if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).map_err(io)?;
                digest.update((target.as_os_str().as_bytes().len() as u64).to_le_bytes());
                digest.update(target.as_os_str().as_bytes());
            } else {
                return Err(invalid(
                    "Worktree contains a special file; migrate it manually.",
                ));
            }
        }
        Ok(())
    }
    let mut digest = Sha256::new();
    visit(path, path, &mut digest)?;
    Ok(hex_digest(digest))
}

fn hex_digest(digest: Sha256) -> String {
    use std::fmt::Write as _;
    let mut value = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(value, "{byte:02x}").expect("writing to a string is infallible");
    }
    value
}

fn destination_manifest(project: &Project, id: Uuid) -> PathBuf {
    project
        .worktree_root()
        .join(format!("session-{}", id.simple()))
        .join("session.json")
}

async fn relocate(
    git: &Git,
    project: &Project,
    movement: &MoveSession,
    config: &Config,
) -> Result<()> {
    let mut session = movement.old.clone();
    session.project = Some(project.clone());
    session.manifest = destination_manifest(project, session.session_id);
    let directory = session.manifest.parent().expect("session directory");
    project::private_directory(directory, true)?;
    let _lease = exclusive_lock(&directory.join("worktree.lock"))?;
    for (worker, expected) in session.worktrees.iter_mut().zip(&movement.fingerprints) {
        let destination = directory.join(&worker.worker_id);
        let before = worker.path.clone();
        let list = git.worktrees().await?;
        let old = list.iter().any(|tree| tree.path == before);
        let new = list.iter().any(|tree| tree.path == destination);
        if old && !new && !destination.exists() {
            verify_fingerprint(
                &fingerprint(&before, &worker.branch, project, config).await?,
                expected,
            )?;
            git.run(
                &[
                    "worktree",
                    "move",
                    "--",
                    utf8(&before)?,
                    utf8(&destination)?,
                ],
                "legacy worktree relocation",
            )
            .await?;
        } else if old || !new || before.exists() {
            return Err(invalid(
                "Worktree move is ambiguous. Preserve both paths and inspect the migration journal.",
            ));
        }
        verify_fingerprint(
            &fingerprint(&destination, &worker.branch, project, config).await?,
            expected,
        )?;
        worker.path = destination;
    }
    worktree::persist(directory, &session)?;
    Ok(())
}

fn verify_fingerprint(current: &Fingerprint, expected: &Fingerprint) -> Result<()> {
    if current.revision != expected.revision
        || current.index != expected.index
        || current.contents != expected.contents
    {
        return Err(invalid(
            "Worktree revision, index or contents changed during migration; all data is preserved.",
        ));
    }
    Ok(())
}

fn import(destination: &mut Registry, journal: &Journal) -> Result<()> {
    let db = destination.connection();
    let journal_id = sha256(
        &serde_json::to_vec(journal).map_err(|_| invalid("Could not encode migration journal."))?,
    );
    db.execute_batch("CREATE TABLE IF NOT EXISTS migration_imports (id TEXT PRIMARY KEY) STRICT;")
        .map_err(sql)?;
    if db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM migration_imports WHERE id=?1)",
            [&journal_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql)?
    {
        return Ok(());
    }
    db.execute(
        "ATTACH DATABASE ?1 AS legacy",
        [utf8(&journal.source.join("registry.sqlite3"))?],
    )
    .map_err(sql)?;
    let result = (|| -> Result<()> {
        let tx = db.transaction().map_err(sql)?;
        tx.execute_batch("CREATE TEMP TABLE migration_sessions(id TEXT PRIMARY KEY, manifest TEXT NOT NULL); CREATE TEMP TABLE migration_workers(session TEXT, id TEXT, workspace TEXT NOT NULL, PRIMARY KEY(session,id));").map_err(sql)?;
        for movement in &journal.moves {
            let id = movement.old.session_id.to_string();
            let manifest = destination_manifest(&journal.project, movement.old.session_id);
            tx.execute(
                "INSERT INTO migration_sessions VALUES(?1,?2)",
                params![id, utf8(&manifest)?],
            )
            .map_err(sql)?;
            for worker in &movement.old.worktrees {
                tx.execute(
                    "INSERT INTO migration_workers VALUES(?1,?2,?3)",
                    params![
                        id,
                        worker.worker_id,
                        utf8(&manifest.with_file_name(&worker.worker_id))?
                    ],
                )
                .map_err(sql)?;
            }
        }
        tx.execute_batch(include_str!("migration.sql"))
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
        tx.execute("INSERT INTO migration_imports VALUES(?1)", [&journal_id])
            .map_err(sql)?;
        tx.execute_batch("DROP TABLE migration_workers; DROP TABLE migration_sessions;")
            .map_err(sql)?;
        tx.commit().map_err(sql)
    })();
    let detach = db.execute_batch("DETACH DATABASE legacy").map_err(sql);
    result.and(detach)
}

fn save(path: &Path, journal: &Journal) -> Result<()> {
    let directory = path.parent().expect("journal parent");
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(io)?;
    serde_json::to_writer_pretty(file.as_file_mut(), journal)
        .map_err(|_| invalid("Could not encode migration journal."))?;
    file.write_all(b"\n")
        .and_then(|_| file.as_file().sync_all())
        .map_err(io)?;
    file.persist_noclobber(path)
        .map_err(|_| invalid("Migration journal already exists."))?;
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(io)
}

fn load(path: &Path) -> Result<Option<Journal>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(error)),
    };
    let info = file.metadata().map_err(io)?;
    // SAFETY: geteuid has no inputs or side effects.
    if !info.is_file()
        || info.nlink() != 1
        || info.uid() != unsafe { libc::geteuid() }
        || info.mode() & 0o077 != 0
        || info.len() > 16 * 1024 * 1024
    {
        return Err(invalid("Invalid private migration journal."));
    }
    serde_json::from_reader(file.take(16 * 1024 * 1024 + 1))
        .map(Some)
        .map_err(|_| invalid("Invalid migration journal."))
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
fn io(_: std::io::Error) -> Error {
    Error::new(
        ErrorCode::Io,
        "Could not read or persist migration state; the journal and source data are preserved.",
    )
}
