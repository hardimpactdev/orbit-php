//! Prune environment files from one Process directory without traversing links.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd as _};
use std::os::unix::fs::OpenOptionsExt as _;

use rustix::fs::{fstat, openat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::conditional::Entry;
use crate::file_revision::{identity, open_directory, stat};
use crate::{invalid, parse, Failure, System, DIGEST};

const OWNER_MARKER: &str = "# Orbit Process ";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    process_id: u64,
    keep_digest: Option<String>,
}

/// The effects, without filenames or environment contents.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct PrunedEnvironment {
    /// Number of digest files and abandoned writer files unlinked by this call.
    pub removed_files: u64,
    /// Whether this call removed the directory.
    pub removed_directory: bool,
}

/// Remove the files in one Process environment directory, optionally keeping one digest.
///
/// # Errors
///
/// Refuses invalid input, any unexpected directory entry, or a failed filesystem change.
pub fn process_environment_prune(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<PrunedEnvironment, Failure> {
    if !input.is_object()
        || input
            .get("keep_digest")
            .is_some_and(serde_json::Value::is_null)
    {
        return Err(invalid("process_id or keep_digest"));
    }
    let input: Input = parse(input)?;
    if input.process_id == 0
        || input.process_id > i64::MAX.unsigned_abs()
        || input
            .keep_digest
            .as_ref()
            .is_some_and(|digest| !valid_digest(digest))
    {
        return Err(invalid("process_id or keep_digest"));
    }
    let root = "/etc/orbit/processes";
    let path = format!("{root}/{}", input.process_id);
    let entry = match Entry::open(system, &path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PrunedEnvironment::default())
        }
        Err(error) => {
            return Err(Errno::from_io_error(&error).map_or_else(|| failed(error), folder_error))
        }
    };
    let leaf = entry.path.file_name().ok_or_else(invalid_entry)?;
    let mut folder = match open_directory(&entry.folder, leaf) {
        Ok(folder) => Entry::at(File::from(folder), OsStr::new(".")),
        Err(Errno::NOENT) => return Ok(PrunedEnvironment::default()),
        Err(error) => return Err(folder_error(error)),
    };
    // Share the sealed writer's lock and explicitly release it even if a fork inherited the descriptor.
    folder.lock_folder().map_err(failed)?;
    prune(&entry, &folder.folder, &input, system.root_ids())
}

fn prune(
    entry: &Entry,
    folder: &File,
    input: &Input,
    root: (u32, u32),
) -> Result<PrunedEnvironment, Failure> {
    let mut result = PrunedEnvironment::default();
    let leaf = entry.path.file_name().ok_or_else(invalid_entry)?;
    let info = fstat(folder).map_err(failed)?;
    let keep = input
        .keep_digest
        .as_ref()
        .map(|digest| format!("{digest}.env"));
    let same_folder = || {
        let current = stat(&entry.folder, leaf).map_err(failed)?;
        if current.is_some_and(|current| {
            (current.st_dev, current.st_ino) == (info.st_dev, info.st_ino)
                && FileType::from_raw_mode(current.st_mode) == FileType::Directory
                && (current.st_uid, current.st_gid) == root
                && current.st_mode & 0o022 == 0
        }) {
            Ok(())
        } else {
            Err(invalid_entry())
        }
    };
    same_folder()?;
    let marker = format!("{OWNER_MARKER}{}\n", input.process_id);
    for (name, before) in entries(folder, root, &marker)? {
        if keep
            .as_ref()
            .is_some_and(|keep| keep.as_bytes() == name.to_bytes())
        {
            continue;
        }
        same_folder()?;
        let Some(current) = stat(folder, name.as_c_str()).map_err(failed)? else {
            continue;
        };
        if !root_file(&current, root.0) || identity(&before) != identity(&current) {
            return Err(invalid_entry());
        }
        match unlinkat(folder, name.as_c_str(), AtFlags::empty()) {
            Ok(()) => result.removed_files += 1,
            Err(Errno::NOENT) => {}
            Err(Errno::ISDIR) => return Err(invalid_entry()),
            Err(error) => return Err(failed(error)),
        }
    }
    same_folder()?;
    if keep.is_some() {
        rustix::fs::fsync(folder).map_err(failed)?;
        return Ok(result);
    }
    match unlinkat(&entry.folder, leaf, AtFlags::REMOVEDIR) {
        Ok(()) => {}
        Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR) => return Err(invalid_entry()),
        Err(error) => return Err(failed(error)),
    }
    entry.folder.sync_all().map_err(failed)?;
    if stat(&entry.folder, leaf).map_err(failed)?.is_some() {
        return Err(invalid_entry());
    }
    result.removed_directory = true;
    Ok(result)
}

fn entries(
    folder: &impl AsFd,
    root: (u32, u32),
    marker: &str,
) -> Result<Vec<(CString, Stat)>, Failure> {
    let mut files = Vec::new();
    for child in Dir::read_from(folder).map_err(failed)? {
        let name = child.map_err(failed)?.file_name().to_owned();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let leaf = name.to_str().map_err(|_| invalid_entry())?;
        let scratch = sealed_writer_scratch(leaf);
        if !scratch && !leaf.strip_suffix(".env").is_some_and(valid_digest) {
            return Err(invalid_entry());
        }
        if let Some(current) = stat(folder, name.as_c_str()).map_err(failed)? {
            if !root_file(&current, root.0) {
                return Err(invalid_entry());
            }
            if !scratch {
                if current.st_gid != root.1 || current.st_mode & 0o7777 != 0o600 {
                    return Err(invalid_entry());
                }
                check_marker(folder, &name, &current, marker)?;
            }
            files.push((name, current));
        }
    }
    Ok(files)
}

fn check_marker(
    folder: &impl AsFd,
    name: &CStr,
    before: &Stat,
    marker: &str,
) -> Result<(), Failure> {
    let entry = openat(
        folder,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(folder_error)?;
    if identity(&fstat(&entry).map_err(failed)?) != identity(before) {
        return Err(invalid_entry());
    }
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOATIME)
        .open(format!("/proc/self/fd/{}", entry.as_raw_fd()))
        .map_err(failed)?;
    let mut prefix = Vec::with_capacity(marker.len());
    file.take(u64::try_from(marker.len()).map_err(failed)?)
        .read_to_end(&mut prefix)
        .map_err(failed)?;
    // The historical Docker renderer wrote only KEY=VALUE lines. A systemd file carries this exact owner line.
    if prefix.starts_with(OWNER_MARKER.as_bytes()) && prefix != marker.as_bytes() {
        return Err(invalid_entry());
    }
    Ok(())
}

fn root_file(stat: &Stat, uid: u32) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_uid == uid
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && DIGEST.is_match(digest)
}

// private_file::replace stages the sealed write with fs::scratch("entry", "partial", ...).
fn sealed_writer_scratch(name: &str) -> bool {
    let Some((pid, suffix)) = name
        .strip_prefix(".entry.partial-")
        .and_then(|tail| tail.split_once('-'))
    else {
        return false;
    };
    let Some((nanos, count)) = suffix.split_at_checked(8) else {
        return false;
    };
    let (Ok(pid), Ok(nanos), Ok(count)) = (
        pid.parse::<u32>(),
        u32::from_str_radix(nanos, 16),
        u64::from_str_radix(count, 16),
    ) else {
        return false;
    };
    pid > 0
        && nanos < 1_000_000_000
        && name == format!(".entry.partial-{pid}-{nanos:08x}{count:04x}")
}

fn invalid_entry() -> Failure {
    Failure::new(
        "process.env_entry_invalid",
        "unexpected Process environment entry",
    )
}

fn folder_error(error: Errno) -> Failure {
    match error {
        Errno::NOTDIR | Errno::LOOP => invalid_entry(),
        _ => failed(error),
    }
}

fn failed(_: impl std::fmt::Display) -> Failure {
    Failure::new("file.ensure_failed", "Process environment pruning failed")
}
