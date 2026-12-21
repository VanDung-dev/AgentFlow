use std::{fs, io::Read, path::Path};

use tokio::process::Command;

use crate::{
    error::{Error, ErrorCode, Result},
    process,
};

use super::{
    Policy,
    model::{Kind, Statement},
    policy::Signer,
};

pub const NAMESPACE: &str = "agentflow-quality-v1";

pub(super) fn authorized<'a>(
    policy: &'a Policy,
    kind: Kind,
    name: &str,
    workers: &[&str],
) -> Result<&'a Signer> {
    let signers = match kind {
        Kind::Review => &policy.reviewers,
        Kind::Approval => &policy.approvers,
    };
    let signer = signers
        .get(name)
        .ok_or_else(|| rejected("The signer is not enrolled for this decision."))?;
    if signer
        .worker
        .as_deref()
        .is_some_and(|worker| workers.contains(&worker))
    {
        return Err(rejected(
            "A worker's assigned signer cannot approve that worker's changes.",
        ));
    }
    Ok(signer)
}

pub(super) fn decode_statement(path: &Path) -> Result<(Statement, Vec<u8>)> {
    let data = read(path, 64 * 1024)?;
    let value =
        serde_json::from_slice(&data).map_err(|_| rejected("Invalid signed statement format."))?;
    Ok((value, data))
}

pub(super) fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    if !fs::metadata(path).is_ok_and(|info| info.is_file() && (1..=limit).contains(&info.len())) {
        return Err(rejected(
            "The attestation file must be a readable regular file within the size limit.",
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|_| rejected("Could not read the attestation file."))?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        return Err(rejected("The attestation file exceeded its size limit."));
    }
    Ok(bytes)
}

pub(super) async fn verify(
    signer: &Signer,
    name: &str,
    message: &[u8],
    signature: &[u8],
    timeout: std::time::Duration,
    project: Option<&crate::project::Project>,
) -> Result<()> {
    let program = process::executable("ssh-keygen")
        .ok_or_else(|| rejected("ssh-keygen with SSH signature verification is required."))?;
    let fixture = crate::project::temporary_directory(project)
        .map_err(|_| rejected("Could not allocate private signature verification state."))?;
    let allowed = fixture.path().join("allowed_signers");
    let proof = fixture.path().join("signature");
    let input = fixture.path().join("statement");
    fs::write(
        &allowed,
        format!("{name} namespaces=\"{NAMESPACE}\" {}\n", signer.public_key),
    )
    .and_then(|()| fs::write(&proof, signature))
    .and_then(|()| fs::write(&input, message))
    .map_err(|_| rejected("Could not prepare signature verification."))?;
    let file = fs::File::open(input).map_err(|_| rejected("Could not read the signed message."))?;
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("LC_ALL", "C")
        .args(["-Y", "verify", "-f"])
        .arg(allowed)
        .args(["-I", name, "-n", NAMESPACE, "-s"])
        .arg(proof);
    process::output(&mut command, timeout, 4096, Some(file))
        .await
        .map_err(|_| {
            rejected(
                "Signature did not verify with the enrolled public key and AgentFlow namespace.",
            )
        })?;
    Ok(())
}

pub(super) fn rejected(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidAttestation, message)
}
