//! Guarded reads and removals of a regular file or a symlink on the Node.

use std::fs::File;
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use rustix::fs::{openat, readlinkat, statat, unlinkat, AtFlags, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::Deserialize;

use crate::conditional::Entry;
use crate::{bounded, invalid, sha256, Failure, System, DIGEST};

const MAX_FILE: u64 = 1024 * 1024;
const ABSENT: &str = "";

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Owner {
    File {
        line: String,
        legacy_sha256: Option<String>,
    },
    Symlink {
        targets: Vec<String>,
    },
}

pub(crate) fn read(
    system: &impl System,
    path: &str,
    owner: &Owner,
) -> Result<Option<String>, Failure> {
    match owner {
        Owner::File {
            line,
            legacy_sha256,
        } if line.split_once('=').is_some_and(|(key, value)| {
            !key.is_empty()
                && !value.is_empty()
                && line.len() <= 256
                && !line.chars().any(char::is_control)
        }) && legacy_sha256
            .as_ref()
            .is_none_or(|digest| DIGEST.is_match(digest)) => {}
        Owner::Symlink { targets }
            if !targets.is_empty()
                && targets.len() <= 4
                && targets.iter().all(|target| {
                    !target.is_empty()
                        && target.len() <= 4096
                        && !target.chars().any(char::is_control)
                }) => {}
        _ => return Err(invalid("revision owner")),
    }
    let Some(entry) = entry(system, path)? else {
        return Ok(None);
    };
    Ok(snapshot(&entry, Some(owner))?.map(|(_, revision)| revision))
}

fn entry(system: &impl System, path: &str) -> Result<Option<Entry>, Failure> {
    if !bounded(path)
        || Path::new(path)
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(invalid("revision path"));
    }
    match Entry::open(system, path) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(conflict()),
    }
}

fn snapshot(entry: &Entry, owner: Option<&Owner>) -> Result<Option<(Stat, String)>, Failure> {
    let name = entry.path.file_name().ok_or_else(conflict)?;
    let Some(before) = stat(&entry.folder, name).map_err(|_| conflict())? else {
        return Ok(None);
    };
    let digest = match rustix::fs::FileType::from_raw_mode(before.st_mode) {
        rustix::fs::FileType::RegularFile if !matches!(owner, Some(Owner::Symlink { .. })) => {
            let file = crate::fs::open_path(&entry.path).map_err(|_| conflict())?;
            let meta = file.metadata().map_err(|_| conflict())?;
            if !meta.is_file()
                || (
                    meta.dev(),
                    meta.ino(),
                    meta.ctime(),
                    i128::from(meta.ctime_nsec()),
                ) != identity(&before)
                || meta.len() > MAX_FILE
            {
                return Err(conflict());
            }
            let file = File::options()
                .read(true)
                .custom_flags(libc::O_NOATIME)
                .open(format!("/proc/self/fd/{}", file.as_raw_fd()))
                .map_err(|_| conflict())?;
            let mut bytes = Vec::new();
            file.take(MAX_FILE + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| conflict())?;
            if u64::try_from(bytes.len()).ok() != Some(meta.len()) {
                return Err(conflict());
            }
            let digest = sha256(&bytes);
            if let Some(Owner::File {
                line,
                legacy_sha256,
            }) = owner
            {
                let key = line.split_once('=').ok_or_else(conflict)?.0;
                let mut markers = bytes.split(|byte| *byte == b'\n').filter(|text| {
                    text.strip_prefix(key.as_bytes())
                        .is_some_and(|rest| rest.starts_with(b"="))
                });
                let approved = match markers.next() {
                    Some(marker) => marker == line.as_bytes() && markers.next().is_none(),
                    None => legacy_sha256.as_ref() == Some(&digest),
                };
                if !approved {
                    return Err(conflict());
                }
            }
            digest
        }
        rustix::fs::FileType::Symlink if !matches!(owner, Some(Owner::File { .. })) => {
            let target = readlinkat(&entry.folder, name, Vec::new()).map_err(|_| conflict())?;
            if let Some(Owner::Symlink { targets }) = owner {
                if !targets
                    .iter()
                    .any(|allowed| allowed.as_bytes() == target.as_bytes())
                {
                    return Err(conflict());
                }
            }
            sha256(target.as_bytes())
        }
        _ => return Err(conflict()),
    };
    if stat(&entry.folder, name)
        .map_err(|_| conflict())?
        .as_ref()
        .map(identity)
        != Some(identity(&before))
    {
        return Err(conflict());
    }
    let (device, inode, seconds, nanos) = identity(&before);
    let revision = sha256(format!("{device}:{inode}:{seconds}:{nanos}:{digest}").as_bytes());
    Ok(Some((before, revision)))
}

pub(crate) fn check(system: &impl System, path: &str, expected: &str) -> Result<(), Failure> {
    validate(expected)?;
    let seen = entry(system, path)?
        .as_ref()
        .map(|entry| snapshot(entry, None))
        .transpose()?
        .flatten();
    if seen
        .as_ref()
        .map_or(ABSENT, |(_, revision)| revision.as_str())
        != expected
    {
        return Err(conflict());
    }
    Ok(())
}

pub(crate) fn remove(system: &impl System, path: &str, expected: &str) -> Result<u32, Failure> {
    validate(expected)?;
    let Some(mut entry) = entry(system, path)? else {
        return Ok(0);
    };
    let failed = || Failure::new("file.delete_failed", "guarded path removal failed");
    entry.lock_folder().map_err(|_| failed())?;
    let Some((before, revision)) = snapshot(&entry, None)? else {
        return Ok(0);
    };
    let name = entry.path.file_name().ok_or_else(conflict)?;
    if revision != expected
        || stat(&entry.folder, name)
            .map_err(|_| conflict())?
            .as_ref()
            .map(identity)
            != Some(identity(&before))
    {
        return Err(conflict());
    }
    unlinkat(&entry.folder, name, AtFlags::empty()).map_err(|_| failed())?;
    entry.folder.sync_all().map_err(|_| failed())?;
    if stat(&entry.folder, name).map_err(|_| failed())?.is_some() {
        return Err(conflict());
    }
    Ok(1)
}

fn validate(revision: &str) -> Result<(), Failure> {
    if revision.is_empty() || DIGEST.is_match(revision) {
        Ok(())
    } else {
        Err(invalid("expected revision"))
    }
}

pub(crate) fn stat(
    directory: &impl std::os::fd::AsFd,
    name: impl rustix::path::Arg,
) -> Result<Option<Stat>, Errno> {
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(entry) => Ok(Some(entry)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn open_directory(
    directory: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
) -> Result<std::os::fd::OwnedFd, Errno> {
    openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

pub(crate) fn identity(stat: &Stat) -> (u64, u64, i64, i128) {
    (
        stat.st_dev,
        stat.st_ino,
        stat.st_ctime,
        i128::from(stat.st_ctime_nsec),
    )
}

fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "path type, owner or revision differs",
    )
}
