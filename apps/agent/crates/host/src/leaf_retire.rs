//! Retire one certificate scope only while the admitted configuration is live.
use std::{
    fs::{self, File, Metadata},
    io::{ErrorKind, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use x509_parser::{certificate::X509Certificate, extensions::GeneralName, prelude::FromDer};

use crate::{absolute, conditional, invalid, sha256, Failure, System, DIGEST, NAME};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    directory: String,
    account: String,
    account_directory: String,
    caddy: String,
    caddy_sha256: String,
    lock: String,
    host: String,
    root: String,
}

struct Version {
    directory: File,
    name: String,
    identity: Metadata,
    cert: Option<Metadata>,
    key: Option<Metadata>,
}

struct Scope {
    path: PathBuf,
    directory: File,
    link: Option<Metadata>,
    versions_dir: Option<File>,
    versions: Vec<Version>,
}

fn failed() -> Failure {
    Failure::new(
        "tls.leaf_retire_failed",
        "the certificate scope could not be retired",
    )
}

fn conflict() -> Failure {
    conditional::conflict()
}

fn directory(path: &Path) -> std::io::Result<File> {
    Ok(File::from(openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?))
}

fn at(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn plain(path: &Path, max: u64) -> Result<Option<(Vec<u8>, Metadata)>, Failure> {
    let Some((file, identity)) = conditional::regular(path).map_err(|_| conflict())? else {
        return Ok(None);
    };
    let mut body = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut body)
        .map_err(|_| failed())?;
    if u64::try_from(body.len()).map_err(|_| failed())? > max
        || !fs::symlink_metadata(path)
            .is_ok_and(|live| conditional::same_revision(&identity, &live))
    {
        return Err(conflict());
    }
    Ok(Some((body, identity)))
}

fn owned(identity: &Metadata, uid: u32) -> bool {
    identity.uid() == uid && identity.nlink() == 1 && identity.mode() & 0o022 == 0
}

fn verify(
    cert: &[u8],
    key: Option<&[u8]>,
    root: &X509Certificate<'_>,
    host: &str,
) -> Result<(), Failure> {
    let cert = CertificateDer::from_pem_slice(cert).map_err(|_| conflict())?;
    let (rest, leaf) = X509Certificate::from_der(&cert).map_err(|_| conflict())?;
    let san = leaf.subject_alternative_name().map_err(|_| conflict())?;
    if !rest.is_empty() || leaf.issuer() != root.subject()
        || !san.is_some_and(|entry| matches!(entry.value.general_names.as_slice(), [GeneralName::DNSName(name)] if *name == host))
        || leaf.verify_signature(Some(root.public_key())).is_err()
    {
        return Err(conflict());
    }
    if let Some(key) = key {
        let key = PrivateKeyDer::from_pem_slice(key).map_err(|_| conflict())?;
        let provider = rustls::crypto::ring::default_provider();
        let signing_key = provider
            .key_provider
            .load_private_key(key)
            .map_err(|_| conflict())?;
        rustls::sign::CertifiedKey::new(vec![cert], signing_key)
            .keys_match()
            .map_err(|_| conflict())?;
    }
    Ok(())
}

fn inspect(
    path: PathBuf,
    uid: u32,
    root: &X509Certificate<'_>,
    hostname: &str,
) -> Result<Option<Scope>, Failure> {
    let folder = match directory(&path) {
        Ok(folder) => folder,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(conflict()),
    };
    let metadata = folder.metadata().map_err(|_| failed())?;
    if (metadata.uid() != uid && metadata.uid() != 0) || metadata.mode() & 0o022 != 0 {
        return Err(conflict());
    }
    let base = at(&folder);
    let mut scope = Scope {
        path,
        directory: folder,
        link: None,
        versions_dir: None,
        versions: Vec::new(),
    };
    let mut target = None;
    for entry in fs::read_dir(&base).map_err(|_| failed())? {
        let entry = entry.map_err(|_| failed())?;
        let name = entry.file_name().into_string().map_err(|_| conflict())?;
        let metadata = fs::symlink_metadata(entry.path()).map_err(|_| conflict())?;
        if name == "current" {
            if !metadata.is_symlink() || metadata.uid() != uid || metadata.nlink() != 1 {
                return Err(conflict());
            }
            target = fs::read_link(entry.path())
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok());
            if target.is_none() {
                return Err(conflict());
            }
            scope.link = Some(metadata);
            continue;
        }
        if name != "versions" || !owned_directory(&metadata, uid) {
            return Err(conflict());
        }
        let versions = directory(&scope.path.join("versions")).map_err(|_| conflict())?;
        if !same_inode(&metadata, &versions.metadata().map_err(|_| failed())?) {
            return Err(conflict());
        }
        scope.versions_dir = Some(versions);
    }
    if let Some(versions) = &scope.versions_dir {
        scope.versions =
            inspect_versions(&scope.path.join("versions"), versions, uid, root, hostname)?;
    }
    if target.is_some_and(|target| {
        !scope
            .versions
            .iter()
            .any(|version| format!("versions/{}", version.name) == target && version.cert.is_some())
    }) {
        return Err(conflict());
    }
    Ok(Some(scope))
}

fn owned_directory(metadata: &Metadata, uid: u32) -> bool {
    metadata.is_dir()
        && (metadata.uid() == uid || metadata.uid() == 0)
        && metadata.mode() & 0o022 == 0
}

fn inspect_versions(
    path: &Path,
    versions: &File,
    uid: u32,
    root: &X509Certificate<'_>,
    hostname: &str,
) -> Result<Vec<Version>, Failure> {
    let mut found = Vec::new();
    for entry in fs::read_dir(at(versions)).map_err(|_| failed())? {
        let entry = entry.map_err(|_| failed())?;
        let name = entry.file_name().into_string().map_err(|_| conflict())?;
        let metadata = fs::symlink_metadata(entry.path()).map_err(|_| conflict())?;
        if name.len() != 16
            || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !owned_directory(&metadata, uid)
            || found.len() >= 128
        {
            return Err(conflict());
        }
        let version = directory(&path.join(&name)).map_err(|_| conflict())?;
        let identity = version.metadata().map_err(|_| failed())?;
        if !same_inode(&metadata, &identity) {
            return Err(conflict());
        }
        let base = at(&version);
        for file in fs::read_dir(&base).map_err(|_| failed())? {
            let name = file.map_err(|_| failed())?.file_name();
            if name != "cert.pem" && name != "key.pem" {
                return Err(conflict());
            }
        }
        let cert = plain(&base.join("cert.pem"), 32_768)?;
        let key = plain(&base.join("key.pem"), 32_768)?;
        let (key_bytes, key) = key.map_or((None, None), |(bytes, metadata)| {
            (Some(bytes), Some(metadata))
        });
        let cert = if let Some((bytes, metadata)) = cert {
            if !owned(&metadata, uid) || key.as_ref().is_some_and(|meta| !owned(meta, uid)) {
                return Err(conflict());
            }
            verify(&bytes, key_bytes.as_deref(), root, hostname)?;
            Some(metadata)
        } else {
            if key.is_some() {
                return Err(conflict());
            }
            None
        };
        found.push(Version {
            directory: version,
            name,
            identity,
            cert,
            key,
        });
    }
    Ok(found)
}

fn same_inode(before: &Metadata, live: &Metadata) -> bool {
    (before.dev(), before.ino(), before.uid()) == (live.dev(), live.ino(), live.uid())
}

fn unlink(path: &Path, identity: &Metadata) -> Result<(), Failure> {
    let live = fs::symlink_metadata(path).map_err(|_| conflict())?;
    let same = if identity.is_symlink() {
        live.is_symlink() && same_inode(identity, &live)
    } else {
        conditional::same_revision(identity, &live)
    };
    if !same {
        return Err(conflict());
    }
    fs::remove_file(path).map_err(|_| failed())
}

fn retire(scope: Scope) -> Result<(), Failure> {
    let base = at(&scope.directory);
    if let Some(link) = scope.link {
        unlink(&base.join("current"), &link)?;
        scope.directory.sync_all().map_err(|_| failed())?;
    }
    if let Some(versions) = scope.versions_dir {
        let versions_path = at(&versions);
        for version in scope.versions {
            let folder = at(&version.directory);
            if let Some(key) = version.key {
                unlink(&folder.join("key.pem"), &key)?;
            }
            if let Some(cert) = version.cert {
                unlink(&folder.join("cert.pem"), &cert)?;
            }
            version.directory.sync_all().map_err(|_| failed())?;
            remove_directory(&versions_path.join(version.name), &version.identity)?;
        }
        versions.sync_all().map_err(|_| failed())?;
        remove_directory(
            &base.join("versions"),
            &versions.metadata().map_err(|_| failed())?,
        )?;
        scope.directory.sync_all().map_err(|_| failed())?;
    }
    let mut entry = conditional::Entry::open_at_path(&scope.path).map_err(|_| failed())?;
    entry.lock_folder().map_err(|_| failed())?;
    let identity = scope.directory.metadata().map_err(|_| failed())?;
    remove_directory(&entry.path, &identity)?;
    entry.folder.sync_all().map_err(|_| failed())
}

fn remove_directory(path: &Path, identity: &Metadata) -> Result<(), Failure> {
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && same_inode(identity, &meta)) {
        return Err(conflict());
    }
    fs::remove_dir(path).map_err(|_| failed())
}

/// Ensure a verified certificate scope and its optional account copy are absent.
///
/// # Errors
///
/// Refuses a changed configuration, unknown certificate, account or filesystem identity.
pub fn tls_leaf_retire(system: &impl System, value: &serde_json::Value) -> Result<u32, Failure> {
    let input: Input = conditional::object(value)?;
    let relative = Path::new(&input.account_directory);
    if !absolute(&input.directory)
        || !absolute(&input.caddy)
        || !absolute(&input.lock)
        || !NAME.is_match(&input.account)
        || !DIGEST.is_match(&input.caddy_sha256)
        || input.account_directory.is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        || input.root.len() > 32_768
        || input.host.is_empty()
    {
        return Err(invalid("certificate scope retirement"));
    }
    let root_der = CertificateDer::from_pem_slice(input.root.as_bytes()).map_err(|_| conflict())?;
    let (rest, root) = X509Certificate::from_der(&root_der).map_err(|_| conflict())?;
    if !rest.is_empty() || !root.is_ca() {
        return Err(conflict());
    }
    let _lock = crate::lock::exclusive(system, &input.lock, crate::lock::WAIT)?;
    let caddy = conditional::Entry::open(system, &input.caddy).map_err(|_| conflict())?;
    let (content, _) = plain(&caddy.path, 4_194_304)?.ok_or_else(conflict)?;
    if sha256(&content) != input.caddy_sha256 {
        return Err(conflict());
    }
    let account = crate::account::native_passwd(&input.account)
        .map_err(|_| conflict())?
        .ok_or_else(conflict)?;
    if !absolute(&account.home) {
        return Err(conflict());
    }
    let primary = inspect(
        system.path(&input.directory),
        system.root_ids().0,
        &root,
        &input.host,
    )?;
    let copy = inspect(
        system.path(&account.home).join(relative),
        account.uid,
        &root,
        &input.host,
    )?;
    let mut removed = 0;
    for scope in [primary, copy].into_iter().flatten() {
        retire(scope)?;
        removed += 1;
    }
    Ok(removed)
}
