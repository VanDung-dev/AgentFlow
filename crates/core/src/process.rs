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

/// Stream bounded stdout into a regular file without buffering the whole
/// payload in memory. The file is returned rewound for immediate reading.
pub(crate) async fn output_to_file(
    command: &mut Command,
    deadline: Duration,
    limit: u64,
    file: std::fs::File,
) -> Result<std::fs::File, Failure> {
    use std::io::{Seek, SeekFrom};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| Failure::Io)?;
    let mut stream = child.stdout.take().ok_or(Failure::Io)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut written = 0_u64;
    let completed: Result<ExitStatus, Failure> = timeout(deadline, async {
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = stream.read(&mut buffer).await.map_err(|_| Failure::Io)?;
            if read == 0 {
                break;
            }
            written = written
                .checked_add(read as u64)
                .ok_or(Failure::OutputLimit)?;
            if written > limit {
                return Err(Failure::OutputLimit);
            }
            file.write_all(&buffer[..read])
                .await
                .map_err(|_| Failure::Io)?;
        }
        file.flush().await.map_err(|_| Failure::Io)?;
        child.wait().await.map_err(|_| Failure::Io)
    })
    .await
    .map_err(|_| Failure::Timeout)?;
    let status = completed?;
    if !status.success() {
        return Err(Failure::Exit(status.code()));
    }
    let mut file = file.into_std().await;
    file.seek(SeekFrom::Start(0)).map_err(|_| Failure::Io)?;
    Ok(file)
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

#[derive(Debug, Default)]
pub(crate) struct BoundedOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub started: bool,
    pub complete: bool,
}

pub(crate) async fn bounded_output(
    command: &mut Command,
    deadline: Duration,
    limit: u64,
    captured: &mut BoundedOutput,
) -> Result<ExitStatus, Failure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| Failure::Io)?;
    captured.started = true;
    let stdout = child.stdout.take().ok_or(Failure::Io)?;
    let stderr = child.stderr.take().ok_or(Failure::Io)?;
    async fn drain(
        mut stream: impl tokio::io::AsyncRead + Unpin,
        buffer: &mut Vec<u8>,
        limit: u64,
        truncated: &mut bool,
    ) -> io::Result<()> {
        let mut bytes = [0; 8192];
        loop {
            let n = stream.read(&mut bytes).await?;
            if n == 0 {
                return Ok(());
            }
            let remaining = limit.saturating_sub(buffer.len() as u64) as usize;
            let kept = n.min(remaining);
            buffer.extend_from_slice(&bytes[..kept]);
            *truncated |= kept < n;
        }
    }
    let result = timeout(deadline, async {
        tokio::join!(
            drain(
                stdout,
                &mut captured.stdout,
                limit,
                &mut captured.stdout_truncated
            ),
            drain(
                stderr,
                &mut captured.stderr,
                limit,
                &mut captured.stderr_truncated
            ),
            child.wait()
        )
    })
    .await;
    match result {
        Ok((Ok(()), Ok(()), Ok(status))) => Ok(status),
        _ => {
            let _ = child.kill().await;
            Err(if result.is_err() {
                Failure::Timeout
            } else {
                Failure::Io
            })
        }
    }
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
