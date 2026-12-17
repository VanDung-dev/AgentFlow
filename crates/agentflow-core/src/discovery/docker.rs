use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::{
    observation::Observation,
    process::{self, Failure},
};

#[derive(Debug, Serialize)]
pub struct Docker {
    pub enabled: bool,
    pub client_version: Observation<String>,
    pub context: Observation<String>,
    pub endpoint_transport: Observation<&'static str>,
    pub engine_version: Observation<String>,
    pub capacity: Observation<Capacity>,
    pub buildx_version: Observation<String>,
    pub buildkit_version: Observation<String>,
    pub storage: Observation<Vec<DiskUsage>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Capacity {
    pub architecture: String,
    pub operating_system: String,
    pub logical_cpus: u32,
    pub memory_bytes: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DiskUsage {
    #[serde(rename(deserialize = "Type"))]
    pub resource_type: String,
    #[serde(rename(deserialize = "Size"))]
    pub size: String,
    #[serde(rename(deserialize = "Reclaimable"))]
    pub reclaimable: String,
}

impl Docker {
    fn unavailable(enabled: bool, reason: &'static str) -> Self {
        Self {
            enabled,
            client_version: Observation::unavailable(reason),
            context: Observation::unavailable(reason),
            endpoint_transport: Observation::unavailable(reason),
            engine_version: Observation::unavailable(reason),
            capacity: Observation::unavailable(reason),
            buildx_version: Observation::unavailable(reason),
            buildkit_version: Observation::unavailable(reason),
            storage: Observation::unavailable(reason),
        }
    }
}

pub(crate) struct DockerCli {
    pub(crate) executable: PathBuf,
    deadline: Duration,
}

impl DockerCli {
    pub(crate) async fn configured_endpoint(deadline: Duration) -> Option<(PathBuf, String)> {
        let cli = Self {
            executable: process::executable("docker")?,
            deadline,
        };
        let context = line(cli.query(&["context", "show"]).await);
        let endpoint = cli.endpoint(&context).await.ok()?;
        local_socket(&endpoint).then_some((cli.executable, endpoint))
    }
    async fn query(&self, args: &[&str]) -> Result<Vec<u8>, Failure> {
        let mut command = Command::new(&self.executable);
        command.args(args);
        process::capture(command, self.deadline).await
    }

    async fn local_query(
        &self,
        endpoint: &str,
        args: &[&str],
        buildx_root: Option<&Path>,
    ) -> Result<Vec<u8>, Failure> {
        let mut command = Command::new(&self.executable);
        command
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_TLS")
            .env_remove("DOCKER_TLS_VERIFY")
            .env_remove("DOCKER_CERT_PATH")
            .args(["--host", endpoint])
            .args(args);
        if let Some(root) = buildx_root {
            command
                .env("BUILDX_CONFIG", root)
                .env_remove("BUILDX_BUILDER");
        }
        process::capture(command, self.deadline).await
    }

    async fn endpoint(&self, context: &Observation<String>) -> Result<String, &'static str> {
        if nonempty_env("DOCKER_CONTEXT").is_none()
            && let Some(host) = nonempty_env("DOCKER_HOST")
        {
            return host
                .into_string()
                .map_err(|_| "Configured Docker endpoint is not valid UTF-8.");
        }
        let context = context.as_value().ok_or("Docker context is unavailable.")?;
        let output = self
            .query(&[
                "context",
                "inspect",
                "--format",
                "{{.Endpoints.docker.Host}}",
                "--",
                context,
            ])
            .await
            .map_err(|error| error.reason())?;
        process::single_line(&output)
            .map(str::to_owned)
            .map_err(|_| "Docker context did not expose an endpoint.")
    }
}

pub async fn discover(enabled: bool, deadline: Duration) -> Docker {
    if !enabled {
        return Docker::unavailable(false, "Docker probes are disabled by policy.");
    }
    let Some(executable) = process::executable("docker") else {
        return Docker::unavailable(
            true,
            "Docker executable was not found on the trusted absolute PATH.",
        );
    };
    let cli = DockerCli {
        executable,
        deadline,
    };
    let mut report = Docker::unavailable(true, "The local Docker Engine has not been verified.");
    let (version, context, buildx) = tokio::join!(
        cli.query(&["--version"]),
        cli.query(&["context", "show"]),
        cli.query(&["buildx", "version"]),
    );
    report.client_version = line(version);
    report.context = line(context);
    report.buildx_version = line(buildx);

    let endpoint = match cli.endpoint(&report.context).await {
        Ok(endpoint) => endpoint,
        Err(reason) => {
            report.endpoint_transport = Observation::unavailable(reason);
            return report;
        }
    };
    if !local_socket(&endpoint) {
        report.endpoint_transport =
            Observation::unsupported("Phase 1 probes only absolute local Unix sockets.");
        return report;
    }
    report.endpoint_transport = Observation::available("unix");
    report.engine_version = line(
        cli.local_query(
            &endpoint,
            &["version", "--format", "{{.Server.Version}}"],
            None,
        )
        .await,
    );
    if report.engine_version.as_value().is_none() {
        report.engine_version = match report.engine_version {
            Observation::Unavailable { reason } => {
                Observation::unavailable(format!("Local Docker Engine query failed. {reason}"))
            }
            status => status,
        };
        return report;
    }

    let (capacity, storage, buildkit) = tokio::join!(
        cli.local_query(&endpoint, &["info", "--format",
            r#"{"architecture":{{json .Architecture}},"operating_system":{{json .OSType}},"logical_cpus":{{json .NCPU}},"memory_bytes":{{json .MemTotal}}}"#], None),
        cli.local_query(&endpoint, &["system", "df", "--format", "json"], None),
        buildkit(&cli, &endpoint, report.buildx_version.as_value().is_some()),
    );
    report.capacity = parse_query(
        capacity,
        |data| {
            let info: Capacity = serde_json::from_slice(data).ok()?;
            (!info.architecture.is_empty()
                && !info.operating_system.is_empty()
                && info.logical_cpus > 0
                && info.memory_bytes > 0)
                .then_some(info)
        },
        "Docker Engine did not report valid capacity.",
    );
    report.storage = parse_query(
        storage,
        parse_disk_usage,
        "Docker Engine did not return a valid disk-usage summary.",
    );
    report.buildkit_version = buildkit;
    report
}

fn nonempty_env(key: &str) -> Option<OsString> {
    std::env::var_os(key).filter(|value| !value.is_empty())
}

fn local_socket(endpoint: &str) -> bool {
    endpoint
        .strip_prefix("unix://")
        .is_some_and(|path| Path::new(path).is_absolute() && !path.contains(['\n', '\r', '\0']))
}

async fn buildkit(cli: &DockerCli, endpoint: &str, has_plugin: bool) -> Observation<String> {
    if !has_plugin {
        return Observation::unavailable(
            "Local Engine BuildKit inspection requires Docker Buildx.",
        );
    }
    let Ok(state) = tempfile::tempdir() else {
        return Observation::unavailable("Could not isolate Buildx discovery state.");
    };
    let output = cli
        .local_query(
            endpoint,
            &["buildx", "inspect", "default"],
            Some(state.path()),
        )
        .await;
    parse_query(
        output,
        parse_buildkit,
        "The Engine-integrated builder did not report a running BuildKit version.",
    )
}

fn parse_buildkit(data: &[u8]) -> Option<String> {
    let output = std::str::from_utf8(data).ok()?;
    let field = |label| {
        output
            .lines()
            .find_map(|line| line.trim_start().strip_prefix(label))
            .map(str::trim)
    };
    if field("Driver:")? != "docker" || field("Status:")? != "running" {
        return None;
    }
    field("BuildKit version:")
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn parse_disk_usage(data: &[u8]) -> Option<Vec<DiskUsage>> {
    let usage: Vec<DiskUsage> = std::str::from_utf8(data)
        .ok()?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .ok()?;
    (!usage.is_empty()).then_some(usage)
}

fn line(result: Result<Vec<u8>, Failure>) -> Observation<String> {
    parse_query(
        result,
        |data| process::single_line(data).ok().map(str::to_owned),
        "Docker returned an empty or invalid response.",
    )
}

fn parse_query<T>(
    result: Result<Vec<u8>, Failure>,
    parse: impl FnOnce(&[u8]) -> Option<T>,
    invalid: &'static str,
) -> Observation<T> {
    match result {
        Ok(data) => {
            parse(&data).map_or_else(|| Observation::unavailable(invalid), Observation::available)
        }
        Err(error) => Observation::unavailable(error.reason()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_unix_endpoints_are_probed() {
        for endpoint in [
            "",
            "unix://relative",
            "ssh://localhost",
            "tcp://127.0.0.1:2375",
        ] {
            assert!(!local_socket(endpoint), "{endpoint}");
        }
        assert!(local_socket("unix:///var/run/docker.sock"));
    }

    #[test]
    fn buildkit_requires_local_driver_running_and_version() {
        assert_eq!(
            parse_buildkit(b"Driver: docker\n  Status: running\n  BuildKit version: v0.25.0\n")
                .as_deref(),
            Some("v0.25.0")
        );
        assert!(
            parse_buildkit(b"Driver: remote\n  Status: running\n  BuildKit version: v0.25.0\n")
                .is_none()
        );
        assert!(parse_buildkit(b"Driver: docker\n  Status: stopped\n").is_none());
    }

    #[test]
    fn parses_docker_disk_usage_as_separate_rows() {
        let rows = parse_disk_usage(b"{\"Type\":\"Images\",\"Size\":\"2GB\",\"Reclaimable\":\"1GB (50%)\"}\n{\"Type\":\"Build Cache\",\"Size\":\"6MB\",\"Reclaimable\":\"6MB\"}\n").unwrap();
        assert_eq!(rows[1].resource_type, "Build Cache");
        assert!(parse_disk_usage(b"").is_none());
    }
}
