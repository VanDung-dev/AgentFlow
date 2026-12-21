use std::{fs::File, path::Path};

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::{
    error::{Error, ErrorCode, Result},
    worktree::Session,
};

use super::model::{Candidate, GateResult, Kind, Member, Statement};

pub(crate) struct Store {
    db: Connection,
    _lock: File,
    session: Uuid,
}

pub(crate) struct Assessment {
    pub id: Uuid,
    pub revision: String,
    pub protected: Vec<String>,
    pub gates: [GateResult; 8],
    pub finished: bool,
}

pub(crate) struct Signed {
    pub statement: Statement,
    pub signature: Vec<u8>,
}

impl Store {
    pub(in crate::runtime) fn from_parts(db: Connection, lock: File, session: Uuid) -> Self {
        Self {
            db,
            _lock: lock,
            session,
        }
    }
    fn db(&mut self) -> &mut Connection {
        &mut self.db
    }

    pub fn bind(&mut self, source: &Session, policy: &str, create: bool) -> Result<()> {
        let session = self.session.to_string();
        let manifest = text_path(&source.manifest)?;
        let git = text_path(&source.git_common_dir)?;
        if create {
            self.db()
                .execute(
                    "INSERT OR IGNORE INTO quality_sessions VALUES (?1,?2,?3,?4,?5)",
                    params![session, manifest, git, source.base_commit, policy],
                )
                .map_err(sql)?;
        }
        let matched: bool = self
            .db()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM quality_sessions WHERE session=?1 AND manifest=?2
              AND common_dir=?3 AND base_revision=?4 AND policy_digest=?5)",
                params![session, manifest, git, source.base_commit, policy],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !matched {
            return Err(Error::new(
                ErrorCode::GateBlocked,
                "This session has no matching quality binding. Initialize it with the trusted policy. Changes to a bound policy invalidate the session.",
            ));
        }
        Ok(())
    }

    pub fn assessments(&mut self) -> AssessmentStore<'_> {
        AssessmentStore {
            db: &mut self.db,
            session: self.session,
        }
    }

    pub fn candidates(&mut self) -> CandidateStore<'_> {
        CandidateStore {
            db: &mut self.db,
            session: self.session,
        }
    }
}

pub(crate) struct AssessmentStore<'a> {
    db: &'a mut Connection,
    session: Uuid,
}

impl AssessmentStore<'_> {
    pub fn begin(
        &mut self,
        subject: &str,
        revision: &str,
        protected: &[String],
        gates: &[GateResult],
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let session = self.session.to_string();
        self.db.execute(
            "INSERT INTO quality_assessments(id,session,subject,revision,protected_paths,gates) VALUES (?1,?2,?3,?4,?5,?6)",
            params![id.to_string(), session, subject, revision, encode(protected)?, encode(gates)?],
        ).map_err(sql)?;
        Ok(id)
    }

    pub fn save(&mut self, id: Uuid, gates: &[GateResult], finished: bool) -> Result<()> {
        let session = self.session.to_string();
        let changed = self.db.execute(
            "UPDATE quality_assessments SET gates=?3,finished_at=CASE WHEN ?4 THEN unixepoch() ELSE NULL END
             WHERE id=?1 AND session=?2 AND finished_at IS NULL AND interrupted_at IS NULL",
            params![id.to_string(), session, encode(gates)?, finished],
        ).map_err(sql)?;
        if changed != 1 {
            return Err(registry("Quality evidence is no longer writable."));
        }
        Ok(())
    }

    pub fn latest(&mut self, subject: &str) -> Result<Option<Assessment>> {
        let session = self.session.to_string();
        let data = self.db.query_row(
            "SELECT id,revision,protected_paths,gates,finished_at IS NOT NULL FROM quality_assessments
             WHERE session=?1 AND subject=?2 ORDER BY seq DESC LIMIT 1",
            params![session, subject], |row| Ok((row.get::<_, String>(0)?, row.get(1)?,
                row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get(4)?)),
        ).optional().map_err(sql)?;
        data.map(|(id, revision, protected, gates, finished)| {
            Ok(Assessment {
                id: uuid(&id)?,
                revision,
                protected: decode(&protected)?,
                gates: decode(&gates)?,
                finished,
            })
        })
        .transpose()
    }

    pub fn signatures(&mut self, assessment: Uuid, kind: Kind) -> Result<Vec<Signed>> {
        let mut query = self.db.prepare(
            "SELECT statement,signature FROM quality_attestations WHERE assessment=?1 AND kind=?2 ORDER BY signer,digest",
        ).map_err(sql)?;
        query
            .query_map(params![assessment.to_string(), kind.key()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(sql)?
            .map(|row| {
                let (statement, signature) = row.map_err(sql)?;
                Ok(Signed {
                    statement: decode(&statement)?,
                    signature,
                })
            })
            .collect()
    }

    pub fn veto(&mut self, subject: &str, revision: &str, kind: Kind) -> Result<bool> {
        let session = self.session.to_string();
        self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM quality_attestations t JOIN quality_assessments a ON t.assessment=a.id
             WHERE a.session=?1 AND a.subject=?2 AND a.revision=?3 AND t.kind=?4 AND t.approved=0)",
            params![session, subject, revision, kind.key()], |row| row.get(0),
        ).map_err(sql)
    }

    pub fn record(
        &mut self,
        statement: &Statement,
        document: &[u8],
        signature: &[u8],
    ) -> Result<()> {
        let message = std::str::from_utf8(document)
            .map_err(|_| registry("Signed statement is not UTF-8."))?;
        let digest = crate::foundation::digest::sha256(encode(statement)?.as_bytes());
        self.db
            .execute(
                "INSERT OR IGNORE INTO quality_attestations VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    statement.assessment.to_string(),
                    statement.kind.key(),
                    statement.signer,
                    digest,
                    statement.approve,
                    message,
                    signature
                ],
            )
            .map_err(sql)?;
        Ok(())
    }
}

pub(crate) struct CandidateStore<'a> {
    db: &'a mut Connection,
    session: Uuid,
}

impl CandidateStore<'_> {
    pub fn plan_candidate(
        &mut self,
        id: Uuid,
        manifest: &Path,
        base: &str,
        members: &[Member],
        provenance: Option<&crate::git::Provenance>,
    ) -> Result<Candidate> {
        let session = self.session.to_string();
        self.db
            .execute(
                "INSERT INTO integration_candidates(id,session,manifest,members,revision,state,provenance)
             VALUES (?1,?2,?3,?4,?5,'provisioning',?6)",
                params![
                    id.to_string(),
                    session,
                    text_path(manifest)?,
                    encode(members)?,
                    base, provenance.map(encode).transpose()?
                ],
            )
            .map_err(sql)?;
        self.candidate(id)
    }

    pub fn candidate(&mut self, id: Uuid) -> Result<Candidate> {
        let session = self.session;
        let row = self.db.query_row(
            "SELECT manifest,members,next_member,revision,state,provenance FROM integration_candidates WHERE id=?1 AND session=?2",
            params![id.to_string(), session.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u32>(2)?,
                row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, Option<String>>(5)?)),
        ).optional().map_err(sql)?.ok_or_else(|| registry("Integration candidate was not found in this session."))?;
        let manifest = std::path::PathBuf::from(row.0);
        let worktree = manifest
            .parent()
            .ok_or_else(|| registry("Invalid candidate journal location."))?
            .join("integration");
        let members: Vec<Member> = decode(&row.1)?;
        if row.2 as usize > members.len() {
            return Err(registry("Invalid integration progress."));
        }
        Ok(Candidate {
            schema_version: 1,
            id,
            source_session: session,
            manifest,
            worktree,
            branch: format!("agentflow/{}/integration", id.simple()),
            members,
            next_member: row.2 as usize,
            revision: row.3,
            state: decode(&format!("\"{}\"", row.4))?,
            provenance: row.5.as_deref().map(decode).transpose()?,
        })
    }

    pub fn progress(&mut self, candidate: &Candidate) -> Result<()> {
        use crate::runtime::event_journal::{self as journal, Kind, Severity, Subject};
        let session = self.session.to_string();
        let tx = self.db.transaction().map_err(sql)?;
        let previous: String = tx
            .query_row(
                "SELECT state FROM integration_candidates WHERE id=?1 AND session=?2",
                params![candidate.id.to_string(), session],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if tx.execute(
            "UPDATE integration_candidates SET next_member=?3,revision=?4,state=?5,updated_at=unixepoch()
             WHERE id=?1 AND session=?2 AND next_member<=?3 AND state!='merged'",
            params![candidate.id.to_string(), session, candidate.next_member as u32, candidate.revision, candidate.state.key()],
        ).map_err(sql)? != 1 {
            return Err(registry("Could not persist integration progress."));
        }
        if previous != candidate.state.key() {
            let subject = Subject {
                session: Some(&session),
                revision: Some(&candidate.revision),
                ..Default::default()
            };
            journal::emit(
                &tx,
                Kind::IntegrationState,
                if candidate.state == super::model::CandidateState::Conflicted {
                    Severity::Warning
                } else {
                    Severity::Info
                },
                subject,
                None,
                serde_json::json!({"candidate_id":candidate.id,"previous":previous,"state":candidate.state,"next_member":candidate.next_member}),
            )?;
            if candidate.state == super::model::CandidateState::Conflicted {
                journal::emit(
                    &tx,
                    Kind::SessionActionRequired,
                    Severity::Warning,
                    Subject {
                        session: Some(&session),
                        revision: Some(&candidate.revision),
                        ..Default::default()
                    },
                    Some("integration_conflict"),
                    serde_json::json!({"candidate_id":candidate.id,"detail":"The integration workspace requires conflict resolution.","report":{"session_id":session}}),
                )?;
            }
        }
        tx.commit().map_err(sql)
    }
}

fn text_path(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| registry("Quality registry paths must be UTF-8."))
}
fn uuid(input: &str) -> Result<Uuid> {
    Uuid::parse_str(input).map_err(|_| registry("Invalid quality registry identity."))
}
fn encode(value: &(impl serde::Serialize + ?Sized)) -> Result<String> {
    serde_json::to_string(value).map_err(|_| registry("Could not encode quality metadata."))
}
fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|_| registry("Could not decode quality metadata."))
}
fn sql(_: rusqlite::Error) -> Error {
    registry("Could not read or update the quality registry.")
}
fn registry(message: &'static str) -> Error {
    Error::new(ErrorCode::Registry, message)
}
