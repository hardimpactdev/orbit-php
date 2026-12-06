//! `file.read`: the digest, type, owner and mode of one path, read only, and a plain file's bytes only when asked, by range. It
//! never follows a final link: the Gateway sends the digest back as a guard (`from_sha256`) on the write that follows, and
//! joins the ranges of a file larger than one reply against that one digest.
//!
//! With `at`, the path is inside one Incus instance on the Node, read through `incus file` ([`crate::at`]): what the entry
//! itself is, and a plain file's digest, owner, mode and range from one `--archive` copy. A FIFO, socket or device in a
//! verified local container answers its type, owner and mode from its `O_PATH` descriptor instead, and is never opened.

use std::fs as stdfs;
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};

use serde::{Deserialize, Serialize};

use crate::at::{At, Kind};
use crate::fs::NOFOLLOW;
use crate::{absolute, invalid, parse, Failure, System};

/// `O_NONBLOCK`: a pipe swapped in for the file never holds the open.
const NONBLOCK: i32 = 0o4000;
/// `O_NOATIME`: reading the bytes leaves the access time as it was. The kernel refuses it (`EPERM`) to a caller that neither
/// owns the file nor holds `CAP_FOWNER`; that read fails rather than open plainly, so a read never writes.
const NOATIME: i32 = 0o1_000_000;
/// The most bytes one range holds: its base64 (about 43.7 KiB) and the rest of the answer fit one reply.
const MOST: u32 = 32 * 1024;
/// With `at`, the most bytes one `incus file pull` may write on the Node: 1 MiB, and one byte more that marks a larger entry.
/// `dotenv.ensure` with `at` uses the same bound for its guest file.
pub(crate) const STAGED: u64 = 1024 * 1024 + 1;
/// `O_DIRECTORY`: the open fails unless the path is a folder.
const DIRECTORY: i32 = 0o200_000;
/// The most directory names one `entries` answer holds, and the most a stored symlink target holds.
const LIST_LIMIT: u32 = 64;
const TARGET_BOUND: usize = 4096;
/// How many directory names are read before the answer is truncated without a further scan.
const SCAN: usize = 4096;
/// The most bytes a sealed read inside a container reads: 1 MiB.
const SEALED_BOUND: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
}

/// The range `content` asks for. It is read by name only, from an object, so a positional order decodes as before it existed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    offset: u64,
    length: u32,
}

/// Preconditions for reading private bytes on this Node.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Guard {
    uid: u32,
    max_size: u64,
}

/// How many directory names to answer. `after` is the last name a previous answer returned. A symlink answers its stored
/// target instead, and never the path it names.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entries {
    #[serde(default)]
    allow_stopped: bool,
    limit: u32,
    /// The last directory name already returned. Absent on the first read.
    #[serde(default)]
    after: Option<String>,
}

/// A bounded glob for immediate children of a running guest directory.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestEntries {
    pattern: String,
}

/// What `entries` adds. A symlink's `target` is the stored text. A directory's `names` are its own names, at most `limit`,
/// sorted. `truncated` is a target or a directory that does not fit. `absent` is any other type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Listing {
    /// The stored symlink target, not followed.
    Target { target: String },
    /// The stored target or the directory does not fit the bound.
    Truncated,
    /// The directory's own names.
    Names { names: Vec<String>, truncated: bool },
    /// The path is not a symlink and not a directory.
    Absent,
}

/// The bytes of the asked range: `length` of them from `offset`, fewer at the end of the file, none at or past it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Content {
    /// Where the range starts, as asked.
    pub offset: u64,
    /// How many bytes it holds.
    pub length: u32,
    /// The bytes, in standard base64 with padding; `None` when the order names `seal_to`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    /// With `seal_to`, the bytes sealed to that key (an X25519 sealed box, in standard base64); never their clear form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed: Option<String>,
}

/// What the path holds. `sha256` is set for a plain file only; owner, group and mode are those of the path itself, also of
/// a link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Read {
    /// Nothing is at the path.
    Absent,
    /// An ownership-checked path revision. An empty revision describes an absent entry.
    OwnedRevision {
        /// The opaque revision to pass to a guarded mutation.
        revision: String,
    },
    /// With `resolve: true`, the absolute canonical path of an existing host entry.
    #[serde(rename = "present")]
    Resolved {
        /// Absolute path with each symlink component resolved.
        resolved_path: String,
    },
    /// With `dotenv_keys`: one verified plain guest file's owner and mode as the instance sees them, and the names its
    /// dotenv assignments set, sorted and without repeats. No value leaves the Node.
    #[serde(rename = "present")]
    DotenvKeys {
        /// Always `file`.
        #[serde(rename = "type")]
        kind: &'static str,
        /// Numeric owner in the guest.
        uid: u32,
        /// Numeric group in the guest.
        gid: u32,
        /// Octal permission bits.
        mode: String,
        /// The SHA-256 of the file's bytes, so a later write can require this exact file (`from_revision`).
        sha256: String,
        /// The names the file's dotenv assignments set, sorted, without repeats.
        keys: Vec<String>,
    },
    /// One verified guest text file was inspected without exposing its contents.
    LinePrefix {
        /// A line starts with the requested prefix.
        found: bool,
    },
    /// One guest entry checked for a supplied byte prefix, with no file content in the answer.
    #[serde(rename = "present")]
    Prefix {
        /// Filesystem entry type.
        #[serde(rename = "type")]
        kind: &'static str,
        /// Digest of a regular file.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// Digest of the stored target of a symlink.
        #[serde(skip_serializing_if = "Option::is_none")]
        link_sha256: Option<String>,
        /// Numeric owner in the guest.
        uid: u32,
        /// Numeric group in the guest.
        gid: u32,
        /// Octal permission bits.
        mode: String,
        /// Whether a regular file starts with the requested bytes.
        prefix_matches: bool,
    },
    /// Something is at the path.
    Present {
        /// `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`.
        #[serde(rename = "type")]
        kind: &'static str,
        /// The SHA-256 of a plain file's bytes, in lower-case hex; `None` for anything else.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// The SHA-256 of a final symlink's stored target, when requested.
        #[serde(skip_serializing_if = "Option::is_none")]
        link_sha256: Option<String>,
        /// The owner's user id.
        uid: u32,
        /// The owner's group id.
        gid: u32,
        /// Octal permission bits, such as `0644`.
        mode: String,
        /// The asked range of a plain file, read in the open that `sha256` digests; `None` when the order asks none.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Content>,
        /// The plain file's length in bytes, with `content` only.
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        /// With `entries`: the stored symlink target or the directory's names. Absent from every other answer.
        #[serde(skip_serializing_if = "Option::is_none")]
        listing: Option<Listing>,
    },
    /// The revision of a Node file and whether its exact ownership marker matches.
    #[serde(rename = "present")]
    OwnerLine {
        /// Digest of the bytes checked for the marker.
        sha256: String,
        /// Numeric owner.
        uid: u32,
        /// Numeric group.
        gid: u32,
        /// Octal permission bits.
        mode: String,
        /// Whether the file holds exactly one marker of the requested kind.
        owner_matches: bool,
    },
    /// With `filesystem: true`: the type of the file system that holds the path, from `fstatfs`, such as `tmpfs`, or the
    /// magic number in hex for a type without a name here.
    #[serde(rename = "present")]
    Filesystem {
        /// The file system's type.
        filesystem: String,
    },
    /// The direct entries of a verified guest directory or the text of one final symlink.
    #[serde(rename = "present")]
    ListedInside {
        /// The guest entry type.
        #[serde(rename = "type")]
        kind: &'static str,
        /// Only direct names or a stored symlink target.
        listing: Listing,
    },
    /// Immediate matching names under a running guest directory.
    #[serde(rename = "present")]
    GuestEntries {
        /// Matched names, sorted and never truncated.
        names: Vec<String>,
    },
    /// Something is at the path inside an instance (`at`), the entry itself. A plain file has a digest, owner, group and
    /// mode; a FIFO, socket or device an owner, group and mode; a folder or a link its type alone, since no `incus file`
    /// subcommand reads their owner.
    #[serde(rename = "present")]
    Inside {
        /// `file`, `directory`, `symlink`, `fifo`, `socket`, `char_device` or `block_device`.
        #[serde(rename = "type")]
        kind: &'static str,
        /// The SHA-256 of a plain file's bytes, in lower-case hex.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// The numeric owner inside the instance of a plain file, FIFO, socket or device.
        #[serde(skip_serializing_if = "Option::is_none")]
        uid: Option<u32>,
        /// The numeric group inside the instance of a plain file, FIFO, socket or device.
        #[serde(skip_serializing_if = "Option::is_none")]
        gid: Option<u32>,
        /// The octal permission bits of a plain file, FIFO, socket or device.
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        /// The asked range of a plain file, read from the copy that `sha256` digests.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Content>,
        /// The plain file's length in bytes, with `content` only.
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
}

/// Reads the path without following a final link and answers what it holds, with `content` also the bytes of one range of a
/// plain file. Changes nothing. With `at`, see [`read_in`]. With `seal_to`, which takes `content`, the range comes back sealed
/// to that X25519 key in `content.sealed`, and its bytes appear in no clear answer or detail.
/// A metadata read can address the host root with `path: "/"`.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, and `file.read_failed` for any read that fails or `content`
/// on anything but a plain file: only a path that is not there answers absent. `seal_to` without `content`, or a key that is
/// not a contributory X25519 key, is `host.input_invalid`; a range that cannot be sealed is `file.read_failed`.
/// A guarded read that finds an unsuitable or changing file fails with `file.read_guard_unmet`.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn file_read(system: &impl System, input: &serde_json::Value) -> Result<Read, Failure> {
    if input.get("owned_revision").is_some() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RevisionInput {
            path: String,
            owned_revision: crate::file_revision::Owner,
        }
        let input: RevisionInput = parse(input)?;
        let revision = crate::file_revision::read(system, &input.path, &input.owned_revision)?.unwrap_or_default();
        return Ok(Read::OwnedRevision { revision });
    }

    let (input, at) = crate::at::take(input)?;
    if let Some(resolve) = input.get("resolve") {
        if resolve != true
            || at.is_some()
            || input.as_object().is_none_or(|fields| fields.len() != 2)
        {
            return Err(invalid("resolve: true needs a Node path alone"));
        }
        let path = input.get("path").and_then(serde_json::Value::as_str)
            .filter(|path| crate::bounded(path)).ok_or_else(|| invalid("path"))?;
        let fail = || Failure::new("file.read_failed", format!("{path}: canonical path is unavailable"));
        let root = system.root().canonicalize().map_err(|_| fail())?;
        let resolved = system.path(path).canonicalize().map_err(|_| fail())?;
        let relative = resolved.strip_prefix(root).map_err(|_| fail())?;
        let resolved_path = format!("/{}", relative.to_str().ok_or_else(fail)?);
        if resolved_path != "/" && !crate::bounded(&resolved_path) {
            return Err(fail());
        }
        return Ok(Read::Resolved { resolved_path });
    }
    if input.get("owner_line").is_some() {
        if at.is_some() {
            return Err(invalid("owner_line requires a Node path"));
        }
        return read_owner_line(system, &input);
    }
    if input.get("dotenv_keys").is_some() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Keys {
            path: String,
            dotenv_keys: bool,
        }
        let Keys { path, dotenv_keys } = parse(&input)?;
        let at = at.as_ref().ok_or_else(|| invalid("dotenv_keys: a local guest"))?;
        if !dotenv_keys || !crate::bounded(&path) {
            return Err(invalid("dotenv_keys: true, with a bounded path"));
        }
        return guest_dotenv_keys(system, at, &path);
    }
    if input.get("line_prefix").is_some() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Prefix {
            path: String,
            line_prefix: String,
        }
        let Prefix { path, line_prefix } = parse(&input)?;
        let at = at.as_ref().ok_or_else(|| invalid("line_prefix: a local guest"))?;
        if !crate::bounded(&path) || line_prefix.is_empty() || line_prefix.len() > 128
            || line_prefix.chars().any(char::is_control)
        {
            return Err(invalid("line_prefix: a bounded path and prefix"));
        }
        return guest_line_prefix(system, at, &path, &line_prefix);
    }
    if let Some(prefix) = input.get("prefix") {
        let at = at.as_ref().filter(|_| input.as_object().is_some_and(|fields| fields.len() == 2));
        let path = input["path"].as_str().filter(|path| crate::bounded(path));
        let prefix = prefix.as_str().filter(|prefix| !prefix.is_empty() && prefix.len() <= 256);
        let (Some(at), Some(path), Some(prefix)) = (at, path, prefix) else {
            return Err(invalid("prefix requires a guest file path and 1 to 256 bytes"));
        };
        return guest_prefix(system, at, path, prefix.as_bytes());
    }
    if let Some(entries) = input.get("guest_entries") {
        let path = input.get("path").and_then(serde_json::Value::as_str);
        let at = at.as_ref().filter(|_| input.as_object().is_some_and(|fields| fields.len() == 2));
        let (Some(at), Some(path)) = (at, path.filter(|path| crate::bounded(path))) else {
            return Err(invalid("guest_entries requires a guest directory path alone"));
        };
        if !entries.is_object() {
            return Err(invalid("guest_entries is an object"));
        }
        let entries: GuestEntries = parse(entries)?;
        return read_guest_entries(system, at, path, &entries.pattern);
    }
    if let Some(revision) = input.get("link_revision") {
        let path = input.get("path").and_then(serde_json::Value::as_str);
        if revision != true || at.is_some() || input.as_object().is_none_or(|fields| fields.len() != 2) {
            return Err(invalid("link_revision: true needs a Node path alone"));
        }
        let path = path.filter(|path| absolute(path)).ok_or_else(|| invalid("path"))?;
        return read_node(system, path, None, None, true);
    }
    let (input, range, seal_to, filesystem, entries, guard) = match &input {
        serde_json::Value::Object(fields) if ["content", "seal_to", "filesystem", "entries", "guard"].iter().any(|field| fields.contains_key(*field)) => {
            let mut fields = fields.clone();
            let filesystem = fields.remove("filesystem");
            let range = fields.remove("content");
            let seal_to = fields.remove("seal_to");
            let entries = fields.remove("entries");
            let guard = fields.remove("guard");
            (serde_json::Value::Object(fields), range, seal_to, filesystem, entries, guard)
        }
        _ => (input, None, None, None, None, None),
    };
    let guard = match guard {
        None => None,
        Some(value @ serde_json::Value::Object(_)) if at.is_none() && seal_to.is_some() && filesystem.is_none() && entries.is_none() => {
            let guard: Guard = parse(&value)?;
            if !usize::try_from(guard.max_size).is_ok_and(|bytes| (1..=SEALED_BOUND).contains(&bytes)) {
                return Err(invalid("guard max_size: 1 to 1048576"));
            }
            Some(guard)
        }
        Some(_) => return Err(invalid("guard: an object, with a sealed range on the Node")),
    };
    // Present at all, `filesystem` is `true`, alone: no range and no seal.
    match filesystem {
        None => {}
        Some(serde_json::Value::Bool(true)) if range.is_none() && seal_to.is_none() && entries.is_none() => {
            let input: Input = parse(&input)?;
            if !crate::bounded(&input.path) {
                return Err(invalid("path"));
            }
            return crate::statfs::filesystem(system, at.as_ref(), &input.path);
        }
        Some(_) => return Err(invalid("filesystem: true, without content or seal_to")),
    }
    // Present at all, `seal_to` is a contributory X25519 key, and asks for a range to seal.
    let seal_to = match seal_to {
        None => None,
        Some(serde_json::Value::String(key)) if range.is_some() && orbit_executor_core::seal::contributory(&key) => Some(key),
        Some(_) => return Err(invalid("seal_to: an X25519 key, with content")),
    };
    let input: Input = parse(&input)?;
    let host_root = input.path == "/" && at.is_none() && range.is_none() && entries.is_none() && seal_to.is_none();
    if !host_root && (!absolute(&input.path) || ((seal_to.is_some() || entries.is_some()) && !crate::bounded(&input.path))) {
        return Err(invalid("path"));
    }
    let entries = match entries {
        None => None,
        Some(_) if range.is_some() || seal_to.is_some() => return Err(invalid("entries: without content or seal_to")),
        Some(value @ serde_json::Value::Object(_)) => {
            if value.get("after").is_some_and(serde_json::Value::is_null) {
                return Err(invalid("entries after: one directory name"));
            }
            Some(parse::<Entries>(&value)?)
        }
        Some(_) => return Err(invalid("entries: an object")),
    };
    if entries.as_ref().is_some_and(|entries| entries.limit == 0 || entries.limit > LIST_LIMIT) {
        return Err(invalid("entries limit: 1 to 64"));
    }
    if entries.as_ref().is_some_and(|entries| entries.after.as_ref().is_some_and(|after| !one_name(after))) {
        return Err(invalid("entries after: one directory name"));
    }
    // Present at all, `null` included, it is an object of `offset` and a `length` of 1 to 32 KiB.
    let range = match range {
        None => None,
        Some(range @ serde_json::Value::Object(_)) => Some(parse::<Range>(&range)?),
        Some(_) => return Err(invalid("content: an object")),
    };
    if range.as_ref().is_some_and(|range| range.length == 0 || range.length > MOST) {
        return Err(invalid("content length: 1 to 32768"));
    }
    let Some(key) = seal_to else {
        return match (at, entries) {
            (Some(at), None) => read_in(system, &at, &input.path, range.as_ref()),
            (None, Some(entries)) => read_listed(system, &input.path, &entries),
            (None, None) => read_node(system, &input.path, range.as_ref(), None, false),
            (Some(at), Some(entries)) if entries.allow_stopped => read_in_listed(system, &at, &input.path, &entries),
            (Some(at), Some(entries)) => read_guest_listed(system, &at, &input.path, &entries),
        };
    };
    // A sealed read's failure carries its step alone: no guest diagnostic, which could quote the content, reaches the log.
    let sealed_failure = |step: &'static str| move |failure: Failure| Failure::new(failure.code, format!("the sealed read failed at {step}"));
    let read = match at {
        Some(at) => read_sealed_in(system, &at, &input.path, range.as_ref()).map_err(sealed_failure("the guest read"))?,
        None => read_node(system, &input.path, range.as_ref(), guard.as_ref(), false).map_err(sealed_failure("the Node read"))?,
    };
    seal(read, &key).map_err(sealed_failure("the seal"))
}

fn read_owner_line(system: &impl System, input: &serde_json::Value) -> Result<Read, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        path: String,
        owner_line: String,
    }
    let Request { path, owner_line } = parse(input)?;
    if !crate::bounded(&path) || owner_line.is_empty() || owner_line.len() > 128
        || owner_line.chars().any(char::is_control)
    {
        return Err(invalid("owner_line requires a bounded path and one line"));
    }
    let failed = || Failure::new("file.read_guard_unmet", "the ownership marker could not be verified");
    let entry = match crate::conditional::Entry::open(system, &path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Read::Absent),
        Err(_) => return Err(failed()),
    };
    let Some((file, observed)) = crate::conditional::regular(&entry.path).map_err(|_| failed())? else {
        return Ok(Read::Absent);
    };
    if observed.nlink() != 1 {
        return Err(failed());
    }
    let file = stdfs::File::options()
        .read(true)
        .custom_flags(NOATIME)
        .open(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|_| failed())?;
    let mut bytes = Vec::new();
    let limit = u64::try_from(SEALED_BOUND).map_err(|_| failed())?;
    file.take(limit + 1).read_to_end(&mut bytes).map_err(|_| failed())?;
    if bytes.len() > SEALED_BOUND || !stdfs::symlink_metadata(&entry.path)
        .is_ok_and(|live| crate::conditional::same_revision(&observed, &live))
    {
        return Err(failed());
    }
    let key = owner_line.split_once('=').map_or(owner_line.as_str(), |(key, _)| key);
    let lines = bytes.split(|byte| *byte == b'\n');
    let mut claims = lines.filter(|line| line.starts_with(key.as_bytes()));
    let owner_matches = claims.next() == Some(owner_line.as_bytes()) && claims.next().is_none();
    Ok(Read::OwnerLine {
        sha256: crate::sha256(&bytes),
        uid: observed.uid(),
        gid: observed.gid(),
        mode: format!("{:04o}", observed.mode() & 0o7777),
        owner_matches,
    })
}

/// `bytes` from its first byte that is neither a space nor a tab.
fn skip(bytes: &[u8]) -> &[u8] {
    bytes.iter().position(|byte| *byte != b' ' && *byte != b'\t').map_or(&[][..], |start| &bytes[start..])
}

/// The names a dotenv file assigns, as the production environment sync reads them: a line of optional blanks, an optional
/// `export` and blanks, then a name and `=`. Sorted, without repeats.
pub(crate) fn dotenv_names(bytes: &[u8]) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let blank = |byte: &u8| *byte == b' ' || *byte == b'\t';
        let mut rest = skip(line);
        if let Some(after) = rest.strip_prefix(b"export").filter(|after| after.first().is_some_and(blank)) {
            rest = skip(after);
        }
        let end = rest.iter().position(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_')).unwrap_or(rest.len());
        let (name, tail) = rest.split_at(end);
        let starts = name.first().is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_');
        let assigns = tail.iter().find(|byte| !blank(byte)) == Some(&b'=');
        if starts && assigns {
            names.insert(String::from_utf8_lossy(name).into_owned());
        }
    }
    names.into_iter().collect()
}

/// `file.read` with `dotenv_keys` and `at`: the verified plain file's names only, read through the same verified parent as
/// a sealed guest read. Its bytes never leave this function.
fn guest_dotenv_keys(system: &impl System, at: &At, shown: &str) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    let (parent, leaf) = crate::guest::split(shown).ok_or_else(|| failed("not a file".to_owned()))?;
    let guest = at.guest(system).map_err(failed)?;
    let found = match guest.folder(parent).map_err(failed)? {
        None => crate::guest::Found::Absent,
        Some(folder) => crate::guest::read_plain(&folder, leaf, SEALED_BOUND).map_err(failed)?,
    };
    at.still(system, &guest).map_err(failed)?;
    let plain = match found {
        crate::guest::Found::Absent => return Ok(Read::Absent),
        crate::guest::Found::Other(kind) => return Err(failed(format!("names of a {kind}"))),
        crate::guest::Found::Plain(plain) => plain,
    };
    let (uid, gid) = guest.guest_ids(plain.uid, plain.gid).map_err(failed)?;
    Ok(Read::DotenvKeys {
        kind: "file",
        uid,
        gid,
        mode: format!("{:04o}", plain.mode),
        sha256: crate::sha256(&plain.bytes),
        keys: dotenv_names(&plain.bytes),
    })
}

fn guest_line_prefix(system: &impl System, at: &At, path: &str, prefix: &str) -> Result<Read, Failure> {
    let failed = || Failure::new("file.read_failed", "cannot inspect a line prefix in the named guest file");
    let (parent, leaf) = crate::guest::split(path).ok_or_else(failed)?;
    let query = |argv: &[String]| At::query_local(system, std::time::Duration::from_secs(5), argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let read = match guest.folder(parent).map_err(|_| failed())? {
        Some(folder) => crate::guest::read_plain(&folder, leaf, 64 * 1024).map_err(|_| failed())?,
        None => crate::guest::Found::Absent,
    };
    at.still_with(&guest, query).map_err(|_| failed())?;
    match read {
        crate::guest::Found::Absent => Ok(Read::Absent),
        crate::guest::Found::Other(_) => Err(failed()),
        crate::guest::Found::Plain(file) => {
            let text = std::str::from_utf8(&file.bytes).map_err(|_| failed())?;
            let found = text.split(['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'])
                .any(|line| line.starts_with(prefix));
            Ok(Read::LinePrefix { found })
        }
    }
}

fn guest_prefix(system: &impl System, at: &At, path: &str, prefix: &[u8]) -> Result<Read, Failure> {
    use rustix::fs::{fstat, readlinkat, FileType};
    use std::time::Duration;

    let failed = || Failure::new("file.read_failed", "cannot inspect the named guest path");
    let query = |argv: &[String]| At::query_local(system, Duration::from_secs(10), argv);
    let guest = at.guest_with(system, query).map_err(|_| failed())?;
    let Some(entry) = guest.entry_across_mounts(path).map_err(|_| failed())? else {
        at.still_with(&guest, query).map_err(|_| failed())?;
        return Ok(Read::Absent);
    };
    let info = fstat(&entry).map_err(|_| failed())?;
    let kind = FileType::from_raw_mode(info.st_mode);
    let link_sha256 = if kind == FileType::Symlink {
        let target = readlinkat(&entry, "", Vec::new()).map_err(|_| failed())?;
        Some(crate::sha256(target.as_bytes()))
    } else {
        None
    };
    let (sha256, prefix_matches) = if kind == FileType::RegularFile {
        let file = stdfs::File::options().read(true).custom_flags(NONBLOCK | NOATIME)
            .open(format!("/proc/self/fd/{}", entry.as_raw_fd())).map_err(|_| failed())?;
        let mut bytes = Vec::new();
        file.take(STAGED)
            .read_to_end(&mut bytes)
            .map_err(|_| failed())?;
        if u64::try_from(bytes.len()).map_or(true, |length| length >= STAGED) {
            return Err(failed());
        }
        (Some(crate::sha256(&bytes)), bytes.starts_with(prefix))
    } else {
        (None, false)
    };
    let (uid, gid) = guest.guest_ids(info.st_uid, info.st_gid).map_err(|_| failed())?;
    at.still_with(&guest, query).map_err(|_| failed())?;
    Ok(Read::Prefix {
        kind: crate::guest::kind_name(kind), sha256, link_sha256, uid, gid,
        mode: format!("{:04o}", info.st_mode & 0o7777), prefix_matches,
    })
}

/// A sealed range inside a verified local container ([`At::guest`]): the parent folder opens from the init's root with no
/// link on the way and no mount crossed, and the entry itself is read with [`crate::guest::read_plain`], never followed and
/// only as a regular file of at most 1 MiB, so a link, device, FIFO or folder at the path is refused and nothing else is read.
/// It answers the owner and group as the instance sees them, and the mode.
fn read_sealed_in(system: &impl System, at: &At, shown: &str, range: Option<&Range>) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    let (parent, leaf) = crate::guest::split(shown).ok_or_else(|| failed("not a file".to_owned()))?;
    let guest = at.guest(system).map_err(failed)?;
    let found = match guest.folder(parent).map_err(failed)? {
        None => crate::guest::Found::Absent,
        Some(folder) => crate::guest::read_plain(&folder, leaf, SEALED_BOUND).map_err(failed)?,
    };
    at.still(system, &guest).map_err(failed)?;
    let plain = match found {
        crate::guest::Found::Absent => return Ok(Read::Absent),
        crate::guest::Found::Other(kind) => return Err(failed(format!("content of a {kind}"))),
        crate::guest::Found::Plain(plain) => plain,
    };
    let (sha256, content, size) = pass(&mut plain.bytes.as_slice(), range).map_err(|error| failed(error.to_string()))?;
    // The owner and group as the instance sees them (`account.read` with `at` answers the same ids), and the mode, of the
    // descriptor the bytes came from: a caller can require the file's owner as a Node guard does.
    let (uid, gid) = guest.guest_ids(plain.uid, plain.gid).map_err(failed)?;
    Ok(Read::Inside {
        kind: "file",
        sha256: Some(sha256),
        uid: Some(uid),
        gid: Some(gid),
        mode: Some(format!("{:04o}", plain.mode)),
        content,
        size,
    })
}

/// The read with its range's bytes sealed to `key`, and their clear form dropped.
fn seal(mut read: Read, key: &str) -> Result<Read, Failure> {
    if let Read::Present { content: Some(content), .. } | Read::Inside { content: Some(content), .. } = &mut read {
        let clear = content.base64.take().unwrap_or_default();
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, clear).map_err(|_| Failure::new("file.read_failed", "the range does not decode"))?;
        content.sealed = Some(orbit_executor_core::seal::seal(key, &bytes).map_err(|_| Failure::new("file.read_failed", "the range cannot be sealed"))?);
    }
    Ok(read)
}

/// The Node's own path, read without following a final link.
#[expect(clippy::fn_params_excessive_bools, reason = "The flag requests a link revision in the same no-follow read")]
fn read_node(system: &impl System, shown: &str, range: Option<&Range>, guard: Option<&Guard>, link_revision: bool) -> Result<Read, Failure> {
    let failed = |error: std::io::Error| Failure::new("file.read_failed", format!("{shown}: {error}"));
    let guard_unmet = || Failure::new("file.read_guard_unmet", "the file did not meet the read guard");
    let path = system.path(shown);
    let held = match crate::fs::open_path(&path) {
        Ok(held) => held,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Read::Absent),
        Err(error) => return Err(failed(error)),
    };
    let mut meta = held.metadata().map_err(failed)?;
    let kind = meta.file_type();
    let kind = if kind.is_file() {
        "file"
    } else if kind.is_dir() {
        "directory"
    } else if kind.is_symlink() {
        "symlink"
    } else if kind.is_fifo() {
        "fifo"
    } else if kind.is_socket() {
        "socket"
    } else if kind.is_char_device() {
        "char_device"
    } else {
        "block_device"
    };
    if range.is_some() && kind != "file" {
        return Err(if guard.is_some() {
            guard_unmet()
        } else {
            failed(std::io::Error::other(format!("content of a {kind}")))
        });
    }
    let (sha256, content, size) = if kind == "file" {
        // A path descriptor cannot be read: the file opens again, and it must still be the file just looked at.
        let mut stream = if guard.is_some() {
            // Reopen the held regular inode. A path replacement cannot substitute a special file.
            stdfs::File::options().read(true).custom_flags(NOATIME).open(format!("/proc/self/fd/{}", held.as_raw_fd()))
        } else {
            stdfs::File::options().read(true).custom_flags(NOFOLLOW | NONBLOCK | NOATIME).open(&path)
        }.map_err(failed)?;
        let again = stream.metadata().map_err(failed)?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(failed(std::io::Error::other("the path changed during the read")));
        }
        let (sha256, content, size) = match guard {
            Some(guard) => {
                if !again.is_file() || again.uid() != guard.uid || again.len() > guard.max_size {
                    return Err(guard_unmet());
                }
                let mut bytes = Vec::new();
                (&mut stream).take(guard.max_size + 1).read_to_end(&mut bytes).map_err(failed)?;
                let after = stream.metadata().map_err(failed)?;
                if usize::try_from(again.len()).ok() != Some(bytes.len())
                    || after.len() != again.len()
                    || after.uid() != again.uid()
                    || (after.ctime(), after.ctime_nsec()) != (again.ctime(), again.ctime_nsec())
                {
                    return Err(guard_unmet());
                }
                meta = after;
                pass(&mut bytes.as_slice(), range).map_err(failed)?
            }
            None => pass(&mut stream, range).map_err(failed)?,
        };
        (Some(sha256), content, size)
    } else {
        (None, None, None)
    };
    let link_sha256 = if kind == "symlink" && link_revision {
        let target = rustix::fs::readlinkat(&held, "", Vec::new()).map_err(|error| failed(error.into()))?;
        Some(crate::sha256(target.as_bytes()))
    } else {
        None
    };
    Ok(Read::Present { kind, sha256, link_sha256, uid: meta.uid(), gid: meta.gid(), mode: format!("{:04o}", meta.mode() & 0o7777), content, size, listing: None })
}

/// The Node path with `entries`: a symlink answers its stored target, a directory its own names up to `limit`, and any
/// other type answers the listing absent. The open does not follow a final link, and a name is never joined onto the path.
fn read_guest_entries(system: &impl System, at: &At, path: &str, pattern: &str) -> Result<Read, Failure> {
    const LIMIT_SECONDS: u32 = 10;
    const MAX_BYTES: usize = 32 * 1024;
    if !one_name(pattern) || pattern.contains(['\n', '\r']) {
        return Err(invalid("guest_entries pattern: one name glob"));
    }
    let limit = std::time::Duration::from_secs(u64::from(LIMIT_SECONDS));
    let argv = crate::strings(&[
        "/usr/bin/find", path, "-mindepth", "1", "-maxdepth", "1", "-name", pattern, "-printf", "%f\\0",
    ]);
    let answer = system.exec_bounded(LIMIT_SECONDS, &at.exec_local(limit, &argv), MAX_BYTES)
        .map_err(|detail| Failure::new("file.read_failed", detail))?;
    if answer.code != Some(0) {
        return Err(Failure::new("file.read_failed", "guest directory enumeration failed"));
    }
    let names = String::from_utf8(answer.stdout)
        .map_err(|_| Failure::new("file.read_failed", "guest directory has a non-UTF-8 name"))?;
    if !names.is_empty() && !names.ends_with('\0') {
        return Err(Failure::new("file.read_failed", "guest directory enumeration is incomplete"));
    }
    let mut names: Vec<_> = names.split_terminator('\0').map(str::to_owned).collect();
    if names.iter().any(|name| !one_name(name)) {
        return Err(Failure::new("file.read_failed", "invalid guest directory entry"));
    }
    names.sort_unstable();
    Ok(Read::GuestEntries { names })
}

fn read_listed(system: &impl System, shown: &str, entries: &Entries) -> Result<Read, Failure> {
    let failed = |error: std::io::Error| Failure::new("file.read_failed", format!("{shown}: {error}"));
    let path = system.path(shown);
    let held = match crate::fs::open_path(&path) {
        Ok(held) => held,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Read::Absent),
        Err(error) => return Err(failed(error)),
    };
    let meta = held.metadata().map_err(failed)?;
    let kind = meta.file_type();
    let (kind, listing) = if kind.is_symlink() {
        if entries.after.is_some() {
            return Err(invalid("entries after: a directory"));
        }
        ("symlink", link_listing(&held, failed)?)
    } else if kind.is_dir() {
        let dir = stdfs::File::options().read(true).custom_flags(NOFOLLOW | DIRECTORY | NOATIME).open(&path).map_err(failed)?;
        let again = dir.metadata().map_err(failed)?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(failed(std::io::Error::other("the path changed during the read")));
        }
        return directory_listing(&dir, entries, failed, |listing| Read::Present {
            kind: "directory",
            sha256: None,
            link_sha256: None,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: format!("{:04o}", meta.mode() & 0o7777),
            content: None,
            size: None,
            listing: Some(listing),
        });
    } else if kind.is_file() {
        if entries.after.is_some() {
            return Err(invalid("entries after: a directory"));
        }
        ("file", Listing::Absent)
    } else {
        return Err(failed(std::io::Error::other("entries of a path that is not a file, directory or symlink")));
    };
    Ok(Read::Present { kind, sha256: None, link_sha256: None, uid: meta.uid(), gid: meta.gid(), mode: format!("{:04o}", meta.mode() & 0o7777), content: None, size: None, listing: Some(listing) })
}

/// The opened directory bounds both the scan and the reply, regardless of where it is mounted.
fn directory_listing(
    dir: impl std::os::fd::AsFd,
    entries: &Entries,
    failed: impl Fn(std::io::Error) -> Failure,
    present: impl Fn(Listing) -> Read,
) -> Result<Read, Failure> {
    let mut names = Vec::new();
    let mut scanned_out = false;
    let errno = |error| failed(std::io::Error::from(error));
    for entry in rustix::fs::Dir::read_from(&dir).map_err(errno)? {
        let name = entry.map_err(errno)?.file_name().to_owned();
        if name == c"." || name == c".." {
            continue;
        }
        let Ok(text) = name.to_str() else {
            return Err(failed(std::io::Error::other("a name that is not UTF-8")));
        };
        if text.contains('/') || text.contains('\0') || text == "." || text == ".." {
            return Err(failed(std::io::Error::other("a name that leaves the directory")));
        }
        if names.len() == SCAN {
            scanned_out = true;
            break;
        }
        names.push(text.to_owned());
    }
    names.sort();
    let after = entries.after.as_deref();
    let mut rest = names.into_iter().filter(|name| after.is_none_or(|after| name.as_str() > after)).peekable();
    let limit = usize::try_from(entries.limit).unwrap_or(usize::MAX);
    let mut chosen = Vec::new();
    while chosen.len() < limit {
        let Some(name) = rest.next() else { break };
        chosen.push(name);
    }
    let mut truncated = rest.peek().is_some() || scanned_out;
    loop {
        let reply = present(Listing::Names { names: chosen.clone(), truncated });
        if listing_fits(&reply) {
            return Ok(reply);
        }
        if chosen.pop().is_none() {
            return Err(failed(std::io::Error::other("the listing does not fit one reply")));
        }
        truncated = true;
    }
}

fn read_guest_listed(system: &impl System, at: &At, path: &str, entries: &Entries) -> Result<Read, Failure> {
    use rustix::fs::{FileType, Mode, OFlags};

    let failed = |error| Failure::new("file.read_failed", format!("{path}: {error}"));
    let query = |argv: &[String]| At::query_local(system, std::time::Duration::from_secs(10), argv);
    let guest = at.guest_with(system, query).map_err(failed)?;
    let held = guest.entry_across_mounts(path).map_err(failed)?;
    let reply = if let Some(held) = held {
        let io_failed = |error: std::io::Error| failed(error.to_string());
        let meta = rustix::fs::fstat(&held).map_err(|error| io_failed(error.into()))?;
        let kind = FileType::from_raw_mode(meta.st_mode);
        if kind == FileType::Directory {
            let dir = rustix::fs::openat(&held, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOATIME | OFlags::CLOEXEC, Mode::empty())
                .map_err(|error| io_failed(error.into()))?;
            directory_listing(&dir, entries, io_failed, |listing| Read::ListedInside { kind: "directory", listing })?
        } else {
            if entries.after.is_some() {
                return Err(invalid("entries after: a directory"));
            }
            match kind {
                FileType::Symlink => Read::ListedInside { kind: "symlink", listing: link_listing(&held, io_failed)? },
                FileType::RegularFile => Read::ListedInside { kind: "file", listing: Listing::Absent },
                _ => return Err(failed("entries of an unsupported file type".to_owned())),
            }
        }
    } else {
        Read::Absent
    };
    at.still_with(&guest, query).map_err(failed)?;
    Ok(reply)
}

fn link_listing(held: impl std::os::fd::AsFd, failed: impl Fn(std::io::Error) -> Failure) -> Result<Listing, Failure> {
    // The empty path reads this descriptor, so a replaced name cannot supply a different target.
    let target = rustix::fs::readlinkat(held, "", Vec::new()).map_err(|error| failed(error.into()))?;
    match target.to_str() {
        Ok(text) if text.len() <= TARGET_BOUND => Ok(Listing::Target { target: text.to_owned() }),
        Ok(_) => Ok(Listing::Truncated),
        Err(_) => Err(failed(std::io::Error::other("a target that is not UTF-8"))),
    }
}

/// One directory name: no slash, no NUL, and neither `.` nor `..`.
fn one_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(['/', '\0']) && name != "." && name != ".."
}

/// The answer's JSON string, escapes included, fits the relay's output bound.
fn listing_fits(read: &Read) -> bool {
    orbit_executor_core::relay::output_fits(&serde_json::json!(read).to_string())
}

fn read_in_listed(system: &impl System, at: &At, path: &str, entries: &Entries) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{path}: {detail}"));
    match at.kind_within(system, path, Some(STAGED)).map_err(failed)? {
        None => Ok(Read::Absent),
        Some(Kind::Link) => {
            if entries.after.is_some() {
                return Err(invalid("entries after: a directory"));
            }
            let Some(target) = at.link(system, path).map_err(failed)? else {
                return Ok(Read::Absent);
            };
            let listing = if target.len() > TARGET_BOUND { Listing::Truncated } else { Listing::Target { target } };
            Ok(Read::ListedInside { kind: "symlink", listing })
        }
        Some(Kind::File) => {
            if entries.after.is_some() {
                return Err(invalid("entries after: a directory"));
            }
            Ok(Read::ListedInside { kind: "file", listing: Listing::Absent })
        }
        Some(Kind::Folder) => {
            let mut names = at.names(system, path).map_err(failed)?;
            if names.iter().any(|name| !one_name(name)) {
                return Err(failed("invalid name in the directory listing".into()));
            }
            names.sort_unstable();
            names.retain(|name| entries.after.as_ref().is_none_or(|after| name > after));
            let limit =
                usize::try_from(entries.limit).expect("a u32 fits in usize on supported hosts");
            let mut truncated = names.len() > limit;
            names.truncate(limit);
            loop {
                let read = Read::ListedInside { kind: "directory", listing: Listing::Names { names: names.clone(), truncated } };
                if listing_fits(&read) {
                    return Ok(read);
                }
                if names.pop().is_none() {
                    return Err(failed("the directory listing does not fit the reply".into()));
                }
                truncated = true;
            }
        }
    }
}

/// Reads what the entry at `path` inside the instance is, itself, and changes nothing there: `absent`, or `present` with its
/// `type`. A final link is never followed. A FIFO, socket or device in a verified local container ([`special_in`]) answers
/// its type, owner, group and mode from its `O_PATH` descriptor, and is never opened. Anything else is read with
/// [`At::kind`]: a plain file is copied once with `incus file pull --archive` into a private folder on the Node, and its
/// digest, numeric owner, mode and asked range come from that one copy; a folder or a link answers its type alone. Each pull
/// writes at most [`STAGED`] bytes on the Node.
///
/// # Errors
///
/// `file.read_failed` for a failed `incus file` call, a copy that is not a plain file or that reaches [`STAGED`] bytes, a
/// staged copy whose owner or bytes cannot be read, a FIFO, socket or device whose owner cannot be read, and `content` on
/// anything but a plain file.
fn read_in(system: &impl System, at: &At, shown: &str, range: Option<&Range>) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    if let Some((kind, uid, gid, mode)) = special_in(system, at, shown).map_err(failed)? {
        if range.is_some() {
            return Err(failed(format!("content of a {kind}")));
        }
        return Ok(Read::Inside { kind, sha256: None, uid: Some(uid), gid: Some(gid), mode: Some(format!("{mode:04o}")), content: None, size: None });
    }
    let kind = match at.kind_within(system, shown, Some(STAGED)).map_err(failed)? {
        None => return Ok(Read::Absent),
        Some(Kind::File) => "file",
        Some(Kind::Folder) => "directory",
        Some(Kind::Link) => "symlink",
    };
    if kind != "file" {
        if range.is_some() {
            return Err(failed(format!("content of a {kind}")));
        }
        return Ok(Read::Inside { kind, sha256: None, uid: None, gid: None, mode: None, content: None, size: None });
    }
    let read = at
        .archived(system, shown, Some(STAGED), |copy| {
            let (uid, gid, mode) = system.owner_of(copy)?;
            let mut stream = stdfs::File::open(copy).map_err(|error| error.to_string())?;
            let (sha256, content, size) = pass(&mut stream, range).map_err(|error| error.to_string())?;
            Ok(Read::Inside { kind, sha256: Some(sha256), uid: Some(uid), gid: Some(gid), mode: Some(format!("{:04o}", mode & 0o7777)), content, size })
        })
        .map_err(failed)?;
    // The entry went between the two calls: nothing is there now.
    Ok(read.unwrap_or(Read::Absent))
}

/// The type, owner and group inside the instance, and permission bits, of a FIFO, socket or device at `path` in a verified
/// local container ([`At::guest`]). The entry opens `O_PATH | O_NOFOLLOW` with `openat2(RESOLVE_BENEATH |
/// RESOLVE_NO_SYMLINKS)` and is only `fstat`ed: `incus file pull` would open it for reading, which fails on a socket, waits
/// on a FIFO with no writer, and reads a device as a file. `None` for any other entry, and when the container cannot be
/// verified or the entry cannot be opened this way, so the `incus file` read answers as before.
fn special_in(system: &impl System, at: &At, path: &str) -> Result<Option<(&'static str, u32, u32, u32)>, String> {
    use rustix::fs::FileType;
    let Ok(guest) = at.guest(system) else {
        return Ok(None);
    };
    let Ok(Some(entry)) = guest.entry_across_mounts(path) else {
        return Ok(None);
    };
    let Ok(info) = rustix::fs::fstat(&entry) else {
        return Ok(None);
    };
    let kind = FileType::from_raw_mode(info.st_mode);
    if !matches!(kind, FileType::Fifo | FileType::Socket | FileType::CharacterDevice | FileType::BlockDevice) {
        return Ok(None);
    }
    let (uid, gid) = guest.seen_ids(info.st_uid, info.st_gid)?;
    at.still(system, &guest)?;
    Ok(Some((crate::guest::kind_name(kind), uid, gid, info.st_mode & 0o7777)))
}

/// The digest of every byte of `stream`, the asked range of them, and with a range the length read.
fn pass(stream: &mut impl std::io::Read, range: Option<&Range>) -> std::io::Result<(String, Option<Content>, Option<u64>)> {
    let mut tee = Tee { hasher: sha2::Sha256::default(), at: 0, range, bytes: Vec::new() };
    std::io::copy(stream, &mut tee)?;
    let content = match range {
        Some(range) => Some(Content {
            offset: range.offset,
            length: u32::try_from(tee.bytes.len()).map_err(std::io::Error::other)?,
            base64: Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &tee.bytes)),
            sealed: None,
        }),
        None => None,
    };
    let size = range.is_some().then_some(tee.at);
    Ok((hex(tee.hasher), content, size))
}

/// One pass over a file's bytes: every byte goes to the digest, and those inside the asked range are kept, so the range and
/// the digest come from the same bytes. The file is read in pieces, so a large file never sits in memory.
struct Tee<'a> {
    hasher: sha2::Sha256,
    /// How many bytes have passed: the file's length once the pass ends.
    at: u64,
    range: Option<&'a Range>,
    bytes: Vec<u8>,
}

impl std::io::Write for Tee<'_> {
    fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(&mut self.hasher, piece);
        let after = self.at.saturating_add(u64::try_from(piece.len()).map_err(std::io::Error::other)?);
        if let Some(range) = self.range {
            let end = range.offset.saturating_add(u64::from(range.length));
            let start = range.offset.max(self.at);
            let stop = end.min(after);
            if start < stop {
                let from = usize::try_from(start - self.at).map_err(std::io::Error::other)?;
                let to = usize::try_from(stop - self.at).map_err(std::io::Error::other)?;
                self.bytes.extend_from_slice(&piece[from..to]);
            }
        }
        self.at = after;
        Ok(piece.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The lower-case hex of a finished digest.
fn hex(hasher: sha2::Sha256) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    hasher.finalize().iter().fold(String::with_capacity(64), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
