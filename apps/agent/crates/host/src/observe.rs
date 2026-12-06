//! Bounded platform and symlink observations.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::Path;

use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::conditional::{object, regular, same_revision, Entry};
use crate::{bounded, invalid, Failure, System, DIGEST};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlatformInput {
    os_release: String,
}

#[derive(Debug, Serialize)]
pub struct Platform {
    id: String,
    version_id: String,
    architecture: String,
}

/// Reads OS release fields as data and gets the kernel architecture.
///
/// # Errors
///
/// Invalid path, missing or malformed release fields, or failed I/O.
pub fn platform_read(system: &impl System, input: &serde_json::Value) -> Result<Platform, Failure> {
    let PlatformInput { os_release } = object(input)?;
    if !bounded(&os_release) {
        return Err(invalid("OS release path"));
    }
    let failed = || Failure::new("platform.read_failed", "platform evidence unavailable");
    let entry = Entry::open(system, &os_release).map_err(|_| failed())?;
    let text = String::from_utf8(
        read(&entry, 16 * 1024, |stream| {
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .map_err(|_| failed())?,
    )
    .map_err(|_| failed())?;
    let field = |key| {
        let mut values = text.lines().filter_map(|line| line.strip_prefix(key));
        let raw = values.next().ok_or_else(failed)?;
        let value = raw
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(raw);
        if values.next().is_some() || !token(value) {
            return Err(failed());
        }
        Ok(value.to_owned())
    };
    let uname = rustix::system::uname();
    let architecture = uname
        .machine()
        .to_str()
        .ok()
        .filter(|value| token(value))
        .ok_or_else(failed)?
        .to_owned();
    Ok(Platform {
        id: field("ID=")?,
        version_id: field("VERSION_ID=")?,
        architecture,
    })
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkInput {
    path: String,
    target_path: String,
    sha256: String,
}

#[derive(Debug, Serialize)]
pub struct LinkEvidence {
    target: String,
    sha256: String,
}

/// Reads one symlink and verifies the digest of its one-hop, explicitly admitted regular target.
///
/// # Errors
///
/// Invalid path or digest, changed link, unsuitable target or digest mismatch.
pub fn symlink_digest_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<LinkEvidence, Failure> {
    let LinkInput {
        path,
        target_path,
        sha256: expected,
    } = object(input)?;
    if !bounded(&path) || !bounded(&target_path) || !DIGEST.is_match(&expected) {
        return Err(invalid("link, target or digest"));
    }
    let failed = || Failure::new("symlink.digest_failed", "link target did not verify");
    let link = Entry::open(system, &path).map_err(|_| failed())?;
    let target = fs::read_link(&link.path).map_err(|_| failed())?;
    let target_text = target.to_str().ok_or_else(failed)?;
    if target_text.contains(['\n', '\r']) {
        return Err(failed());
    }
    let file = Entry::open(system, &target_path).map_err(|_| failed())?;
    let root = File::open(system.root()).map_err(|_| failed())?;
    let (binary, before) = regular(&file.path)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    let resolves = || {
        openat2(
            &root,
            path.trim_start_matches('/'),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        )
        .ok()
        .and_then(|fd| File::from(fd).metadata().ok())
        .is_some_and(|resolved| same_revision(&before, &resolved))
    };
    if !resolves() {
        return Err(failed());
    }
    let sha256 = read_open(binary, &before, &file.path, 128 * 1024 * 1024, |stream| {
        let mut hash = Sha256::new();
        io::copy(stream, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()))
    })
    .map_err(|_| failed())?;
    if sha256 != expected
        || !resolves()
        || fs::read_link(&link.path).map_err(|_| failed())? != target
    {
        return Err(failed());
    }
    Ok(LinkEvidence {
        target: target_text.to_owned(),
        sha256,
    })
}

fn read<T>(
    entry: &Entry,
    limit: u64,
    read: impl FnOnce(&mut dyn io::Read) -> io::Result<T>,
) -> io::Result<T> {
    let (file, before) = regular(&entry.path)?.ok_or(io::ErrorKind::NotFound)?;
    read_open(file, &before, &entry.path, limit, read)
}

fn read_open<T>(
    file: File,
    before: &fs::Metadata,
    path: &Path,
    limit: u64,
    read: impl FnOnce(&mut dyn io::Read) -> io::Result<T>,
) -> io::Result<T> {
    if before.len() > limit {
        return Err(io::Error::other("file too large"));
    }
    let mut stream = file.take(limit + 1);
    let result = read(&mut stream)?;
    if stream.limit() == 0
        || !fs::symlink_metadata(path).is_ok_and(|after| same_revision(before, &after))
    {
        return Err(io::Error::other("file changed while reading"));
    }
    Ok(result)
}
