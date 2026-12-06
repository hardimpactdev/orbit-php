//! Read-only observations of one cgroup, the listeners on one address or port, and one session or tty.
//!
//! Each reads one resource the order names and changes nothing. A process that disappears during the read, and a path or
//! name that is not that resource, answer idle or absent. The answer never carries a process environment, a command line
//! or the contents of a file. No command runs.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::OwnedFd;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::{bounded, invalid, parse, Failure, System};

/// The most bytes of one cgroup's process list this read takes.
const PROCS_BYTES: usize = 64 * 1024;
/// The most member processes checked in one cgroup.
const MAX_MEMBERS: usize = 4096;
/// The most bytes of one process's cgroup or stat file.
const PROCESS_BYTES: usize = 8 * 1024;
/// The most bytes of the mount table.
const MOUNT_BYTES: usize = 256 * 1024;
/// The most bytes of one TCP table.
const TCP_BYTES: usize = 1024 * 1024;
/// The most processes a listener or session walk visits.
const MAX_PROCESSES: usize = 4096;
/// The most file descriptors read in one process while confirming a listener.
const MAX_FDS: usize = 1024;
/// The most listeners in one answer.
const MAX_LISTENERS: usize = 32;
/// Linux `PID_MAX_LIMIT`: a session id is the session leader's pid.
const PID_MAX: u32 = 4_194_304;
/// `cgroup2` as mountinfo spells the file system type.
const CGROUP2: &str = "cgroup2";
const CGROUP_FAILED: &str = "cgroup.busy.read_failed";
const TCP_FAILED: &str = "tcp.listen.read_failed";
const TTY_FAILED: &str = "user.tty.read_failed";

/// Whether one cgroup has a live member process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CgroupBusy {
    /// A process listed in the cgroup was still a member on a second read.
    Busy,
    /// The cgroup has no confirmed member. A listed process that has exited or moved counts as none.
    Idle,
    /// The path is not a cgroup on this host.
    Absent,
}

/// The listeners on one address or one port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TcpListen {
    /// At least one confirmed listener. The list holds at most 32 distinct addresses.
    Listening {
        /// Each local address a live process still holds, in address order.
        listeners: Vec<Listener>,
    },
    /// The TCP tables were read and no listener on the named address or port was confirmed.
    Idle,
    /// The host's TCP tables cannot be read.
    Absent,
}

/// One listening socket's local address. No process name, command line or environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Listener {
    /// The local address, IPv4 or IPv6.
    pub address: String,
    /// The local port.
    pub port: u16,
    /// Whether the guest's init holds this socket. Node reads omit this field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init_owned: Option<bool>,
}

/// Whether one session or one tty is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TtyActivity {
    /// A process still had that session or controlling terminal on a second read.
    Active,
    /// No confirmed process has it. A process that exits during the read counts as none.
    Idle,
    /// `/proc` cannot be read, so the session or tty cannot be observed.
    Absent,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CgroupInput {
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TcpInput {
    port: Option<u16>,
    address: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TtyInput {
    session: Option<u32>,
    tty: Option<String>,
}

enum Asked {
    Port(u16),
    Address(IpAddr, u16),
}

enum Sought {
    Session(u32),
    Tty(String),
}

enum Body {
    Missing,
    TooBig,
    Bytes(Vec<u8>),
}

struct Candidates {
    rows: Vec<Candidate>,
    truncated: bool,
}

struct Candidate {
    address: String,
    port: u16,
    inode: u64,
}

struct Pids {
    pids: Vec<u32>,
    truncated: bool,
}

/// Reads whether the cgroup at `path` has a live member. `busy` only when a pid from `cgroup.procs` is still in that
/// cgroup on a second read. The compared path is the mount's subtree root joined to the path under the mount point, so
/// a subtree bind matches the path in the process's cgroup file. A direct member, the service main PID included, answers
/// `busy`. Members that live only in a child cgroup do not, and the read does not separate workers from terminals. A pid
/// that has gone, or a path that is not a cgroup, is `idle` or `absent`.
///
/// # Errors
///
/// `host.input_invalid` when `path` is not one absolute path, and `cgroup.busy.read_failed` when a file cannot be read.
pub fn cgroup_busy_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<CgroupBusy, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let input: CgroupInput = parse(input)?;
    if !bounded(&input.path) {
        return Err(invalid("path"));
    }
    let root = open_root(system, CGROUP_FAILED)?;
    let Some(proc) = open_proc(&root, CGROUP_FAILED)? else {
        return Ok(CgroupBusy::Absent);
    };
    let Some(mount) = cgroup_mount(&proc, &input.path)? else {
        return Ok(CgroupBusy::Absent);
    };
    let Some(dir) = walk(&root, &input.path, CGROUP_FAILED)? else {
        return Ok(CgroupBusy::Absent);
    };
    let Some(procs) = text_file(&dir, "cgroup.procs", PROCS_BYTES, CGROUP_FAILED)? else {
        return Ok(CgroupBusy::Absent);
    };
    let members = members(&procs)?;
    if members.pids.is_empty() && !members.truncated {
        return Ok(CgroupBusy::Idle);
    }
    let relative = relative_cgroup(&mount, &input.path);
    for pid in &members.pids {
        if member(&proc, *pid, &relative)? {
            return Ok(CgroupBusy::Busy);
        }
    }
    if members.truncated {
        return Err(Failure::new(
            CGROUP_FAILED,
            "the cgroup lists more processes than the read checks",
        ));
    }
    Ok(CgroupBusy::Idle)
}

/// Reads the listeners on one port, or on one exact address. A row in the TCP table counts only when a live process
/// still holds its socket on a second read. A different address or port is not in the answer.
///
/// # Errors
///
/// `host.input_invalid` when the input is not exactly one port or one address, and `tcp.listen.read_failed` when a table
/// cannot be read.
pub fn tcp_listen_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<TcpListen, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let (input, at) = crate::at::take(input)?;
    let asked = asked(&input)?;
    if let Some(at) = at {
        return guest_listeners(system, &at, &asked);
    }
    let root = open_root(system, TCP_FAILED)?;
    let Some(proc) = open_proc(&root, TCP_FAILED)? else {
        return Ok(TcpListen::Absent);
    };
    let Some(candidates) = listeners(&proc, &asked)? else {
        return Ok(TcpListen::Absent);
    };
    if candidates.rows.is_empty() && !candidates.truncated {
        return Ok(TcpListen::Idle);
    }
    let found = confirm_listeners(&proc, &candidates.rows)?;
    if found.is_empty() {
        return if candidates.truncated {
            Err(Failure::new(
                TCP_FAILED,
                "the process table was not read to its end",
            ))
        } else {
            Ok(TcpListen::Idle)
        };
    }
    let listeners = found
        .into_iter()
        .take(MAX_LISTENERS)
        .map(|(address, port)| Listener {
            address,
            port,
            init_owned: None,
        })
        .collect();
    Ok(TcpListen::Listening { listeners })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SendQueueInput {
    port: u16,
    budget_seconds: u32,
}

/// Read whether one guest TCP port has queued send bytes on a connected or closing socket.
///
/// # Errors
///
/// `host.input_invalid` for a guest, port or budget outside the admitted shape, and
/// `tcp.send_queue.read_failed` when the table cannot be read to its end.
pub fn tcp_send_queue_read(system: &impl System, raw: &serde_json::Value) -> Result<serde_json::Value, Failure> {
    let (input, at) = crate::at::take(raw)?;
    let at = at.ok_or_else(|| invalid("a guest is required"))?;
    if !input.is_object() {
        return Err(invalid("send queue input"));
    }
    let input: SendQueueInput = parse(&input)?;
    if input.port == 0 || !(1..=10).contains(&input.budget_seconds) {
        return Err(invalid("send queue port or budget"));
    }
    let failed = || Failure::new("tcp.send_queue.read_failed", "the guest TCP send queue could not be verified");
    let limit = std::time::Duration::from_secs(u64::from(input.budget_seconds));
    let argv = at.exec_local(limit, &crate::strings(&[
        "/usr/bin/ss", "-tanH", &format!("sport = :{}", input.port),
    ]));
    let result = system.exec_bounded(input.budget_seconds, &argv, TCP_BYTES).map_err(|_| failed())?;
    if result.code != Some(0) {
        return Err(failed());
    }
    let output = std::str::from_utf8(&result.stdout).map_err(|_| failed())?;
    let pending = queued_response(output, input.port).ok_or_else(failed)?;
    Ok(serde_json::json!({"state": if pending { "pending" } else { "drained" }}))
}

fn queued_response(rows: &str, port: u16) -> Option<bool> {
    let mut pending = false;
    for line in rows.lines() {
        let mut fields = line.split_ascii_whitespace();
        let state = fields.next()?;
        if matches!(state, "LISTEN" | "TIME-WAIT") {
            continue;
        }
        let bytes = fields.nth(1)?.parse::<u64>().ok()?;
        let (_, socket_port) = fields.next()?.rsplit_once(':')?;
        if socket_port.parse::<u16>().ok()? != port {
            return None;
        }
        pending |= bytes != 0;
    }
    Some(pending)
}

fn guest_listeners(
    system: &impl System,
    at: &crate::at::At,
    asked: &Asked,
) -> Result<TcpListen, Failure> {
    let failed = || Failure::new(TCP_FAILED, "cannot read the named guest port's listeners");
    let guest = at.guest(system).map_err(|_| failed())?;
    guest.network(system).map_err(|_| failed())?;
    let net = open_dir(&guest.process, "net")
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    let tcp = text_file(&net, "tcp", TCP_BYTES, TCP_FAILED)?.ok_or_else(failed)?;
    let tcp6 = text_file(&net, "tcp6", TCP_BYTES, TCP_FAILED)?;
    let mut listeners = Vec::new();
    for text in [Some(tcp), tcp6].into_iter().flatten() {
        let parsed = parse_table(&text, asked);
        if parsed.truncated {
            return Err(failed());
        }
        listeners.extend(parsed.rows);
    }
    if listeners.len() > MAX_LISTENERS {
        return Err(failed());
    }
    let wanted = listeners.iter().map(|row| row.inode).collect();
    let (held, capped) = socket_fds(&guest.process, &wanted)?;
    if capped {
        return Err(failed());
    }
    at.still(system, &guest).map_err(|_| failed())?;
    if listeners.is_empty() {
        return Ok(TcpListen::Idle);
    }
    listeners.sort_by(|left, right| {
        left.address
            .cmp(&right.address)
            .then(left.inode.cmp(&right.inode))
    });
    Ok(TcpListen::Listening {
        listeners: listeners
            .into_iter()
            .map(|row| Listener {
                address: row.address,
                port: row.port,
                init_owned: Some(held.contains(&row.inode)),
            })
            .collect(),
    })
}

/// Reads whether one session or one tty is active. Active only when a process still has it on a second read of `stat`.
/// `comm` is read as bytes, so a name that is not UTF-8 keeps its session and terminal. A process that exits during the
/// read is not counted. An unreadable or oversized `stat` fails the read.
///
/// # Errors
///
/// `host.input_invalid` when the input is not exactly one session or one tty, and `user.tty.read_failed` when `/proc`
/// cannot be read or a `stat` is unreadable or oversized.
pub fn user_tty_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<TtyActivity, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let sought = sought(input)?;
    let root = open_root(system, TTY_FAILED)?;
    let Some(proc) = open_proc(&root, TTY_FAILED)? else {
        return Ok(TtyActivity::Absent);
    };
    let pids = pid_list(&proc, TTY_FAILED)?;
    for pid in &pids.pids {
        if holds_tty(&proc, *pid, &sought)? {
            return Ok(TtyActivity::Active);
        }
    }
    if pids.truncated {
        return Err(Failure::new(
            TTY_FAILED,
            "the process table was not read to its end",
        ));
    }
    Ok(TtyActivity::Idle)
}

fn asked(input: &serde_json::Value) -> Result<Asked, Failure> {
    let input: TcpInput = parse(input)?;
    match (input.port, input.address) {
        (Some(port), None) if port > 0 => Ok(Asked::Port(port)),
        (None, Some(address)) => parse_address(&address)
            .map(|(ip, port)| Asked::Address(ip, port))
            .ok_or_else(|| invalid("address")),
        _ => Err(invalid("port or address")),
    }
}

fn sought(input: &serde_json::Value) -> Result<Sought, Failure> {
    let input: TtyInput = parse(input)?;
    match (input.session, input.tty) {
        (Some(session), None) if (1..=PID_MAX).contains(&session) => Ok(Sought::Session(session)),
        (None, Some(tty)) if valid_tty(&tty) => Ok(Sought::Tty(tty)),
        _ => Err(invalid("session or tty")),
    }
}

/// An IPv4 `a.b.c.d:port` or a bracketed IPv6 `[addr]:port`. No name is resolved.
fn parse_address(value: &str) -> Option<(IpAddr, u16)> {
    if value.len() > 64 {
        return None;
    }
    let (host, port) = value.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    if port == 0 || host.is_empty() {
        return None;
    }
    let ip = if let Some(inner) = host
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
    {
        IpAddr::V6(inner.parse().ok()?)
    } else if host.contains(':') {
        return None;
    } else {
        IpAddr::V4(host.parse().ok()?)
    };
    Some((ip, port))
}

fn valid_tty(name: &str) -> bool {
    if name == "tty" || name == "console" {
        return true;
    }
    if let Some(rest) = name.strip_prefix("pts/") {
        return plain_number(rest, 1_048_575);
    }
    if let Some(rest) = name.strip_prefix("ttyS") {
        return plain_number(rest, 191);
    }
    if let Some(rest) = name.strip_prefix("tty") {
        return plain_number(rest, 63);
    }
    false
}

fn plain_number(text: &str, max: u32) -> bool {
    if text.is_empty() || (text.starts_with('0') && text != "0") {
        return false;
    }
    text.parse::<u32>().is_ok_and(|number| number <= max)
}

fn open_root(system: &impl System, code: &'static str) -> Result<OwnedFd, Failure> {
    rustix::fs::open(
        system.root(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| failed(code, &error))
}

fn open_proc(root: &OwnedFd, code: &'static str) -> Result<Option<OwnedFd>, Failure> {
    open_dir(root, "proc").map_err(|error| failed(code, &error))
}

fn open_dir(dir: &OwnedFd, name: &str) -> std::io::Result<Option<OwnedFd>> {
    match rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(next) => Ok(Some(next)),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn walk(root: &OwnedFd, path: &str, code: &'static str) -> Result<Option<OwnedFd>, Failure> {
    let mut at = rustix::fs::openat(
        root,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| failed(code, &error))?;
    for part in path.trim_start_matches('/').split('/') {
        match open_dir(&at, part).map_err(|error| failed(code, &error))? {
            Some(next) => at = next,
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

/// The executor's own `/proc/<pid>`, through the `self` link when the kernel offers one. The link target must be a pid,
/// so no other link is followed.
fn self_dir(proc: &OwnedFd) -> std::io::Result<Option<OwnedFd>> {
    if let Some(dir) = open_dir(proc, "self")? {
        return Ok(Some(dir));
    }
    let Some(target) = link_target(proc, "self")? else {
        return Ok(None);
    };
    let Ok(name) = std::str::from_utf8(&target) else {
        return Ok(None);
    };
    if name.bytes().all(|byte| byte.is_ascii_digit()) && !name.is_empty() {
        open_dir(proc, name)
    } else {
        Ok(None)
    }
}

/// One cgroup2 mount. Field 4 is the root of the mounted subtree and field 5 is the mount point.
#[derive(Clone)]
struct CgroupMount {
    root: String,
    point: String,
}

fn cgroup_mount(proc: &OwnedFd, path: &str) -> Result<Option<CgroupMount>, Failure> {
    let Some(dir) = self_dir(proc).map_err(|error| failed(CGROUP_FAILED, &error))? else {
        return Ok(None);
    };
    let Some(text) = text_file(&dir, "mountinfo", MOUNT_BYTES, CGROUP_FAILED)? else {
        return Ok(None);
    };
    let mounts = cgroup_mounts(&text);
    Ok(covering(&mounts, path).cloned())
}

fn cgroup_mounts(text: &str) -> Vec<CgroupMount> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        if right.split_whitespace().next() != Some(CGROUP2) {
            continue;
        }
        let mut fields = left.split_whitespace();
        let Some(root) = fields.nth(3).and_then(unescape) else {
            continue;
        };
        let Some(point) = fields.next().and_then(unescape) else {
            continue;
        };
        if root.starts_with('/')
            && point.starts_with('/')
            && !root.contains('\0')
            && !point.contains('\0')
        {
            mounts.push(CgroupMount { root, point });
        }
    }
    mounts
}

fn covering<'a>(mounts: &'a [CgroupMount], path: &str) -> Option<&'a CgroupMount> {
    mounts
        .iter()
        .filter(|mount| path == mount.point || path.starts_with(&format!("{}/", mount.point)))
        .max_by_key(|mount| mount.point.len())
}

/// The cgroup path of `path`: the mounted subtree's root plus the path under the mount point.
fn relative_cgroup(mount: &CgroupMount, path: &str) -> String {
    let Some(rest) = path.strip_prefix(&mount.point) else {
        return path.to_owned();
    };
    let base = if mount.root == "/" {
        ""
    } else {
        mount.root.trim_end_matches('/')
    };
    match (base.is_empty(), rest.is_empty()) {
        (true, true) => "/".to_owned(),
        (true, false) => rest.to_owned(),
        (false, true) => base.to_owned(),
        (false, false) => format!("{base}{rest}"),
    }
}

fn members(text: &str) -> Result<Pids, Failure> {
    let mut pids = Vec::new();
    for token in text.split_whitespace() {
        let Ok(pid) = token.parse::<u32>() else {
            return Err(Failure::new(
                CGROUP_FAILED,
                "cgroup.procs holds a value that is not a process id",
            ));
        };
        if pid == 0 || pid > PID_MAX {
            return Err(Failure::new(
                CGROUP_FAILED,
                "cgroup.procs holds a process id outside the host range",
            ));
        }
        if pids.len() == MAX_MEMBERS {
            return Ok(Pids {
                pids,
                truncated: true,
            });
        }
        pids.push(pid);
    }
    Ok(Pids {
        pids,
        truncated: false,
    })
}

/// Two reads, both naming this cgroup. A pid that exits or moves between them is not a member.
fn member(proc: &OwnedFd, pid: u32, relative: &str) -> Result<bool, Failure> {
    Ok(in_cgroup(proc, pid, relative)? && in_cgroup(proc, pid, relative)?)
}

fn in_cgroup(proc: &OwnedFd, pid: u32, relative: &str) -> Result<bool, Failure> {
    let name = pid.to_string();
    let Some(dir) = open_dir(proc, &name).map_err(|error| failed(CGROUP_FAILED, &error))? else {
        return Ok(false);
    };
    let Some(text) = process_text(&dir, "cgroup").map_err(|error| failed(CGROUP_FAILED, &error))?
    else {
        return Ok(false);
    };
    Ok(text.lines().any(|line| {
        line.splitn(3, ':')
            .nth(2)
            .is_some_and(|path| path.trim() == relative)
    }))
}

fn listeners(proc: &OwnedFd, asked: &Asked) -> Result<Option<Candidates>, Failure> {
    let Some(dir) = self_dir(proc).map_err(|error| failed(TCP_FAILED, &error))? else {
        return Ok(None);
    };
    let Some(net) = open_dir(&dir, "net").map_err(|error| failed(TCP_FAILED, &error))? else {
        return Ok(None);
    };
    let tcp = text_file(&net, "tcp", TCP_BYTES, TCP_FAILED)?;
    let tcp6 = text_file(&net, "tcp6", TCP_BYTES, TCP_FAILED)?;
    if tcp.is_none() && tcp6.is_none() {
        return Ok(None);
    }
    let mut rows = Vec::new();
    let mut truncated = false;
    for text in [tcp, tcp6].into_iter().flatten() {
        let parsed = parse_table(&text, asked);
        rows.extend(parsed.rows);
        truncated = truncated || parsed.truncated;
    }
    Ok(Some(Candidates { rows, truncated }))
}

fn parse_table(text: &str, asked: &Asked) -> Candidates {
    let mut rows = Vec::new();
    let mut truncated = false;
    for line in text.lines() {
        let Some(row) = parse_tcp_line(line) else {
            continue;
        };
        if !row.listen || !matches_asked(asked, &row.local, row.port) {
            continue;
        }
        if rows.len() == MAX_MEMBERS {
            truncated = true;
            break;
        }
        rows.push(Candidate {
            address: row.local.to_string(),
            port: row.port,
            inode: row.inode,
        });
    }
    Candidates { rows, truncated }
}

struct TcpRow {
    local: IpAddr,
    port: u16,
    listen: bool,
    inode: u64,
}

fn parse_tcp_line(line: &str) -> Option<TcpRow> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let (address, port) = fields.get(1)?.split_once(':')?;
    let local = decode_ip(address)?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let state = u8::from_str_radix(fields.get(3)?, 16).ok()?;
    let inode: u64 = fields.get(9)?.parse().ok()?;
    if port == 0 || inode == 0 {
        return None;
    }
    Some(TcpRow {
        local,
        port,
        listen: state == 0x0a,
        inode,
    })
}

fn matches_asked(asked: &Asked, local: &IpAddr, port: u16) -> bool {
    match asked {
        Asked::Port(wanted) => port == *wanted,
        Asked::Address(ip, wanted) => local == ip && port == *wanted,
    }
}

/// `/proc/net/tcp` prints each address little-endian, four bytes at a time. IPv4 is one word and IPv6 is four.
fn decode_ip(hex: &str) -> Option<IpAddr> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks(2) {
        let text = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(text, 16).ok()?);
    }
    match bytes.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::new(
            bytes[3], bytes[2], bytes[1], bytes[0],
        ))),
        16 => {
            let mut out = [0_u8; 16];
            for (index, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
                let start = index * 4;
                out[start] = word[3];
                out[start + 1] = word[2];
                out[start + 2] = word[1];
                out[start + 3] = word[0];
            }
            Some(IpAddr::V6(Ipv6Addr::from(out)))
        }
        _ => None,
    }
}

fn confirm_listeners(
    proc: &OwnedFd,
    rows: &[Candidate],
) -> Result<BTreeSet<(String, u16)>, Failure> {
    let mut wanted: BTreeSet<u64> = rows.iter().map(|row| row.inode).collect();
    let mut held: BTreeSet<u64> = BTreeSet::new();
    if wanted.is_empty() {
        return Ok(BTreeSet::new());
    }
    let pids = pid_list(proc, TCP_FAILED)?;
    let mut incomplete = false;
    for pid in &pids.pids {
        if wanted.is_empty() {
            break;
        }
        let (found, capped) = sockets(proc, *pid, &wanted)?;
        for inode in found {
            wanted.remove(&inode);
            held.insert(inode);
        }
        incomplete |= capped && !wanted.is_empty();
    }
    incomplete |= pids.truncated && !wanted.is_empty();
    if held.is_empty() && incomplete {
        return Err(Failure::new(
            TCP_FAILED,
            "the process table was not read to its end",
        ));
    }
    let mut listeners = BTreeSet::new();
    for row in rows {
        if held.contains(&row.inode) {
            listeners.insert((row.address.clone(), row.port));
        }
    }
    Ok(listeners)
}

/// The inodes this process still holds, and whether it has more descriptors than the walk reads. A descriptor that
/// vanishes between the two reads is not held. The link text is the only thing read.
fn sockets(proc: &OwnedFd, pid: u32, wanted: &BTreeSet<u64>) -> Result<(Vec<u64>, bool), Failure> {
    let name = pid.to_string();
    let Some(dir) = open_dir(proc, &name).map_err(|error| failed(TCP_FAILED, &error))? else {
        return Ok((Vec::new(), false));
    };
    socket_fds(&dir, wanted)
}

fn socket_fds(process: &OwnedFd, wanted: &BTreeSet<u64>) -> Result<(Vec<u64>, bool), Failure> {
    if wanted.is_empty() {
        return Ok((Vec::new(), false));
    }
    let Some(fds) = open_dir(process, "fd").map_err(|error| failed(TCP_FAILED, &error))? else {
        return Ok((Vec::new(), false));
    };
    let (names, capped) = fd_names(&fds)?;
    let mut found = Vec::new();
    for fd in names {
        let fd = fd.to_str().map_err(|_| {
            failed(
                TCP_FAILED,
                &std::io::Error::other("a descriptor name is not UTF-8"),
            )
        })?;
        let Some(target) = link_target(&fds, fd).map_err(|error| failed(TCP_FAILED, &error))?
        else {
            continue;
        };
        let Some(inode) = socket_inode(&target) else {
            continue;
        };
        if !wanted.contains(&inode) {
            continue;
        }
        let Some(again) = link_target(&fds, fd).map_err(|error| failed(TCP_FAILED, &error))? else {
            continue;
        };
        if socket_inode(&again) == Some(inode) {
            found.push(inode);
        }
    }
    Ok((found, capped))
}

fn fd_names(dir: &OwnedFd) -> Result<(Vec<CString>, bool), Failure> {
    let mut names = Vec::new();
    let mut capped = false;
    let mut entries = Dir::read_from(dir).map_err(|error| failed(TCP_FAILED, &error))?;
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|error| failed(TCP_FAILED, &error))?;
        let name = entry.file_name();
        let bytes = name.to_bytes();
        if !bytes.iter().all(u8::is_ascii_digit) || bytes.is_empty() {
            continue;
        }
        if names.len() == MAX_FDS {
            capped = true;
            break;
        }
        names.push(name.to_owned());
    }
    Ok((names, capped))
}

fn socket_inode(target: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(target).ok()?;
    let inner = text.strip_prefix("socket:[")?.strip_suffix(']')?;
    let inode: u64 = inner.parse().ok()?;
    (inode > 0).then_some(inode)
}

fn holds_tty(proc: &OwnedFd, pid: u32, sought: &Sought) -> Result<bool, Failure> {
    Ok(tty_matches(proc, pid, sought)? && tty_matches(proc, pid, sought)?)
}

fn tty_matches(proc: &OwnedFd, pid: u32, sought: &Sought) -> Result<bool, Failure> {
    let name = pid.to_string();
    let Some(dir) = open_dir(proc, &name).map_err(|error| failed(TTY_FAILED, &error))? else {
        return Ok(false);
    };
    let Some((session, tty)) = read_stat(&dir)? else {
        return Ok(false);
    };
    Ok(match sought {
        Sought::Session(wanted) => session == *wanted,
        Sought::Tty(wanted) => tty_name(tty).is_some_and(|name| name == *wanted),
    })
}

/// The session and terminal in `stat`, or `None` when the process has gone. `comm` may be any bytes. An oversized or
/// unreadable file is a read failure, not a disappearance.
fn read_stat(dir: &OwnedFd) -> Result<Option<(u32, u32)>, Failure> {
    match read_body(dir, "stat", PROCESS_BYTES).map_err(|error| failed(TTY_FAILED, &error))? {
        Body::Missing => Ok(None),
        Body::TooBig => Err(Failure::new(
            TTY_FAILED,
            "stat is larger than the read bound",
        )),
        Body::Bytes(bytes) => stat_fields(&bytes)
            .map(Some)
            .ok_or_else(|| Failure::new(TTY_FAILED, "stat does not hold a session and a terminal")),
    }
}

/// `pid (comm) state ppid pgrp session tty_nr`. `comm` is arbitrary bytes inside parentheses, so the session and
/// terminal are the fourth and fifth fields of the byte tail after the last `)`.
fn stat_fields(bytes: &[u8]) -> Option<(u32, u32)> {
    let end = bytes.iter().rposition(|byte| *byte == b')')?;
    let tail = std::str::from_utf8(&bytes[end + 1..]).ok()?;
    let mut fields = tail.split_whitespace();
    let session = fields.nth(3)?.parse().ok()?;
    let tty = fields.next()?.parse().ok()?;
    Some((session, tty))
}

/// The name `ps` prints for a controlling terminal, from the `stat` device number. `0` is no terminal.
fn tty_name(encoded: u32) -> Option<String> {
    if encoded == 0 {
        return None;
    }
    let major = (encoded & 0xfff00) >> 8;
    let minor = (encoded & 0xff) | ((encoded >> 12) & 0xfff00);
    match major {
        136 => Some(format!("pts/{minor}")),
        4 if minor <= 63 => Some(format!("tty{minor}")),
        4 if (64..256).contains(&minor) => {
            let index = minor - 64;
            Some(format!("ttyS{index}"))
        }
        5 if minor == 0 => Some("tty".to_owned()),
        5 if minor == 1 => Some("console".to_owned()),
        _ => None,
    }
}

fn pid_list(proc: &OwnedFd, code: &'static str) -> Result<Pids, Failure> {
    let mut pids = Vec::new();
    let mut entries = Dir::read_from(proc).map_err(|error| failed(code, &error))?;
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|error| failed(code, &error))?;
        let name = entry.file_name();
        let bytes = name.to_bytes();
        if !bytes.iter().all(u8::is_ascii_digit) || bytes.is_empty() {
            continue;
        }
        let stat = match rustix::fs::statat(proc, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(failed(code, &error)),
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            continue;
        };
        let Ok(pid) = text.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid > PID_MAX {
            continue;
        }
        if pids.len() == MAX_PROCESSES {
            return Ok(Pids {
                pids,
                truncated: true,
            });
        }
        pids.push(pid);
    }
    Ok(Pids {
        pids,
        truncated: false,
    })
}

fn text_file(
    dir: &OwnedFd,
    name: &str,
    bound: usize,
    code: &'static str,
) -> Result<Option<String>, Failure> {
    match read_body(dir, name, bound).map_err(|error| failed(code, &error))? {
        Body::Missing => Ok(None),
        Body::TooBig => Err(Failure::new(
            code,
            format!("{name} is larger than the read bound"),
        )),
        Body::Bytes(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| Failure::new(code, format!("{name} is not UTF-8"))),
    }
}

/// A process file that is missing, too large or not UTF-8 does not confirm the process. It is not treated as a match.
/// `stat` does not use this: its `comm` is not required to be UTF-8, and an oversized `stat` fails the read.
fn process_text(dir: &OwnedFd, name: &str) -> std::io::Result<Option<String>> {
    match read_body(dir, name, PROCESS_BYTES)? {
        Body::Bytes(bytes) => Ok(String::from_utf8(bytes).ok()),
        Body::Missing | Body::TooBig => Ok(None),
    }
}

fn read_body(dir: &OwnedFd, name: &str, bound: usize) -> std::io::Result<Body> {
    let file = match rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => file,
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => return Ok(Body::Missing),
        Err(error) => return Err(error.into()),
    };
    let stat = rustix::fs::fstat(&file)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Ok(Body::Missing);
    }
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 8192];
    loop {
        let read = rustix::io::read(&file, &mut tmp)?;
        if read == 0 {
            return Ok(Body::Bytes(buf));
        }
        if buf.len().saturating_add(read) > bound {
            return Ok(Body::TooBig);
        }
        buf.extend_from_slice(&tmp[..read]);
    }
}

fn link_target(dir: &OwnedFd, name: &str) -> std::io::Result<Option<Vec<u8>>> {
    for size in [256_usize, 4096] {
        match rustix::fs::readlinkat(dir, name, vec![0_u8; size]) {
            Ok(target) => return Ok(Some(target.into_bytes())),
            Err(Errno::RANGE) if size == 256 => (),
            Err(Errno::NOENT | Errno::INVAL | Errno::LOOP | Errno::RANGE) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

/// Mountinfo escapes a space as `\040` and a backslash as `\134`.
fn unescape(value: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(char) = chars.next() {
        if char != '\\' {
            out.push(char);
            continue;
        }
        let octal: String = chars.by_ref().take(3).collect();
        let byte = u8::from_str_radix(&octal, 8).ok()?;
        out.push(char::from(byte));
    }
    Some(out)
}

fn failed(code: &'static str, error: &impl ToString) -> Failure {
    Failure::new(code, error.to_string())
}

#[cfg(test)]
#[path = "busy_tests.rs"]
mod busy_tests;


#[cfg(test)]
mod send_queue_tests {
    use super::queued_response;

    #[test]
    fn closing_sockets_still_count_and_an_unreadable_row_cannot_drain() {
        assert_eq!(queued_response("LISTEN 0 128 0.0.0.0:8080 0.0.0.0:*\nTIME-WAIT 0 100 [::1]:8080 [::1]:45412\n", 8080), Some(false));
        assert_eq!(queued_response("ESTAB 4 0 127.0.0.1:8080 127.0.0.1:23020\nFIN-WAIT-1 0 17 127.0.0.1:8080 127.0.0.1:23021\n", 8080), Some(true));
        assert_eq!(queued_response("ESTAB 0 ? 127.0.0.1:8080 127.0.0.1:23020\n", 8080), None);
        assert_eq!(queued_response("ESTAB 0 0 127.0.0.1:8081 127.0.0.1:23020\n", 8080), None);
    }
}
