//! Typed Valkey reads and a guarded password change for one ACL user.

#[path = "valkey_file.rs"]
mod file;
pub use file::valkey_acl_file_ensure;

use std::io::{BufRead as _, BufReader, Read, Seek as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_executor_core::order::VerifiedOrder;
use rustix::fs::{linkat, openat2, AtFlags, Dir, Mode, OFlags, ResolveFlags, CWD};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::database_run::{self, Login, Run, Target};
use crate::{invalid, Failure};

const LIMIT: u64 = 65_536;
const ACL_UNKNOWN: &str = "valkey.acl_outcome_unknown";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    run: Target,
    key: ConfigKey,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConfigKey {
    Databases,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AclInput {
    run: Target,
    acl_file: String,
    #[serde(default)]
    mode: AclMode,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AclMode {
    #[default]
    Close,
    VerifyClosed,
}

#[derive(Clone, Copy)]
enum DefaultSessions {
    RequireEmpty,
    Preserve,
}

impl DefaultSessions {
    fn check(self, client: &mut Client) -> Result<(), Failure> {
        match self {
            Self::RequireEmpty => require_drained(client),
            Self::Preserve => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rotation {
    password: String,
    new_password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_field_names,
    reason = "Match the signed endpoint input fields"
)]
struct Endpoint {
    id: String,
    started_at: String,
    port: u16,
    endpoint: SocketAddr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AclCreate {
    volume: orbit_executor_docker::DedicatedVolume,
    filename: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointLogin {
    endpoint: Endpoint,
    #[serde(rename = "sealed")]
    _sealed: String,
}

/// Publishes a private initial ACL at a vacant name in a dedicated local volume.
///
/// # Errors
///
/// The volume, filename, sealed credential or exclusive file publication failed.
pub fn valkey_acl_file_create(order: &VerifiedOrder, key_path: &Path) -> Result<Value, Failure> {
    let input: AclCreate = database_run::input(order)?;
    let name = &input.filename;
    if name.contains('/') || !acl_path(&format!("/{name}")) {
        return Err(invalid("invalid ACL filename"));
    }
    let login: Login = database_run::secret(order, key_path)?;
    let password = zeroize::Zeroizing::new(login.password);
    database_run::validate_password(&password)?;
    let hash = format!("{:x}", Sha256::digest(password.as_bytes()));
    let docker = orbit_executor_docker::NodeSystem::new(
        "/var/run/docker.sock",
        Instant::now() + Duration::from_secs(10),
    );
    let lookup = || {
        input
            .volume
            .unmounted_path(&docker)
            .map_err(|_| acl_create_failed())
    };
    let path = lookup()?;
    let directory = openat2(
        CWD,
        &path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| acl_create_failed())?;
    write_acl(&directory, name, &hash, || {
        if lookup()? == path {
            Ok(())
        } else {
            Err(acl_create_failed())
        }
    })?;
    Ok(json!({"created":true}))
}

fn write_acl(
    directory: &impl std::os::fd::AsFd,
    name: &str,
    hash: &str,
    check_volume: impl FnOnce() -> Result<(), Failure>,
) -> Result<(), Failure> {
    for entry in Dir::read_from(directory).map_err(|_| acl_create_failed())? {
        let entry = entry.map_err(|_| acl_create_failed())?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            return Err(acl_create_failed());
        }
    }
    let fd = openat2(
        directory,
        ".",
        OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| acl_create_failed())?;
    let mut file = std::fs::File::from(fd);
    let bytes = zeroize::Zeroizing::new(format!("user default on #{hash} ~* &* +@all\n"));
    let mode = Mode::RUSR | Mode::WUSR;
    rustix::fs::fchmod(&file, mode).map_err(|_| acl_create_failed())?;
    file.write_all(bytes.as_bytes())
        .map_err(|_| acl_create_failed())?;
    file.sync_all().map_err(|_| acl_create_failed())?;
    file.rewind().map_err(|_| acl_create_failed())?;
    let mut verified = zeroize::Zeroizing::new(vec![0; bytes.len()]);
    file.read_exact(&mut verified)
        .map_err(|_| acl_create_failed())?;
    if verified.as_slice() != bytes.as_bytes() {
        return Err(acl_create_failed());
    }
    check_volume()?;
    let source = format!("/proc/self/fd/{}", file.as_raw_fd());
    linkat(CWD, source, directory, name, AtFlags::SYMLINK_FOLLOW)
        .map_err(|_| acl_create_failed())?;
    rustix::fs::fsync(directory).map_err(|_| acl_create_failed())
}

fn acl_create_failed() -> Failure {
    Failure::new(
        "valkey.acl_create_failed",
        "the private ACL file could not be published exclusively",
    )
}

/// Authenticates on the exact container's published endpoint and checks for PONG.
///
/// # Errors
///
/// The sealed login, exact run, published binding or authenticated PING failed.
pub fn valkey_endpoint_authenticate(
    order: &VerifiedOrder,
    key_path: &Path,
) -> Result<Value, Failure> {
    let input: EndpointLogin = database_run::input(order)?;
    let login: Login = database_run::secret(order, key_path)?;
    let password = zeroize::Zeroizing::new(login.password);
    database_run::validate_password(&password)?;
    let endpoint = input.endpoint;
    endpoint.attest(|socket, deadline| {
        let mut client = Client::authenticate(socket, deadline, "default", &password)?;
        if matches!(client.command(&["PING"])?, Resp::Pong) {
            Ok(json!({"authenticated":true}))
        } else {
            Err(failed())
        }
    })
}

/// Tests passwordless PING on a fresh socket to an exact run's published TCP endpoint.
///
/// # Errors
///
/// The endpoint is not bound to the named run, or the reply is neither PONG nor NOAUTH.
pub fn valkey_endpoint_read(_: &crate::NodeSystem, input: &Value) -> Result<Value, Failure> {
    let input: Endpoint = serde_json::from_value(input.clone())
        .map_err(|_| invalid("invalid published Valkey endpoint input"))?;
    input.attest(|socket, deadline| Ok(json!({"requires_password":probe(socket, deadline)?})))
}

impl Endpoint {
    fn attest(
        &self,
        check: impl FnOnce(TcpStream, Instant) -> Result<Value, Failure>,
    ) -> Result<Value, Failure> {
        if self.port == 0 || self.endpoint.port() == 0 || self.endpoint.ip().is_unspecified() {
            return Err(invalid(
                "the published probe requires a specific TCP endpoint",
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let docker = orbit_executor_docker::NodeSystem::new("/var/run/docker.sock", deadline);
        let inspect = || {
            docker
                .exact_published_tcp(&self.id, &self.started_at, self.port, self.endpoint)
                .map_err(|_| failed())
        };
        let pid = inspect()?;
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(failed)?;
        let socket = TcpStream::connect_timeout(&self.endpoint, left).map_err(|_| failed())?;
        let mut result = check(socket, deadline)?;
        if inspect()? != pid {
            return Err(failed());
        }
        result["id"] = json!(self.id);
        result["started_at"] = json!(self.started_at);
        result["endpoint"] = json!(self.endpoint);
        Ok(result)
    }
}

fn probe(socket: TcpStream, deadline: Instant) -> Result<bool, Failure> {
    let mut client = Client {
        socket: BufReader::new(socket),
        deadline,
    };
    match client.command(&["PING"])? {
        Resp::Pong => Ok(false),
        Resp::NoAuth => Ok(true),
        _ => Err(failed()),
    }
}

/// Reads the configured database count from the exact authenticated Valkey run.
///
/// # Errors
///
/// The order, run, authenticated login or fixed configuration read failed.
pub fn valkey_config_read(order: &VerifiedOrder, key_path: &Path) -> Result<Value, Failure> {
    let input: Config = database_run::input(order)?;
    let ConfigKey::Databases = input.key;
    let login: Login = database_run::secret(order, key_path)?;
    let run = Run::attach(&input.run)?;
    let mut client = Client::login(&run, &login.password)?;
    let values = client.command(&["CONFIG", "GET", "databases"])?.array()?;
    let count = config_value(&values, "databases")?
        .parse::<u32>()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(failed)?;
    run.check()?;
    Ok(json!({"id": input.run.id, "started_at": input.run.started_at, "databases": count}))
}

/// Closes passwordless access for the default ACL user and verifies the live and saved entry.
///
/// # Errors
///
/// The run, login or preceding ACL state could not be verified, the user is in use, or persistence is uncertain.
pub fn valkey_acl_user_ensure(
    order: &VerifiedOrder,
    key_path: &Path,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    let input: AclInput = database_run::input(order)?;
    if input.run.user != "default" || !acl_path(&input.acl_file) {
        return Err(invalid(
            "the ACL action requires the default user and an absolute canonical ACL file",
        ));
    }
    let rotation: Rotation = database_run::secret(order, key_path)?;
    database_run::validate_password(&rotation.new_password)?;
    // A replay of a journalled write authenticates with the resulting credential.
    let login = if order.is_recovered() && order.note() == Some(&json!({"started": true})) {
        &rotation.new_password
    } else {
        &rotation.password
    };
    let run = Run::attach(&input.run)?;
    let hash = format!("{:x}", Sha256::digest(rotation.new_password.as_bytes()));
    let mut client = Client::login(&run, login)?;
    check_file(&mut client, &input.acl_file)?;
    let saved = saved_file(&run, &input.acl_file)?;
    let live = live_user(&mut client)?;
    let (flags, passwords) = acl_fields(&live)?;
    let closed = closed_password(flags, passwords, &hash)?;
    let sessions = if input.mode == AclMode::Close || has_text(flags, "nopass") {
        DefaultSessions::RequireEmpty
    } else {
        DefaultSessions::Preserve
    };
    sessions.check(&mut client)?;
    if closed && saved_user(&saved, Some(&hash)) {
        return read_saved(&run, &input.acl_file, &mut client, &hash);
    }

    let live_open = has_text(flags, "on") && has_text(flags, "nopass") && passwords.is_empty();
    run.check()?;
    note(&json!({"started": true})).map_err(|_| {
        Failure::new(
            "valkey.record_failed",
            "the ACL intent could not be recorded",
        )
    })?;
    if input.mode == AclMode::Close && live_open && saved_user(&saved, None) {
        require_drained(&mut client)?;
        run.check()?;
        client
            .command(&[
                "ACL",
                "SETUSER",
                "default",
                "resetpass",
                &format!("#{hash}"),
            ])?
            .ok()
            .map_err(|_| unknown())?;
        client
            .command(&["ACL", "SAVE"])
            .and_then(|reply| reply.ok())
            .map_err(|_| unknown())?;
        require_drained(&mut client)?;
        let mut verification = Client::login(&run, &rotation.new_password)?;
        return read_saved(&run, &input.acl_file, &mut verification, &hash);
    }
    repair_acl(
        &run,
        &input.acl_file,
        &mut client,
        &saved,
        &rotation.new_password,
        &hash,
        sessions,
    )
}

fn repair_acl(
    run: &Run<'_>,
    path: &str,
    client: &mut Client,
    saved: &str,
    password: &str,
    hash: &str,
    sessions: DefaultSessions,
) -> Result<Value, Failure> {
    let candidate = replace_default_password(saved, hash)?;
    let live = client.command(&["ACL", "LIST"])?.array()?;
    let live = live
        .iter()
        .map(Resp::text)
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    // Reload also applies the other ACL entries. Refuse when it would change another user.
    if other_acl_users(&candidate) != other_acl_users(&live) {
        return Err(Failure::new(
            "valkey.acl_conflict",
            "another ACL user differs from its saved entry",
        ));
    }
    sessions.check(client)?;
    rewrite_acl(run, path, saved, &candidate)?;
    match client.command(&["ACL", "LOAD"])? {
        Resp::UnsupportedAclLoad => {
            require_drained(client)?;
            let started_at =
                orbit_executor_docker::NodeSystem::new("/var/run/docker.sock", run.deadline)
                    .restart_exact_running(&run.target.id, &run.target.started_at)
                    .map_err(|_| unknown())?;
            let target = Target {
                started_at,
                id: run.target.id.clone(),
                port: run.target.port,
                user: run.target.user.clone(),
            };
            let restarted = Run::attach(&target)?;
            let mut verification = Client::login(&restarted, password)?;
            let mut evidence = read_saved(&restarted, path, &mut verification, hash)?;
            evidence["restarted"] = json!(true);
            Ok(evidence)
        }
        reply => {
            reply.ok()?;
            sessions.check(client)?;
            let mut verification = Client::login(run, password)?;
            read_saved(run, path, &mut verification, hash)
        }
    }
}

fn other_acl_users(text: &str) -> Vec<Vec<&str>> {
    let mut users: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            (fields.first() == Some(&"user") && fields.get(1) != Some(&"default")).then_some(fields)
        })
        .collect();
    users.sort_unstable();
    users
}

fn replace_default_password(saved: &str, hash: &str) -> Result<String, Failure> {
    let mut matches = 0;
    let mut output = String::new();
    for line in saved.lines() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("user") || fields.next() != Some("default") {
            output.push_str(line);
        } else {
            matches += 1;
            output.push_str("user default on #");
            output.push_str(hash);
            for field in fields {
                if matches!(field, "reset" | "resetpass") || field.starts_with(['>', '<', '!']) {
                    return Err(failed());
                }
                if !matches!(field, "on" | "off" | "nopass") && !field.starts_with('#') {
                    output.push(' ');
                    output.push_str(field);
                }
            }
        }
        output.push('\n');
    }
    if matches != 1 {
        return Err(failed());
    }
    Ok(output)
}

fn rewrite_acl(run: &Run<'_>, path: &str, original: &str, candidate: &str) -> Result<(), Failure> {
    let file = Path::new(path);
    let parent = file.parent().ok_or_else(failed)?;
    let name = file.file_name().ok_or_else(failed)?;
    let dir = openat2(
        &run.root,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| failed())?;
    let old = openat2(
        &dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| failed())?;
    let metadata = std::fs::File::from(old).metadata().map_err(|_| failed())?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(failed());
    }
    let fd_path = Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string());
    let mut staged = tempfile::NamedTempFile::new_in(&fd_path).map_err(|_| failed())?;
    staged
        .write_all(candidate.as_bytes())
        .map_err(|_| failed())?;
    rustix::fs::fchown(
        staged.as_file(),
        Some(rustix::process::Uid::from_raw(metadata.uid())),
        Some(rustix::process::Gid::from_raw(metadata.gid())),
    )
    .map_err(|_| failed())?;
    rustix::fs::fchmod(
        staged.as_file(),
        Mode::from_bits_truncate(metadata.mode() & 0o777),
    )
    .map_err(|_| failed())?;
    staged.as_file().sync_all().map_err(|_| failed())?;
    if saved_file(run, path)? != original {
        return Err(failed());
    }
    run.check()?;
    staged.persist(fd_path.join(name)).map_err(|_| failed())?;
    rustix::fs::fsync(&dir).map_err(|_| failed())
}

fn config_value<'a>(values: &'a [Resp], key: &str) -> Result<&'a str, Failure> {
    match values {
        [name, value] if name.text()? == key => value.text(),
        _ => Err(failed()),
    }
}

fn check_file(client: &mut Client, path: &str) -> Result<(), Failure> {
    let actual = client.command(&["CONFIG", "GET", "aclfile"])?.array()?;
    if config_value(&actual, "aclfile")? != path {
        return Err(Failure::new(
            "valkey.acl_conflict",
            "the configured ACL file differs",
        ));
    }
    Ok(())
}

fn read_saved(
    run: &Run<'_>,
    path: &str,
    client: &mut Client,
    hash: &str,
) -> Result<Value, Failure> {
    check_file(client, path)?;
    verify_closed_user(client, hash)?;
    let saved = saved_file(run, path)?;
    if !saved_user(&saved, Some(hash)) {
        return Err(failed());
    }
    run.check()?;
    Ok(json!({"id":run.target.id, "started_at":run.target.started_at, "saved":true}))
}

fn verify_closed_user(client: &mut Client, hash: &str) -> Result<(), Failure> {
    let user = live_user(client)?;
    let (flags, passwords) = acl_fields(&user)?;
    if !closed_password(flags, passwords, hash)? {
        return Err(failed());
    }
    Ok(())
}

fn closed_password(flags: &[Resp], passwords: &[Resp], hash: &str) -> Result<bool, Failure> {
    Ok(has_text(flags, "on")
        && !has_text(flags, "nopass")
        && matches!(passwords, [password] if password.text()? == hash))
}

fn require_drained(client: &mut Client) -> Result<(), Failure> {
    let id = client.command(&["CLIENT", "ID"])?.integer()?;
    let sessions = client.command(&["CLIENT", "LIST"])?;
    if !is_drained(sessions.text()?, id) {
        return Err(Failure::new(
            "valkey.acl_in_use",
            "another default ACL session is active",
        ));
    }
    Ok(())
}

fn is_drained(sessions: &str, own_id: i64) -> bool {
    let mut seen_self = false;
    for line in sessions.lines() {
        let fields = line.split_ascii_whitespace();
        let user = fields.clone().find_map(|field| field.strip_prefix("user="));
        let id = fields
            .clone()
            .find_map(|field| field.strip_prefix("id="))
            .and_then(|id| id.parse::<i64>().ok());
        match (user, id) {
            (Some("default"), Some(id)) if id == own_id && !seen_self => seen_self = true,
            (Some(user), Some(id)) if user != "default" && id != own_id => {}
            _ => return false,
        }
    }
    seen_self
}

fn live_user(client: &mut Client) -> Result<Vec<Resp>, Failure> {
    client.command(&["ACL", "GETUSER", "default"])?.array()
}

fn acl_fields(fields: &[Resp]) -> Result<(&[Resp], &[Resp]), Failure> {
    let mut flags = None;
    let mut passwords = None;
    let (pairs, remainder) = fields.as_chunks::<2>();
    for pair in pairs {
        match pair[0].text()? {
            "flags" if flags.is_none() => flags = Some(pair[1].as_array()?),
            "passwords" if passwords.is_none() => passwords = Some(pair[1].as_array()?),
            "flags" | "passwords" => return Err(failed()),
            _ => {}
        }
    }
    if !remainder.is_empty() {
        return Err(failed());
    }
    flags.zip(passwords).ok_or_else(failed)
}

fn has_text(values: &[Resp], value: &str) -> bool {
    values
        .iter()
        .any(|entry| entry.text().is_ok_and(|entry| entry == value))
}

fn acl_path(path: &str) -> bool {
    path.len() <= 4096
        && path.strip_prefix('/').is_some_and(|suffix| {
            suffix.split('/').all(|part| {
                !part.is_empty()
                    && part.len() <= 255
                    && !matches!(part, "." | "..")
                    && part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
        })
}

fn saved_file(run: &Run<'_>, path: &str) -> Result<String, Failure> {
    let descriptor = openat2(
        &run.root,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| failed())?;
    let file = std::fs::File::from(descriptor);
    let meta = file.metadata().map_err(|_| failed())?;
    if !meta.is_file() || meta.len() >= LIMIT {
        return Err(failed());
    }
    let mut text = String::new();
    file.take(LIMIT)
        .read_to_string(&mut text)
        .map_err(|_| failed())?;
    if u64::try_from(text.len()).map_err(|_| failed())? >= LIMIT {
        return Err(failed());
    }
    Ok(text)
}

fn saved_user(text: &str, hash: Option<&str>) -> bool {
    let mut entries = text.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next() == Some("user") && fields.next() == Some("default")).then_some(fields)
    });
    let Some(fields) = entries.next() else {
        return false;
    };
    let mut hashes = fields.clone().filter_map(|field| field.strip_prefix('#'));
    let password_matches = hashes.next() == hash
        && hashes.next().is_none()
        && fields.clone().any(|field| field == "nopass") == hash.is_none();
    password_matches
        && fields.clone().any(|field| field == "on")
        && !fields.clone().any(|field| {
            matches!(field, "off" | "reset" | "resetpass") || field.starts_with(['>', '<', '!'])
        })
        && entries.next().is_none()
}

struct Client {
    socket: BufReader<TcpStream>,
    deadline: Instant,
}

impl Client {
    fn login(run: &Run<'_>, password: &str) -> Result<Self, Failure> {
        database_run::validate_password(password)?;
        let socket = run.connect()?;
        let client = Self::authenticate(socket, run.deadline, &run.target.user, password)?;
        run.check()?;
        Ok(client)
    }

    fn authenticate(
        socket: TcpStream,
        deadline: Instant,
        user: &str,
        password: &str,
    ) -> Result<Self, Failure> {
        let mut client = Self {
            socket: BufReader::new(socket),
            deadline,
        };
        let authentication = client.command(&["AUTH", user, password])?;
        if matches!(authentication, Resp::WrongPassword) {
            return Err(Failure::new(
                "valkey.authentication_refused",
                "the Valkey login was refused",
            ));
        }
        authentication.ok()?;
        let who = client.command(&["ACL", "WHOAMI"])?;
        if who.text()? != user {
            return Err(failed());
        }
        Ok(client)
    }

    fn command(&mut self, args: &[&str]) -> Result<Resp, Failure> {
        let mut request = zeroize::Zeroizing::new(format!("*{}\r\n", args.len()));
        for arg in args {
            use std::fmt::Write as _;
            write!(request, "${}\r\n{arg}\r\n", arg.len()).map_err(|_| failed())?;
        }
        let left = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(failed)?;
        let socket = self.socket.get_mut();
        socket.set_write_timeout(Some(left)).map_err(|_| failed())?;
        socket.write_all(request.as_bytes()).map_err(|_| failed())?;
        let reader = DeadlineRead {
            inner: &mut self.socket,
            deadline: self.deadline,
        };
        response(&mut reader.take(LIMIT), 0)
    }
}

struct DeadlineRead<'a> {
    inner: &'a mut BufReader<TcpStream>,
    deadline: Instant,
}

impl Read for DeadlineRead<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let left = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or(std::io::ErrorKind::TimedOut)?;
        self.inner.get_ref().set_read_timeout(Some(left))?;
        self.inner.read(bytes)
    }
}

enum Resp {
    Pong,
    NoAuth,
    UnsupportedAclLoad,
    WrongPassword,
    CommandError,
    Text(String),
    Integer(i64),
    Array(Vec<Resp>),
}

impl Resp {
    fn text(&self) -> Result<&str, Failure> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Pong => Ok("PONG"),
            _ => Err(failed()),
        }
    }

    fn integer(&self) -> Result<i64, Failure> {
        match self {
            Self::Integer(value) => Ok(*value),
            _ => Err(failed()),
        }
    }

    fn array(self) -> Result<Vec<Self>, Failure> {
        match self {
            Self::Array(values) => Ok(values),
            _ => Err(failed()),
        }
    }

    fn as_array(&self) -> Result<&[Self], Failure> {
        match self {
            Self::Array(values) => Ok(values),
            _ => Err(failed()),
        }
    }

    fn ok(&self) -> Result<(), Failure> {
        if self.text()? == "OK" {
            Ok(())
        } else {
            Err(failed())
        }
    }
}

fn response(reader: &mut impl Read, depth: u8) -> Result<Resp, Failure> {
    if depth > 4 {
        return Err(failed());
    }
    let mut marker = [0];
    reader.read_exact(&mut marker).map_err(|_| failed())?;
    // A one-byte buffer keeps the next frame in the underlying reader.
    let mut line = String::new();
    BufReader::with_capacity(1, &mut *reader)
        .take(256)
        .read_line(&mut line)
        .map_err(|_| failed())?;
    let line = line.strip_suffix("\r\n").ok_or_else(failed)?;
    match marker[0] {
        b'+' if line == "PONG" => Ok(Resp::Pong),
        b'+' => Ok(Resp::Text(line.to_owned())),
        b'-' if line.starts_with("NOAUTH ") => Ok(Resp::NoAuth),
        b'-' if line
            .starts_with("ERR Unknown subcommand or wrong number of arguments for 'LOAD'") =>
        {
            Ok(Resp::UnsupportedAclLoad)
        }
        b'-' if line.starts_with("WRONGPASS ") => Ok(Resp::WrongPassword),
        b'-' => Ok(Resp::CommandError),
        b':' => line.parse().map(Resp::Integer).map_err(|_| failed()),
        b'$' => {
            let size = line
                .parse::<u64>()
                .ok()
                .filter(|size| *size < LIMIT)
                .ok_or_else(failed)?;
            let size = usize::try_from(size).map_err(|_| failed())?;
            let mut raw = vec![0; size + 2];
            reader.read_exact(&mut raw).map_err(|_| failed())?;
            if !raw.ends_with(b"\r\n") {
                return Err(failed());
            }
            raw.truncate(size);
            String::from_utf8(raw).map(Resp::Text).map_err(|_| failed())
        }
        b'*' => {
            let size = line
                .parse::<usize>()
                .ok()
                .filter(|size| *size <= 1024)
                .ok_or_else(failed)?;
            (0..size)
                .map(|_| response(reader, depth + 1))
                .collect::<Result<_, _>>()
                .map(Resp::Array)
        }
        _ => Err(failed()),
    }
}

fn failed() -> Failure {
    Failure::new("valkey.request_failed", "the guarded Valkey request failed")
}

fn unknown() -> Failure {
    Failure::new(
        ACL_UNKNOWN,
        "the exact-run ACL change and persistence could not be verified",
    )
}

#[cfg(test)]
mod tests {
    use super::{acl_fields, acl_path, config_value, is_drained, response, saved_user};

    #[test]
    fn initial_acl_is_private_exclusive_and_requires_validated_provenance() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::File::open(temp.path()).unwrap();
        let path = temp.path().join("users.acl");

        assert!(super::write_acl(&directory, "users.acl", "first", || Err(
            super::acl_create_failed()
        ))
        .is_err());
        assert!(!path.exists());
        fs::write(temp.path().join("unrelated-data"), "existing data").unwrap();
        assert!(super::write_acl(&directory, "users.acl", "first", || Ok(())).is_err());
        fs::remove_file(temp.path().join("unrelated-data")).unwrap();

        super::write_acl(&directory, "users.acl", "first", || Ok(())).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(super::write_acl(&directory, "users.acl", "second", || Ok(())).is_err());
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "user default on #first ~* &* +@all\n"
        );
    }

    #[test]
    fn published_probe_sends_only_ping_and_requires_a_definitive_reply() {
        use std::io::{Read as _, Write as _};
        use std::net::{TcpListener, TcpStream};
        use std::time::{Duration, Instant};

        for (reply, expected) in [
            ("+PONG\r\n", Some(false)),
            ("-NOAUTH Authentication required.\r\n", Some(true)),
            ("-NOPERM permission denied\r\n", None),
            ("-NOAUTHENTICATION unexpected\r\n", None),
            ("$4\r\nPONG\r\n", None),
            ("", None),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut ping = [0; 14];
                socket.read_exact(&mut ping).unwrap();
                assert_eq!(&ping, b"*1\r\n$4\r\nPING\r\n");
                socket.write_all(reply.as_bytes()).unwrap();
            });
            assert_eq!(
                super::probe(socket, Instant::now() + Duration::from_secs(2)).ok(),
                expected
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn config_is_one_typed_key() {
        let wire = b"*2\r\n$9\r\ndatabases\r\n$2\r\n16\r\n";
        let reply = response(&mut wire.as_slice(), 0)
            .expect("RESP")
            .array()
            .expect("array");
        assert_eq!(
            config_value(&reply, "databases").expect("database count"),
            "16"
        );
        assert!(config_value(&reply, "aclfile").is_err());
    }

    #[test]
    fn failure_does_not_repeat_server_text() {
        let reply = response(&mut b"-ERR sensitive inline credential\r\n".as_slice(), 0)
            .expect("typed command error");
        assert!(matches!(reply, super::Resp::CommandError));
        for error in [
            reply.text().expect_err("command error has no text"),
            reply.ok().expect_err("command failed"),
        ] {
            assert_eq!(error.code, "valkey.request_failed");
            assert_eq!(error.detail, "the guarded Valkey request failed");
        }
        assert!(response(&mut b"$65536\r\n".as_slice(), 0).is_err());
    }

    #[test]
    fn drain_guard_requires_exactly_one_default_session() {
        let own = "id=4 name= user=default\nid=7 name= user=app";
        assert!(is_drained(own, 4));
        assert!(!is_drained(&format!("{own}\nid=8 user=default"), 4));
        assert!(!is_drained("id=4 name=user=default", 4));
        assert!(!is_drained("id=7 user=app", 4));
    }

    #[test]
    fn persistence_requires_one_closed_default_entry() {
        let saved = "user default on #wanted ~* +@all\nuser sibling on #other ~test*";
        assert!(saved_user(saved, Some("wanted")));
        assert!(!saved_user(saved, Some("other")));
        assert!(!saved_user(
            "user default on nopass #wanted",
            Some("wanted")
        ));
        assert!(!saved_user(
            "user default on #wanted #other",
            Some("wanted")
        ));
        assert!(!saved_user(
            &format!("{saved}\nuser default on #wanted"),
            Some("wanted")
        ));
        assert!(saved_user("user default on nopass ~* +@all", None));
        assert!(!saved_user("user default on nopass >credential", None));
        assert!(acl_path("/data/users.acl"));
        assert!(!acl_path("/data/../users.acl"));
        assert!(!acl_path("/data//users.acl"));
    }

    #[test]
    fn repair_keeps_the_default_rules_and_other_users() {
        let saved = "user default on nopass ~* &* +@all\nuser sibling on #other ~test*";
        let fixed = super::replace_default_password(saved, "wanted").unwrap();
        assert_eq!(
            fixed,
            "user default on #wanted ~* &* +@all\nuser sibling on #other ~test*\n"
        );
        assert!(saved_user(&fixed, Some("wanted")));
        assert!(super::replace_default_password("user sibling on #other", "wanted").is_err());
    }

    #[test]
    fn live_acl_requires_both_flags_and_passwords() {
        let wire = b"*4\r\n$5\r\nflags\r\n*2\r\n+on\r\n+nopass\r\n$9\r\npasswords\r\n*0\r\n";
        let reply = response(&mut wire.as_slice(), 0)
            .expect("RESP")
            .array()
            .expect("array");
        let (flags, passwords) = acl_fields(&reply).expect("an ACL entry");
        assert_eq!(flags.len(), 2);
        assert!(passwords.is_empty());
        assert!(acl_fields(&reply[..2]).is_err());
    }

    #[test]
    #[ignore = "requires a disposable Valkey server with an open default ACL user and a configured ACL file"]
    fn valkey_round_trip() {
        use sha2::{Digest as _, Sha256};
        use std::{
            net::TcpStream,
            time::{Duration, Instant},
        };

        let endpoint = std::env::var("SLICE_B_VALKEY_ENDPOINT").expect("disposable Valkey address");
        let path = std::env::var("SLICE_B_VALKEY_ACL_FILE").expect("disposable Valkey ACL file");
        let deadline = Instant::now() + Duration::from_secs(30);
        let login = |password| {
            super::Client::authenticate(
                TcpStream::connect(&endpoint).expect("connect"),
                deadline,
                "default",
                password,
            )
        };
        let mut client = login("unused-open-password").expect("open default login");
        let config = client
            .command(&["CONFIG", "GET", "databases"])
            .expect("config")
            .array()
            .expect("map");
        assert_eq!(config_value(&config, "databases").expect("count"), "21");
        super::check_file(&mut client, &path).expect("configured file");
        super::require_drained(&mut client).expect("only this session");
        let other = login("other-open-password").expect("second default session");
        assert_eq!(
            super::require_drained(&mut client)
                .expect_err("other session is active")
                .code,
            "valkey.acl_in_use"
        );
        drop(other);
        client
            .command(&["CLIENT", "KILL", "USER", "default", "SKIPME", "yes"])
            .expect("drain fixture")
            .integer()
            .expect("count");
        super::require_drained(&mut client).expect("only this session");
        let password = "disposable-valkey-test-credential";
        let hash = format!("{:x}", Sha256::digest(password));
        client
            .command(&[
                "ACL",
                "SETUSER",
                "default",
                "resetpass",
                &format!("#{hash}"),
            ])
            .expect("set user")
            .ok()
            .expect("ack");
        client
            .command(&["ACL", "SAVE"])
            .expect("save")
            .ok()
            .expect("ack");
        assert!(login("unused-open-password").is_err());
        let mut verification = login(password).expect("new authenticated session");
        super::verify_closed_user(&mut verification, &hash).expect("live default user");
        let contents = std::fs::read_to_string(&path).expect("persisted file");
        assert!(saved_user(&contents, Some(&hash)));
        assert!(contents
            .lines()
            .any(|line| line.starts_with("user sibling ")));
    }
}
