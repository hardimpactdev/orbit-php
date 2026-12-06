//! `dotenv.ensure`: keys of one dotenv file. Lifted from `Site::url_line` of the route family, for any key.
//!
//! With `at`, the file is inside one verified local container. Its user is resolved from that instance's account files, the
//! entry must be a regular file under the read bound, and the bytes are read from that inode. The owner is the open file's
//! uid and gid, translated through the init's id map. A changed file is staged beside the path with the same owner, mode,
//! access list and other extended attributes. Publication holds another link to the original inode, then renames a new link
//! of the staged copy over the path. That link stays until the path is verified to name the copy. A different inode at the
//! staged name is left unpublished. When the path does not name the copy, the original inode is put back.

use std::collections::BTreeMap;
use std::fs as stdfs;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::sync::LazyLock;

use regex::Regex;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::at::{self, At};
use crate::fs;
use crate::guest::Opened as Inode;
use crate::{absolute, bounded, invalid, parse, BlobRef, Failure, Ids, System, NAME};

static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").expect("a valid pattern"));

/// The UTF-8 BOM phpdotenv strips from the first line before it reads a name.
const BOM: &[u8] = &[0xef, 0xbb, 0xbf];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    /// The user the file must belong to: a link to another user's file is refused.
    user: String,
    /// Each key's desired value, in order.
    values: Vec<Pair>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    key: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionLines {
    lines: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiteralExchange {
    key: String,
    replacements: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParityInput {
    path: String,
    content: Option<BlobRef>,
    literal_exchange: Option<LiteralExchange>,
    #[serde(default)]
    preview: bool,
    from_sha256: Option<String>,
}

#[derive(Default, Serialize)]
struct KeyChanges {
    written: Vec<String>,
    added: Vec<String>,
    kept: Vec<String>,
    unchanged: Vec<String>,
}

/// One assignment's first and last line, as phpdotenv groups a multiline value into one entry.
struct Span {
    start: usize,
    end: usize,
}

/// A multiline value that has opened and not yet closed.
struct Opened {
    index: usize,
    line: Vec<u8>,
}

/// How many unescaped quotes close a value: the opening line needs a second quote, a later line needs one.
#[derive(Clone, Copy)]
enum QuoteScan {
    Opening,
    Later,
}

/// One verified regular file: the inode the type check opened, its bytes, and the owner inside the instance.
struct Held {
    /// The read descriptor of the inode, kept open through the rename.
    file: OwnedFd,
    bytes: Vec<u8>,
    /// Uid inside the instance.
    uid: u32,
    /// Gid inside the instance.
    gid: u32,
    /// Permission bits inside the instance.
    mode: u32,
    dev: u64,
    ino: u64,
    /// Uid as this host sees the inode.
    host_uid: u32,
    /// Gid as this host sees the inode.
    host_gid: u32,
    /// The access list and every other extended attribute, by name.
    attributes: BTreeMap<String, Vec<u8>>,
}

/// The most bytes of extended attributes one file may carry. Past this the replacement is refused.
const ATTRIBUTE_BOUND: usize = orbit_executor_core::relay::MAX_OUTPUT_BYTES;

/// Sets each key in an existing file. On the Node, the last `KEY=` line is replaced, or the line is appended. Inside an
/// instance, an existing assignment that holds an unescaped `${` stays, every ordinary duplicate is updated, and every other
/// byte stays. The file keeps its owner and mode, and a missing file fails. Answers `1` when the file changed and `0` on a
/// repeat.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `dotenv.ensure_failed` for a missing file, a file of
/// another user, a guest entry that is not a regular file under the read bound, a refused guest assignment, or a failed write.
pub fn dotenv_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let (body, at) = at::take(input)?;
    let input: Input = parse(&body)?;
    if !absolute(&input.path)
        || !NAME.is_match(&input.user)
        || input.values.is_empty()
        || !input.values.iter().all(|pair| KEY.is_match(&pair.key) && !pair.value.contains(['\n', '\r', '\0']))
    {
        return Err(invalid("dotenv"));
    }
    let mut keys: Vec<&str> = input.values.iter().map(|pair| pair.key.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    if keys.len() != input.values.len() {
        return Err(invalid("a key named twice"));
    }
    match at {
        Some(at) => dotenv_at(system, &input, &at),
        None => dotenv_node(system, &input),
    }
}

/// Edits one guest dotenv file using private rendered lines or an exact literal exchange.
/// Replies contain key names, line numbers and edit status. Values remain in the guest file.
///
/// # Errors
///
/// The request is malformed, the guest or file cannot be verified, or the edit cannot be applied safely.
pub fn dotenv_ensure_report(system: &impl System, raw: &Value) -> Result<Value, Failure> {
    let (body, at) = at::take(raw)?;
    let input: ParityInput = parse(&body)?;
    let at = at.ok_or_else(|| invalid("a guest is required"))?;
    if !bounded(&input.path) || input.content.is_some() == input.literal_exchange.is_some() {
        return Err(invalid("dotenv edit"));
    }
    let pairs = input.content.as_ref().map(|reference| {
        let bytes = reference.private_bytes(system)
            .map_err(|error| Failure::new(error.code, "private dotenv input unavailable"))?;
        let payload: ConnectionLines = serde_json::from_slice(&bytes).map_err(|_| invalid("dotenv lines"))?;
        if !(1..=128).contains(&payload.lines.len()) {
            return Err(invalid("dotenv lines"));
        }
        payload.lines.into_iter().map(|(key, line)| {
            let value = line.strip_prefix(&key).and_then(|tail| tail.strip_prefix('='))
                .filter(|value| !value.contains(['\n', '\r', '\0']))
                .filter(|_| KEY.is_match(&key)
                    && key.bytes().next().is_some_and(|byte| byte.is_ascii_uppercase())
                    && key.bytes().all(|byte| !byte.is_ascii_lowercase()))
                .ok_or_else(|| invalid("dotenv lines"))?.to_owned();
            Ok(Pair { key, value })
        }).collect::<Result<Vec<_>, _>>()
    }).transpose()?;
    let revision = literal_revision(&input)?;
    let failed = || {
        Failure::new(
            "env.configuration_invalid",
            "cannot safely edit the named guest dotenv file",
        )
    };
    let query = |argv: &[String]| At::query_local(system, std::time::Duration::from_secs(10), argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let still = || at.still_with(&guest, query).map_err(|_| failed());
    let (parent, leaf) = crate::guest::split(&input.path).ok_or_else(failed)?;
    let entry = guest
        .entry_across_mounts(&input.path)
        .map_err(|_| failed())?;
    if revision.is_some() && entry.is_none() {
        return Err(failed());
    }
    let regular = if let Some(entry) = entry {
        let stat = rustix::fs::fstat(&entry).map_err(|_| failed())?;
        rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::RegularFile
    } else {
        still()?;
        return if input.literal_exchange.is_some() {
            Ok(json!({"status": "not_present"}))
        } else {
            Err(failed())
        };
    };
    if !regular {
        if revision.is_some() {
            return Err(failed());
        }
        still()?;
        return if input.literal_exchange.is_some() { Ok(json!({"status": "left_as_written", "lines": []})) } else { Err(failed()) };
    }
    let folder = guest.folder(parent).map_err(|_| failed())?.ok_or_else(failed)?;
    let read_flags = if input.literal_exchange.is_some() { OFlags::NOATIME } else { OFlags::empty() };
    let held = hold(system, &guest, &folder, leaf, &input.path, read_flags).map_err(|_| failed())?;
    let before = (input.preview || revision.is_some()).then(|| crate::sha256(&held.bytes));
    if revision.is_some_and(|expected| before.as_deref() != Some(expected)) {
        return Err(failed());
    }
    let (content, mut report) = if let Some(pairs) = pairs {
        let mut changes = KeyChanges::default();
        let content = edited_keys(&held.bytes, &pairs, &mut changes)
            .map_err(|detail| Failure::new("env.configuration_invalid", detail))?;
        (content, json!({"status": if changes.written.is_empty() && changes.added.is_empty() { "unchanged" } else { "changed" },
            "written": changes.written, "added": changes.added, "kept": changes.kept, "unchanged": changes.unchanged}))
    } else {
        let literal = input.literal_exchange.as_ref().ok_or_else(failed)?;
        literal_edit(&held.bytes, literal)
    };
    if input.preview {
        report["before_sha256"] = json!(before);
        report["after_sha256"] = json!(crate::sha256(content.as_deref().unwrap_or(&held.bytes)));
        still()?;
        return Ok(report);
    }
    if let Some(content) = content {
        let name = crate::guest::temporary(leaf);
        still()?;
        crate::guest::stage(system, &folder, &name, &content,
            Ids { uid: held.host_uid, gid: held.host_gid, mode: held.mode },
            held.attributes.get(crate::acl::ACCESS).map(Vec::as_slice))
            .map_err(|_| failed())?;
        let _cleanup = Unlink { folder: &folder, name: name.clone(), remove: true };
        placed(system, &guest, &folder, GuestFile { parent, leaf, path: &input.path, preserve_times: true }, &name, &held, &content)
            .map_err(|_| failed())?;
    }
    still()?;
    Ok(report)
}

fn literal_revision(input: &ParityInput) -> Result<Option<&str>, Failure> {
    let revision = input.from_sha256.as_deref();
    if let Some(exchange) = &input.literal_exchange {
        if !KEY.is_match(&exchange.key) || !(1..=8).contains(&exchange.replacements.len())
            || exchange.replacements.iter().any(|(old, new)| {
                old == new || [old, new].into_iter().any(|line| {
                    line.len() > 256 || line.contains(['\n', '\r', '\0'])
                        || !line.strip_prefix(&exchange.key).is_some_and(|tail| tail.starts_with('='))
                })
            })
        {
            return Err(invalid("literal dotenv exchange"));
        }
    }

    if (input.preview || revision.is_some()) && input.literal_exchange.is_none()
        || input.preview && revision.is_some()
        || revision.is_some_and(|digest| !crate::DIGEST.is_match(digest))
    {
        return Err(invalid("literal exchange preview or revision"));
    }
    Ok(revision)
}

/// The file on the Node.
fn dotenv_node(system: &impl System, input: &Input) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("dotenv.ensure_failed", detail);
    let real = stdfs::canonicalize(system.path(&input.path)).map_err(|error| failed(error.to_string()))?;
    let uid = system.user(&input.user).map_err(failed)?;
    let meta = stdfs::metadata(&real).map_err(|error| failed(error.to_string()))?;
    if meta.uid() != uid {
        return Err(failed(not_own(&input.path)));
    }
    let text = stdfs::read_to_string(&real).map_err(|error| failed(error.to_string()))?;
    let Some(content) = revised(&text, &input.values) else {
        return Ok(0);
    };
    fs::replace(&real, content.as_bytes(), Ids { uid: meta.uid(), gid: meta.gid(), mode: meta.mode() & 0o7777 }).map_err(|error| failed(error.to_string()))?;
    if stdfs::read(&real).map_err(|error| failed(error.to_string()))? != content.as_bytes() {
        return Err(failed(format!("{} read-back", input.path)));
    }
    Ok(1)
}

/// The file inside the instance. A path that is not that user's regular file, or that is at least the read bound, fails
/// before a push. The bytes come from the inode the type check opened. The new bytes are written beside the file and a
/// link of that copy is renamed over the path only when the copy keeps the owner, mode and attributes and the path still
/// names that inode. The original inode keeps a directory entry until the path is verified to name the copy. A different
/// inode at the staged name is not published, and the original file stays.
fn dotenv_at(system: &impl System, input: &Input, at: &At) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("dotenv.ensure_failed", detail);
    let guest = at.guest(system).map_err(failed)?;
    let (parent, leaf) =
        crate::guest::split(&input.path).ok_or_else(|| failed(not_own(&input.path)))?;
    let folder = guest
        .folder(parent)
        .map_err(failed)?
        .ok_or_else(|| failed(not_own(&input.path)))?;
    let held = hold(system, &guest, &folder, leaf, &input.path, OFlags::empty()).map_err(failed)?;
    let owner = crate::account::user_in(system, at, &input.user)
        .map_err(failed)?
        .ok_or_else(|| failed(not_own(&input.path)))?;
    if held.uid != owner.uid {
        return Err(failed(not_own(&input.path)));
    }
    let Some(content) = edited(&held.bytes, &input.values).map_err(failed)? else {
        return Ok(0);
    };
    at.still(system, &guest).map_err(failed)?;
    let staged = stage(
        system,
        at,
        &guest,
        &folder,
        GuestFile {
            parent,
            leaf,
            path: &input.path,
            preserve_times: false,
        },
        &held,
        &content,
    )
    .map_err(failed)?;
    let back = opened(&folder, leaf)
        .map_err(failed)?
        .ok_or_else(|| failed(format!("{} read-back", input.path)))?;
    let back_owner = guest_owner(system, &guest, back.file.as_fd()).map_err(failed)?;
    let back_attributes = attributes(system, back.file.as_fd()).map_err(failed)?;
    if back.bytes != content
        || back_owner != (held.uid, held.gid, held.mode)
        || back_attributes != held.attributes
        || (back.dev, back.ino) != staged
    {
        return Err(failed(format!("{} read-back", input.path)));
    }
    at.still(system, &guest).map_err(failed)?;
    Ok(1)
}

fn not_own(path: &str) -> String {
    format!("{path} is not the user's own file")
}

/// The verified inode at `leaf`, with the instance's owner taken from that open file.
fn hold(
    system: &impl System,
    guest: &crate::guest::Guest,
    folder: &OwnedFd,
    leaf: &str,
    path: &str,
    read_flags: OFlags,
) -> Result<Held, String> {
    let Some(opened) = crate::guest::open_regular_with_flags(folder, leaf, crate::read::STAGED, read_flags)? else {
        return Err(not_own(path));
    };
    let attributes = attributes(system, opened.file.as_fd())?;
    let (uid, gid, mode) = guest_owner(system, guest, opened.file.as_fd())?;
    if mode != opened.mode {
        return Err(format!("{path}: the mode is not the verified file's"));
    }
    Ok(Held {
        file: opened.file,
        bytes: opened.bytes,
        uid,
        gid,
        mode,
        dev: opened.dev,
        ino: opened.ino,
        host_uid: opened.uid,
        host_gid: opened.gid,
        attributes,
    })
}

fn opened(folder: &OwnedFd, leaf: &str) -> Result<Option<Inode>, String> {
    crate::guest::open_regular(folder, leaf, crate::read::STAGED)
}

/// Uid, gid and mode inside the instance, from the open file. `fstat` reports host ids. The init's id map translates them.
/// The mode is the open file's permission bits.
fn guest_owner(
    system: &impl System,
    guest: &crate::guest::Guest,
    file: std::os::fd::BorrowedFd<'_>,
) -> Result<(u32, u32, u32), String> {
    let (uid, gid, mode) = system.owner_of_fd(file)?;
    let (uid, gid) = guest.guest_ids(uid, gid)?;
    Ok((uid, gid, mode))
}

/// A hard link of `file` under a free name in `folder`. `linkat` runs before the name is armed, so a name that is already
/// there is left alone. Each try takes its own name, so the next link does not reuse this one.
fn link_verified<'a>(
    folder: &'a OwnedFd,
    file: std::os::fd::BorrowedFd<'_>,
    leaf: &str,
) -> Result<Unlink<'a>, String> {
    for attempt in 0..64 {
        let name = format!("{}-{attempt}", crate::guest::temporary(leaf));
        match link_exclusive(folder, file, &name) {
            Ok(linked) => return Ok(linked),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(format!("{leaf}: {error}")),
        }
    }
    Err(format!("{leaf}: no free name"))
}

/// Links `file` at `name`. The name is removed when the guard drops, and only after `linkat` has succeeded.
fn link_exclusive<'a>(
    folder: &'a OwnedFd,
    file: std::os::fd::BorrowedFd<'_>,
    name: &str,
) -> Result<Unlink<'a>, rustix::io::Errno> {
    // `AT_EMPTY_PATH` links the descriptor itself. `linkat` accepts no `AT_SYMLINK_NOFOLLOW`.
    rustix::fs::linkat(file, "", folder, name, rustix::fs::AtFlags::EMPTY_PATH)?;
    Ok(Unlink {
        folder,
        name: name.to_owned(),
        remove: true,
    })
}

/// Whether `name` in `folder` is still the regular file `(dev, ino)`. A missing name, a different inode, or anything that
/// is not a regular file, a FIFO included, is `Ok(false)`. `stat` does not open the entry for reading.
fn same_identity(folder: &OwnedFd, name: &str, dev: u64, ino: u64) -> Result<bool, String> {
    match rustix::fs::statat(folder, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(rustix::fs::FileType::from_raw_mode(stat.st_mode)
            == rustix::fs::FileType::RegularFile
            && (stat.st_dev, stat.st_ino) == (dev, ino)),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

/// The access list and every other extended attribute of `file`. A set larger than [`ATTRIBUTE_BOUND`] is refused.
fn attributes(
    system: &impl System,
    file: std::os::fd::BorrowedFd<'_>,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut listed = vec![0_u8; 256];
    let size = loop {
        match rustix::fs::flistxattr(file, &mut listed) {
            Ok(size) => break size,
            Err(rustix::io::Errno::RANGE) if listed.len() < ATTRIBUTE_BOUND => {
                listed.resize(listed.len().saturating_mul(2).min(ATTRIBUTE_BOUND), 0);
            }
            Err(rustix::io::Errno::RANGE) => return Err("attributes exceed the bound".to_owned()),
            Err(error) => return Err(error.to_string()),
        }
    };
    let mut found = BTreeMap::new();
    let mut total = 0_usize;
    for name in listed[..size].split(|byte| *byte == 0) {
        if name.is_empty() {
            continue;
        }
        let name =
            std::str::from_utf8(name).map_err(|_| "an attribute name is not text".to_owned())?;
        let Some(value) = system
            .xattr(file, name)
            .map_err(|error| error.to_string())?
        else {
            return Err(format!("{name} changed during the read"));
        };
        total = total.saturating_add(name.len()).saturating_add(value.len());
        if total > ATTRIBUTE_BOUND {
            return Err("attributes exceed the bound".to_owned());
        }
        found.insert(name.to_owned(), value);
    }
    Ok(found)
}

/// Where the guest file sits, and the name of its replacement in the same directory.
#[derive(Clone, Copy)]
struct GuestFile<'a> {
    parent: &'a str,
    leaf: &'a str,
    path: &'a str,
    preserve_times: bool,
}

/// Removes `name` from `folder` when dropped, so a hard link does not stay behind. Armed only after that link exists.
/// [`Unlink::keep`] leaves the name when the original inode could not be put back at its path.
struct Unlink<'a> {
    folder: &'a OwnedFd,
    name: String,
    remove: bool,
}

impl Unlink<'_> {
    /// Leaves the directory entry in place. The inode stays linked after this guard drops.
    fn keep(&mut self) {
        self.remove = false;
    }
}

impl Drop for Unlink<'_> {
    fn drop(&mut self) {
        if !self.remove {
            return;
        }
        let _ = rustix::fs::unlinkat(
            self.folder,
            self.name.as_str(),
            rustix::fs::AtFlags::empty(),
        );
    }
}

/// Writes `content` beside the file and publishes a link of that copy only when it matches and the path is still the
/// verified inode. A push that stops is discarded, and the live file is not opened for writing. Answers the new inode.
fn stage(
    system: &impl System,
    at: &At,
    guest: &crate::guest::Guest,
    folder: &OwnedFd,
    place: GuestFile<'_>,
    held: &Held,
    content: &[u8],
) -> Result<(u64, u64), String> {
    let name = crate::guest::temporary(place.leaf);
    let staged = join_path(place.parent, &name);
    push_aside(system, at, &staged, content, held)?;
    match placed(system, guest, folder, place, &name, held, content) {
        Ok(identity) => Ok(identity),
        Err(error) => {
            let _ = at.delete(system, &staged);
            Err(error)
        }
    }
}

/// `incus file push` of the replacement. A stopped push is removed, so a partial copy never stays beside the file.
fn push_aside(
    system: &impl System,
    at: &At,
    staged: &str,
    content: &[u8],
    held: &Held,
) -> Result<(), String> {
    if let Err(error) = at.push(system, staged, content, held.uid, held.gid, held.mode) {
        let _ = at.delete(system, staged);
        return Err(error);
    }
    Ok(())
}

/// Checks the staged copy, copies the verified inode's attributes onto it, and publishes a link of that copy.
fn placed(
    system: &impl System,
    guest: &crate::guest::Guest,
    folder: &OwnedFd,
    place: GuestFile<'_>,
    name: &str,
    held: &Held,
    content: &[u8],
) -> Result<(u64, u64), String> {
    let Some(copy) = opened(folder, name)? else {
        return Err(format!("{}: the staged file does not match", place.path));
    };
    if copy.bytes != content {
        return Err(format!("{}: the staged file does not match", place.path));
    }
    let owner = guest_owner(system, guest, copy.file.as_fd())?;
    if owner != (held.uid, held.gid, held.mode) {
        return Err(format!("{}: the staged file does not match", place.path));
    }
    retain(system, copy.file.as_fd(), &held.attributes, held.mode)?;
    if place.preserve_times {
        let held = rustix::fs::fstat(&held.file).map_err(|error| error.to_string())?;
        let times = rustix::fs::Timestamps {
            last_access: rustix::fs::Timespec { tv_sec: held.st_atime, tv_nsec: i64::try_from(held.st_atime_nsec).map_err(|error| error.to_string())? },
            last_modification: rustix::fs::Timespec { tv_sec: held.st_mtime, tv_nsec: i64::try_from(held.st_mtime_nsec).map_err(|error| error.to_string())? },
        };
        rustix::fs::futimens(&copy.file, &times).map_err(|error| error.to_string())?;
        rustix::fs::fsync(&copy.file).map_err(|error| error.to_string())?;
    }
    if !same_identity(folder, name, copy.dev, copy.ino)? {
        return Err(format!("{}: the staged file does not match", place.path));
    }
    // The pin is a second name of this inode, taken while `name` still is. Publication renames the pin.
    let pinned = link_verified(folder, copy.file.as_fd(), place.leaf)?;
    if !same_identity(folder, &pinned.name, copy.dev, copy.ino)? {
        return Err(format!("{}: the staged file does not match", place.path));
    }
    same_file(system, folder, place.leaf, held)?;
    publish(folder, place, &copy, held, &pinned)?;
    let _ = rustix::fs::unlinkat(folder, name, rustix::fs::AtFlags::empty());
    crate::guest::sync(folder)?;
    Ok((copy.dev, copy.ino))
}

/// Renames a new link of `copy` over the live file. The owner and the attributes were checked on `copy`'s descriptor.
/// A different inode at the staged name is not the source of the rename. An extra link keeps the original inode until the
/// path is verified to name `copy`, including when the replaced name was that inode's only directory entry. When the path
/// does not name `copy`, that inode is put back and the call fails.
fn publish(
    folder: &OwnedFd,
    place: GuestFile<'_>,
    copy: &Inode,
    held: &Held,
    pinned: &Unlink<'_>,
) -> Result<(), String> {
    if !same_identity(folder, &pinned.name, copy.dev, copy.ino)? {
        return Err(format!("{}: the staged file does not match", place.path));
    }
    // Taken while the live name still exists, so a last link survives the rename that removes it.
    let mut recovery = link_verified(folder, held.file.as_fd(), place.leaf)?;
    if !same_identity(folder, &recovery.name, held.dev, held.ino)? {
        return Err(format!("{}: the original file could not be kept", place.path));
    }
    rustix::fs::renameat(folder, pinned.name.as_str(), folder, place.leaf)
        .map_err(|error| format!("{}: rename: {error}", place.path))?;
    #[cfg(test)]
    after_rename();
    let verified = same_identity(folder, place.leaf, copy.dev, copy.ino);
    if verified == Ok(true) {
        return Ok(());
    }
    if let Err(error) = restore(folder, place, held) {
        recovery.keep();
        return Err(error);
    }
    match verified {
        Err(error) => Err(error),
        Ok(_) => Err(format!("{}: the staged file does not match", place.path)),
    }
}

/// Puts `held`'s inode back at the live name after a publication that did not leave that name on the verified copy.
fn restore(folder: &OwnedFd, place: GuestFile<'_>, held: &Held) -> Result<(), String> {
    let pinned = link_verified(folder, held.file.as_fd(), place.leaf)?;
    if !same_identity(folder, &pinned.name, held.dev, held.ino)? {
        return Err(format!("{}: the original file could not be restored", place.path));
    }
    rustix::fs::renameat(folder, pinned.name.as_str(), folder, place.leaf)
        .map_err(|error| format!("{}: restore: {error}", place.path))?;
    if same_identity(folder, place.leaf, held.dev, held.ino)? {
        return Ok(());
    }
    Err(format!("{}: the original file could not be restored", place.path))
}

/// Copies `wanted` onto `file` and reads it back. An inherited attribute the verified inode does not have is removed.
/// A copy that does not stick, or a mode the copy changes, is refused.
fn retain(
    system: &impl System,
    file: std::os::fd::BorrowedFd<'_>,
    wanted: &BTreeMap<String, Vec<u8>>,
    mode: u32,
) -> Result<(), String> {
    let current = attributes(system, file)?;
    for name in current.keys() {
        if !wanted.contains_key(name) {
            system
                .set_xattr(file, name, None)
                .map_err(|error| error.to_string())?;
        }
    }
    for (name, value) in wanted {
        system
            .set_xattr(file, name, Some(value))
            .map_err(|error| error.to_string())?;
    }
    if attributes(system, file)? != *wanted {
        return Err("the staged file does not keep the file's attributes".to_owned());
    }
    let stat = rustix::fs::fstat(file).map_err(|error| error.to_string())?;
    if stat.st_mode & 0o7777 != mode {
        return Err("the staged file does not keep the file's mode".to_owned());
    }
    Ok(())
}

/// The path still names `held`, and that inode still has the owner, mode and attributes read with the type check.
fn same_file(
    system: &impl System,
    folder: &OwnedFd,
    leaf: &str,
    held: &Held,
) -> Result<(), String> {
    if !same_identity(folder, leaf, held.dev, held.ino)? {
        return Err(format!("{leaf} changed before the rename"));
    }
    let stat = rustix::fs::fstat(&held.file).map_err(|error| error.to_string())?;
    if stat.st_uid != held.host_uid
        || stat.st_gid != held.host_gid
        || stat.st_mode & 0o7777 != held.mode
    {
        return Err(format!("{leaf} changed before the rename"));
    }
    if attributes(system, held.file.as_fd())? != held.attributes {
        return Err(format!("{leaf} changed before the rename"));
    }
    Ok(())
}

fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// The file with each named key's last line replaced, or the line appended. A value is copied as text, so `$VAR` and
/// `${VAR}` stay those characters. Keys the order does not name stay. `None` when the bytes already hold the keys.
fn revised(text: &str, values: &[Pair]) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut changed = false;
    for pair in values {
        let wanted = format!("{}={}", pair.key, pair.value);
        let prefix = format!("{}=", pair.key);
        match lines.iter().rposition(|line| line.starts_with(&prefix)) {
            Some(index) if lines[index] == wanted => {}
            Some(index) => {
                lines[index] = wanted;
                changed = true;
            }
            None => {
                lines.push(wanted);
                changed = true;
            }
        }
    }
    if !changed {
        return None;
    }
    let mut content = lines.join("\n");
    content.push('\n');
    (content.as_bytes() != text.as_bytes()).then_some(content)
}

/// The guest file with the order's keys applied, or `None` when every byte already matches. An existing assignment whose
/// text holds an unescaped `${` stays. Every ordinary duplicate is replaced. Every byte that is not one of those lines stays,
/// including its line ending. A bare carriage return, an unclosed multiline value, or a multiline value of a named key fails.
fn edited(data: &[u8], values: &[Pair]) -> Result<Option<Vec<u8>>, String> {
    edited_keys(data, values, &mut KeyChanges::default())
}

fn edited_keys(data: &[u8], values: &[Pair], changes: &mut KeyChanges) -> Result<Option<Vec<u8>>, String> {
    if bare_cr(data) {
        return Err("line endings".to_owned());
    }
    let mut lines: Vec<Vec<u8>> = data.split(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect();
    let found = assignments(&lines)?;
    let mut order: Vec<&Pair> = values.iter().collect();
    order.sort_by(|one, other| one.key.cmp(&other.key));
    let mut appended = Vec::new();
    for pair in order {
        let rendered = format!("{}={}", pair.key, pair.value).into_bytes();
        let Some(spans) = found.get(pair.key.as_bytes()) else {
            appended.push(rendered);
            changes.added.push(pair.key.clone());
            continue;
        };
        if spans.iter().any(|span| referenced(&lines, span)) {
            changes.kept.push(pair.key.clone());
            continue;
        }
        if let Some(span) = spans.iter().find(|span| span.start != span.end) {
            return Err(format!("line {}", span.start + 1));
        }
        let mut replaced = false;
        for span in spans {
            let mut next = Vec::new();
            if span.start == 0 && lines[0].starts_with(BOM) {
                next.extend_from_slice(BOM);
            }
            next.extend_from_slice(&rendered);
            if lines[span.start].ends_with(b"\r") {
                next.push(b'\r');
            }
            if lines[span.start] != next {
                lines[span.start] = next;
                replaced = true;
            }
        }
        if replaced {
            changes.written.push(pair.key.clone());
        } else {
            changes.unchanged.push(pair.key.clone());
        }
    }
    if !appended.is_empty() {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(Vec::new());
        }
        lines.pop();
        lines.append(&mut appended);
        lines.push(Vec::new());
    }
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
    }
    Ok((out != data).then_some(out))
}

fn literal_edit(data: &[u8], input: &LiteralExchange) -> (Option<Vec<u8>>, Value) {
    let key = input.key.as_bytes();
    let mut lines: Vec<&[u8]> = data.split(|byte| *byte == b'\n').collect();
    let mut numbers = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let mut rest = *line;
        while let Some(at) = rest.windows(key.len()).position(|candidate| candidate == key) {
            numbers.push(index + 1);
            rest = &rest[at + key.len()..];
        }
    }
    let [number] = numbers.as_slice() else {
        return (None, if numbers.is_empty() { json!({"status": "not_present"}) }
            else { json!({"status": "left_as_written", "lines": numbers}) });
    };
    let index = number - 1;
    if let Some(guard_line) = lines[..index].iter().enumerate()
        .find_map(|(index, line)| (!simple_prefix(line, index == 0)).then_some(index + 1))
    {
        return (None, json!({"status": "left_as_written", "lines": numbers, "guard_line": guard_line}));
    }
    let line = lines[index];
    let body = if index + 1 < lines.len() { line.strip_suffix(b"\r").unwrap_or(line) } else { line };
    if input.replacements.values().any(|line| line.as_bytes() == body) {
        return (None, json!({"status": "already_desired"}));
    }
    let Some(next) = input.replacements.iter().find_map(|(old, new)| (old.as_bytes() == body).then_some(new)) else {
        return (None, json!({"status": "left_as_written", "lines": numbers}));
    };
    let next = [next.as_bytes(), &line[body.len()..]].concat();
    lines[index] = &next;
    (Some(lines.join(&b'\n')), json!({"status": "changed", "lines": numbers}))
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
fn simple_prefix(raw: &[u8], first: bool) -> bool {
    static ASSIGNMENT: LazyLock<regex::bytes::Regex> = LazyLock::new(||
        regex::bytes::Regex::new(r"(?-u)^[A-Za-z_][A-Za-z0-9_.]*=(.*)$").expect("dotenv prefix assignment"));
    let line = raw.strip_suffix(b"\r").unwrap_or(raw);
    if line.contains(&b'\r') {
        return false;
    }
    let line = if first { line.strip_prefix(BOM).unwrap_or(line) } else { line };
    let trimmed = line.trim_ascii_start();
    if line.iter().all(|byte| matches!(byte, b' ' | b'\t'))
        || (trimmed.first() == Some(&b'#') && line[..line.len() - trimmed.len()].iter().all(|byte| matches!(byte, b' ' | b'\t'))
            && !trimmed.iter().any(|byte| matches!(byte, b'\'' | b'"' | b'\\')))
    {
        return true;
    }
    let Some(value) = ASSIGNMENT.captures(line).and_then(|captures| captures.get(1)).map(|value| value.as_bytes()) else {
        return false;
    };
    if !value.iter().any(|byte| matches!(byte, b'\'' | b'"' | b'\\' | b'#' | 0x0b) || byte.is_ascii_whitespace()) {
        return true;
    }
    let [quote @ (b'\'' | b'"'), inside @ .., close] = value else { return false; };
    quote == close && !inside.contains(quote) && !inside.contains(&b'\\')
        && (*quote != b'\'' || !inside.windows(2).any(|pair| pair == b"=\""))
}

/// A carriage return that is not the start of a CRLF pair: this editor accepts LF and CRLF files only.
fn bare_cr(data: &[u8]) -> bool {
    data.iter().enumerate().any(|(index, byte)| *byte == b'\r' && data.get(index + 1) != Some(&b'\n'))
}

/// Whether the assignment's own bytes hold an unescaped `${`.
fn referenced(lines: &[Vec<u8>], span: &Span) -> bool {
    let mut joined = Vec::new();
    for (offset, index) in (span.start..=span.end).enumerate() {
        if offset > 0 {
            joined.push(b'\n');
        }
        joined.extend_from_slice(&lines[index]);
    }
    joined.windows(2).enumerate().any(|(index, pair)| pair == b"${" && (index == 0 || joined[index - 1] != b'\\'))
}

/// Each key's assignment spans. An unclosed multiline value fails with its opening line.
fn assignments(lines: &[Vec<u8>]) -> Result<std::collections::BTreeMap<Vec<u8>, Vec<Span>>, String> {
    let mut found: std::collections::BTreeMap<Vec<u8>, Vec<Span>> = std::collections::BTreeMap::new();
    let mut opened: Option<Opened> = None;
    for (index, raw) in lines.iter().enumerate() {
        let mut line = raw.strip_suffix(b"\r").unwrap_or(raw).to_vec();
        if index == 0 && line.starts_with(BOM) {
            line.drain(..BOM.len());
        }
        if opened.is_none() && opens_multiline(&line) {
            opened = Some(Opened { index, line });
            continue;
        }
        let start = if let Some(open) = &opened {
            if !closes_quotes(&line, QuoteScan::Later) {
                continue;
            }
            let start = open.index;
            line.clone_from(&open.line);
            opened = None;
            start
        } else {
            index
        };
        if blank_or_comment(&line) {
            continue;
        }
        if let Some(name) = entry_name(&line) {
            found.entry(name).or_default().push(Span { start, end: index });
        }
    }
    if let Some(open) = opened {
        return Err(format!("line {}", open.index + 1));
    }
    Ok(found)
}

/// phpdotenv's multiline start: a `="` before any `#`, not closed on this line.
fn opens_multiline(line: &[u8]) -> bool {
    let Some(pos) = line.windows(2).position(|pair| pair == b"=\"") else {
        return false;
    };
    if line.iter().position(|byte| *byte == b'#').is_some_and(|hash| hash < pos) {
        return false;
    }
    !closes_quotes(line, QuoteScan::Opening)
}

/// phpdotenv's quote count, after backslash pairs are removed: an opening line closes only with a second quote.
fn closes_quotes(line: &[u8], scan: QuoteScan) -> bool {
    let mut stripped = Vec::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        if index + 1 < line.len() && line[index] == b'\\' && line[index + 1] == b'\\' {
            index += 2;
            continue;
        }
        stripped.push(line[index]);
        index += 1;
    }
    let quotes = stripped.iter().enumerate().filter(|(at, byte)| **byte == b'"' && (*at == 0 || stripped[*at - 1] != b'\\')).count();
    match scan {
        QuoteScan::Opening => quotes > 1,
        QuoteScan::Later => quotes >= 1,
    }
}

fn blank_or_comment(line: &[u8]) -> bool {
    matches!(trim(line).first(), None | Some(b'#'))
}

/// The assignment's name: text before the first `=`, trimmed, without a leading `export` and one layer of quotes.
fn entry_name(entry: &[u8]) -> Option<Vec<u8>> {
    let eq = entry.iter().position(|byte| *byte == b'=')?;
    let mut name = trim(&entry[..eq]).to_vec();
    if name.len() > 6 && name.starts_with(b"export") && matches!(name[6], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        let rest = name[6..].iter().position(|byte| !matches!(*byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)).unwrap_or(name.len() - 6);
        name = name[6 + rest..].to_vec();
    }
    if name.len() >= 3 && (name[0] == b'"' || name[0] == b'\'') && name[0] == name[name.len() - 1] {
        name = name[1..name.len() - 1].to_vec();
    }
    Some(name)
}

/// phpdotenv's trim set for names and comment lines.
fn trim(bytes: &[u8]) -> &[u8] {
    let is_trim = |byte: u8| matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | 0 | 0x0b);
    let start = bytes.iter().position(|byte| !is_trim(*byte)).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|byte| !is_trim(*byte)).map_or(start, |index| index + 1);
    &bytes[start..end]
}

/// Runs `hook` once, after the copy is renamed over the path and before that path is checked.
#[cfg(test)]
pub(crate) fn arm_after_rename(hook: impl FnOnce() + 'static) {
    AFTER_RENAME.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Clears a hook [`arm_after_rename`] did not run.
#[cfg(test)]
pub(crate) fn clear_after_rename() {
    AFTER_RENAME.with(|slot| *slot.borrow_mut() = None);
}

#[cfg(test)]
fn after_rename() {
    let hook = AFTER_RENAME.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
thread_local! {
    static AFTER_RENAME: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod edit_tests {
    use super::{KeyChanges, LiteralExchange, Pair, edited_keys, literal_edit};
    use serde_json::json;

    fn pairs(values: &[(&str, &str)]) -> Vec<Pair> {
        values.iter().map(|(key, value)| Pair { key: (*key).to_owned(), value: (*value).to_owned() }).collect()
    }

    #[test]
    fn a_reference_stays_duplicates_are_updated_and_other_bytes_stay() {
        let before = b"DB_HOST=old\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nexport DB_PORT=3308\nDB_DATABASE=a\nDB_DATABASE=b\n";
        let values = pairs(&[("DB_HOST", "\"10.44.0.7\""), ("DB_PASSWORD", "\"pw-Secret\\$1\\\"x\""), ("DB_PORT", "\"3306\""), ("DB_DATABASE", "\"servauto\"")]);
        let edited = super::edited(before, &values).expect("edit");
        assert_eq!(
            edited.as_deref(),
            Some(&b"DB_HOST=\"10.44.0.7\"\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nDB_PORT=\"3306\"\nDB_DATABASE=\"servauto\"\nDB_DATABASE=\"servauto\"\n"[..])
        );
    }

    #[test]
    fn line_endings_a_multiline_value_and_an_escaped_reference_follow_the_editor() {
        let crlf = b"OTHER=stay\r\nDB_HOST=old\r\n";
        assert_eq!(super::edited(crlf, &pairs(&[("DB_HOST", "\"x\"")])).expect("crlf").as_deref(), Some(&b"OTHER=stay\r\nDB_HOST=\"x\"\r\n"[..]));
        let bare = b"A=1\rDB_HOST=old\r";
        assert_eq!(super::edited(bare, &pairs(&[("DB_HOST", "x")])).expect_err("bare cr"), "line endings");
        let open = b"DB_HOST=\"open\nnever closes\n";
        assert_eq!(super::edited(open, &pairs(&[("DB_HOST", "x")])).expect_err("unclosed"), "line 1");
        let multi = b"DB_HOST=\"a\nb\"\n";
        assert_eq!(super::edited(multi, &pairs(&[("DB_HOST", "x")])).expect_err("multiline"), "line 1");
        let escaped = b"DB_PASSWORD=\"a\\${b\"\n";
        assert_eq!(super::edited(escaped, &pairs(&[("DB_PASSWORD", "new")])).expect("escaped").as_deref(), Some(&b"DB_PASSWORD=new\n"[..]));
        let odd = b"# \xff\nDB_HOST=old\n";
        assert_eq!(super::edited(odd, &pairs(&[("DB_HOST", "new")])).expect("bytes").as_deref(), Some(&b"# \xff\nDB_HOST=new\n"[..]));
        let order = pairs(&[("NEW", "n"), ("APP", "a")]);
        assert_eq!(super::edited(b"Z=1", &order).expect("append").as_deref(), Some(&b"Z=1\nAPP=a\nNEW=n\n"[..]));
    }

    #[test]
    fn connection_receipt_identifies_each_key_without_its_value() {
        let mut changes = KeyChanges::default();
        let values = pairs(&[("OLD", "new"), ("NEW", "private"), ("KEEP", "not-used"), ("SAME", "same")]);
        let bytes = b"OLD=before\nOLD=second\nKEEP=${VAR}\nSAME=same\n";
        assert_eq!(edited_keys(bytes, &values, &mut changes).unwrap().unwrap(),
            b"OLD=new\nOLD=new\nKEEP=${VAR}\nSAME=same\nNEW=private\n");
        assert_eq!(serde_json::to_value(changes).unwrap(),
            json!({"written":["OLD"],"added":["NEW"],"kept":["KEEP"],"unchanged":["SAME"]}));
    }

    #[test]
    fn literal_exchange_requires_one_complete_assignment_after_a_safe_prefix() {
        let exchange = LiteralExchange {
            key: "MODE".into(),
            replacements: [("MODE=old".into(), "MODE=new".into()), ("MODE='old'".into(), "MODE='new'".into())].into(),
        };
        assert_eq!(literal_edit(b"SAFE=\"quoted value\"\r\nMODE='old'\r\nKEEP=\xff", &exchange),
            (Some(b"SAFE=\"quoted value\"\r\nMODE='new'\r\nKEEP=\xff".to_vec()), json!({"status":"changed","lines":[2]})));
        assert_eq!(literal_edit(b"MODE=old\n# another MODE\n", &exchange),
            (None, json!({"status":"left_as_written","lines":[1,2]})));
        assert_eq!(literal_edit(b"FOREIGN=\"open\nMODE=old\n", &exchange),
            (None, json!({"status":"left_as_written","lines":[2],"guard_line":1})));
        assert_eq!(literal_edit(b"MODE=new\n", &exchange), (None, json!({"status":"already_desired"})));
    }
}

#[cfg(test)]
mod link_tests {
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::MetadataExt as _;

    use super::link_exclusive;

    #[test]
    fn a_link_binds_the_descriptor_and_a_collision_leaves_the_existing_entry() {
        let dir = tempfile::tempdir().expect("dir");
        let folder = rustix::fs::open(
            dir.path(),
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .expect("folder");
        let source_path = dir.path().join("source");
        std::fs::write(&source_path, b"source").expect("source");
        let source = std::fs::File::open(&source_path).expect("open");
        let linked = link_exclusive(&folder, source.as_fd(), "fresh").expect("link");
        assert_eq!(
            std::fs::metadata(dir.path().join("fresh")).expect("fresh").ino(),
            std::fs::metadata(&source_path).expect("source").ino(),
            "the link is the descriptor's inode"
        );
        drop(linked);
        assert!(!dir.path().join("fresh").exists(), "the link is removed");
        assert_eq!(std::fs::read(&source_path).expect("source"), b"source");

        let occupant = dir.path().join("occupant");
        std::fs::write(&occupant, b"keep").expect("occupant");
        assert!(link_exclusive(&folder, source.as_fd(), "occupant").is_err());
        assert!(occupant.is_file(), "a name that is already there stays");
        assert_eq!(std::fs::read(&occupant).expect("occupant"), b"keep");
        assert_eq!(std::fs::read(&source_path).expect("source"), b"source");
    }
}
