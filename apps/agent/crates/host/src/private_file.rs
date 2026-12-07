//! Single-file changes and match-only verification. Diagnostics contain no file bytes.

use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use crypto_box::SecretKey;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::conditional::{cleanup, conflict, object, regular, same_revision, Entry};
use crate::lock::FileLock;
use crate::{bounded, invalid, sha256, BlobRef, Failure, Ids, Owner, System, DIGEST};

const MAX_KEYS: usize = 1024 * 1024;
const MAX_PRIVATE: usize = 1024;
/// The padded standard base64 length of a 32-byte recipient key.
const RECIPIENT_TEXT: usize = 44;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorizedKey {
    path: String,
    owner: Owner,
    key: String,
    /// `absent` (feature `ssh.authorized_key.ensure_absent`) removes the key; without it the key is appended.
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedFile {
    path: String,
    recipient_path: String,
    owner: SealedOwner,
    sealed: String,
    sha256: String,
    from_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SealedOwner {
    Named(Owner),
    Numeric(PrivateReader),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateReader {
    uid: u32,
    gid: u32,
    mode: String,
}

impl PrivateReader {
    fn ids(&self) -> Result<Ids, Failure> {
        if self.uid == 0 || self.uid == u32::MAX || self.gid == u32::MAX || self.mode != "0400" {
            return Err(invalid("private file owner or mode"));
        }
        Ok(Ids { uid: self.uid, gid: self.gid, mode: 0o400 })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchFile {
    path: String,
    sha256: String,
    owner: Option<PrivateReader>,
}

#[derive(Debug, Serialize)]
pub struct FileMatch {
    matches: bool,
}

/// Appends a public key to one file and preserves existing bytes, owner and mode.
///
/// # Errors
///
/// Invalid input, unsafe entry, conflicting revision or failed I/O.
pub fn authorized_key_ensure(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let AuthorizedKey { path, owner, key, state } = object(input)?;
    let absent = match state.as_deref() {
        None => false,
        Some("absent") => true,
        Some(_) => return Err(invalid("authorized key state: absent")),
    };
    if !bounded(&path)
        || !owner.valid()
        || key.len() > 2048
        || key.trim() != key
        || key
            .bytes()
            .any(|byte| byte.is_ascii_control() && byte != b'\t')
    {
        return Err(invalid("authorized key"));
    }
    let identity = identity(&key).ok_or_else(|| invalid("authorized key"))?;
    let failed = || {
        Failure::new(
            "ssh.authorized_key_failed",
            "authorized key file update failed",
        )
    };
    let requested = owner
        .ids(system, "ssh.authorized_key_failed")
        .map_err(|_| failed())?;
    if requested.uid == 0 || !ssh_mode(requested.mode) {
        return Err(invalid("authorized key owner or mode"));
    }
    let entry = locked(system, &path, failed)?;
    let existing = snapshot(system, &entry, MAX_KEYS).map_err(|_| failed())?;
    let mut ids = requested;
    let mut bytes = Vec::new();
    if let Some(old) = &existing {
        ids = attributes(&old.meta);
        if ids.uid != requested.uid || ids.gid != requested.gid || !ssh_mode(ids.mode) {
            return Err(conflict());
        }
        if absent {
            return remove_key(system, &entry, old, ids, identity, failed);
        }
        if old.bytes.split(|&byte| byte == b'\n').any(|line| {
            // Comments may use a legacy encoding. The key fields themselves are ASCII.
            let line = String::from_utf8_lossy(line);
            has_identity(line.trim_start(), identity)
        }) {
            return Ok(0);
        }
        bytes.extend_from_slice(&old.bytes);
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
    }
    if absent {
        // No file holds no key: nothing to remove.
        return Ok(0);
    }
    bytes.extend_from_slice(key.as_bytes());
    bytes.push(b'\n');
    if bytes.len() > MAX_KEYS {
        return Err(failed());
    }
    replace(
        system,
        &entry,
        existing.as_ref(),
        ids,
        &bytes,
        MAX_KEYS,
        failed,
    )
}

/// Removes every line that holds `identity`, also behind an options prefix, and keeps every other byte, the owner and the
/// mode. Answers the count of lines removed: 0 when none held it.
fn remove_key(
    system: &impl System,
    entry: &Entry,
    old: &Snapshot,
    ids: Ids,
    identity: (&str, &str),
    failed: impl Fn() -> Failure,
) -> Result<u32, Failure> {
    let mut removed = 0u32;
    let mut bytes = Vec::with_capacity(old.bytes.len());
    for line in old.bytes.split_inclusive(|&byte| byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        if has_identity(text.trim(), identity) {
            removed += 1;
        } else {
            bytes.extend_from_slice(line);
        }
    }
    if removed == 0 {
        return Ok(0);
    }
    replace(system, entry, Some(old), ids, &bytes, MAX_KEYS, failed)?;
    Ok(removed)
}

fn ssh_mode(mode: u32) -> bool {
    mode & !0o644 == 0 && mode & 0o400 != 0
}

fn key_fields(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.split_ascii_whitespace();
    Some((fields.next()?, fields.next()?))
}

fn identity(line: &str) -> Option<(&str, &str)> {
    let (kind, body) = key_fields(line)?;
    let wire = STANDARD.decode(body).ok()?;
    let length = u32::try_from(kind.len()).ok()?.to_be_bytes();
    let data = wire
        .strip_prefix(length.as_slice())?
        .strip_prefix(kind.as_bytes())?;
    let valid = match kind {
        "ssh-ed25519" => data.len() == 36 && data.starts_with(&[0, 0, 0, 32]),
        "ssh-rsa" => ssh_fields(data, 2),
        "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" => {
            let curve = kind.strip_prefix("ecdsa-sha2-")?;
            let prefix = u32::try_from(curve.len()).ok()?.to_be_bytes();
            let point = data
                .strip_prefix(prefix.as_slice())?
                .strip_prefix(curve.as_bytes())?;
            ssh_fields(point, 1)
        }
        _ => false,
    };
    valid.then_some((kind, body))
}

fn has_identity(line: &str, expected: (&str, &str)) -> bool {
    if line.starts_with('#') {
        return false;
    }
    if key_fields(line) == Some(expected) {
        return true;
    }
    // Skip only the initial options token, respecting OpenSSH's quoted spaces.
    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && byte.is_ascii_whitespace() {
            return key_fields(&line[index..]) == Some(expected);
        }
    }
    false
}

fn ssh_fields(mut bytes: &[u8], count: usize) -> bool {
    for _ in 0..count {
        let Some((size, data)) = bytes.split_first_chunk::<4>() else {
            return false;
        };
        let Ok(len) = usize::try_from(u32::from_be_bytes(*size)) else {
            return false;
        };
        let Some((_, rest)) = data.split_at_checked(len) else {
            return false;
        };
        if len == 0 {
            return false;
        }
        bytes = rest;
    }
    bytes.is_empty()
}

/// Opens signed ciphertext with a root-owned, mode-0600 `X25519` recipient file: the 32 raw bytes, or
/// the same bytes in standard base64 with at most one trailing newline.
/// Publishes the plaintext as a root-owned mode-0600 file or a mode-0400 file for one numeric owner.
///
/// # Errors
///
/// Invalid input, unavailable recipient, revision conflict or failed I/O.
pub fn sealed_file_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let root_ids = private_ids(system);
    let SealedFile {
        path,
        recipient_path,
        owner,
        sealed,
        sha256: expected,
        from_sha256,
    } = object(input)?;
    if !bounded(&path)
        || !bounded(&recipient_path)
        || path == recipient_path
        || !DIGEST.is_match(&expected)
        || from_sha256
            .as_ref()
            .is_some_and(|value| !DIGEST.is_match(value))
        || sealed.len() > 1432
    {
        return Err(invalid("sealed file"));
    }
    let failed = || Failure::new("file.sealed_failed", "sealed file update failed");
    let ids = match owner {
        SealedOwner::Named(owner) => {
            if !owner.valid() || owner.ids(system, "file.sealed_failed").map_err(|_| failed())? != root_ids {
                return Err(invalid("private file owner or mode"));
            }
            root_ids
        }
        SealedOwner::Numeric(owner) => owner.ids()?,
    };
    let mut entry = Entry::open(system, &path).map_err(|_| failed())?;
    // A guarded replacement can lock the expected inode even when a service
    // uses the parent directory for its own singleton lock.
    let locked_file = if from_sha256.is_some() {
        let (file, meta) = regular(&entry.path).map_err(|_| failed())?.ok_or_else(conflict)?;
        Some((FileLock::try_new(file).map_err(|_| failed())?, meta))
    } else {
        entry.lock_folder().map_err(|_| failed())?;
        None
    };
    let recipient = Entry::open(system, &recipient_path).map_err(|_| failed())?;
    for parent in [&entry.folder, &recipient.folder] {
        let metadata = parent.metadata().map_err(|_| failed())?;
        if metadata.uid() != root_ids.uid || metadata.mode() & 0o022 != 0 {
            return Err(failed());
        }
    }
    let key = snapshot(system, &recipient, RECIPIENT_TEXT + 1)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    if attributes(&key.meta) != root_ids {
        return Err(failed());
    }
    let key = recipient_secret(&key.bytes).ok_or_else(failed)?;
    let sealed = STANDARD.decode(sealed).map_err(|_| failed())?;
    let secret = SecretKey::from(*key);
    let bytes = Zeroizing::new(secret.unseal(&sealed).map_err(|_| failed())?);
    if bytes.is_empty() || bytes.len() > MAX_PRIVATE || sha256(&bytes) != expected {
        return Err(failed());
    }
    let live = snapshot(system, &entry, MAX_PRIVATE).map_err(|_| failed())?;
    if let Some(current) = &live {
        if locked_file.as_ref().is_some_and(|(_, meta)| !same_revision(meta, &current.meta))
            || attributes(&current.meta) != ids
        {
            return Err(conflict());
        }
        let current = sha256(&current.bytes);
        if current == expected {
            return Ok(0);
        }
        if from_sha256.as_ref() != Some(&current) {
            return Err(conflict());
        }
    } else if from_sha256.is_some() {
        return Err(conflict());
    }
    replace(
        system,
        &entry,
        live.as_ref(),
        ids,
        &bytes,
        MAX_PRIVATE,
        failed,
    )
}

const PROCESS_ENV_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessEnvironment {
    path: String,
    recipient_path: String,
    sealed: Vec<BlobRef>,
}

/// Writes a private digest file from ciphertext. The signed path names the file, while the
/// ciphertext carries authenticated contents. No plaintext hash enters the order.
///
/// # Errors
///
/// Refuses invalid input, an unsafe directory or recipient, and conflicting file contents.
pub fn process_environment_ensure(system: &impl System, value: &serde_json::Value) -> Result<u32, Failure> {
    let input: ProcessEnvironment = object(value)?;
    if !bounded(&input.path) || !bounded(&input.recipient_path) || input.path == input.recipient_path {
        return Err(invalid("sealed digest file"));
    }
    let path = Path::new(&input.path);
    let (Some(leaf), Some(folder), Some(parent)) = (path.file_name(), path.parent().and_then(Path::file_name),
        path.parent().and_then(Path::parent).and_then(Path::file_name)) else {
        return Err(invalid("sealed digest file path"));
    };
    let root_dir = path.parent().and_then(Path::parent).and_then(Path::to_str)
        .ok_or_else(|| invalid("sealed digest file parent"))?;
    let failed = || Failure::new("file.sealed_failed", "sealed digest file could not be published");
    let ids = private_ids(system);
    let recipient = Entry::open(system, &input.recipient_path).map_err(|_| failed())?;
    let key = snapshot(system, &recipient, RECIPIENT_TEXT + 1).map_err(|_| failed())?.ok_or_else(failed)?;
    if attributes(&key.meta) != ids {
        return Err(failed());
    }
    let key = recipient_secret(&key.bytes).ok_or_else(failed)?;
    let sealed = process_content(system, &input.sealed, PROCESS_ENV_LIMIT + 48)?;
    let bytes = Zeroizing::new(SecretKey::from(*key).unseal(&sealed).map_err(|_| failed())?);
    if bytes.is_empty() || bytes.len() > PROCESS_ENV_LIMIT {
        return Err(failed());
    }

    let root = Entry::open(system, root_dir).map_err(|_| failed())?;
    let root = process_env_folder(&root.folder, parent, ids).map_err(|_| failed())?;
    let folder = process_env_folder(&root, folder, ids).map_err(|_| failed())?;
    let mut entry = Entry::at(folder, leaf);
    entry.lock_folder().map_err(|_| failed())?;
    let existing = snapshot(system, &entry, PROCESS_ENV_LIMIT).map_err(|_| failed())?;
    if let Some(existing) = existing {
        if attributes(&existing.meta) != ids || existing.bytes.as_slice() != bytes.as_slice() {
            return Err(conflict());
        }
        return Ok(0);
    }
    replace(system, &entry, None, ids, &bytes, PROCESS_ENV_LIMIT, failed)
}

pub(crate) fn process_content(system: &impl System, parts: &[BlobRef], limit: usize) -> Result<Vec<u8>, Failure> {
    if parts.is_empty() || parts.len() > 12 {
        return Err(invalid("process content"));
    }
    let mut content = Vec::new();
    for part in parts {
        let bytes = part.bytes(system)?;
        if bytes.len() > limit.saturating_sub(content.len()) {
            return Err(invalid("process content size"));
        }
        content.extend(bytes);
    }
    Ok(content)
}

/// Read the signed Process container definition from its content references.
///
/// # Errors
///
/// Refuses missing, changed, oversized or non-JSON content.
pub fn process_container_definition(system: &impl System, value: &serde_json::Value) -> Result<serde_json::Value, Failure> {
    let parts: Vec<BlobRef> = crate::parse(value)?;
    let bytes = process_content(system, &parts, 4 * 1024 * 1024)?;
    serde_json::from_slice(&bytes).map_err(|_| invalid("process container definition"))
}

/// Read one managed Docker environment from the verified Process digest path for an executor action.
///
/// # Errors
///
/// Refuses a foreign path, file or recipient-owned directory, and invalid bytes.
pub fn process_environment_read(system: &impl System, path: &str) -> Result<Vec<String>, Failure> {
    if !bounded(path) {
        return Err(invalid("sealed digest file path"));
    }
    let unavailable = || Failure::new("process.environment_unavailable", "the verified Process environment is unavailable");
    let entry = Entry::open(system, path).map_err(|_| unavailable())?;
    let ids = private_ids(system);
    let meta = entry.folder.metadata().map_err(|_| unavailable())?;
    if meta.uid() != ids.uid || meta.mode() & 0o022 != 0 {
        return Err(unavailable());
    }
    let file = snapshot(system, &entry, PROCESS_ENV_LIMIT).map_err(|_| unavailable())?.ok_or_else(unavailable)?;
    if attributes(&file.meta) != ids {
        return Err(unavailable());
    }
    let text = std::str::from_utf8(&file.bytes).map_err(|_| unavailable())?;
    Ok(text.lines().map(str::to_owned).collect())
}

fn process_env_folder(parent: &File, name: &std::ffi::OsStr, ids: Ids) -> io::Result<File> {
    use rustix::fs::{mkdirat, openat, Mode, OFlags};
    use rustix::io::Errno;

    let meta = parent.metadata()?;
    if meta.uid() != ids.uid || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other("unsafe parent"));
    }
    match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let folder = File::from(openat(parent, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?);
    let meta = folder.metadata()?;
    if meta.uid() != ids.uid || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other("unsafe environment folder"));
    }
    Ok(folder)
}

/// The recipient's 32 secret bytes, from the raw bytes or their padded standard base64 with at most one
/// trailing newline. Anything else answers `None`, so no part of the file reaches an error.
fn recipient_secret(file: &[u8]) -> Option<Zeroizing<[u8; 32]>> {
    if let Ok(raw) = <[u8; 32]>::try_from(file) {
        return Some(Zeroizing::new(raw));
    }
    let text = file.strip_suffix(b"\n").unwrap_or(file);
    if text.len() != RECIPIENT_TEXT {
        return None;
    }
    let decoded = Zeroizing::new(STANDARD.decode(text).ok()?);
    <[u8; 32]>::try_from(decoded.as_slice()).ok().map(Zeroizing::new)
}

/// Answers only whether the expected protected contents, owner and mode match.
///
/// # Errors
///
/// Invalid input or an unsafe or unreadable entry.
pub fn private_file_match(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<FileMatch, Failure> {
    let MatchFile {
        path,
        sha256: expected,
        owner,
    } = object(input)?;
    if !bounded(&path) || !DIGEST.is_match(&expected) {
        return Err(invalid("private file match"));
    }
    let failed = || Failure::new("file.match_failed", "private file check failed");
    let owner = owner.as_ref().map(PrivateReader::ids).transpose()?.unwrap_or_else(|| private_ids(system));
    let matches = contents_with_owner(system, &path, MAX_PRIVATE, owner)
        .map_err(|_| failed())?
        .is_some_and(|bytes| sha256(&bytes) == expected);
    Ok(FileMatch { matches })
}

pub(crate) fn private_contents(
    system: &impl System,
    path: &str,
    limit: usize,
) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    contents_with_owner(system, path, limit, private_ids(system))
}

fn contents_with_owner(
    system: &impl System,
    path: &str,
    limit: usize,
    owner: Ids,
) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    let entry = match Entry::open(system, path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(snapshot(system, &entry, limit)?
        .filter(|file| attributes(&file.meta) == owner)
        .map(|file| file.bytes))
}

fn locked(
    system: &impl System,
    path: &str,
    failed: impl Fn() -> Failure,
) -> Result<Entry, Failure> {
    let mut entry = Entry::open(system, path).map_err(|_| failed())?;
    entry.lock_folder().map_err(|_| failed())?;
    Ok(entry)
}

fn private_ids(system: &impl System) -> Ids {
    let (uid, gid) = system.root_ids();
    Ids {
        uid,
        gid,
        mode: 0o600,
    }
}

fn attributes(meta: &Metadata) -> Ids {
    Ids {
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode() & 0o7777,
    }
}

pub(crate) struct Snapshot {
    pub(crate) meta: Metadata,
    pub(crate) bytes: Zeroizing<Vec<u8>>,
    acl: Option<Vec<u8>>,
}

pub(crate) fn snapshot(system: &impl System, entry: &Entry, limit: usize) -> io::Result<Option<Snapshot>> {
    let Some((file, meta)) = regular(&entry.path)? else {
        return Ok(None);
    };
    let read_limit = u64::try_from(limit).map_err(io::Error::other)?;
    if meta.nlink() != 1 || meta.len() > read_limit {
        return Err(io::Error::other("unsafe file"));
    }
    let acl = system.xattr(file.as_fd(), crate::acl::ACCESS)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(limit + 1));
    file.take(read_limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit || !unchanged(&entry.path, &meta) {
        return Err(io::Error::other("file changed while reading"));
    }
    Ok(Some(Snapshot { meta, bytes, acl }))
}

pub(crate) fn unchanged(path: &Path, meta: &Metadata) -> bool {
    fs::symlink_metadata(path).is_ok_and(|live| same_revision(meta, &live))
}

pub(crate) fn replace(
    system: &impl System,
    entry: &Entry,
    before: Option<&Snapshot>,
    ids: Ids,
    bytes: &[u8],
    limit: usize,
    failed: impl Fn() -> Failure,
) -> Result<u32, Failure> {
    let (temp, mut file) =
        crate::fs::scratch(&entry.folder_path.join("entry"), "partial", |path| {
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        })
        .map_err(|_| failed())?;
    let acl = before.and_then(|file| file.acl.as_deref());
    let published = (|| {
        file.write_all(bytes)?;
        fchown(&file, Some(ids.uid), Some(ids.gid))?;
        file.set_permissions(Permissions::from_mode(ids.mode))?;
        system.set_xattr(file.as_fd(), crate::acl::ACCESS, acl)?;
        file.sync_all()?;
        let staged = file.metadata()?;
        if attributes(&staged) != ids
            || system.xattr(file.as_fd(), crate::acl::ACCESS)?.as_deref() != acl
            || !unchanged(&temp, &staged)
        {
            return Ok(false);
        }
        if let Some(old) = before {
            if !unchanged(&entry.path, &old.meta) {
                return Ok(false);
            }
            fs::rename(&temp, &entry.path)?;
            entry.folder.sync_all()?;
            Ok(true)
        } else {
            entry.publish(&temp)
        }
    })();
    if !cleanup(published, &temp).map_err(|_| failed())? {
        return Err(conflict());
    }
    if !snapshot(system, entry, limit)
        .map_err(|_| failed())?
        .is_some_and(|read| {
            attributes(&read.meta) == ids
                && read.bytes.as_slice() == bytes
                && read.acl.as_deref() == acl
        })
    {
        return Err(conflict());
    }
    Ok(1)
}
