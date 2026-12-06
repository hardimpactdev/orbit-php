//! Conditional publication and deletion on the Node.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{
    fchown, symlink, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};

use rustix::fs::{openat2, renameat_with, Mode, OFlags, RenameFlags, ResolveFlags, CWD};
use rustix::io::Errno;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::{bounded, fs as host_fs, invalid, BlobRef, Failure, Ids, Owner, System, DIGEST, NAME};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    path: String,
    content: BlobRef,
    owner: Owner,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    path: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    path: String,
    target: String,
    user: String,
    group: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkGuard {
    link_sha256: String,
    lock: String,
}

pub(crate) fn replace_link(
    system: &impl System,
    path: &str,
    target: &str,
    uid: u32,
    gid: u32,
    guard: &LinkGuard,
) -> Result<u32, Failure> {
    if !bounded(path)
        || !bounded(&guard.lock)
        || path == guard.lock
        || !DIGEST.is_match(&guard.link_sha256)
        || target.len() > 4096
    {
        return Err(invalid("guarded link"));
    }
    let _lock = crate::lock::checked(system, &guard.lock)?;
    replace_link_locked(system, path, target, uid, gid, &guard.link_sha256)
}

pub(crate) fn guarded_link_target(
    system: &impl System,
    path: &str,
    uid: u32,
    gid: u32,
) -> Result<String, Failure> {
    let entry = Entry::open(system, path).map_err(|_| conflict())?;
    let (target, _) = link_state(&entry, uid, gid)?;
    target.into_os_string().into_string().map_err(|_| conflict())
}

pub(crate) fn replace_link_locked(
    system: &impl System,
    path: &str,
    target: &str,
    uid: u32,
    gid: u32,
    previous: &str,
) -> Result<u32, Failure> {
    let failed = || {
        Failure::new(
            "symlink.publish_failed",
            "guarded symlink publication failed",
        )
    };
    let entry = Entry::open(system, path).map_err(|_| failed())?;
    let (before, metadata) = link_state(&entry, uid, gid)?;
    if before.as_os_str() == target {
        return Ok(0);
    }
    if crate::sha256(before.as_os_str().as_bytes()) != previous {
        return Err(conflict());
    }

    let (temporary, ()) = host_fs::scratch(&entry.folder_path.join("entry"), "link", |path| {
        symlink(target, path)
    })
    .map_err(|_| failed())?;
    let result = (|| {
        system.lchown(&temporary, uid, gid).map_err(|_| failed())?;
        let (live, current) = link_state(&entry, uid, gid)?;
        if live != before || !same_identity(&metadata, &current) {
            return Err(conflict());
        }
        fs::rename(&temporary, &entry.path).map_err(|_| failed())?;
        entry.folder.sync_all().map_err(|_| failed())?;
        let (published, _) = link_state(&entry, uid, gid)?;
        if published.as_os_str() != target {
            return Err(conflict());
        }
        Ok(1)
    })();
    if result.is_err()
        && fs::remove_file(&temporary).is_err_and(|error| error.kind() != ErrorKind::NotFound)
    {
        return Err(failed());
    }
    result
}

fn link_state(entry: &Entry, uid: u32, gid: u32) -> Result<(PathBuf, fs::Metadata), Failure> {
    let before = fs::symlink_metadata(&entry.path).map_err(|_| conflict())?;
    if !before.is_symlink() || (before.uid(), before.gid()) != (uid, gid) {
        return Err(conflict());
    }
    let target = fs::read_link(&entry.path).map_err(|_| conflict())?;
    let after = fs::symlink_metadata(&entry.path).map_err(|_| conflict())?;
    if !after.is_symlink() || !same_identity(&before, &after) {
        return Err(conflict());
    }
    Ok((target, after))
}

/// Publishes a fully written file, with the supplied owner and mode, at a vacant name.
///
/// # Errors
///
/// Invalid input or content, a conflicting entry, or a failed file operation.
pub fn file_create_if_absent(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let Create {
        path,
        content,
        owner,
    } = object(input)?;
    create_file(system, &path, &content, &owner, false)
}

#[expect(clippy::fn_params_excessive_bools, reason = "Exclusivity is a single flag carried across both guarded file checks")]
pub(crate) fn create_file(
    system: &impl System,
    path: &str,
    content: &BlobRef,
    owner: &Owner,
    exclusive: bool,
) -> Result<u32, Failure> {
    if !bounded(path) || !owner.valid() {
        return Err(invalid("file"));
    }
    let failed = || Failure::new("file.create_failed", "conditional file publication failed");
    let ids = owner
        .ids(system, "file.create_failed")
        .map_err(|_| failed())?;
    if !DIGEST.is_match(&content.blob.sha256) {
        return Err(invalid("blob reference"));
    }
    let mut dest = Entry::open(system, path).map_err(|_| failed())?;
    if exclusive {
        dest.lock_folder().map_err(|_| failed())?;
    }
    if file_present(&dest.path, ids, &content.blob.sha256, exclusive, failed)? {
        return Ok(0);
    }
    let bytes = content
        .bytes(system)
        .map_err(|error| Failure::new(error.code, "file content unavailable"))?;
    let (temporary, mut file) =
        host_fs::scratch(&dest.folder_path.join("entry"), "partial", |path| {
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        })
        .map_err(|_| failed())?;
    let result = (|| {
        file.write_all(&bytes)?;
        fchown(&file, Some(ids.uid), Some(ids.gid))?;
        file.set_permissions(fs::Permissions::from_mode(ids.mode))?;
        file.sync_all()?;
        dest.publish(&temporary)
    })();
    let changed = cleanup(result, &temporary).map_err(|_| failed())?;
    if !file_present(&dest.path, ids, &content.blob.sha256, exclusive, failed)? {
        return Err(conflict());
    }
    Ok(u32::from(changed))
}

#[expect(clippy::fn_params_excessive_bools, reason = "Exclusivity only controls the guarded link-count check")]
fn file_present(
    path: &Path,
    ids: Ids,
    expected: &str,
    exclusive: bool,
    failed: impl Fn() -> Failure,
) -> Result<bool, Failure> {
    let Some((file, metadata)) = regular(path).map_err(|_| conflict())? else {
        return Ok(false);
    };
    if (metadata.uid(), metadata.gid(), metadata.mode() & 0o7777) != (ids.uid, ids.gid, ids.mode)
        || (exclusive && metadata.nlink() != 1)
        || digest(file).map_err(|_| failed())? != expected
        || !fs::symlink_metadata(path).is_ok_and(|live| same_revision(&metadata, &live))
    {
        return Err(conflict());
    }
    Ok(true)
}

/// Removes only the observed symlink revision. A missing link is already absent.
pub(crate) fn delete_link(
    system: &impl System,
    path: &str,
    sha256: &str,
    uid: u32,
    gid: u32,
) -> Result<u32, Failure> {
    if !bounded(path) || !DIGEST.is_match(sha256) {
        return Err(invalid("guarded symlink removal"));
    }
    let failed = || Failure::new("file.delete_failed", "conditional symlink deletion failed");
    let mut entry = match Entry::open(system, path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err(failed()),
    };
    entry.lock_folder().map_err(|_| failed())?;
    if fs::symlink_metadata(&entry.path).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Ok(0);
    }
    let (target, observed) = link_state(&entry, uid, gid)?;
    if crate::sha256(target.as_os_str().as_bytes()) != sha256
        || !fs::symlink_metadata(&entry.path).is_ok_and(|live| same_identity(&observed, &live))
    {
        return Err(conflict());
    }
    fs::remove_file(&entry.path).map_err(|_| failed())?;
    entry.folder.sync_all().map_err(|_| failed())?;
    match fs::symlink_metadata(&entry.path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(1),
        _ => Err(conflict()),
    }
}

/// Removes a plain file whose SHA-256 matches. A missing path is already absent.
///
/// # Errors
///
/// Invalid input, a non-regular or changed entry, a digest mismatch, or a failed file operation.
pub fn file_delete_if_digest(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let Delete { path, sha256 } = object(input)?;
    delete_file(system, &path, &sha256, None)
}

pub(crate) fn delete_file(
    system: &impl System,
    path: &str,
    sha256: &str,
    owned: Option<Ids>,
) -> Result<u32, Failure> {
    if !bounded(path) || !DIGEST.is_match(sha256) {
        return Err(invalid("file or digest"));
    }
    let failed = || Failure::new("file.delete_failed", "conditional file deletion failed");
    let mut dest = match Entry::open(system, path) {
        Ok(dest) => dest,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err(failed()),
    };
    delete_entry(&mut dest, sha256, owned)
}

pub(crate) fn delete_entry(
    dest: &mut Entry,
    sha256: &str,
    owned: Option<Ids>,
) -> Result<u32, Failure> {
    let failed = || Failure::new("file.delete_failed", "conditional file deletion failed");
    // Serialize conditional deletes in this directory. The descriptor also pins the parent across the check and unlink.
    dest.lock_folder().map_err(|_| failed())?;
    let Some((file, before)) = regular(&dest.path).map_err(|_| {
        if owned.is_some() {
            conflict()
        } else {
            failed()
        }
    })?
    else {
        return Ok(0);
    };
    if owned.is_some_and(|ids| {
        (
            before.uid(),
            before.gid(),
            before.mode() & 0o7777,
            before.nlink(),
        ) != (ids.uid, ids.gid, ids.mode, 1)
    }) || digest(&file).map_err(|_| failed())? != sha256
    {
        return Err(conflict());
    }
    let live = fs::symlink_metadata(&dest.path).map_err(|_| conflict())?;
    if !same_revision(&before, &live) {
        return Err(conflict());
    }
    fs::remove_file(&dest.path).map_err(|_| failed())?;
    dest.folder.sync_all().map_err(|_| failed())?;
    match fs::symlink_metadata(&dest.path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(1),
        _ => Err(conflict()),
    }
}

/// Publishes a symlink at a vacant name. A link holding the exact target is already present.
///
/// # Errors
///
/// Invalid input, a conflicting entry, or a failed link operation.
pub fn symlink_publish_if_absent(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let Link {
        path,
        target,
        user,
        group,
    } = object(input)?;
    if !bounded(&path) || !bounded(&target) || !NAME.is_match(&user) || !NAME.is_match(&group) {
        return Err(invalid("symlink"));
    }
    let failed = || {
        Failure::new(
            "symlink.publish_failed",
            "conditional symlink publication failed",
        )
    };
    let dest = Entry::open(system, &path).map_err(|_| failed())?;
    match fs::read_link(&dest.path) {
        Ok(live) if live.as_os_str() == target.as_str() => return Ok(0),
        Ok(_) => return Err(conflict()),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) if error.kind() == ErrorKind::InvalidInput => return Err(conflict()),
        Err(_) => return Err(failed()),
    }
    let uid = system.user(&user).map_err(|_| failed())?;
    let gid = system.group(&group).map_err(|_| failed())?;
    let (temporary, ()) = host_fs::scratch(&dest.folder_path.join("entry"), "link", |path| {
        symlink(&target, path)
    })
    .map_err(|_| failed())?;
    let result = system
        .lchown(&temporary, uid, gid)
        .map_err(io::Error::other)
        .and_then(|()| dest.publish(&temporary));
    let changed = cleanup(result, &temporary).map_err(|_| failed())?;
    let live = fs::read_link(&dest.path).map_err(|_| conflict())?;
    if live.as_os_str() != target.as_str() {
        return Err(conflict());
    }
    Ok(u32::from(changed))
}

pub(crate) struct Entry {
    pub(crate) folder: File,
    folder_locked: bool,
    pub(crate) folder_path: PathBuf,
    pub(crate) path: PathBuf,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if self.folder_locked {
            // Closing our descriptor alone leaves a concurrent fork holding the directory lock.
            let _ = self.folder.unlock();
        }
    }
}

impl Entry {
    pub(crate) fn lock_folder(&mut self) -> Result<(), std::fs::TryLockError> {
        self.folder.try_lock()?;
        self.folder_locked = true;
        Ok(())
    }

    pub(crate) fn open(system: &impl System, path: &str) -> io::Result<Self> {
        Self::open_at_path(&system.path(path))
    }

    pub(crate) fn open_at_path(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
        let leaf = path.file_name().ok_or(ErrorKind::InvalidInput)?;
        let folder = File::from(openat2(
            CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        Ok(Self::at(folder, leaf))
    }

    pub(crate) fn at(folder: File, leaf: &std::ffi::OsStr) -> Self {
        let folder_path = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()));
        let path = folder_path.join(leaf);
        Self {
            folder,
            folder_locked: false,
            folder_path,
            path,
        }
    }

    pub(crate) fn publish(&self, temporary: &Path) -> io::Result<bool> {
        match renameat_with(CWD, temporary, CWD, &self.path, RenameFlags::NOREPLACE) {
            Ok(()) => self.folder.sync_all().map(|()| true),
            Err(Errno::EXIST) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

pub(crate) fn cleanup(result: io::Result<bool>, temporary: &Path) -> io::Result<bool> {
    if !matches!(result, Ok(true)) {
        match fs::remove_file(temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    result
}

pub(crate) fn regular(path: &Path) -> io::Result<Option<(File, fs::Metadata)>> {
    let before = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err(io::Error::other("expected a plain file")),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let file = File::options()
        .read(true)
        .custom_flags(host_fs::NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let opened = file.metadata()?;
    if !same_revision(&before, &opened) {
        return Err(io::Error::other("file changed while opening"));
    }
    Ok(Some((file, opened)))
}

pub(crate) fn same_revision(before: &fs::Metadata, live: &fs::Metadata) -> bool {
    live.is_file() && same_identity(before, live)
}

fn same_identity(before: &fs::Metadata, live: &fs::Metadata) -> bool {
    (before.dev(), before.ino(), before.len()) == (live.dev(), live.ino(), live.len())
        && (before.ctime(), before.ctime_nsec()) == (live.ctime(), live.ctime_nsec())
        && (before.mtime(), before.mtime_nsec()) == (live.mtime(), live.mtime_nsec())
}

fn digest(mut file: impl io::Read) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "the entry differs from its expected state",
    )
}

pub(crate) fn object<T: serde::de::DeserializeOwned>(
    input: &serde_json::Value,
) -> Result<T, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    crate::parse(input).map_err(|_| invalid("input"))
}
