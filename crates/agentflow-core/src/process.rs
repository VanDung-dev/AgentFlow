use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum Failure {
    Io,
    Timeout,
    OutputLimit,
    Exit(Option<i32>),
}

impl Failure {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Io => "Tool could not be started or its output could not be read.",
            Self::Timeout => "Tool timed out.",
            Self::OutputLimit => "Tool output exceeded the diagnostic limit.",
            Self::Exit(_) => "Tool exited unsuccessfully.",
        }
    }
}

pub(crate) async fn capture(mut command: Command, deadline: Duration) -> Result<Vec<u8>, Failure> {
    output(&mut command, deadline, OUTPUT_LIMIT, None).await
}

pub(crate) async fn output(
    command: &mut Command,
    deadline: Duration,
    limit: u64,
    input: Option<std::fs::File>,
) -> Result<Vec<u8>, Failure> {
    command
        .stdin(input.map_or_else(Stdio::null, Stdio::from))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| Failure::Io)?;
    let mut stream = child.stdout.take().ok_or(Failure::Io)?.take(limit + 1);
    let mut output = Vec::new();
    let completed: Result<ExitStatus, Failure> = timeout(deadline, async {
        stream
            .read_to_end(&mut output)
            .await
            .map_err(|_| Failure::Io)?;
        if output.len() as u64 > limit {
            return Err(Failure::OutputLimit);
        }
        child.wait().await.map_err(|_| Failure::Io)
    })
    .await
    .map_err(|_| Failure::Timeout)?;
    let status = completed?;
    if !status.success() {
        return Err(Failure::Exit(status.code()));
    }
    Ok(output)
}

pub(crate) fn executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
}

pub(crate) fn single_line(data: &[u8]) -> io::Result<&str> {
    let data = data.strip_suffix(b"\n").unwrap_or(data);
    std::str::from_utf8(data)
        .ok()
        .filter(|value| !value.is_empty() && !value.contains(['\n', '\r', '\0']))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Expected one nonempty UTF-8 line",
            )
        })
}

pub(crate) fn git_environment(key: &OsStr) -> bool {
    std::os::unix::ffi::OsStrExt::as_bytes(key).starts_with(b"GIT_")
}
