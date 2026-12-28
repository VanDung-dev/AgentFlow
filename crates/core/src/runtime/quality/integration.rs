use std::{collections::BTreeSet, path::Path};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    git::Git,
    worktree::{self, WorkspaceState},
};

use super::{Candidate, CandidateState, Context, Member, Proposal, blocked, policy};

#[derive(Debug, Serialize)]
pub struct Application {
    pub schema_version: u32,
    pub candidate: Uuid,
    pub session: Uuid,
    pub branch: String,
    pub previous_revision: String,
    pub revision: String,
    pub policy_sha256: String,
}

pub async fn prepare_integration(
    config: &Config,
    manifest: &Path,
    workers: &[String],
) -> Result<Candidate> {
    prepare_integration_for_target(config, manifest, workers, None).await
}

pub async fn prepare_integration_for_target(
    config: &Config,
    manifest: &Path,
    workers: &[String],
    target: Option<&str>,
) -> Result<Candidate> {
    if !(1..=32).contains(&workers.len())
        || workers.iter().any(|worker| !policy::worker_id(worker))
        || workers.iter().collect::<BTreeSet<_>>().len() != workers.len()
    {
        return Err(blocked(
            "Select a nonempty ordered list of distinct managed workers.",
        ));
    }
    let mut context = Context::open(config, manifest, false).await?;
    context.prepare_members(workers, target).await
}

pub async fn resume_integration(config: &Config, manifest: &Path, id: Uuid) -> Result<Candidate> {
    let mut context = Context::open(config, manifest, false).await?;
    context.resume_candidate(id).await
}

pub async fn proposal(config: &Config, manifest: &Path, id: Uuid) -> Result<Proposal> {
    let mut context = Context::open(config, manifest, false).await?;
    context.propose(id).await
}

pub async fn apply_integration(config: &Config, manifest: &Path, id: Uuid) -> Result<Application> {
    let mut context = Context::open(config, manifest, false).await?;
    let proposal = context.propose(id).await?;
    let candidate = &proposal.candidate;
    let origin = candidate
        .provenance
        .as_ref()
        .ok_or_else(|| blocked("The integration candidate has no source provenance."))?;
    let target = origin
        .target
        .as_ref()
        .ok_or_else(|| blocked("The integration candidate has no recorded local target branch."))?;
    let git = Git::new(&origin.source_checkout, config.git_timeout())?;
    if git.root().await? != origin.source_checkout
        || git.common_dir().await? != context.source.git_common_dir
    {
        return Err(blocked(
            "The recorded target checkout is not attached to the session repository.",
        ));
    }
    git.verify_target(target).await?;
    git.fast_forward(&target.branch, &target.revision, &candidate.revision)
        .await?;
    Ok(Application {
        schema_version: 1,
        candidate: candidate.id,
        session: context.source.session_id,
        branch: target.branch.clone(),
        previous_revision: target.revision.clone(),
        revision: candidate.revision.clone(),
        policy_sha256: proposal.policy_sha256,
    })
}

impl Context<'_> {
    async fn prepare_members(
        &mut self,
        workers: &[String],
        target: Option<&str>,
    ) -> Result<Candidate> {
        let mut members = Vec::with_capacity(workers.len());
        for worker in workers {
            let subject = self.subject(worker).await?;
            if !self.report(&subject)?.eligible {
                return Err(Error::new(
                    ErrorCode::GateBlocked,
                    format!("Worker {worker} lacks current passing mandatory gates."),
                ));
            }
            members.push(Member {
                worker: worker.clone(),
                branch: Some(subject.source.branch),
                revision: subject.source.revision,
            });
        }
        let planned = self.plan_candidate(&members, target).await?;
        self.drive(planned).await
    }
    async fn resume_candidate(&mut self, id: Uuid) -> Result<Candidate> {
        let candidate = self.store.candidates().candidate(id)?;
        self.drive(candidate).await
    }
    async fn propose(&mut self, id: Uuid) -> Result<Proposal> {
        let subject = self.subject(&id.to_string()).await?;
        let candidate = subject
            .candidate
            .as_ref()
            .ok_or_else(|| blocked("A merge proposal requires an integration candidate."))?;
        self.verify_members(&candidate.members).await?;
        let report = self.report(&subject)?;
        if !report.eligible {
            return Err(blocked(
                "The integration candidate lacks current passing mandatory gates or final approval.",
            ));
        }
        self.proposal_record(&subject, &report)
    }
    pub(super) async fn verify_members(&mut self, members: &[Member]) -> Result<()> {
        for member in members {
            let subject = self.subject(&member.worker).await?;
            if subject.source.revision != member.revision
                || member
                    .branch
                    .as_ref()
                    .is_some_and(|branch| branch != &subject.source.branch)
                || !self.report(&subject)?.eligible
            {
                return Err(Error::new(
                    ErrorCode::GateBlocked,
                    format!(
                        "Worker {} changed or its required evidence is no longer eligible.",
                        member.worker
                    ),
                ));
            }
        }
        Ok(())
    }

    async fn drive(&mut self, mut candidate: Candidate) -> Result<Candidate> {
        if candidate.manifest != worktree::integration_manifest(&self.source, candidate.id)?
            || !policy::valid_revision(&candidate.revision)
        {
            return Err(blocked(
                "The integration candidate journal or revision is invalid.",
            ));
        }
        self.verify_candidate_target(&candidate).await?;
        self.verify_members(&candidate.members).await?;
        if candidate.state == CandidateState::Merged {
            self.subject(&candidate.id.to_string()).await?;
            return Ok(candidate);
        }

        if candidate.state == CandidateState::Provisioning {
            let directory = candidate.manifest.parent().expect("managed candidate path");
            if !directory.exists() {
                worktree::create_integration(
                    &self.source,
                    candidate.id,
                    self.config,
                    candidate.provenance.clone(),
                )
                .await
                .map_err(|error| error.with_manifest(candidate.manifest.clone()))?;
            } else {
                worktree::reconcile(self.config, &candidate.manifest, true).await?;
            }
            let session = crate::worktree::read_session(&candidate.manifest, Some(self.config))?;
            if session.session_id != candidate.id
                || session
                    .worktrees
                    .iter()
                    .all(|worker| worker.state != WorkspaceState::Created)
            {
                return Err(blocked(
                    "The candidate worktree was interrupted during provisioning. Its journal and files are preserved.",
                ));
            }
            candidate.state = CandidateState::Merging;
            self.store.candidates().progress(&candidate)?;
        }

        let session = crate::worktree::read_session(&candidate.manifest, Some(self.config))?;
        if session.repository != self.source.repository
            || session.git_common_dir != self.source.git_common_dir
            || session.base_commit != candidate.integration_base(&self.source.base_commit)
            || session.provenance != candidate.provenance
            || session.session_id != candidate.id
            || !matches!(session.worktrees.as_slice(), [worker] if worker.worker_id == "integration"
            && worker.state == WorkspaceState::Created && worker.path == candidate.worktree
            && worker.branch == candidate.branch)
            || candidate.worktree.canonicalize().ok().as_ref() != Some(&candidate.worktree)
        {
            return Err(blocked(
                "The integration worktree differs from its ownership record.",
            ));
        }
        let git = Git::new(&candidate.worktree, self.config.git_timeout())?;
        if git.root().await? != candidate.worktree
            || git.common_dir().await? != self.source.git_common_dir
        {
            return Err(blocked(
                "The integration checkout is attached to a different repository.",
            ));
        }

        while let Some(member) = candidate.members.get(candidate.next_member) {
            let subject = self.subject(&member.worker).await?;
            if subject.source.revision != member.revision || !self.report(&subject)?.eligible {
                return Err(blocked(
                    "A selected worker changed while integration was in progress.",
                ));
            }
            let initial = git.head().await?;
            git.require_worker_head(&candidate.branch, &initial).await?;
            let merge_head = git.merge_head().await?;
            let result = if initial != candidate.revision {
                // Covers a completed, exact two-parent commit before the registry cursor was saved.
                if merge_head.is_some()
                    || git.status().await?.has_changes
                    || !git
                        .merge_parents_match(&initial, &candidate.revision, &member.revision)
                        .await?
                {
                    return Err(blocked(
                        "Integration HEAD changed outside the recorded merge. The checkout is preserved.",
                    ));
                }
                initial
            } else if merge_head.is_none() && git.is_ancestor(&member.revision, &initial).await? {
                if git.status().await?.has_changes {
                    return Err(blocked(
                        "Pending integration work must be preserved before continuing.",
                    ));
                }
                initial
            } else {
                if let Some(pending) = merge_head {
                    if pending != member.revision {
                        return Err(blocked(
                            "The checkout contains a different in-progress merge.",
                        ));
                    }
                } else {
                    git.begin_merge(&candidate.branch, &initial, &member.revision)
                        .await?;
                }
                if git.has_conflicts().await? {
                    candidate.state = CandidateState::Conflicted;
                    self.store.candidates().progress(&candidate)?;
                    return Ok(candidate);
                }
                let revision = git
                    .finish_merge(&candidate.branch, &initial, &member.revision)
                    .await?;
                if !git
                    .merge_parents_match(&revision, &initial, &member.revision)
                    .await?
                {
                    return Err(blocked(
                        "The recorded integration commit does not have the approved parents.",
                    ));
                }
                revision
            };
            candidate.revision = result;
            candidate.next_member += 1;
            candidate.state = CandidateState::Merging;
            self.store.candidates().progress(&candidate)?;
        }
        git.require_worker_head(&candidate.branch, &candidate.revision)
            .await?;
        if git.status().await?.has_changes || git.merge_head().await?.is_some() {
            return Err(blocked("The integrated revision has pending changes."));
        }
        candidate.state = CandidateState::Merged;
        self.store.candidates().progress(&candidate)?;
        Ok(candidate)
    }
}
