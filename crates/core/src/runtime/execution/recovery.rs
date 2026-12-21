use std::collections::BTreeSet;

use serde::Serialize;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{Error, ErrorCode, Result},
};

use super::{CleanupEntry, CleanupMode, cleanup_resources, docker::Docker, registry::Registry};

#[derive(Serialize)]
pub struct Run {
    pub id: Uuid,
    pub state: &'static str,
    pub resources: Vec<CleanupEntry>,
}

#[derive(Serialize)]
pub struct Orphan {
    pub kind: &'static str,
    pub reference: String,
}

#[derive(Serialize)]
pub struct Inventory {
    pub enabled: bool,
    pub engine: Option<String>,
    pub error: Option<Error>,
    pub runs: Vec<Run>,
    pub unclaimed: Vec<Orphan>,
}

pub(crate) async fn inspect(
    config: &Config,
    registry: &mut Registry,
    apply: bool,
) -> Result<Inventory> {
    let (_domain, docker) = match Docker::connect(config).await {
        Ok(docker) if apply => match registry.host_domain().await {
            Ok(domain) => (Some(domain), Ok(docker)),
            Err(error) => (None, Err(error)),
        },
        result => (None, result),
    };
    let runs = reconcile_runs(
        registry,
        docker.as_ref().ok(),
        apply,
        config.recovery.cleanup_orphans,
        false,
    )
    .await?;
    let docker = match docker {
        Ok(docker) => docker,
        Err(error) => {
            return Ok(Inventory {
                enabled: config.docker.enabled,
                engine: None,
                error: Some(error),
                runs,
                unclaimed: Vec::new(),
            });
        }
    };
    let mut unclaimed = Vec::new();
    let mut error = None;
    // A preview may verify an intent whose engine ID was not persisted yet.
    let verified = runs
        .iter()
        .flat_map(|run| &run.resources)
        .filter_map(|entry| {
            matches!(entry.action, "would_stop" | "would_remove" | "retained")
                .then_some(entry.resource_id.as_deref())
                .flatten()
        })
        .collect::<BTreeSet<_>>();
    for kind in ["container", "image", "network", "volume"] {
        let references = match docker.managed(kind, true).await {
            Ok(references) => references.into_iter().collect::<BTreeSet<_>>(),
            Err(failure) => {
                error = Some(failure);
                continue;
            }
        };
        for reference in references {
            if !verified.contains(reference.as_str())
                && !registry.owns_id(docker.engine_id(), kind, &reference)?
            {
                unclaimed.push(Orphan { kind, reference });
            }
        }
    }
    Ok(Inventory {
        enabled: true,
        engine: Some(docker.engine_id().to_owned()),
        error,
        runs,
        unclaimed,
    })
}

pub(crate) async fn reconcile_runs(
    registry: &mut Registry,
    docker: Option<&Docker>,
    apply: bool,
    remove: bool,
    same_engine_only: bool,
) -> Result<Vec<Run>> {
    let mode = match (apply, remove) {
        (false, _) => CleanupMode::Preview,
        (true, false) => CleanupMode::Reconcile,
        (true, true) => CleanupMode::Remove,
    };
    let engine = docker.map(|docker| docker.engine_id());
    let items = registry.recovery_runs(engine.filter(|_| same_engine_only))?;
    let mut reports = Vec::new();
    for id in items {
        let _lease = match registry.lease(id) {
            Ok(lease) => lease,
            Err(error) if error.code == ErrorCode::Busy => {
                reports.push(Run {
                    id,
                    state: "active",
                    resources: Vec::new(),
                });
                continue;
            }
            Err(error) => return Err(error),
        };
        let (run, state) = registry.lookup(id)?;
        if apply && state == "running" {
            registry.finish(&run, "interrupted")?;
        }
        let state = if state == "finished" {
            "finished"
        } else {
            "interrupted"
        };
        let resources = match docker.filter(|docker| docker.engine_id() == run.engine) {
            Some(docker) => cleanup_resources(docker, registry, &run, mode, remove).await?,
            None => registry
                .resources(&run)?
                .into_iter()
                .map(|resource| CleanupEntry {
                    role: resource.role,
                    resource_id: resource.id,
                    action: "engine_unavailable",
                    stopped: false,
                })
                .collect(),
        };
        if apply {
            // No release if a Docker mutation is still ambiguous or needs its original Engine.
            registry.release(&run)?;
        }
        reports.push(Run {
            id,
            state,
            resources,
        });
    }
    Ok(reports)
}
