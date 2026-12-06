//! Reconcile the saved ACL and the exact running Valkey instance.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::MetadataExt,
    },
    path::Path,
    time::{Duration, Instant},
};

use orbit_executor_core::order::VerifiedOrder;
use rustix::fs::{
    linkat, openat2, renameat, unlinkat, AtFlags, Gid, Mode, OFlags, ResolveFlags, Uid, CWD,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{
    acl_fields, config_value, failed, has_text, saved_user, unknown, Client, Endpoint, Resp, LIMIT,
};
use crate::{database_run, Failure};

const NAME: &str = "users.acl";
const PATH: &str = "/data/users.acl";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    profile: Value,
    default_open: bool,
    run: Option<Endpoint>,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    password: String,
    #[serde(default)]
    users: BTreeMap<String, AclUser>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AclUser {
    password: String,
    rules: String,
}

impl Drop for AclUser {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.password.zeroize();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultAccess {
    Open,
    Protected,
}

fn password_hash(password: &str) -> Result<String, Failure> {
    database_run::validate_password(password)?;
    Ok(format!("{:x}", Sha256::digest(password.as_bytes())))
}

fn acl(credentials: &Credentials, access: DefaultAccess) -> Result<Zeroizing<String>, Failure> {
    use std::fmt::Write as _;
    let default = if access == DefaultAccess::Open {
        "nopass".to_owned()
    } else {
        format!("#{}", password_hash(&credentials.password)?)
    };
    let mut text = Zeroizing::new(format!("user default on {default} ~* &* +@all\n"));
    for (name, entry) in &credentials.users {
        if name == "default"
            || name.is_empty()
            || name.len() > 63
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || entry.rules.is_empty()
            || !entry.rules.is_ascii()
            || entry
                .rules
                .bytes()
                .any(|b| b.is_ascii_control() || matches!(b, b'"' | b'\''))
            || entry
                .rules
                .split_ascii_whitespace()
                .any(|rule| rule.starts_with(['#', '>', '<', '!']))
        {
            return Err(failed());
        }
        let hash = password_hash(&entry.password)?;
        writeln!(text, "user {name} #{hash} {}", entry.rules).map_err(|_| failed())?;
    }
    if u64::try_from(text.len()).map_err(|_| failed())? >= LIMIT {
        return Err(failed());
    }
    Ok(text)
}

fn publish(
    directory: &impl AsFd,
    text: &str,
    check_identity: impl FnOnce() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let owner = match openat2(
        directory,
        NAME,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(fd) => {
            let file = std::fs::File::from(fd);
            let meta = file.metadata().map_err(|_| failed())?;
            if !meta.is_file() || meta.len() >= LIMIT {
                return Err(failed());
            }
            let mut existing = Zeroizing::new(String::new());
            file.take(LIMIT)
                .read_to_string(&mut existing)
                .map_err(|_| failed())?;
            if *existing == text && meta.mode() & 0o777 == 0o600 {
                return check_identity();
            }
            (Uid::from_raw(meta.uid()), Gid::from_raw(meta.gid()))
        }
        Err(rustix::io::Errno::NOENT) => {
            let meta = rustix::fs::fstat(directory).map_err(|_| failed())?;
            (Uid::from_raw(meta.st_uid), Gid::from_raw(meta.st_gid))
        }
        Err(_) => return Err(failed()),
    };
    let fd = openat2(
        directory,
        ".",
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| failed())?;
    let mut file = std::fs::File::from(fd);
    file.write_all(text.as_bytes()).map_err(|_| failed())?;
    rustix::fs::fchown(&file, Some(owner.0), Some(owner.1)).map_err(|_| failed())?;
    file.sync_all().map_err(|_| failed())?;
    let mut random = [0_u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut random))
        .map_err(|_| failed())?;
    let staging = format!(".acl-{:032x}", u128::from_ne_bytes(random));
    let source = format!("/proc/self/fd/{}", file.as_raw_fd());
    check_identity()?;
    linkat(CWD, source, directory, &staging, AtFlags::SYMLINK_FOLLOW).map_err(|_| failed())?;
    if renameat(directory, &staging, directory, NAME).is_err() {
        let _ = unlinkat(directory, &staging, AtFlags::empty());
        return Err(failed());
    }
    rustix::fs::fsync(directory).map_err(|_| failed())
}

fn directory(path: &Path) -> Result<std::os::fd::OwnedFd, Failure> {
    openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| failed())
}

/// Ensure the private saved ACL, then apply it to the attested Valkey run. Falls back to restarting
/// that exact run when its live configuration cannot reload the startup ACL.
///
/// # Errors
///
/// The volume, credentials, ACL state or exact Valkey run could not be verified.
pub fn valkey_acl_file_ensure(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Input = database_run::input(order)?;
    let mut credentials: Credentials = database_run::secret(order, key)?;
    let access = if input.default_open {
        DefaultAccess::Open
    } else {
        DefaultAccess::Protected
    };
    let text = acl(&credentials, access)?;
    let password = Zeroizing::new(std::mem::take(&mut credentials.password));
    let expected = input
        .run
        .as_ref()
        .map(|run| (run.id.as_str(), run.started_at.as_str()));
    let lookup = || {
        orbit_executor_docker::database_acl_volume(&input.profile, expected).map_err(|_| failed())
    };
    let Some(path) = lookup()? else {
        return Ok(json!({"prepared":true}));
    };
    let attest_path = || {
        (lookup()?.as_ref() == Some(&path))
            .then_some(())
            .ok_or_else(failed)
    };
    let target = directory(&path)?;
    let Some(run) = &input.run else {
        publish(&target, &text, attest_path)?;
        return Ok(json!({"prepared":true}));
    };

    publish(&target, &text, attest_path)?;
    let live = run.attest(|socket, deadline| {
        let mut client = match Client::authenticate(socket, deadline, "default", &password) {
            Ok(client) => client,
            Err(error) if error.code == "valkey.authentication_refused" => {
                return Ok(json!({"restart":true}));
            }
            Err(error) => return Err(error),
        };
        let configured = client.command(&["CONFIG", "GET", "aclfile"])?.array()?;
        let path = config_value(&configured, "aclfile")?;
        if path != PATH && path != NAME {
            return Ok(json!({"restart":true}));
        }
        match client.command(&["ACL", "LOAD"]) {
            Ok(Resp::UnsupportedAclLoad) => return Ok(json!({"restart":true})),
            Ok(reply) => reply.ok()?,
            Err(_) => {
                // A lost reply may follow a successful load. Read a fresh session before reporting uncertainty.
                let now = Instant::now();
                let left = deadline.checked_duration_since(now).ok_or_else(unknown)?;
                let socket = std::net::TcpStream::connect_timeout(
                    &run.endpoint,
                    left.min(Duration::from_secs(2)),
                )
                .map_err(|_| unknown())?;
                let mut verification = Client::authenticate(socket, deadline, "default", &password)
                    .map_err(|_| unknown())?;
                if !same_lines(
                    &text,
                    &verification
                        .command(&["ACL", "LIST"])
                        .map_err(|_| unknown())?,
                )? {
                    return Err(unknown());
                }
                client = verification;
            }
        }
        verify_users(&mut client, &password, &credentials.users, access)?;
        Ok(json!({"reloaded":true}))
    })?;
    if live["restart"] == true {
        let restarted =
            orbit_executor_docker::database_acl_restart(&input.profile, &run.id, &run.started_at)
                .map_err(|_| failed())?;
        let new_run = Endpoint {
            id: run.id.clone(),
            started_at: restarted["started_at"]
                .as_str()
                .ok_or_else(failed)?
                .to_owned(),
            port: run.port,
            endpoint: run.endpoint,
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let verified = new_run.attest(|socket, deadline| {
                let mut client = Client::authenticate(socket, deadline, "default", &password)?;
                verify_users(&mut client, &password, &credentials.users, access)?;
                Ok(json!({"restarted":true}))
            });
            if verified.is_ok() || Instant::now() >= deadline {
                return verified;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(live)
}

fn same_lines(text: &str, live: &Resp) -> Result<bool, Failure> {
    let lines = live
        .as_array()?
        .iter()
        .map(Resp::text)
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(lines == text.lines().collect())
}

fn verify_users(
    client: &mut Client,
    password: &str,
    users: &BTreeMap<String, AclUser>,
    access: DefaultAccess,
) -> Result<(), Failure> {
    let live = client.command(&["ACL", "LIST"])?;
    let rows = live
        .as_array()?
        .iter()
        .map(Resp::text)
        .collect::<Result<Vec<_>, _>>()?;
    let default = rows
        .iter()
        .copied()
        .find(|line| line.starts_with("user default "))
        .ok_or_else(failed)?;
    let hash = password_hash(password)?;
    if rows.len() != users.len() + 1
        || !saved_user(
            default,
            (access == DefaultAccess::Protected).then_some(hash.as_str()),
        )
    {
        return Err(failed());
    }
    for (name, entry) in users {
        let response = client.command(&["ACL", "GETUSER", name])?.array()?;
        let (flags, passwords) = acl_fields(&response)?;
        if !has_text(flags, "on")
            || has_text(flags, "nopass")
            || !matches!(passwords, [hash] if hash.text()? == password_hash(&entry.password)?)
        {
            return Err(failed());
        }
    }
    Ok(())
}
