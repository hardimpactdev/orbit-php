//! Temporary copy of process.environment.prune. Replace with the implementation from process.destroy.
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use rustix::fs::{fstat, openat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::Deserialize;

use crate::{conditional::Entry, invalid, parse, Failure, System, DIGEST};

const FOLDER: &str = "/etc/orbit/processes";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prune {
    process_id: u64,
    keep_digest: Option<String>,
}

/// Removes obsolete, regularly named environment files from the exact Process directory.
///
/// # Errors
///
/// Refuses a symlink, an unexpected directory entry, an absent retained file or a changed directory.
pub fn process_environment_prune(
    system: &impl System,
    value: &serde_json::Value,
) -> Result<u32, Failure> {
    let input: Prune = parse(value)?;
    if input.process_id == 0
        || input
            .keep_digest
            .as_ref()
            .is_some_and(|digest| !DIGEST.is_match(digest))
    {
        return Err(invalid("process environment"));
    }
    let unexpected = || {
        Failure::new(
            "process.environment_foreign",
            "unexpected Process environment directory entry",
        )
    };
    let failed = || {
        Failure::new(
            "process.environment_prune_failed",
            "Process environment could not be pruned",
        )
    };
    let absent = || {
        if input.keep_digest.is_none() {
            Ok(0)
        } else {
            Err(Failure::new(
                "process.environment_missing",
                "retained Process environment is missing",
            ))
        }
    };
    let name = input.process_id.to_string();
    let path = format!("{FOLDER}/{name}");
    let parent = match Entry::open(system, &path) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return absent(),
        Err(_) => return Err(unexpected()),
    };
    let folder = match openat(
        &parent.folder,
        &name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(folder) => folder,
        Err(Errno::NOENT) => return absent(),
        Err(_) => return Err(unexpected()),
    };
    let folder = std::fs::File::from(folder);
    folder.try_lock().map_err(|_| failed())?;
    let (uid, _) = system.root_ids();
    for metadata in [folder.metadata(), parent.folder.metadata()] {
        let metadata = metadata.map_err(|_| failed())?;
        if metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
            return Err(unexpected());
        }
    }
    let keep = input.keep_digest.map(|digest| format!("{digest}.env"));
    let remove = checked_entries(&folder, keep.as_deref())?;
    for (leaf, dev, ino) in &remove {
        let live =
            statat(&folder, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|_| failed())?;
        if live.st_dev != *dev || live.st_ino != *ino {
            return Err(unexpected());
        }
        unlinkat(&folder, leaf.as_str(), AtFlags::empty()).map_err(|_| failed())?;
    }
    folder.sync_all().map_err(|_| failed())?;
    let mut changes = u32::try_from(remove.len()).map_err(|_| failed())?;
    if keep.is_none() {
        let opened = fstat(&folder).map_err(|_| failed())?;
        let live = statat(&parent.folder, OsStr::new(&name), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| failed())?;
        if opened.st_dev != live.st_dev || opened.st_ino != live.st_ino {
            return Err(unexpected());
        }
        unlinkat(&parent.folder, Path::new(&name), AtFlags::REMOVEDIR).map_err(|_| failed())?;
        parent.folder.sync_all().map_err(|_| failed())?;
        changes += 1;
    }
    Ok(changes)
}

fn checked_entries(
    folder: &std::fs::File,
    keep: Option<&str>,
) -> Result<Vec<(String, u64, u64)>, Failure> {
    let unexpected = || {
        Failure::new(
            "process.environment_foreign",
            "unexpected Process environment directory entry",
        )
    };
    let failed = || {
        Failure::new(
            "process.environment_prune_failed",
            "Process environment could not be enumerated",
        )
    };
    let mut retained = false;
    let mut remove = Vec::new();
    for item in Dir::read_from(folder).map_err(|_| failed())? {
        let item = item.map_err(|_| failed())?;
        let leaf = item.file_name().to_str().map_err(|_| unexpected())?;
        if matches!(leaf, "." | "..") {
            continue;
        }
        let metadata = statat(folder, leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| failed())?;
        if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile
            || !leaf
                .strip_suffix(".env")
                .is_some_and(|digest| DIGEST.is_match(digest))
        {
            return Err(unexpected());
        }
        if keep == Some(leaf) {
            retained = true;
        } else {
            remove.push((leaf.to_owned(), metadata.st_dev, metadata.st_ino));
        }
    }
    if keep.is_some() && !retained {
        return Err(Failure::new(
            "process.environment_missing",
            "retained Process environment is missing",
        ));
    }
    Ok(remove)
}
