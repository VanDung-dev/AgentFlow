mod codex;
mod messages;

use std::{fs::File, future::Future, io, os::fd::RawFd, path::Path, pin::Pin};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{config::Config, error::Result};

pub use codex::Codex;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    #[default]
    Codex,
    Anthropic,
    Ollama,
}

impl Selection {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Anthropic => "anthropic",
            Self::Ollama => "ollama",
        }
    }
}

pub async fn inspect(config: &Config, verify: bool) -> Result<Capabilities> {
    if config.providers.selected == Selection::Codex {
        let codex = Codex::connect(config).await?;
        if verify {
            codex.verify(config).await?;
        }
        Ok(codex.capabilities(verify))
    } else {
        Ok(messages::Adapter::connect(config).await?.capabilities())
    }
}

pub(crate) async fn connect(config: &Config) -> Result<Box<dyn Provider>> {
    if config.providers.selected == Selection::Codex {
        Codex::verify_auth(config)?;
        let codex = Codex::connect(config).await?;
        codex.verify(config).await?;
        Ok(Box::new(codex))
    } else {
        Ok(Box::new(messages::Adapter::connect(config).await?))
    }
}

fn retain_lease_for_exec(lease: RawFd) -> io::Result<()> {
    // SAFETY: called in a pre-exec hook with the coordinator's open lease descriptor.
    unsafe {
        let flags = libc::fcntl(lease, libc::F_GETFD);
        if flags < 0 || libc::fcntl(lease, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

const EDITS_SCHEMA: &str = r#"{
  "type":"object","required":["edits"],"additionalProperties":false,
  "properties":{"edits":{"type":"array","items":{"type":"object",
    "required":["path","content"],"additionalProperties":false,
    "properties":{"path":{"type":"string"},"content":{"type":["string","null"]}}}}}
}"#;

fn decode_edits(text: &str) -> Option<Vec<Edit>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Edits {
        edits: Vec<Edit>,
    }
    if text.len() > 512 * 1024 {
        return None;
    }
    let result: Edits = serde_json::from_str(text).ok()?;
    (result.edits.len() <= 32).then_some(result.edits)
}

#[derive(Debug, Serialize)]
pub struct Capabilities {
    pub schema_version: u32,
    pub provider: &'static str,
    pub version: Option<String>,
    pub independent_sessions: bool,
    pub structured_results: bool,
    pub process_group_cancellation: bool,
    pub native_subagent_control: bool,
    pub pause_resume: bool,
    pub aggregate_provider_memory_and_pids: bool,
    pub sandbox_probe: &'static str,
    pub remote_inference: bool,
    pub command_network_policy: &'static str,
    pub filesystem_policy: &'static str,
    pub credential_policy: &'static str,
}

pub struct Job<'a> {
    pub view: &'a Path,
    pub packet: &'a [u8],
    pub policy: &'a Config,
    pub(crate) lease: &'a File,
}

#[derive(Debug)]
pub(crate) struct Output {
    pub thread: String,
    pub edits: Vec<Edit>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edit {
    pub path: String,
    #[serde(deserialize_with = "required_content")]
    pub content: Option<String>,
}

fn required_content<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<String>, D::Error> {
    Option::deserialize(input)
}

pub(crate) trait Provider {
    fn execute<'a>(
        &'a self,
        job: Job<'a>,
        cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<Output>> + 'a>>;
}

pub(crate) async fn cancelled(mut receiver: watch::Receiver<bool>) {
    while !*receiver.borrow() {
        if receiver.changed().await.is_err() {
            return;
        }
    }
}
