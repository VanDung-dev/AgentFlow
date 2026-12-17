mod codex;

use std::{fs::File, future::Future, path::Path, pin::Pin};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{config::Config, error::Result};

pub use codex::Codex;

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
