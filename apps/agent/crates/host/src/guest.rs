//! A verified local container, reached through its init's root on this host: what `file.read` `filesystem` and `seal_to`,
//! `hostname.ensure`, `file.line.ensure` and `json.ensure` with `at` act inside. `dotenv.ensure` with `at` uses the same root
//! for its type check, the read of that inode, the owner of that open file and its rename. No `incus file` call reads
//! or writes through these walks, so no
//! probe is ever separate from the act: every path walks from one descriptor of the container's root with `openat2`, and the
//! entry itself is opened, read or renamed through the descriptor of its verified parent.
//!
//! [`At::guest`] establishes the container before any action:
//! - `incus query /1.0/instances/<name>` reads `type: container`, and its `location` is this host's own Incus server name
//!   (`/1.0`'s `environment.server_name`), unless that server is not clustered;
//! - its state reads `Running` with an init pid above 1;
//! - `/proc/<pid>`, opened once, names the instance's payload cgroup in its `cgroup` (`lxc.payload.<name>`, or
//!   `lxc.payload.<project>_<name>` outside the `default` project, as the first component of the cgroup v2 path), and its
//!   `mnt` and `uts` namespaces differ from the executor's own;
//! - its `root`, opened through that same `/proc/<pid>` descriptor, is the root every walk starts from.
//!
//! [`At::still`] reads the pid again at the end, and a pid that changed, or a process that ended, fails.

use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags};
use rustix::io::Errno;
use serde_json::Value;

use crate::at::At;
use crate::System;

/// How every path inside the container resolves: beneath its root, through no link at all and on the root's own mount.
pub(crate) const WALK: ResolveFlags = ResolveFlags::BENEATH.union(ResolveFlags::NO_SYMLINKS).union(ResolveFlags::NO_XDEV);

/// How a final name is opened: beneath the root and on its mount, with `O_NOFOLLOW`, so a link at the name is the link itself.
const LEAF: ResolveFlags = ResolveFlags::BENEATH.union(ResolveFlags::NO_XDEV);

/// The most of `/proc/<pid>/cgroup` that is read.
const CGROUP_BOUND: usize = 4096;

/// The most of `/proc/<pid>/uid_map` or `gid_map` that is read.
const ID_MAP_BOUND: usize = 64 * 1024;

/// The most bytes an edit reads from one regular file in the container. A larger file fails before a write, and a device is
/// never opened for reading.
pub(crate) const EDIT_BOUND: usize = 1024 * 1024;

/// The time limit of one `incus query`.
const QUERY_SECONDS: u64 = 10;

/// A local container whose init has been verified, with the descriptors of its `/proc` folder and of its root.
pub(crate) struct Guest {
    pub(crate) pid: u32,
    pub(crate) process: OwnedFd,
    root: OwnedFd,
    /// The init's UTS namespace, opened through `process` at the verification and never again by its pid.
    uts: OwnedFd,
}

/// A plain file inside the container, read whole: its bytes, and the owner and permission bits `fstat` reports in the
/// executor's user namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plain {
    pub(crate) bytes: Vec<u8>,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

/// A regular file in the container, with the inode and access list a later replace must still find. `uid` and `gid` are
/// what `fstat` reports in the executor's user namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestFile {
    pub(crate) bytes: Vec<u8>,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) links: u64,
    /// Its `system.posix_acl_access` attribute, `None` when it has only its mode bits.
    pub(crate) acl: Option<Vec<u8>>,
}

/// What [`Guest::place`] found at a path.
#[derive(Debug)]
pub(crate) enum Entry {
    Absent,
    File(GuestFile),
    /// Anything but a regular file, by its name: a link, a folder, a device, a FIFO or a socket.
    Other(&'static str),
}

/// The parent of a path and what its final name is, when the parent could be opened.
pub(crate) struct Place {
    pub(crate) folder: OwnedFd,
    pub(crate) leaf: String,
    pub(crate) entry: Entry,
}

/// Whether [`replace_entry`] renamed the staged file over the live name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Swap {
    /// Renamed in place, holding this `system.posix_acl_access` attribute.
    Replaced(Option<Vec<u8>>),
    /// The live entry was no longer the revision named by `before`.
    Conflict,
}

/// What a bounded read of an entry found.
#[derive(Debug)]
pub(crate) enum Found {
    Absent,
    Plain(Plain),
    /// Anything but a plain file: a link, a folder, a device, a FIFO or a socket, by its name.
    Other(&'static str),
}

/// The name of an entry's type.
pub(crate) fn kind_name(kind: FileType) -> &'static str {
    match kind {
        FileType::RegularFile => "file",
        FileType::Directory => "directory",
        FileType::Symlink => "symlink",
        FileType::Fifo => "fifo",
        FileType::Socket => "socket",
        FileType::CharacterDevice => "char_device",
        FileType::BlockDevice => "block_device",
        FileType::Unknown => "unknown",
    }
}

/// `path` as `openat2(RESOLVE_BENEATH)` takes it: relative to the root, `.` for the root itself.
fn relative(path: &str) -> &str {
    match path.trim_start_matches('/') {
        "" => ".",
        rest => rest,
    }
}

/// The parent folder and the final name of an absolute path; `None` for `/`.
pub(crate) fn split(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once('/').filter(|(_, leaf)| !leaf.is_empty()).map(|(parent, leaf)| (if parent.is_empty() { "/" } else { parent }, leaf))
}

/// A name of its own for a new entry in a folder: `.<leaf>.<executor pid>-<nanoseconds>`. Created exclusively, so a name that
/// is there fails rather than being reused.
pub(crate) fn temporary(leaf: &str) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
    format!(".{leaf}.{}-{nanos}", std::process::id())
}

impl At {
    /// The container, verified as [the module](self) describes, before any action; else why not.
    pub(crate) fn guest(&self, system: &impl System) -> Result<Guest, String> {
        self.guest_with(system, |argv| At::query_local(system, Duration::from_secs(QUERY_SECONDS), argv))
    }

    pub(crate) fn guest_with(&self, system: &impl System, query: impl Fn(&[String]) -> Result<String, String>) -> Result<Guest, String> {
        let name = self.name();
        let info: Value = serde_json::from_str(&query(&self.info())?)
            .map_err(|error| format!("{name}: {error}"))?;
        if !self.matches_identity(&info) {
            return Err(format!("{name}: the admitted guest changed"));
        }
        match info.get("type").and_then(Value::as_str) {
            Some("container") => {}
            other => return Err(format!("{name} is not a container: {}", other.unwrap_or("no type"))),
        }
        let server: Value = serde_json::from_str(&query(&Self::server())?).map_err(|error| format!("the server: {error}"))?;
        let environment = server.get("environment");
        let clustered = environment.and_then(|environment| environment.get("server_clustered")).and_then(Value::as_bool).ok_or("the server does not say whether it is clustered")?;
        if clustered {
            let own = environment.and_then(|environment| environment.get("server_name")).and_then(Value::as_str).filter(|own| !own.is_empty()).ok_or("the server has no name")?;
            if info.get("location").and_then(Value::as_str) != Some(own) {
                return Err(format!("{name} is not on this server"));
            }
        }
        let pid = self.pid(&query)?;
        let process = rustix::fs::open(system.path(&format!("/proc/{pid}")), OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("/proc/{pid}: {error}"))?;
        let cgroup = self.payload();
        if !payload_cgroup(&bounded_read(&process, "cgroup", CGROUP_BOUND)?, &cgroup) {
            return Err(format!("{name}'s init is not in {cgroup}"));
        }
        for kind in ["mnt", "uts"] {
            let theirs = rustix::fs::statat(&process, format!("ns/{kind}"), AtFlags::empty()).map_err(|error| format!("ns/{kind}: {error}"))?;
            let ours = rustix::fs::stat(system.path(&format!("/proc/self/ns/{kind}"))).map_err(|error| format!("ns/{kind}: {error}"))?;
            if (theirs.st_dev, theirs.st_ino) == (ours.st_dev, ours.st_ino) {
                return Err(format!("{name} shares the executor's {kind} namespace"));
            }
        }
        let root = rustix::fs::openat(&process, "root", OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("the root: {error}"))?;
        let uts = rustix::fs::openat(&process, "ns/uts", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("ns/uts: {error}"))?;
        foreign_uts(&uts, &system.path("/proc/self/ns/uts")).map_err(|error| format!("{name}: {error}"))?;
        Ok(Guest { pid, process, root, uts })
    }

    /// That the container's init is still the verified one: its pid reads again unchanged, and through the pinned `/proc`
    /// folder the process still answers and is still in the instance's payload cgroup. A process that ended answers nothing
    /// there, even when its pid number now names another one.
    pub(crate) fn still(&self, system: &impl System, guest: &Guest) -> Result<(), String> {
        self.still_with(guest, |argv| At::query_local(system, Duration::from_secs(QUERY_SECONDS), argv))
    }

    pub(crate) fn still_with(&self, guest: &Guest, query: impl Fn(&[String]) -> Result<String, String>) -> Result<(), String> {
        let changed = || "the instance's init changed during the call".to_owned();
        if self.pid(&query)? != guest.pid {
            return Err(changed());
        }
        match bounded_read(&guest.process, "cgroup", CGROUP_BOUND) {
            Ok(cgroup) if payload_cgroup(&cgroup, &self.payload()) => Ok(()),
            _ => Err(changed()),
        }
    }

    /// The init's pid from the instance's state, which must read `Running`.
    fn pid(&self, query: &impl Fn(&[String]) -> Result<String, String>) -> Result<u32, String> {
        let answer = query(&self.state())?;
        self.running(&answer)?;
        let state: Value = serde_json::from_str(&answer).map_err(|error| error.to_string())?;
        state.get("pid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 1).ok_or_else(|| "the state holds no init pid".to_owned())
    }
}

/// Whether a `/proc/<pid>/cgroup` names `payload` as the first component of its cgroup v2 path.
pub(crate) fn payload_cgroup(text: &[u8], payload: &str) -> bool {
    let text = String::from_utf8_lossy(text);
    text.lines().filter_map(|line| line.strip_prefix("0::/")).any(|path| path.split('/').next() == Some(payload))
}

/// Up to `bound` bytes of `name` in `folder`; more fails.
fn bounded_read(folder: &OwnedFd, name: &str, bound: usize) -> Result<Vec<u8>, String> {
    let file = rustix::fs::openat(folder, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("{name}: {error}"))?;
    read_up_to(&file, bound).map_err(|error| format!("{name}: {error}"))?.ok_or_else(|| format!("{name} is larger than {bound} bytes"))
}

/// Every byte of `file`, or `None` past `bound`: at most `bound` and one bytes are read.
fn read_up_to(file: &OwnedFd, bound: usize) -> Result<Option<Vec<u8>>, Errno> {
    let mut bytes = vec![0; bound + 1];
    let mut at = 0;
    loop {
        let read = rustix::io::read(file, &mut bytes[at..])?;
        if read == 0 {
            bytes.truncate(at);
            return Ok(Some(bytes));
        }
        at += read;
        if at > bound {
            return Ok(None);
        }
    }
}

/// `Ok` unless the UTS namespace `namespace` is the executor's own, the one at `own` (`/proc/self/ns/uts`): the same device
/// and inode, or either that cannot be read.
pub(crate) fn foreign_uts(namespace: &impl AsFd, own: &std::path::Path) -> Result<(), String> {
    let theirs = rustix::fs::fstat(namespace).map_err(|error| format!("ns/uts: {error}"))?;
    let ours = rustix::fs::stat(own).map_err(|error| format!("{}: {error}", own.display()))?;
    if (theirs.st_dev, theirs.st_ino) == (ours.st_dev, ours.st_ino) {
        return Err("the UTS namespace is the executor's own".to_owned());
    }
    Ok(())
}

impl Guest {
    /// Pin the current network namespace through the already verified init.
    pub(crate) fn network(&self, system: &impl System) -> Result<OwnedFd, String> {
        let namespace = rustix::fs::openat(
            &self.process,
            "ns/net",
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| error.to_string())?;
        let theirs = rustix::fs::fstat(&namespace).map_err(|error| error.to_string())?;
        let ours = rustix::fs::stat(system.path("/proc/self/ns/net")).map_err(|error| error.to_string())?;
        if (theirs.st_dev, theirs.st_ino) == (ours.st_dev, ours.st_ino) {
            return Err("the network namespace is the executor's own".to_owned());
        }
        Ok(namespace)
    }

    /// The init's UTS namespace, pinned at the verification ([`At::guest`]).
    pub(crate) fn uts(&self) -> std::os::fd::BorrowedFd<'_> {
        self.uts.as_fd()
    }

    /// The init PID, its kernel start time and its UTS namespace during this host boot.
    pub(crate) fn identity(&self) -> Result<(u32, u64, u64), String> {
        let stat = bounded_read(&self.process, "stat", 4096)?;
        // The parenthesized process name may contain spaces and closing parentheses. Field 22 is the start time.
        let started = stat.rsplit(|byte| *byte == b')').next()
            .and_then(|fields| std::str::from_utf8(fields).ok())
            .and_then(|fields| fields.split_ascii_whitespace().nth(19))
            .and_then(|field| field.parse::<u64>().ok()).ok_or("the init stat holds no start time")?;
        let uts = rustix::fs::fstat(&self.uts).map_err(|error| error.to_string())?;
        Ok((self.pid, started, uts.st_ino))
    }

    /// Translates the order's numeric guest owner to host ids through the init's `/proc/<pid>/uid_map` and `gid_map`.
    pub(crate) fn host_ids(&self, ids: crate::Ids) -> Result<crate::Ids, String> {
        let uid_map = bounded_read(&self.process, "uid_map", ID_MAP_BOUND)?;
        let gid_map = bounded_read(&self.process, "gid_map", ID_MAP_BOUND)?;
        let uid = map_id(&uid_map, ids.uid, "uid_map")?;
        let gid = map_id(&gid_map, ids.gid, "gid_map")?;
        Ok(crate::Ids { uid, gid, mode: ids.mode })
    }

    /// Translates host ids from an open file back to ids inside the instance, through the init's `/proc/<pid>/uid_map` and
    /// `gid_map`.
    pub(crate) fn guest_ids(&self, uid: u32, gid: u32) -> Result<(u32, u32), String> {
        let uid_map = bounded_read(&self.process, "uid_map", ID_MAP_BOUND)?;
        let gid_map = bounded_read(&self.process, "gid_map", ID_MAP_BOUND)?;
        Ok((unmap_id(&uid_map, uid, "uid_map")?, unmap_id(&gid_map, gid, "gid_map")?))
    }

    /// As [`Guest::guest_ids`], except that a host id with no mapping reads as the kernel's default overflow id, 65534, the
    /// way `stat` inside the instance shows it, such as for a device that the runtime bind-mounts from the Node.
    pub(crate) fn seen_ids(&self, uid: u32, gid: u32) -> Result<(u32, u32), String> {
        const OVERFLOW_ID: u32 = 65534;
        let seen = |text: &[u8], id: u32, name: &str| match unmap_id(text, id, name) {
            Err(error) if error.ends_with(" is not mapped") => Ok(OVERFLOW_ID),
            other => other,
        };
        let uid_map = bounded_read(&self.process, "uid_map", ID_MAP_BOUND)?;
        let gid_map = bounded_read(&self.process, "gid_map", ID_MAP_BOUND)?;
        Ok((seen(&uid_map, uid, "uid_map")?, seen(&gid_map, gid, "gid_map")?))
    }

    /// The folder at `path`, opened for reading from the root with [`WALK`]: no link anywhere on the way, the folder itself
    /// included, and no mount crossed. `None` when a component is missing.
    pub(crate) fn folder(&self, path: &str) -> Result<Option<OwnedFd>, String> {
        match rustix::fs::openat2(&self.root, relative(path), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), WALK) {
            Ok(folder) => Ok(Some(folder)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP) => Err(format!("{path}: a link is on the way")),
            Err(Errno::XDEV) => Err(format!("{path}: another mount is on the way")),
            Err(error) => Err(format!("{path}: {error}")),
        }
    }

    /// The guest's root folder, for read-only walks beneath it.
    pub(crate) fn root(&self) -> &OwnedFd {
        &self.root
    }

    /// The folder at `path`, reached from the root with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`: no link on the way and
    /// never above the root, but crossing mounts, so a folder on the guest's own `/tmp` mount is reached too. `None` when missing.
    pub(crate) fn folder_across_mounts(&self, path: &str) -> Result<Option<OwnedFd>, String> {
        match rustix::fs::openat2(&self.root, relative(path), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS) {
            Ok(folder) => Ok(Some(folder)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP) => Err(format!("{path}: a link is on the way")),
            Err(error) => Err(format!("{path}: {error}")),
        }
    }

    /// The entry at `path` itself, opened `O_PATH | O_NOFOLLOW` from the root with `openat2(RESOLVE_BENEATH |
    /// RESOLVE_NO_SYMLINKS)`: no link on the way, a final link opened as itself, and mounts crossed, so the file system that
    /// holds the entry is the one it is on. `None` when it is missing.
    pub(crate) fn entry_across_mounts(&self, path: &str) -> Result<Option<OwnedFd>, String> {
        match rustix::fs::openat2(&self.root, relative(path), OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS) {
            Ok(entry) => Ok(Some(entry)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP) => Err(format!("{path}: a link is on the way")),
            Err(error) => Err(format!("{path}: {error}")),
        }
    }

    /// The parent of `path` and what its final name is, read up to `bound` bytes. `None` when a parent component is missing.
    /// A link on the way to the parent fails; a link at the final name is reported as a link.
    pub(crate) fn place(&self, system: &impl System, path: &str, bound: usize) -> Result<Option<Place>, String> {
        let Some((parent, leaf)) = split(path) else {
            return Err(format!("{path} has no name"));
        };
        let Some(folder) = self.folder(parent)? else {
            return Ok(None);
        };
        let entry = read_entry(system, &folder, leaf, bound)?;
        Ok(Some(Place { folder, leaf: leaf.to_owned(), entry }))
    }
}

/// Maps one guest id to its host id through a `/proc/<pid>/{uid,gid}_map` table. Each non-empty line holds
/// `inside outside length`.
pub(crate) fn map_id(text: &[u8], id: u32, name: &str) -> Result<u32, String> {
    let text = std::str::from_utf8(text).map_err(|_| format!("{name}: not UTF-8"))?;
    let mut mapped = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let (Some(second), Some(third), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("{name}: malformed map line"));
        };
        let inside: u32 = first.parse().map_err(|_| format!("{name}: malformed map line"))?;
        let outside: u32 = second.parse().map_err(|_| format!("{name}: malformed map line"))?;
        let length: u32 = third.parse().map_err(|_| format!("{name}: malformed map line"))?;
        if mapped.is_none() {
            if let Some(offset) = id.checked_sub(inside).filter(|offset| *offset < length) {
                let host = outside
                    .checked_add(offset)
                    .filter(|host| *host != u32::MAX)
                    .ok_or_else(|| format!("{name}: mapped id overflows"))?;
                mapped = Some(host);
            }
        }
    }
    mapped.ok_or_else(|| format!("{name}: guest id {id} is not mapped"))
}

/// Maps one host id back to its guest id through a `/proc/<pid>/{uid,gid}_map` table. Each non-empty line holds
/// `inside outside length`. The first range that contains the host id wins, and a later malformed line still fails.
/// [`map_id`] never produces `u32::MAX`, so that host id is not mapped.
pub(crate) fn unmap_id(text: &[u8], id: u32, name: &str) -> Result<u32, String> {
    if id == u32::MAX {
        return Err(format!("{name}: host id {id} is not mapped"));
    }
    let text = std::str::from_utf8(text).map_err(|_| format!("{name}: not UTF-8"))?;
    let mut mapped = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let (Some(second), Some(third), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("{name}: malformed map line"));
        };
        let inside: u32 = first.parse().map_err(|_| format!("{name}: malformed map line"))?;
        let outside: u32 = second.parse().map_err(|_| format!("{name}: malformed map line"))?;
        let length: u32 = third.parse().map_err(|_| format!("{name}: malformed map line"))?;
        if mapped.is_none() {
            if let Some(offset) = id.checked_sub(outside).filter(|offset| *offset < length) {
                let guest = inside.checked_add(offset).filter(|guest| *guest != u32::MAX).ok_or_else(|| format!("{name}: mapped id overflows"))?;
                mapped = Some(guest);
            }
        }
    }
    mapped.ok_or_else(|| format!("{name}: host id {id} is not mapped"))
}

fn is_unsupported(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Unsupported || error.raw_os_error() == Some(Errno::OPNOTSUPP.raw_os_error())
}

fn read_access_acl(system: &impl System, fd: BorrowedFd<'_>) -> Result<Option<Vec<u8>>, String> {
    match system.xattr(fd, crate::acl::ACCESS) {
        Ok(acl) => Ok(acl),
        Err(error) if is_unsupported(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn write_access_acl(system: &impl System, fd: BorrowedFd<'_>, acl: Option<&[u8]>) -> Result<(), String> {
    match system.set_xattr(fd, crate::acl::ACCESS, acl) {
        Ok(()) => Ok(()),
        Err(error) if acl.is_none() && is_unsupported(&error) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// A regular file opened from the inode [`open_regular`] checked. The descriptor stays open on that inode, so a later read
/// through it is the file the type check covered, even when the name has since been replaced.
#[derive(Debug)]
pub(crate) struct Opened {
    /// The inode, opened for reading and not for a path lookup.
    pub(crate) file: OwnedFd,
    /// Every byte of the file, fewer than the bound.
    pub(crate) bytes: Vec<u8>,
    /// `st_dev` of the inode.
    pub(crate) dev: u64,
    /// `st_ino` of the inode.
    pub(crate) ino: u64,
    /// The uid this host sees.
    pub(crate) uid: u32,
    /// The gid this host sees.
    pub(crate) gid: u32,
    /// The permission bits.
    pub(crate) mode: u32,
}

/// The regular file `leaf` in `folder`, of fewer than `bound` bytes, opened and read. `Ok(None)` when the name is absent.
/// The entry opens `O_PATH | O_NOFOLLOW` with [`WALK`], as [`read_plain`] does, so a link is never followed and an entry on
/// another mount fails. `fstat` decides: a folder, link, device, FIFO or socket fails before anything is opened for reading,
/// and so does a regular file of `bound` bytes or more. Only then is that same inode opened through `/proc/self/fd/<n>`,
/// checked again, and read. The returned descriptor is that read, and it is left open.
///
/// # Errors
///
/// The entry cannot be opened, it is not a regular file, it is at least `bound` bytes, or it changes during the read.
pub(crate) fn open_regular(folder: &OwnedFd, leaf: &str, bound: u64) -> Result<Option<Opened>, String> {
    open_regular_with_flags(folder, leaf, bound, OFlags::empty())
}

pub(crate) fn open_regular_with_flags(folder: &OwnedFd, leaf: &str, bound: u64, read_flags: OFlags) -> Result<Option<Opened>, String> {
    let entry = match rustix::fs::openat2(folder, leaf, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), WALK) {
        Ok(entry) => entry,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::XDEV) => return Err(format!("{leaf}: another mount is there")),
        Err(error) => return Err(format!("{leaf}: {error}")),
    };
    let stat = rustix::fs::fstat(&entry).map_err(|error| format!("{leaf}: {error}"))?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind != FileType::RegularFile {
        return Err(format!("{leaf} is a {}, not a plain file", kind_name(kind)));
    }
    // A size that does not fit `st_size` is larger than any file this host can name.
    if i64::try_from(bound).is_ok_and(|limit| stat.st_size >= limit) {
        return Err(format!("{leaf} is larger than the read bound"));
    }
    // The descriptor's own magic link names exactly the inode just looked at, so it is followed, once.
    let file = rustix::fs::open(
        format!("/proc/self/fd/{}", entry.as_raw_fd()),
        OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC | read_flags,
        Mode::empty(),
    )
    .map_err(|error| format!("{leaf}: {error}"))?;
    let again = rustix::fs::fstat(&file).map_err(|error| format!("{leaf}: {error}"))?;
    if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) || FileType::from_raw_mode(again.st_mode) != FileType::RegularFile {
        return Err(format!("{leaf} changed during the read"));
    }
    let limit = usize::try_from(bound.saturating_sub(1)).unwrap_or(usize::MAX);
    let bytes = read_up_to(&file, limit).map_err(|error| format!("{leaf}: {error}"))?.ok_or_else(|| format!("{leaf} is larger than the read bound"))?;
    Ok(Some(Opened { file, bytes, dev: again.st_dev, ino: again.st_ino, uid: again.st_uid, gid: again.st_gid, mode: again.st_mode & 0o7777 }))
}

/// The plain file `leaf` in `folder`, read whole up to `bound` bytes. The entry opens `O_PATH | O_NOFOLLOW` with [`WALK`], as
/// the parent's walk does, so nothing is read, a link is never followed and an entry on another mount, a file bind-mounted
/// at the leaf included, fails; only when `fstat` reports a regular file is that same inode opened for reading, through
/// the executor's own `/proc/self/fd/<n>`, and checked again. A device, FIFO, socket, folder or link is never opened for
/// reading. A file larger than `bound` fails.
pub(crate) fn read_plain(folder: &OwnedFd, leaf: &str, bound: usize) -> Result<Found, String> {
    let entry = match rustix::fs::openat2(folder, leaf, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), WALK) {
        Ok(entry) => entry,
        Err(Errno::NOENT) => return Ok(Found::Absent),
        Err(Errno::XDEV) => return Err(format!("{leaf}: another mount is there")),
        Err(error) => return Err(format!("{leaf}: {error}")),
    };
    let stat = rustix::fs::fstat(&entry).map_err(|error| format!("{leaf}: {error}"))?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind != FileType::RegularFile {
        return Ok(Found::Other(kind_name(kind)));
    }
    // The descriptor's own magic link names exactly the inode just looked at, so it is followed, once.
    let file = rustix::fs::open(format!("/proc/self/fd/{}", entry.as_raw_fd()), OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())
        .map_err(|error| format!("{leaf}: {error}"))?;
    let again = rustix::fs::fstat(&file).map_err(|error| format!("{leaf}: {error}"))?;
    if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) || FileType::from_raw_mode(again.st_mode) != FileType::RegularFile {
        return Err(format!("{leaf} changed during the read"));
    }
    let bytes = read_up_to(&file, bound).map_err(|error| format!("{leaf}: {error}"))?.ok_or_else(|| format!("{leaf} is larger than the read bound"))?;
    Ok(Found::Plain(Plain { bytes, uid: again.st_uid, gid: again.st_gid, mode: again.st_mode & 0o7777 }))
}

/// The entry `leaf` in `folder`. Its type comes from `fstat` before any byte is copied. A regular file larger than `bound`
/// fails before the read. A link, folder, device, FIFO or socket is never opened for reading.
pub(crate) fn read_entry(system: &impl System, folder: &OwnedFd, leaf: &str, bound: usize) -> Result<Entry, String> {
    let entry = match rustix::fs::openat2(folder, leaf, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), LEAF) {
        Ok(entry) => entry,
        Err(Errno::NOENT) => return Ok(Entry::Absent),
        Err(Errno::XDEV) => return Err(format!("{leaf}: another mount is there")),
        Err(error) => return Err(format!("{leaf}: {error}")),
    };
    let stat = rustix::fs::fstat(&entry).map_err(|error| format!("{leaf}: {error}"))?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind != FileType::RegularFile {
        return Ok(Entry::Other(kind_name(kind)));
    }
    let limit = i64::try_from(bound).map_err(|_| format!("{leaf}: the read bound does not fit"))?;
    if stat.st_size > limit {
        return Err(format!("{leaf} is larger than the read bound"));
    }
    // The descriptor's own magic link names exactly the inode just looked at, so it is followed, once, and never blocks on a device.
    let file = rustix::fs::open(format!("/proc/self/fd/{}", entry.as_raw_fd()), OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())
        .map_err(|error| format!("{leaf}: {error}"))?;
    let again = rustix::fs::fstat(&file).map_err(|error| format!("{leaf}: {error}"))?;
    if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) || FileType::from_raw_mode(again.st_mode) != FileType::RegularFile {
        return Err(format!("{leaf} changed during the read"));
    }
    let bytes = read_up_to(&file, bound).map_err(|error| format!("{leaf}: {error}"))?.ok_or_else(|| format!("{leaf} is larger than the read bound"))?;
    let acl = read_access_acl(system, file.as_fd()).map_err(|error| format!("{leaf}: {error}"))?;
    Ok(Entry::File(GuestFile {
        bytes,
        uid: again.st_uid,
        gid: again.st_gid,
        mode: again.st_mode & 0o7777,
        dev: again.st_dev,
        ino: again.st_ino,
        links: again.st_nlink,
        acl,
    }))
}

/// Stages `bytes` beside `leaf` (preserving `before`'s `system.posix_acl_access` attribute and stripping any inherited
/// default ACL when `before` had none) and publishes that name only when the live entry is still `before` (`None` when
/// the name was absent). A second hard link of `before` refuses before the stage. A mismatch removes the staged name and
/// answers [`Swap::Conflict`].
///
/// A missing name is published with `renameat2` and `RENAME_NOREPLACE`, so a file that appears after the re-read stays.
/// An existing name is renamed over with no further lock: the re-read and the rename are separate, as they are for
/// `file.line.ensure` on the Node. The folder is synced only after the rename.
pub(crate) fn replace_entry(
    system: &impl System,
    folder: &OwnedFd,
    leaf: &str,
    bytes: &[u8],
    ids: crate::Ids,
    before: Option<&GuestFile>,
    bound: usize,
) -> Result<Swap, String> {
    if before.is_some_and(|file| file.links > 1) {
        return Err(format!("{leaf} has more than one hard link"));
    }
    let temporary = temporary(leaf);
    let outcome = stage_and_commit(system, Staging { folder, leaf, temporary: &temporary }, bytes, ids, before, bound);
    if !matches!(outcome, Ok(Swap::Replaced(_))) {
        let _ = rustix::fs::unlinkat(folder, temporary.as_str(), AtFlags::empty());
    }
    outcome
}

#[derive(Clone, Copy)]
struct Staging<'a> {
    folder: &'a OwnedFd,
    leaf: &'a str,
    temporary: &'a str,
}

/// Stages the new file, re-reads `leaf`, and publishes it when the live entry is still `before`.
fn stage_and_commit(system: &impl System, target: Staging<'_>, bytes: &[u8], ids: crate::Ids, before: Option<&GuestFile>, bound: usize) -> Result<Swap, String> {
    let before_acl = before.and_then(|file| file.acl.as_deref());
    let staged_acl = stage(system, target.folder, target.temporary, bytes, ids, before_acl)?;
    if before.is_none_or(|file| file.mode == ids.mode) && staged_acl.as_deref() != before_acl {
        return Err(format!("{}: the new file does not hold the expected access list", target.leaf));
    }
    let live = read_entry(system, target.folder, target.leaf, bound)?;
    let same = match (&live, before) {
        (Entry::Absent, None) => true,
        (Entry::File(live), Some(before)) => live == before,
        _ => false,
    };
    if !same {
        return Ok(Swap::Conflict);
    }
    // A test can put a name here after the comparison and before the rename.
    #[cfg(test)]
    run_commit_hook();
    commit(target.folder, target.temporary, target.leaf, placement(before), staged_acl)
}

/// Whether `before` names an existing file.
fn placement(before: Option<&GuestFile>) -> Placement {
    match before {
        None => Placement::Create,
        Some(_) => Placement::Replace,
    }
}

/// How [`commit`] publishes the staged name.
#[derive(Clone, Copy)]
enum Placement {
    /// The name was absent. `RENAME_NOREPLACE` leaves a file that appears meanwhile.
    Create,
    /// The name was the revision just read. The rename replaces it.
    Replace,
}

/// Publishes the staged name. A create that finds the name taken answers [`Swap::Conflict`] and leaves that name.
fn commit(folder: &OwnedFd, temporary: &str, leaf: &str, placement: Placement, staged_acl: Option<Vec<u8>>) -> Result<Swap, String> {
    let flags = match placement {
        Placement::Create => RenameFlags::NOREPLACE,
        Placement::Replace => RenameFlags::empty(),
    };
    match rustix::fs::renameat_with(folder, temporary, folder, leaf, flags) {
        Ok(()) => {
            sync(folder)?;
            Ok(Swap::Replaced(staged_acl))
        }
        Err(Errno::EXIST) if matches!(placement, Placement::Create) => Ok(Swap::Conflict),
        Err(error) => Err(format!("rename: {error}")),
    }
}

/// Writes `bytes` to a new entry `temporary` in `folder` (`O_CREAT | O_EXCL | O_NOFOLLOW`, so a name that is there, a link or
/// another hard link included, fails), sets its owner, `system.posix_acl_access` attribute and mode on the descriptor,
/// checks them back, and syncs it.
pub(crate) fn stage(
    system: &impl System,
    folder: &OwnedFd,
    temporary: &str,
    bytes: &[u8],
    ids: crate::Ids,
    acl: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, String> {
    let failed = |error: String| format!("{temporary}: {error}");
    let file = rustix::fs::openat(folder, temporary, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600))
        .map_err(|error| failed(error.to_string()))?;
    let written = (|| -> Result<Option<Vec<u8>>, String> {
        let mut at = 0;
        while at < bytes.len() {
            let wrote = rustix::io::write(&file, &bytes[at..]).map_err(|error| error.to_string())?;
            if wrote == 0 {
                return Err(Errno::IO.to_string());
            }
            at += wrote;
            // A test stops the write after the first bytes land in the new file, which is then removed.
            #[cfg(test)]
            if write_fault_armed() {
                clear_write_fault();
                return Err(Errno::IO.to_string());
            }
        }
        rustix::fs::fchown(&file, Some(rustix::fs::Uid::from_raw(ids.uid)), Some(rustix::fs::Gid::from_raw(ids.gid))).map_err(|error| error.to_string())?;
        write_access_acl(system, file.as_fd(), acl)?;
        rustix::fs::fchmod(&file, Mode::from_raw_mode(ids.mode)).map_err(|error| error.to_string())?;
        rustix::fs::fsync(&file).map_err(|error| error.to_string())?;
        let staged = rustix::fs::fstat(&file).map_err(|error| error.to_string())?;
        let staged_acl = read_access_acl(system, file.as_fd())?;
        if (staged.st_uid, staged.st_gid, staged.st_mode & 0o7777) != (ids.uid, ids.gid, ids.mode) {
            return Err("the new file does not hold the expected owner and mode".to_owned());
        }
        if acl.is_none() && staged_acl.is_some() {
            return Err("the new file kept an access list".to_owned());
        }
        if acl.is_some() && staged_acl.is_none() {
            return Err("the new file lost its access list".to_owned());
        }
        Ok(staged_acl)
    })();
    match written {
        Ok(staged_acl) => Ok(staged_acl),
        Err(error) => {
            let _ = rustix::fs::unlinkat(folder, temporary, AtFlags::empty());
            Err(failed(error))
        }
    }
}

#[cfg(test)]
thread_local! {
    /// When set, the next [`stage`] fails with `EIO` after its first successful write and removes the new file.
    static WRITE_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Runs after the re-read agrees and before the rename, then clears.
    static COMMIT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Arms the staged-write fault for this thread.
#[cfg(test)]
pub(crate) fn arm_write_fault() {
    WRITE_FAULT.with(|fault| fault.set(true));
}

/// Clears the staged-write fault.
#[cfg(test)]
pub(crate) fn clear_write_fault() {
    WRITE_FAULT.with(|fault| fault.set(false));
}

/// Whether the staged-write fault is armed.
#[cfg(test)]
pub(crate) fn write_fault_armed() -> bool {
    WRITE_FAULT.with(std::cell::Cell::get)
}

/// Runs `hook` once, after the next re-read agrees and before the rename.
#[cfg(test)]
pub(crate) fn arm_commit_hook(hook: impl FnOnce() + 'static) {
    COMMIT_HOOK.with(|hook_slot| *hook_slot.borrow_mut() = Some(Box::new(hook)));
}

/// Clears the commit hook.
#[cfg(test)]
pub(crate) fn clear_commit_hook() {
    COMMIT_HOOK.with(|hook_slot| *hook_slot.borrow_mut() = None);
}

/// Runs the armed commit hook, if this thread has one.
#[cfg(test)]
fn run_commit_hook() {
    let hook = COMMIT_HOOK.with(|hook_slot| hook_slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

/// Syncs a folder's entries, so a rename in it survives a crash.
pub(crate) fn sync(folder: &impl AsFd) -> Result<(), String> {
    rustix::fs::fsync(folder).map_err(|error| format!("sync: {error}"))
}
