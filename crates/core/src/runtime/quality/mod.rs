mod attest;
mod integration;
use crate::runtime::quality_records::model;
mod policy;
use crate::runtime::quality_records::store;

use std::{fs::File, path::Path};

use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
    execution::{self, Evidence, RunReport, RunRequest, Status},
    foundation::digest::sha256,
    git::Git,
    runtime::database::{self as registry, Registry},
    worktree::Source,
    worktree::{self, Session},
};

use store::{Assessment, Store};

pub use attest::NAMESPACE;
pub use integration::{
    Application, apply_integration, prepare_integration, prepare_integration_for_target, proposal,
    resume_integration,
};
pub use model::{
    Binding, Candidate, CandidateState, Gate, GateResult, Kind, Member, Outcome, Proposal, Report,
    Statement,
};
pub use policy::Policy;

pub async fn initialize(config: &Config, manifest: &Path) -> Result<Binding> {
    let context = Context::open(config, manifest, true).await?;
    context.binding()
}

pub async fn status(config: &Config, manifest: &Path, subject: &str) -> Result<Report> {
    let mut context = Context::open(config, manifest, false).await?;
    let subject = context.subject(subject).await?;
    context.report(&subject)
}

pub async fn check(config: &Config, manifest: &Path, subject: &str) -> Result<Report> {
    let mut context = Context::open(config, manifest, false).await?;
    context.check(subject).await
}

async fn execute(
    config: &Config,
    source: &Source,
    policy: &Policy,
    script: &str,
) -> Result<RunReport> {
    let worker = source
        .workspace
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| blocked("Could not resolve the managed workspace identity."))?;
    let run = execution::run(
        config,
        RunRequest {
            manifest: &source.session.manifest,
            worker,
            base_image: &policy.base_image,
            build_script: &policy.build_script,
            test_script: script,
            priority: 50,
            expected_revision: Some(&source.revision),
            task: None,
            attempt: None,
        },
    )
    .await?;
    if run.source_commit != source.revision || run.base_image_id != policy.base_image {
        return Err(blocked(
            "The execution did not validate the expected source and image.",
        ));
    }
    Ok(run)
}

fn measured(
    gate: Gate,
    required: bool,
    run: &RunReport,
    evidence: &Evidence,
    require_clean_run: bool,
) -> GateResult {
    let (status, reason) = match evidence.status {
        Status::Passed
            if evidence.exit_code == Some(0) && (!require_clean_run || run.exit_code() == 0) =>
        {
            (
                Outcome::Passed,
                "Recorded a successful managed process exit.",
            )
        }
        Status::Passed => (
            Outcome::Unavailable,
            "The successful exit lacked a completed managed run.",
        ),
        Status::Failed => (Outcome::Failed, "The managed process failed."),
        Status::TimedOut => (
            Outcome::Failed,
            "The managed process exceeded its deadline.",
        ),
        Status::Unavailable => (
            Outcome::Unavailable,
            "The managed process could not supply evidence.",
        ),
        Status::Skipped => (Outcome::Skipped, "The managed process did not run."),
        Status::Cancelled => (Outcome::Cancelled, "The managed process was cancelled."),
    };
    let interrupted = run
        .failure
        .as_ref()
        .filter(|_| !matches!(status, Outcome::Passed | Outcome::Failed));
    GateResult {
        gate,
        required,
        status,
        execution_run: Some(run.run_id.clone()),
        exit_code: evidence.exit_code,
        snapshot: (!run.snapshot_sha256.is_empty()).then(|| run.snapshot_sha256.clone()),
        script_sha256: evidence.script_sha256.clone(),
        image_id: evidence.image_id.clone(),
        container_id: evidence.container_id.clone(),
        engine_version: Some(run.engine_version.clone()),
        engine_architecture: Some(run.engine_architecture.clone()),
        reason: Some(interrupted.map_or_else(|| reason.into(), |error| error.message.clone())),
    }
}

fn unable(gate: Gate, required: bool, error: &Error) -> GateResult {
    GateResult::new(
        gate,
        required,
        if error.code == ErrorCode::Cancelled {
            Outcome::Cancelled
        } else {
            Outcome::Unavailable
        },
        &error.message,
    )
}

pub struct StatementRequest<'a> {
    pub subject: &'a str,
    pub kind: Kind,
    pub signer: &'a str,
    pub approve: bool,
    pub approve_protected_changes: bool,
}

pub async fn statement(
    config: &Config,
    manifest: &Path,
    request: StatementRequest<'_>,
) -> Result<Statement> {
    let mut context = Context::open(config, manifest, false).await?;
    let subject = context.subject(request.subject).await?;
    context.statement(&subject, request)
}

pub async fn record(
    config: &Config,
    manifest: &Path,
    document: &Path,
    signature: &Path,
) -> Result<Report> {
    let (value, raw) = attest::decode_statement(document)?;
    let signature = attest::read(signature, 16 * 1024)?;
    let mut context = Context::open(config, manifest, false).await?;
    context.record(value, raw, signature).await
}

struct Context<'a> {
    config: &'a Config,
    policy: &'a Policy,
    source: Session,
    digest: String,
    store: Store,
    _project: File,
    _domain: File,
}

struct Subject {
    pub key: String,
    pub source: Source,
    pub candidate: Option<Candidate>,
}

impl Subject {
    pub fn workers(&self) -> Vec<&str> {
        self.candidate.as_ref().map_or_else(
            || vec![self.key.as_str()],
            |candidate| {
                candidate
                    .members
                    .iter()
                    .map(|member| member.worker.as_str())
                    .collect()
            },
        )
    }
}

impl<'a> Context<'a> {
    fn binding(&self) -> Result<Binding> {
        Ok(Binding {
            schema_version: 1,
            session: self.source.session_id,
            base_revision: self.source.base_commit.clone(),
            policy_sha256: self.digest.clone(),
        })
    }
    async fn check(&mut self, subject: &str) -> Result<Report> {
        let subject = self.subject(subject).await?;
        if let Some(candidate) = &subject.candidate {
            self.verify_members(&candidate.members).await?;
        }
        let protected = self.protected(&subject).await?;
        let integrated = subject.candidate.is_some();
        let mut gates = self.initial_gates(integrated);
        let id = self.store.assessments().begin(
            &subject.key,
            &subject.source.revision,
            &protected,
            &gates,
        )?;

        let unit = execute(
            self.config,
            &subject.source,
            self.policy,
            &self.policy.unit_script,
        )
        .await;
        let mut prior_runs = Vec::new();
        match unit {
            Ok(run) => {
                gates[Gate::Build as usize] = measured(Gate::Build, true, &run, &run.build, false);
                gates[Gate::UnitTest as usize] =
                    measured(Gate::UnitTest, true, &run, &run.test, true);
                prior_runs.push((self.policy.unit_script.clone(), run));
            }
            Err(error) => {
                gates[Gate::Build as usize] = unable(Gate::Build, true, &error);
                gates[Gate::UnitTest as usize] = unable(Gate::UnitTest, true, &error);
            }
        }
        self.store.assessments().save(id, &gates, false)?;

        let supplemental = [
            (
                Gate::StaticAnalysis,
                self.policy.static_analysis.script.as_deref(),
            ),
            (Gate::Security, self.policy.security.script.as_deref()),
            (
                Gate::Integration,
                integrated.then_some(self.policy.integration_script.as_str()),
            ),
            (
                Gate::Regression,
                integrated.then_some(self.policy.regression_script.as_str()),
            ),
        ];
        let build_passed = gates[Gate::Build as usize].status == Outcome::Passed;
        let mut cancelled = gates[..2]
            .iter()
            .any(|result| result.status == Outcome::Cancelled);
        for (gate, script) in supplemental {
            let Some(script) = script else {
                continue;
            };
            let index = gate as usize;
            let required = gates[index].required;
            gates[index] = if cancelled {
                GateResult::new(
                    gate,
                    required,
                    Outcome::Cancelled,
                    "Validation was cancelled before this gate ran.",
                )
            } else if !build_passed {
                GateResult::new(
                    gate,
                    required,
                    Outcome::Skipped,
                    "The source did not pass its managed build.",
                )
            } else if let Some(prior) = prior_runs.iter().find(|(name, _)| name == script) {
                measured(gate, required, &prior.1, &prior.1.test, true)
            } else {
                match execute(self.config, &subject.source, self.policy, script).await {
                    Ok(run) => {
                        let result = measured(gate, required, &run, &run.test, true);
                        prior_runs.push((script.to_owned(), run));
                        result
                    }
                    Err(error) => unable(gate, required, &error),
                }
            };
            cancelled |= gates[index].status == Outcome::Cancelled;
            self.store.assessments().save(id, &gates, false)?;
        }
        // Use a fresh Git check before publishing a report even if the Docker
        // snapshot was pinned successfully earlier.
        self.store.assessments().save(id, &gates, true)?;
        let refreshed = self.subject(&subject.key).await?;
        self.report(&refreshed)
    }
    async fn record(
        &mut self,
        value: Statement,
        raw: Vec<u8>,
        signature: Vec<u8>,
    ) -> Result<Report> {
        let subject = self.subject(&value.subject).await?;
        let expected = self.statement(
            &subject,
            StatementRequest {
                subject: &value.subject,
                kind: value.kind,
                signer: &value.signer,
                approve: value.approve,
                approve_protected_changes: value.approve_protected_changes,
            },
        )?;
        if expected != value {
            return Err(attest::rejected(
                "The signed statement is stale or differs from the current revision, policy, or evidence.",
            ));
        }
        let workers = subject.workers();
        let authority = attest::authorized(self.policy, value.kind, &value.signer, &workers)?;
        attest::verify(
            authority,
            &value.signer,
            &raw,
            &signature,
            self.config.probe_timeout(),
            self.config.project.as_ref(),
        )
        .await?;
        let checked = self.subject(&value.subject).await?;
        if checked.source.revision != value.revision {
            return Err(attest::rejected(
                "The source changed during signature verification.",
            ));
        }
        self.store.assessments().record(&value, &raw, &signature)?;
        self.report(&checked)
    }

    async fn plan_candidate(
        &mut self,
        members: &[Member],
        target: Option<&str>,
    ) -> Result<Candidate> {
        let git = Git::new(&self.source.repository, self.config.git_timeout())?;
        let mut provenance = self.source.provenance.clone();
        if let Some(branch) = target {
            let selected = git.target(branch).await?;
            let origin = provenance.get_or_insert_with(|| crate::git::Provenance {
                source_checkout: self.source.repository.clone(),
                source_branch: None,
                pinned_base: self.source.base_commit.clone(),
                target: None,
            });
            origin.target = Some(selected);
        }
        if let Some(selected) = provenance
            .as_ref()
            .and_then(|origin| origin.target.as_ref())
        {
            git.verify_target(selected).await?;
        }
        let base = provenance
            .as_ref()
            .map_or(self.source.base_commit.as_str(), |origin| {
                origin.integration_base()
            });
        let id = Uuid::new_v4();
        let location = crate::worktree::integration_manifest(&self.source, id)?;
        self.store
            .candidates()
            .plan_candidate(id, &location, base, members, provenance.as_ref())
    }

    async fn verify_candidate_target(&self, candidate: &Candidate) -> Result<()> {
        if let Some(origin) = &candidate.provenance {
            if !origin.valid()
                || origin.source_checkout != self.source.repository
                || origin.pinned_base != self.source.base_commit
                || self
                    .source
                    .provenance
                    .as_ref()
                    .is_some_and(|source| source.source_branch != origin.source_branch)
            {
                return Err(blocked(
                    "The integration candidate's recorded source provenance differs from the session.",
                ));
            }
            if let Some(target) = &origin.target {
                let git = Git::new(&self.source.repository, self.config.git_timeout())?;
                if candidate.state == CandidateState::Merged {
                    git.verify_target_or_applied(target, &candidate.revision)
                        .await?;
                } else {
                    git.verify_target(target).await?;
                }
            }
        }
        Ok(())
    }

    fn proposal_record(&mut self, subject: &Subject, report: &Report) -> Result<Proposal> {
        let candidate = subject
            .candidate
            .as_ref()
            .ok_or_else(|| blocked("A proposal requires an integration candidate."))?;
        let assessment = self
            .assessment(subject)?
            .filter(|assessment| Some(assessment.id) == report.assessment)
            .ok_or_else(|| {
                blocked("The integration candidate has no current validation assessment.")
            })?;
        let (_, review) = self.review_state(subject, &assessment)?;
        let review = review
            .ok_or_else(|| blocked("The integration candidate lacks current review evidence."))?;
        let approvals = self
            .store
            .assessments()
            .signatures(assessment.id, Kind::Approval)?
            .into_iter()
            .filter(|record| {
                record.statement.approve
                    && record.statement.review_sha256.as_deref() == Some(&review)
            })
            .map(|record| model::ApprovalReference {
                signer: record.statement.signer,
                signature_sha256: sha256(&record.signature),
                review_sha256: review.clone(),
            })
            .collect();
        Ok(Proposal {
            schema_version: 1,
            candidate: candidate.clone(),
            base_revision: candidate
                .integration_base(&self.source.base_commit)
                .to_owned(),
            assessment: assessment.id,
            policy_sha256: self.digest.clone(),
            approvals,
        })
    }

    pub async fn open(config: &'a Config, manifest: &Path, create: bool) -> Result<Self> {
        Self::open_with_lease(config, manifest, create, None).await
    }

    async fn open_with_lease(
        config: &'a Config,
        manifest: &Path,
        create: bool,
        held: Option<&File>,
    ) -> Result<Self> {
        let policy = config.quality.as_ref().ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidConfig,
                "An explicit trusted [quality] policy is required. Pass --config or place .agentflow.toml in the invocation directory.",
            )
        })?;
        policy.validate()?;
        let digest = policy.digest(&config.execution)?;
        let source = crate::worktree::read_session(manifest, Some(config))?;
        if !policy::valid_revision(&source.base_commit)
            || source
                .worktrees
                .iter()
                .any(|worker| !policy::worker_id(&worker.worker_id))
        {
            return Err(blocked(
                "Quality commands require the original managed worker session manifest.",
            ));
        }
        let git = Git::new(&source.repository, config.git_timeout())?;
        if git.root().await? != source.repository
            || git.common_dir().await? != source.git_common_dir
        {
            return Err(blocked(
                "The worktree manifest is not attached to the recorded repository.",
            ));
        }
        let state = registry::state_path(config.execution.state_dir.as_deref())?;
        if (config.project.is_none() && state.starts_with(&source.repository))
            || state.starts_with(&source.git_common_dir)
            || source
                .worktrees
                .iter()
                .any(|worker| state.starts_with(&worker.path))
        {
            return Err(blocked(
                "Quality state must be outside the repository and worker worktrees.",
            ));
        }
        let registry = Registry::open(Some(&state), create)?;
        let domain = registry.host_domain().await?;
        let project = match held {
            Some(lease) => lease
                .try_clone()
                .map_err(|_| blocked("Could not retain the quality verification lease."))?,
            None => registry.quality_lease(&source.git_common_dir)?,
        };
        let mut store = registry.into_quality(source.session_id);
        store.bind(&source, &digest, create)?;
        Ok(Self {
            config,
            policy,
            source,
            digest,
            store,
            _project: project,
            _domain: domain,
        })
    }

    pub async fn subject(&mut self, name: &str) -> Result<Subject> {
        if policy::worker_id(name) {
            let source = crate::worktree::inspect(&self.source.manifest, name, self.config).await?;
            let git = Git::new(&source.workspace, self.config.git_timeout())?;
            if git.merge_head().await?.is_some()
                || !git
                    .is_ancestor(&self.source.base_commit, &source.revision)
                    .await?
            {
                return Err(blocked(
                    "The worker has a pending merge or its revision is outside the session's base history.",
                ));
            }
            return Ok(Subject {
                key: name.into(),
                source,
                candidate: None,
            });
        }
        let id = Uuid::parse_str(name)
            .map_err(|_| blocked("Select a worker ID or integration candidate UUID."))?;
        let candidate = self.store.candidates().candidate(id)?;
        self.verify_candidate_target(&candidate).await?;
        if candidate.state != CandidateState::Merged
            || candidate.manifest != worktree::integration_manifest(&self.source, id)?
        {
            return Err(blocked(
                "The integration candidate is incomplete or its journal location has changed.",
            ));
        }
        let source =
            crate::worktree::inspect(&candidate.manifest, "integration", self.config).await?;
        let git = Git::new(&candidate.worktree, self.config.git_timeout())?;
        if git.merge_head().await?.is_some() {
            return Err(blocked("The integration workspace has a pending merge."));
        }
        if source.revision != candidate.revision
            || source.session.git_common_dir != self.source.git_common_dir
            || source.session.base_commit != candidate.integration_base(&self.source.base_commit)
            || source.session.provenance != candidate.provenance
            || source.workspace != candidate.worktree
        {
            return Err(blocked(
                "The integration revision or workspace changed. Its existing validation cannot be used.",
            ));
        }
        Ok(Subject {
            key: id.to_string(),
            source,
            candidate: Some(candidate),
        })
    }

    pub async fn protected(&self, subject: &Subject) -> Result<Vec<String>> {
        let git = Git::new(&subject.source.workspace, self.config.git_timeout())?;
        Ok(git
            .changed_paths(
                &subject.source.session.base_commit,
                &subject.source.revision,
            )
            .await?
            .into_iter()
            .filter(|path| self.policy.protects(path))
            .collect())
    }

    fn initial_gates(&self, integrated: bool) -> [GateResult; 8] {
        let empty = |gate, required| {
            GateResult::new(
                gate,
                required,
                Outcome::Unavailable,
                "No current evidence has been recorded.",
            )
        };
        let optional = |gate, check: &policy::Check| {
            if check.script.is_none() && !check.required {
                GateResult::new(
                    gate,
                    false,
                    Outcome::Skipped,
                    "This optional check is unconfigured.",
                )
            } else {
                empty(gate, check.required)
            }
        };
        let integration = |gate| {
            if integrated {
                empty(gate, true)
            } else {
                GateResult::new(
                    gate,
                    false,
                    Outcome::Skipped,
                    "This gate applies to the integration candidate.",
                )
            }
        };
        [
            empty(Gate::Build, true),
            empty(Gate::UnitTest, true),
            optional(Gate::StaticAnalysis, &self.policy.static_analysis),
            optional(Gate::Security, &self.policy.security),
            empty(Gate::IndependentReview, true),
            integration(Gate::Integration),
            integration(Gate::Regression),
            integration(Gate::FinalApproval),
        ]
    }

    fn assessment(&mut self, subject: &Subject) -> Result<Option<Assessment>> {
        Ok(self
            .store
            .assessments()
            .latest(&subject.key)?
            .filter(|record| record.revision == subject.source.revision))
    }

    pub fn report(&mut self, subject: &Subject) -> Result<Report> {
        let assessment = self.assessment(subject)?;
        let expected = self.initial_gates(subject.candidate.is_some());
        let mut gates = if let Some(value) = &assessment {
            if expected
                .iter()
                .zip(&value.gates)
                .any(|(expected, recorded)| {
                    (expected.gate, expected.required) != (recorded.gate, recorded.required)
                })
            {
                return Err(blocked(
                    "Recorded gates differ from the bound mandatory policy.",
                ));
            }
            value.gates.clone()
        } else {
            expected
        };
        if let Some(value) = assessment.as_ref().filter(|value| value.finished) {
            let (review, digest) = self.review_state(subject, value)?;
            gates[Gate::IndependentReview as usize] = review;
            if subject.candidate.is_some() {
                let mut approval = GateResult::new(
                    Gate::FinalApproval,
                    true,
                    Outcome::Unavailable,
                    "A current signed final approval is required.",
                );
                if self
                    .store
                    .assessments()
                    .veto(&subject.key, &value.revision, Kind::Approval)?
                {
                    approval.status = Outcome::Failed;
                    approval.reason =
                        Some("An authorized final approver rejected this revision.".into());
                } else if let Some(digest) = digest {
                    let approvals = self
                        .store
                        .assessments()
                        .signatures(value.id, Kind::Approval)?;
                    if approvals.iter().any(|record| {
                        record.statement.approve
                            && record.statement.review_sha256.as_deref() == Some(&digest)
                    }) {
                        approval.status = Outcome::Passed;
                        approval.reason = Some(
                            "An authorized final approver signed the current reviewed evidence."
                                .into(),
                        );
                    }
                }
                gates[Gate::FinalApproval as usize] = approval;
            }
        }
        if self.config.project.is_some() {
            for gate in &mut gates {
                if gate.required
                    && gate.status == Outcome::Passed
                    && let Some(run) = &gate.execution_run
                    && !Uuid::parse_str(run)
                        .ok()
                        .and_then(|id| crate::evidence::required_verified(self.config, id).ok())
                        .unwrap_or(false)
                {
                    gate.status = Outcome::Unavailable;
                    gate.reason =
                        Some("Required durable evidence is missing or failed verification.".into());
                }
            }
        }
        let eligible = assessment.as_ref().is_some_and(|value| value.finished)
            && gates
                .iter()
                .all(|entry| !entry.required || entry.status == Outcome::Passed);
        Ok(Report {
            schema_version: 1,
            session: self.source.session_id,
            subject: subject.key.clone(),
            revision: subject.source.revision.clone(),
            policy_sha256: self.digest.clone(),
            assessment: assessment.as_ref().map(|value| value.id),
            protected_changes: assessment.map_or_else(Vec::new, |value| value.protected),
            gates: gates.into(),
            eligible,
        })
    }

    fn review_state(
        &mut self,
        subject: &Subject,
        value: &Assessment,
    ) -> Result<(GateResult, Option<String>)> {
        let rejected =
            self.store
                .assessments()
                .veto(&subject.key, &value.revision, Kind::Review)?;
        let approved = self
            .store
            .assessments()
            .signatures(value.id, Kind::Review)?
            .into_iter()
            .filter(|record| {
                record.statement.approve
                    && (value.protected.is_empty() || record.statement.approve_protected_changes)
            })
            .collect::<Vec<_>>();
        if rejected {
            Ok((
                GateResult::new(
                    Gate::IndependentReview,
                    true,
                    Outcome::Failed,
                    "An independent reviewer rejected this revision.",
                ),
                None,
            ))
        } else if approved.is_empty() {
            Ok((
                GateResult::new(
                    Gate::IndependentReview,
                    true,
                    Outcome::Unavailable,
                    "A signed independent review, including explicit acceptance of protected changes when applicable, is required.",
                ),
                None,
            ))
        } else {
            let proof = approved
                .iter()
                .map(|record| (&record.statement, sha256(&record.signature)))
                .collect::<Vec<_>>();
            let digest = sha256(
                &serde_json::to_vec(&proof)
                    .map_err(|_| blocked("Could not encode the review proof."))?,
            );
            Ok((
                GateResult::new(
                    Gate::IndependentReview,
                    true,
                    Outcome::Passed,
                    "Independent approval is bound to the current evidence.",
                ),
                Some(digest),
            ))
        }
    }

    fn statement(&mut self, subject: &Subject, request: StatementRequest<'_>) -> Result<Statement> {
        let authority = &subject.workers();
        attest::authorized(self.policy, request.kind, request.signer, authority)?;
        if request.kind == Kind::Approval
            && (subject.candidate.is_none() || request.approve_protected_changes)
        {
            return Err(attest::rejected(
                "Final approval applies only to the integration candidate. Protected changes are accepted during independent review.",
            ));
        }
        if request.approve_protected_changes && !request.approve {
            return Err(attest::rejected(
                "A rejected review cannot approve protected changes.",
            ));
        }
        let assessment = self
            .assessment(subject)?
            .filter(|value| value.finished)
            .ok_or_else(|| {
                blocked(
                    "Run quality checks for the current revision before creating an attestation.",
                )
            })?;
        let report = self.report(subject)?;
        if request.approve && !report.machine_passed() {
            return Err(blocked(
                "Mandatory execution gates must pass before an approval can be recorded.",
            ));
        }
        let review_sha256 = if request.kind == Kind::Approval {
            let (_, review) = self.review_state(subject, &assessment)?;
            if request.approve && review.is_none() {
                return Err(blocked(
                    "A current independent review must pass before final approval.",
                ));
            }
            review
        } else {
            None
        };
        if request.approve
            && request.kind == Kind::Review
            && !assessment.protected.is_empty()
            && !request.approve_protected_changes
        {
            return Err(attest::rejected(
                "This approval must explicitly accept the listed protected changes.",
            ));
        }
        Ok(Statement {
            schema_version: 1,
            session: self.source.session_id,
            subject: subject.key.clone(),
            assessment: assessment.id,
            revision: assessment.revision,
            policy_sha256: self.digest.clone(),
            gates_sha256: sha256(
                &serde_json::to_vec(&assessment.gates)
                    .map_err(|_| blocked("Could not encode gate evidence."))?,
            ),
            review_sha256,
            protected_changes: assessment.protected,
            kind: request.kind,
            signer: request.signer.into(),
            approve: request.approve,
            approve_protected_changes: request.approve_protected_changes,
        })
    }
}

#[derive(serde::Serialize)]
pub(crate) struct CandidateInspection {
    pub candidate: Candidate,
    recorded_assessment: Option<RecordedAssessment>,
    pub quality: Option<Report>,
    pub proposal: Option<Proposal>,
    pub blocker: Option<String>,
}

#[derive(serde::Serialize)]
struct RecordedAssessment {
    id: Uuid,
    revision: String,
    finished: bool,
    gates: [GateResult; 8],
    attestations: Vec<RecordedAttestation>,
}

#[derive(serde::Serialize)]
struct RecordedAttestation {
    kind: Kind,
    signer: String,
    approved: bool,
    signature_sha256: String,
    review_sha256: Option<String>,
}

fn recorded_assessment(store: &mut Store, id: Uuid) -> Result<Option<RecordedAssessment>> {
    let Some(assessment) = store.assessments().latest(&id.to_string())? else {
        return Ok(None);
    };
    let mut attestations = Vec::new();
    for kind in [Kind::Review, Kind::Approval] {
        for record in store.assessments().signatures(assessment.id, kind)? {
            attestations.push(RecordedAttestation {
                kind,
                signer: record.statement.signer,
                approved: record.statement.approve,
                signature_sha256: sha256(&record.signature),
                review_sha256: record.statement.review_sha256,
            });
        }
    }
    Ok(Some(RecordedAssessment {
        id: assessment.id,
        revision: assessment.revision,
        finished: assessment.finished,
        gates: assessment.gates,
        attestations,
    }))
}

pub(crate) async fn inspect_candidates(
    config: &Config,
    manifest: &Path,
    session: Uuid,
    ids: &[Uuid],
    held: Option<&File>,
) -> Result<Vec<CandidateInspection>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut store =
        Registry::open(config.execution.state_dir.as_deref(), false)?.into_quality(session);
    let mut context = Context::open_with_lease(config, manifest, false, held).await;
    let mut inspections = Vec::with_capacity(ids.len());
    for id in ids {
        let candidate = store.candidates().candidate(*id)?;
        let mut inspection = CandidateInspection {
            candidate,
            recorded_assessment: recorded_assessment(&mut store, *id)?,
            quality: None,
            proposal: None,
            blocker: None,
        };
        let result = match &mut context {
            Ok(context) => inspect_proposal(context, &mut inspection).await,
            Err(error) => Err(Error::new(error.code, error.message.clone())),
        };
        if let Err(error) = result {
            inspection.blocker = Some(error.message);
        }
        inspections.push(inspection);
    }
    Ok(inspections)
}

async fn inspect_proposal(
    context: &mut Context<'_>,
    inspection: &mut CandidateInspection,
) -> Result<()> {
    let subject = context
        .subject(&inspection.candidate.id.to_string())
        .await?;
    let report = context.report(&subject)?;
    let eligible = report.eligible;
    inspection.quality = Some(report);
    if !eligible {
        return Err(blocked(
            "The candidate lacks current passing mandatory gates or final approval.",
        ));
    }
    context
        .verify_members(&inspection.candidate.members)
        .await?;
    inspection.proposal = Some(context.proposal_record(
        &subject,
        inspection.quality.as_ref().expect("recorded report"),
    )?);
    Ok(())
}

pub(super) fn blocked(message: &'static str) -> Error {
    Error::new(ErrorCode::GateBlocked, message)
}
