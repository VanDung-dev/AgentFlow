use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use sha2::{Digest, Sha256};

use crate::{
    error::{Error, ErrorCode, Result},
    foundation::digest::hex,
    git::Git,
    worktree::Source,
};

pub(super) const UID: u64 = 65_532;

pub(super) struct Payload {
    pub digest: String,
    pub directory: String,
    pub test_script_path: String,
    pub test_script_digest: String,
    pub build_script_digest: String,
    pub tar: File,
}

pub(super) async fn prepare(
    source: &Source,
    script_paths: [&str; 2],
    git_timeout: Duration,
    limit: u64,
) -> Result<Payload> {
    let git = Git::new(&source.workspace, git_timeout)?;
    let raw = match source.session.project.as_ref() {
        Some(project) => tempfile::tempfile_in(project.temporary_root()),
        None => tempfile::tempfile(),
    }
    .map_err(|_| invalid("Could not prepare the committed source snapshot."))?;
    let raw = git.archive_to(&source.revision, limit, raw).await?;
    let directory = format!("af-src-{}", uuid::Uuid::new_v4().simple());
    let test_script_path = format!("/{directory}-test.sh");
    let (tar, digest, test_script_digest, build_script_digest) = package(
        raw,
        &directory,
        &test_script_path,
        script_paths,
        limit,
        source.session.project.as_ref(),
    )?;
    Ok(Payload {
        digest,
        directory,
        test_script_path,
        test_script_digest,
        build_script_digest,
        tar,
    })
}

fn package(
    raw: File,
    directory: &str,
    test_script_path: &str,
    scripts: [&str; 2],
    limit: u64,
    project: Option<&crate::project_fs::Project>,
) -> Result<(File, String, String, String)> {
    let fail = |_| invalid("Could not package the committed source snapshot.");
    let mut input = tar::Archive::new(raw);
    let output_file = match project {
        Some(project) => tempfile::tempfile_in(project.temporary_root()),
        None => tempfile::tempfile(),
    }
    .map_err(fail)?;
    let mut output = tar::Builder::new(HashingWriter::new(output_file));
    let mut root = tar::Header::new_gnu();
    root.set_entry_type(tar::EntryType::Directory);
    root.set_size(0);
    permissions(&mut root, 0o755);
    output
        .append_data(&mut root, directory, std::io::empty())
        .map_err(fail)?;

    let mut seen = HashSet::new();
    let remaining = scripts.map(PathBuf::from);
    let mut wanted = [false; 2];
    let mut test_script = Vec::new();
    let mut build_digest = String::new();
    for entry in input.entries().map_err(fail)? {
        let mut entry = entry.map_err(fail)?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            // Git records the commit ID in a global PAX header. It is metadata, not a source file.
            continue;
        }
        let path = entry.path().map_err(fail)?.into_owned();
        if !safe_path(&path) || !seen.insert(path.clone()) {
            return Err(invalid(
                "Source snapshot contains an unsafe or duplicate path.",
            ));
        }
        let destination = Path::new(directory).join(&path);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(entry.size());
        if kind.is_file() {
            let mode = 0o644 | (entry.header().mode().map_err(fail)? & 0o111);
            permissions(&mut header, mode);
            for (index, script) in remaining.iter().enumerate() {
                if *script == path {
                    wanted[index] = true;
                }
            }
            if path == remaining[1] {
                if entry.size() > 1024 * 1024 {
                    return Err(invalid("The committed test script exceeds one MiB."));
                }
                entry.read_to_end(&mut test_script).map_err(fail)?;
                if path == remaining[0] {
                    build_digest = sha256(&test_script);
                }
                output
                    .append_data(&mut header, &destination, test_script.as_slice())
                    .map_err(fail)?;
            } else if path == remaining[0] {
                let mut build_script = Vec::new();
                entry.read_to_end(&mut build_script).map_err(fail)?;
                build_digest = sha256(&build_script);
                output
                    .append_data(&mut header, &destination, build_script.as_slice())
                    .map_err(fail)?;
            } else {
                output
                    .append_data(&mut header, &destination, entry)
                    .map_err(fail)?;
            }
        } else if kind.is_dir() {
            permissions(&mut header, 0o755);
            output
                .append_data(&mut header, &destination, entry)
                .map_err(fail)?;
        } else if kind.is_symlink() {
            let target = entry
                .link_name()
                .map_err(fail)?
                .ok_or_else(|| invalid("Missing symbolic link target."))?;
            if !scoped_link(&path, &target) {
                return Err(invalid(
                    "Source snapshot contains a symbolic link outside its root.",
                ));
            }
            permissions(&mut header, 0o777);
            output
                .append_link(&mut header, &destination, &*target)
                .map_err(fail)?;
        } else {
            return Err(invalid(
                "Source snapshot contains an unsupported tar entry.",
            ));
        }
    }
    if !wanted.into_iter().all(|found| found) {
        return Err(invalid(
            "Build and test scripts must be regular files in the committed Git archive.",
        ));
    }
    // Keep the selected test script separate from the build's writable source directory.
    let mut script = tar::Header::new_gnu();
    script.set_entry_type(tar::EntryType::Regular);
    script.set_size(test_script.len() as u64);
    script.set_mode(0o444);
    script.set_uid(0);
    script.set_gid(0);
    script.set_mtime(0);
    output
        .append_data(
            &mut script,
            test_script_path.trim_start_matches('/'),
            test_script.as_slice(),
        )
        .map_err(fail)?;
    let (mut file, size, digest) = output.into_inner().map_err(fail)?.finish();
    if size > limit {
        return Err(invalid(
            "Packaged source snapshot exceeds the configured size limit.",
        ));
    }
    file.rewind().map_err(fail)?;
    Ok((file, digest, sha256(&test_script), build_digest))
}

struct HashingWriter {
    inner: File,
    hasher: Sha256,
    bytes: u64,
}

impl HashingWriter {
    fn new(inner: File) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(self) -> (File, u64, String) {
        let digest = self.hasher.finalize();
        (self.inner, self.bytes, hex(&digest))
    }
}

impl Write for HashingWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        self.bytes = self.bytes.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn verify_test_script(archive: &[u8], expected_digest: &str) -> Result<()> {
    let invalid_script =
        |_| invalid("The generated image does not contain the committed test script.");
    let mut archive = tar::Archive::new(archive);
    let mut entries = archive.entries().map_err(invalid_script)?;
    let mut entry = entries
        .next()
        .ok_or_else(|| invalid("The generated image has no test script."))?
        .map_err(invalid_script)?;
    if !entry.header().entry_type().is_file() || entry.size() > 1024 * 1024 {
        return Err(invalid(
            "The generated image test script is not a supported regular file.",
        ));
    }
    let mut contents = Vec::new();
    entry.read_to_end(&mut contents).map_err(invalid_script)?;
    if entries.next().is_some() || sha256(&contents) != expected_digest {
        return Err(invalid(
            "The test script in the generated image does not match the committed source.",
        ));
    }
    Ok(())
}

pub(crate) use crate::foundation::digest::sha256;

pub(super) fn safe_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !crate::project_fs::contains_state(path)
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn scoped_link(path: &Path, target: &Path) -> bool {
    let mut depth = path.components().count() - 1;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::ParentDir if depth > 0 => depth -= 1,
            Component::CurDir => {}
            _ => return false,
        }
    }
    true
}

fn permissions(header: &mut tar::Header, mode: u32) {
    header.set_mode(mode);
    header.set_uid(UID);
    header.set_gid(UID);
    header.set_mtime(0);
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidWorkspace, message)
}

#[cfg(test)]
#[path = "../../../tests/unit/execution/snapshot.rs"]
mod tests;
