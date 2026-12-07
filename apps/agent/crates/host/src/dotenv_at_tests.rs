//! `dotenv.ensure` with `at`, on a verified local container. `incus file` reads and writes the same files the init's root
//! names, so a rename of a staged file is the guest's own file, and a fifo is a fifo to `fstat` even when a pull would call it a file.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::os::fd::AsFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use super::{dotenv_ensure, dotenv_ensure_report, strings, Exit, System};
use crate::read::STAGED;

const PID: &str = "4242";

struct Guest {
    root: tempfile::TempDir,
    calls: RefCell<Vec<Vec<String>>>,
    runs: RefCell<Vec<Vec<String>>>,
    bounds: RefCell<Vec<Option<u64>>>,
    /// Guest uid, gid and mode by inode. The test cannot `chown`, and `incus file` reports the instance's ids.
    owners: RefCell<BTreeMap<u64, (u32, u32, u32)>>,
    /// Owner recorded for each Node copy a pull wrote.
    pulled: RefCell<BTreeMap<PathBuf, (u32, u32, u32)>>,
    /// The next push writes this many bytes and fails, as a transfer that stops.
    partial: Cell<Option<usize>>,
    /// The next archive of a path this push wrote reports this owner.
    lie: Cell<Option<(u32, u32, u32)>>,
    /// Paths `incus file push` wrote, so a lie applies to the staged copy and not to the verified inode's hard link.
    pushed: RefCell<Vec<String>>,
    /// Inodes `incus file push` wrote, so a lie applies to the staged copy.
    pushed_inos: RefCell<BTreeSet<u64>>,
    /// The last path `incus file push` wrote, so a swap replaces that name and not a later link of it.
    staged_path: RefCell<Option<PathBuf>>,
    /// The bytes of each push, in order.
    bodies: RefCell<Vec<Vec<u8>>>,
    /// Replace `/app/.env` at this owner read or archive, counted from 0.
    swap: Cell<Option<(usize, Swap)>>,
    archives_seen: Cell<usize>,
    owner_reads: Cell<usize>,
    /// Set once the staged copy has received an attribute, so a later `user.kept` read can be counted.
    copied: Cell<bool>,
    /// `user.kept` reads after an attribute was copied onto the staged file.
    kept_after: Cell<usize>,
    /// On the live-file check's `user.kept` read, replace the staged sibling and leave that inode there.
    swap_on_xattr: Cell<bool>,
    /// `set_xattr` fails, so an attribute cannot be copied onto the staged file.
    block_attribute: Cell<bool>,
    /// `xattr` answers a value larger than the output bound.
    inflate: Cell<bool>,
    /// During this archive, replace the pulled path with another file of the same bytes and this owner, then put the
    /// original inode back before the pull returns. `(archive index, uid, gid, mode)`.
    forge: Cell<Option<(usize, u32, u32, u32)>>,
    /// On the first `set_xattr`, replace the staged sibling and leave that new inode there.
    swap_staged: Cell<bool>,
}

/// Puts the original inode back at `path` when dropped, after the pull has copied the forged file.
struct Forged {
    path: PathBuf,
    saved: PathBuf,
}

impl Drop for Forged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        std::fs::hard_link(&self.saved, &self.path).expect("restore the verified inode");
        std::fs::remove_file(&self.saved).expect("drop the saved link");
    }
}

/// Drops a publication hook so a later test on this thread does not run it.
struct ClearAfterRename;

impl Drop for ClearAfterRename {
    fn drop(&mut self) {
        crate::dotenv::clear_after_rename();
    }
}

/// What replaces `/app/.env` when [`Guest::swap`] says so. The new entry has the same owner and mode as the file the
/// order is allowed to edit, so a check of uid, gid and mode alone would accept it.
#[derive(Clone, Copy)]
enum Swap {
    Fifo,
    Kept,
}

struct Snap {
    bytes: Vec<u8>,
    ino: u64,
    mode: u32,
    modified: SystemTime,
    uid: u32,
    gid: u32,
}

impl Guest {
    fn new() -> Self {
        let guest = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            calls: RefCell::default(),
            runs: RefCell::default(),
            bounds: RefCell::default(),
            owners: RefCell::default(),
            pulled: RefCell::default(),
            partial: Cell::new(None),
            lie: Cell::new(None),
            pushed: RefCell::default(),
            pushed_inos: RefCell::default(),
            staged_path: RefCell::default(),
            bodies: RefCell::default(),
            swap: Cell::new(None),
            archives_seen: Cell::new(0),
            owner_reads: Cell::new(0),
            copied: Cell::new(false),
            kept_after: Cell::new(0),
            swap_on_xattr: Cell::new(false),
            block_attribute: Cell::new(false),
            inflate: Cell::new(false),
            forge: Cell::new(None),
            swap_staged: Cell::new(false),
        };
        for process in ["self", PID] {
            for kind in ["mnt", "uts"] {
                guest.write_proc(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
        }
        guest.write_proc(
            "/proc/4242/cgroup",
            b"0::/lxc.payload.copies_copy-1/init.scope\n",
        );
        let identity = b"         0          0 4294967295\n";
        guest.write_proc("/proc/4242/uid_map", identity);
        guest.write_proc("/proc/4242/gid_map", identity);
        std::fs::create_dir_all(guest.path("/tmp")).expect("scratch");
        std::fs::create_dir_all(guest.guest("/app")).expect("app");
        std::fs::create_dir_all(guest.guest("/etc")).expect("etc");
        guest.accounts("u:x:2000:2000::/home/u:/bin/sh\n", "u:x:2000:\n");
        guest
    }

    fn path(&self, path: &str) -> PathBuf {
        System::path(self, path)
    }

    fn guest(&self, path: &str) -> PathBuf {
        self.path(&format!("/proc/{PID}/root{path}"))
    }

    fn write_proc(&self, path: &str, bytes: &[u8]) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent");
        std::fs::write(path, bytes).expect("write");
    }

    fn accounts(&self, passwd: &str, group: &str) {
        self.file("/etc/passwd", passwd.as_bytes(), 0, 0, 0o644);
        self.file("/etc/group", group.as_bytes(), 0, 0, 0o644);
    }

    fn file(&self, path: &str, bytes: &[u8], uid: u32, gid: u32, mode: u32) {
        let full = self.guest(path);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("parent");
        let _ = std::fs::remove_file(&full);
        std::fs::write(&full, bytes).expect("file");
        self.own(&full, uid, gid, mode);
    }

    fn replace_env(&self, kind: Swap) {
        match kind {
            Swap::Fifo => self.fifo("/app/.env", 1000, 1000, 0o640),
            Swap::Kept => self.file("/app/.env", b"KEPT=1\n", 1000, 1000, 0o640),
        }
    }

    /// Replaces the pushed sibling of `/app/.env` with a new regular file and leaves that inode at the staged name.
    fn replace_staged(&self) {
        let staged = self.staged_path.borrow().clone().expect("the staged sibling");
        std::fs::remove_file(&staged).expect("unlink the staged name");
        std::fs::write(&staged, b"SWAPPED=1\n").expect("the swapped inode");
        self.own(&staged, 2000, 2750, 0o640);
    }

    /// Puts another inode at `path` for the pull, then puts the original inode back when the guard drops.
    fn forge_inode(&self, path: &str, uid: u32, gid: u32, mode: u32) -> Forged {
        let full = self.guest(path);
        let bytes = std::fs::read(&full).expect("the archived bytes");
        let saved = full.with_file_name(".owner-saved");
        std::fs::hard_link(&full, &saved).expect("save the inode");
        std::fs::remove_file(&full).expect("unlink the archive name");
        std::fs::write(&full, bytes).expect("the forged file");
        self.own(&full, uid, gid, mode);
        Forged { path: full, saved }
    }

    fn attribute(&self, path: &str, name: &str) -> Option<Vec<u8>> {
        let file = std::fs::File::open(self.guest(path)).expect("open");
        crate::acl::read_xattr(file.as_fd(), name).expect("xattr")
    }

    fn set_attribute(&self, path: &str, name: &str, value: &[u8]) {
        let file = OpenOptions::new().read(true).open(self.guest(path)).expect("open");
        crate::acl::write_xattr(file.as_fd(), name, Some(value)).expect("set xattr");
    }

    fn fifo(&self, path: &str, uid: u32, gid: u32, mode: u32) {
        let full = self.guest(path);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("parent");
        let _ = std::fs::remove_file(&full);
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &full,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(mode),
            0,
        )
        .expect("a fifo");
        self.own(&full, uid, gid, mode);
    }

    fn sparse(&self, path: &str, len: u64, uid: u32, gid: u32, mode: u32) {
        let full = self.guest(path);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("parent");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&full)
            .expect("sparse");
        file.set_len(len).expect("length");
        self.own(&full, uid, gid, mode);
    }

    fn own(&self, full: &Path, uid: u32, gid: u32, mode: u32) {
        std::fs::set_permissions(full, std::fs::Permissions::from_mode(mode)).expect("mode");
        let ino = std::fs::symlink_metadata(full).expect("inode").ino();
        self.owners.borrow_mut().insert(ino, (uid, gid, mode));
    }

    fn snap(&self, path: &str) -> Snap {
        let full = self.guest(path);
        let meta = std::fs::symlink_metadata(&full).expect("metadata");
        let (uid, gid, _) = self
            .owners
            .borrow()
            .get(&meta.ino())
            .copied()
            .expect("owner");
        Snap {
            bytes: std::fs::read(&full).expect("bytes"),
            ino: meta.ino(),
            mode: meta.mode() & 0o7777,
            modified: meta.modified().expect("mtime"),
            uid,
            gid,
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.borrow().clone()
    }

    fn names(&self, path: &str) -> Vec<String> {
        let mut names = std::fs::read_dir(self.guest(path))
            .expect("dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn archives(&self) -> Vec<(String, Option<u64>)> {
        self.calls()
            .iter()
            .zip(self.bounds.borrow().iter())
            .filter(|(argv, _)| {
                argv.get(4).map(String::as_str) == Some("pull")
                    && argv.get(5).map(String::as_str) == Some("--archive")
            })
            .map(|(argv, bound)| (inside(&argv[6]), *bound))
            .collect()
    }
}

impl System for Guest {
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::Run)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.runs.borrow_mut().push(argv.to_vec());
        if argv
            == strings(&[
                "/usr/bin/incus",
                "query",
                "/1.0/instances/copy-1?project=copies",
            ])
        {
            return Ok(
                json!({"type": "container", "status": "Running", "location": "none"}).to_string(),
            );
        }
        if argv == strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(
                json!({"environment": {"server_name": "beast", "server_clustered": false}})
                    .to_string(),
            );
        }
        if argv
            == strings(&[
                "/usr/bin/incus",
                "query",
                "/1.0/instances/copy-1/state?project=copies",
            ])
        {
            return Ok(json!({"status": "Running", "pid": 4242}).to_string());
        }
        Err(format!("unexpected {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        let (bound, argv) = match argv.first().map(String::as_str) {
            Some("/usr/bin/prlimit") => {
                let limit = argv
                    .get(1)
                    .and_then(|flag| flag.strip_prefix("--fsize="))
                    .and_then(|limits| limits.split_once(':'))
                    .filter(|(soft, hard)| soft == hard)
                    .map(|(soft, _)| soft.parse::<u64>().expect("a bound"));
                if argv.get(2).map(String::as_str) != Some("--") {
                    return Err(format!("the bounded command does not follow --: {argv:?}"));
                }
                (Some(limit.expect("--fsize=<n>:<n>")), &argv[3..])
            }
            _ => (None, argv),
        };
        self.bounds.borrow_mut().push(bound);
        self.calls.borrow_mut().push(argv.to_vec());
        if argv.get(3).map(String::as_str) != Some("file") {
            return Err(format!("no incus exec: {argv:?}"));
        }
        Ok(self.file_call(argv, stdin, bound))
    }

    fn xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        if name == "user.kept" && self.copied.get() {
            let seen = self.kept_after.get();
            self.kept_after.set(seen + 1);
            // The first read-back is still inside the attribute copy. The next one is the live file, after the staged
            // name was checked.
            if self.swap_on_xattr.get() && seen == 1 {
                self.swap_on_xattr.set(false);
                self.replace_staged();
            }
        }
        if self.inflate.get() {
            return Ok(Some(vec![b'x'; orbit_executor_core::relay::MAX_OUTPUT_BYTES + 1]));
        }
        crate::acl::read_xattr(fd, name)
    }

    fn set_xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
        if self.swap_staged.replace(false) {
            self.replace_staged();
        }
        if self.block_attribute.get() {
            return Err(std::io::Error::from_raw_os_error(1));
        }
        let written = crate::acl::write_xattr(fd, name, value);
        if written.is_ok() {
            self.copied.set(true);
        }
        written
    }

    fn owner_of(&self, path: &Path) -> Result<(u32, u32, u32), String> {
        self.pulled
            .borrow()
            .get(path)
            .copied()
            .ok_or_else(|| format!("no copy {}", path.display()))
    }

    /// Host ids for the open inode. The recorded owner is a guest id. It is translated through the fixture's id map, so
    /// production's reverse map round-trips. A lie on a pushed inode is returned the same way.
    fn owner_of_fd(&self, file: std::os::fd::BorrowedFd<'_>) -> Result<(u32, u32, u32), String> {
        let stat = rustix::fs::fstat(file).map_err(|error| error.to_string())?;
        let recorded = self.owners.borrow().get(&stat.st_ino).copied().ok_or_else(|| format!("no owner {}", stat.st_ino))?;
        let seen = self.owner_reads.get();
        self.owner_reads.set(seen + 1);
        if self.swap.get().is_some_and(|(at, _)| at == seen) {
            let kind = self.swap.take().expect("the swap is set").1;
            self.replace_env(kind);
        }
        let (uid, gid, mode) = if self.pushed_inos.borrow().contains(&stat.st_ino) {
            self.lie.take().unwrap_or(recorded)
        } else {
            recorded
        };
        let uid_map = std::fs::read(self.path("/proc/4242/uid_map")).map_err(|error| error.to_string())?;
        let gid_map = std::fs::read(self.path("/proc/4242/gid_map")).map_err(|error| error.to_string())?;
        Ok((
            crate::guest::map_id(&uid_map, uid, "uid_map")?,
            crate::guest::map_id(&gid_map, gid, "gid_map")?,
            mode,
        ))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    /// The Node's account map: `u` is 1000 here, whatever uid the instance's own files give that name.
    fn user(&self, name: &str) -> Result<u32, String> {
        if name == "u" {
            Ok(1000)
        } else {
            Err(format!("no user {name}"))
        }
    }
}

impl Guest {
    fn file_call(&self, argv: &[String], stdin: Option<&[u8]>, bound: Option<u64>) -> Exit {
        let done = |stdout: Vec<u8>| Exit {
            code: Some(0),
            stdout,
            stderr: Vec::new(),
        };
        let error = |message: String| Exit {
            code: Some(1),
            stdout: Vec::new(),
            stderr: format!("Error: {message}\n").into_bytes(),
        };
        let missing = || error("file does not exist".to_owned());
        match argv.get(4).map(String::as_str) {
            Some("push") => self.push(argv, stdin.unwrap_or_default(), error),
            Some("delete") => self.delete(
                argv.last().map(String::as_str).unwrap_or_default(),
                done,
                missing,
            ),
            Some("pull") if argv.get(5).map(String::as_str) == Some("--archive") => {
                self.archive(argv, bound, done, error, missing)
            }
            Some("pull") => match std::fs::read(
                self.guest(&inside(argv.get(5).map(String::as_str).unwrap_or_default())),
            ) {
                Ok(bytes) => done(bytes),
                Err(_) => missing(),
            },
            _ => error("unexpected".to_owned()),
        }
    }

    fn push(&self, argv: &[String], bytes: &[u8], error: impl Fn(String) -> Exit) -> Exit {
        let path = inside(argv.last().map(String::as_str).unwrap_or_default());
        self.pushed.borrow_mut().push(path.clone());
        self.bodies.borrow_mut().push(bytes.to_vec());
        let uid = flag(argv, "--uid").parse::<u32>().expect("uid");
        let gid = flag(argv, "--gid").parse::<u32>().expect("gid");
        let mode = u32::from_str_radix(&flag(argv, "--mode"), 8).expect("mode");
        let full = self.guest(&path);
        if let Some(kept) = self.partial.take() {
            if special(&full) {
                return error("transfer stopped".to_owned());
            }
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("parent");
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&full)
                .expect("partial");
            let end = kept.min(bytes.len());
            std::io::Write::write_all(&mut file, &bytes[..end]).expect("partial bytes");
            self.own(&full, uid, gid, mode);
            return error("transfer stopped".to_owned());
        }
        if special(&full) {
            return Exit {
                code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
        }
        if let Some(parent) = full.parent() {
            if !parent.is_dir() {
                return error(format!(
                    "Failed to open target file \"{path}\": file does not exist"
                ));
            }
        }
        std::fs::write(&full, bytes).expect("push");
        self.own(&full, uid, gid, mode);
        let ino = std::fs::symlink_metadata(&full).expect("inode").ino();
        self.pushed_inos.borrow_mut().insert(ino);
        *self.staged_path.borrow_mut() = Some(full);
        Exit {
            code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    fn delete(
        &self,
        target: &str,
        done: impl Fn(Vec<u8>) -> Exit,
        missing: impl Fn() -> Exit,
    ) -> Exit {
        let full = self.guest(&inside(target));
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            return missing();
        };
        self.owners.borrow_mut().remove(&meta.ino());
        let removed = if meta.is_dir() {
            std::fs::remove_dir_all(&full)
        } else {
            std::fs::remove_file(&full)
        };
        match removed {
            Ok(()) => done(Vec::new()),
            Err(error) => Exit {
                code: Some(1),
                stdout: Vec::new(),
                stderr: format!("Error: {error}\n").into_bytes(),
            },
        }
    }

    fn archive(
        &self,
        argv: &[String],
        bound: Option<u64>,
        done: impl Fn(Vec<u8>) -> Exit,
        error: impl Fn(String) -> Exit,
        missing: impl Fn() -> Exit,
    ) -> Exit {
        let guest_path = inside(argv.get(6).map(String::as_str).unwrap_or_default());
        let local = PathBuf::from(argv.get(7).map(String::as_str).unwrap_or_default());
        let seen = self.archives_seen.get();
        self.archives_seen.set(seen + 1);
        let _forged = if self.forge.get().is_some_and(|(at, ..)| at == seen) {
            let (_, uid, gid, mode) = self.forge.take().expect("the forge is set");
            Some(self.forge_inode(&guest_path, uid, gid, mode))
        } else {
            None
        };
        if self.swap.get().is_some_and(|(at, _)| at == seen) {
            let kind = self.swap.take().expect("the swap is set").1;
            self.replace_env(kind);
        }
        let full = self.guest(&guest_path);
        let meta = std::fs::symlink_metadata(&full);
        let probe = local.parent().is_some_and(|parent| !parent.exists());
        if probe {
            return match meta {
                Err(_) => missing(),
                Ok(meta) if meta.is_dir() => error(format!(
                    "mkdir {}: no such file or directory",
                    local.display()
                )),
                Ok(meta) if meta.file_type().is_symlink() => error(format!(
                    "symlink {} {}: no such file or directory",
                    guest_path,
                    local.display()
                )),
                Ok(_) => error(format!(
                    "open {}: no such file or directory",
                    local.display()
                )),
            };
        }
        let Ok(meta) = meta else {
            return missing();
        };
        // A device or a fifo is what `incus file` calls a file, and the archive it writes is empty. Nothing reads the fifo.
        let bytes = if special_meta(&meta) {
            Vec::new()
        } else {
            std::fs::read(&full).unwrap_or_default()
        };
        let kept = bound.map_or(bytes.len(), |bound| {
            bytes
                .len()
                .min(usize::try_from(bound).unwrap_or(bytes.len()))
        });
        if let Some(parent) = local.parent() {
            std::fs::create_dir_all(parent).expect("copy parent");
        }
        std::fs::write(&local, &bytes[..kept]).expect("the pulled copy");
        let mut owner = self
            .owners
            .borrow()
            .get(&meta.ino())
            .copied()
            .unwrap_or((0, 0, 0));
        if self.pushed.borrow().iter().any(|pushed| pushed == &guest_path) {
            if let Some(lie) = self.lie.take() {
                owner = lie;
            }
        }
        self.pulled.borrow_mut().insert(local, owner);
        if kept < bytes.len() {
            return error(format!("write {guest_path}: file too large"));
        }
        done(Vec::new())
    }
}

fn special(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| special_meta(&meta))
}

fn special_meta(meta: &std::fs::Metadata) -> bool {
    let kind = meta.file_type();
    kind.is_fifo() || kind.is_socket() || kind.is_char_device() || kind.is_block_device()
}

fn inside(target: &str) -> String {
    target
        .find('/')
        .map_or_else(String::new, |slash| target[slash..].to_owned())
}

fn flag(argv: &[String], name: &str) -> String {
    argv.iter().position(|part| part == name).map_or_else(|| panic!("missing {name}"), |at| argv[at + 1].clone())
}

fn order(user: &str, values: &[(&str, &str)]) -> Value {
    json!({
        "path": "/app/.env",
        "user": user,
        "at": {"instance": {"project": "copies", "name": "copy-1"}},
        "values": values.iter().map(|(key, value)| json!({"key": key, "value": value})).collect::<Vec<_>>(),
    })
}

#[test]
fn a_guest_reference_stays_every_duplicate_is_updated_and_other_bytes_stay() {
    let guest = Guest::new();
    let before = b"DB_HOST=old\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nexport DB_PORT=3308\nDB_DATABASE=a\nDB_DATABASE=b\n";
    guest.file("/app/.env", before, 2000, 2750, 0o640);
    let values = [
        ("DB_HOST", "\"10.44.0.7\""),
        ("DB_PASSWORD", "\"pw-Secret\\$1\\\"x\""),
        ("DB_PORT", "\"3306\""),
        ("DB_DATABASE", "\"servauto\""),
    ];
    assert_eq!(dotenv_ensure(&guest, &order("u", &values)), Ok(1));
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"DB_HOST=\"10.44.0.7\"\nDB_PASSWORD=\"${MYSQL_PASSWORD}\"\nDB_PORT=\"3306\"\nDB_DATABASE=\"servauto\"\nDB_DATABASE=\"servauto\"\n"
    );
    let snap = guest.snap("/app/.env");
    assert_eq!((snap.uid, snap.gid, snap.mode), (2000, 2750, 0o640));
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
    assert!(
        guest.archives().is_empty(),
        "the open file is not pulled by name"
    );
    assert!(
        guest
            .calls()
            .iter()
            .all(|argv| argv.get(3).map(String::as_str) == Some("file")),
        "incus file, never exec"
    );
    guest.calls.borrow_mut().clear();
    guest.bounds.borrow_mut().clear();
    assert_eq!(dotenv_ensure(&guest, &order("u", &values)), Ok(0));
    assert!(guest
        .calls()
        .iter()
        .all(|argv| argv.get(4).map(String::as_str) != Some("push")));
    // A value that holds `${` is written as those characters, and the next order leaves that assignment alone.
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "https://$HOST/${NAME}")])),
        Ok(1)
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=https://$HOST/${NAME}\n"
    );
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "other")])),
        Ok(0)
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=https://$HOST/${NAME}\n"
    );
}

#[test]
fn a_literal_preview_keeps_the_access_time_on_the_original_inode() {
    let guest = Guest::new();
    guest.file("/app/.env", b"MAIL_MAILER=log\n", 2000, 2750, 0o640);
    let path = guest.guest("/app/.env");
    let atime = SystemTime::UNIX_EPOCH + Duration::from_secs(1234);
    std::fs::File::open(&path).unwrap().set_times(std::fs::FileTimes::new().set_accessed(atime)).unwrap();

    let result = dotenv_ensure_report(&guest, &json!({"path":"/app/.env", "preview":true,
        "literal_exchange":{"key":"MAIL_MAILER", "replacements":{"MAIL_MAILER=log":"MAIL_MAILER=smtp"}},
        "at":{"instance":{"project":"copies","name":"copy-1"}},
    })).unwrap();

    assert_eq!(result["status"], "changed");
    assert_eq!(std::fs::metadata(path).unwrap().accessed().unwrap(), atime);
}

#[test]
fn the_owner_is_the_instance_account_when_the_node_map_differs() {
    let guest = Guest::new();
    // The Node calls `u` uid 1000. In this instance that uid is a different account, and `u` is 2000.
    guest.file("/app/.env", b"APP_URL=old\n", 1000, 1000, 0o640);
    let before = guest.snap("/app/.env");
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("collision")
            .code,
        "dotenv.ensure_failed"
    );
    assert_eq!(guest.snap("/app/.env").bytes, before.bytes);
    assert!(guest
        .calls()
        .iter()
        .all(|argv| argv.get(4).map(String::as_str) != Some("push")));
    // `app` exists only in the instance. The Node has no such account.
    guest.accounts(
        "app:x:3000:3000::/home/app:/bin/sh\nu:x:2000:2000::/home/u:/bin/sh\n",
        "app:x:3000:\nu:x:2000:\n",
    );
    guest.file("/app/.env", b"APP_URL=old\n", 3000, 3000, 0o640);
    assert_eq!(
        dotenv_ensure(&guest, &order("app", &[("APP_URL", "next")])),
        Ok(1)
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=next\n"
    );
    assert_eq!(guest.snap("/app/.env").uid, 3000);
}

#[test]
fn a_stopped_transfer_leaves_the_original_bytes_and_metadata() {
    let guest = Guest::new();
    guest.accounts("u:x:1000:1000::/home/u:/bin/sh\n", "u:x:1000:\n");
    guest.file("/app/.env", b"KEEP=other\nAPP_URL=old\n", 1000, 2750, 0o640);
    let before = guest.snap("/app/.env");
    guest.partial.set(Some(4));
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("stopped")
            .code,
        "dotenv.ensure_failed"
    );
    let after = guest.snap("/app/.env");
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(
        (after.ino, after.mode, after.modified, after.uid, after.gid),
        (
            before.ino,
            before.mode,
            before.modified,
            before.uid,
            before.gid
        )
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
    let pushes = guest
        .calls()
        .into_iter()
        .filter(|argv| argv.get(4).map(String::as_str) == Some("push"))
        .collect::<Vec<_>>();
    assert_eq!(pushes.len(), 1, "the stopped push is the staged copy");
    assert_ne!(
        pushes[0].last().map(String::as_str).map(inside).as_deref(),
        Some("/app/.env")
    );
}

#[test]
fn staged_metadata_that_differs_never_replaces_the_file() {
    let guest = Guest::new();
    guest.accounts("u:x:1000:1000::/home/u:/bin/sh\n", "u:x:1000:\n");
    guest.file("/app/.env", b"KEEP=other\nAPP_URL=old\n", 1000, 2750, 0o640);
    let before = guest.snap("/app/.env");
    guest.lie.set(Some((9, 9, 0o600)));
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("metadata")
            .code,
        "dotenv.ensure_failed"
    );
    let after = guest.snap("/app/.env");
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(
        (after.ino, after.mode, after.modified, after.uid, after.gid),
        (
            before.ino,
            before.mode,
            before.modified,
            before.uid,
            before.gid
        )
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
    assert!(
        guest
            .calls()
            .iter()
            .any(|argv| argv.get(4).map(String::as_str) == Some("push")),
        "the copy is staged before it is refused"
    );
}

#[test]
fn a_fifo_or_a_file_past_the_bound_is_refused_before_the_transfer() {
    let guest = Guest::new();
    guest.accounts("u:x:1000:1000::/home/u:/bin/sh\n", "u:x:1000:\n");
    guest.fifo("/app/.env", 1000, 1000, 0o640);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("fifo")
            .code,
        "dotenv.ensure_failed"
    );
    assert!(guest
        .guest("/app/.env")
        .symlink_metadata()
        .expect("fifo")
        .file_type()
        .is_fifo());
    assert!(
        guest.calls().is_empty(),
        "a fifo is refused before incus file reads it"
    );

    let guest = Guest::new();
    guest.accounts("u:x:1000:1000::/home/u:/bin/sh\n", "u:x:1000:\n");
    guest.sparse("/app/.env", STAGED, 1000, 1000, 0o640);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("bound")
            .code,
        "dotenv.ensure_failed"
    );
    assert_eq!(
        guest.guest("/app/.env").metadata().expect("meta").len(),
        STAGED
    );
    assert!(
        guest.calls().is_empty(),
        "the size is refused before the pull"
    );
}

#[test]
fn a_link_a_folder_a_missing_file_and_a_bad_at_write_nothing() {
    let guest = Guest::new();
    guest.file("/app/target", b"APP_URL=old\n", 2000, 2000, 0o640);
    std::os::unix::fs::symlink("target", guest.guest("/app/.env")).expect("link");
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("link")
            .code,
        "dotenv.ensure_failed"
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/target")).expect("target"),
        b"APP_URL=old\n"
    );

    let guest = Guest::new();
    std::fs::create_dir(guest.guest("/app/.env")).expect("directory");
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("directory")
            .code,
        "dotenv.ensure_failed"
    );
    assert!(guest
        .guest("/app/.env")
        .symlink_metadata()
        .expect("dir")
        .is_dir());

    let guest = Guest::new();
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("missing")
            .code,
        "dotenv.ensure_failed"
    );
    assert!(!guest.guest("/app/.env").exists());

    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2000, 0o640);
    for input in [
        json!({"path": "/app/.env", "user": "u", "at": null, "values": [{"key": "A", "value": "1"}]}),
        json!({"path": "/app/.env", "user": "u", "at": ["copies"], "values": [{"key": "A", "value": "1"}]}),
        json!({"path": "/app/.env", "user": "u", "at": {"instance": {"project": "copies", "name": "-nope"}}, "values": [{"key": "A", "value": "1"}]}),
    ] {
        assert_eq!(
            dotenv_ensure(&guest, &input).expect_err("shape").code,
            "host.input_invalid"
        );
    }
    assert!(
        guest.calls().is_empty() && guest.runs.borrow().is_empty(),
        "a refused at runs nothing"
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=old\n"
    );
}

#[test]
fn a_fifo_swapped_in_at_the_read_is_not_the_verified_inode() {
    let guest = Guest::new();
    guest.accounts("u:x:1000:1000::/home/u:/bin/sh\n", "u:x:1000:\n");
    guest.file("/app/.env", b"KEEP=1\nAPP_URL=old\n", 1000, 1000, 0o640);
    // The first owner read is the open file. The name becomes a fifo only then, after the inode was opened.
    guest.swap.set(Some((0, Swap::Fifo)));
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("swapped")
            .code,
        "dotenv.ensure_failed"
    );
    assert!(
        guest
            .guest("/app/.env")
            .symlink_metadata()
            .expect("fifo")
            .file_type()
            .is_fifo(),
        "the fifo that replaced the name stays"
    );
    let pushes = pushes(&guest);
    assert_eq!(pushes.len(), 1, "the verified inode was read and staged");
    assert_ne!(
        pushes[0].last().map(String::as_str).map(inside).as_deref(),
        Some("/app/.env"),
        "the push is the sibling, not the live name"
    );
    assert_eq!(
        guest.bodies.borrow().as_slice(),
        [b"KEEP=1\nAPP_URL=next\n".to_vec()],
        "the staged bytes are the verified inode, not the fifo"
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn an_owner_link_swapped_during_the_pull_leaves_the_file() {
    let guest = Guest::new();
    // `u` is 2000. The file belongs to 1000. A pull of the name reports 2000 and would edit a file it must not.
    guest.file("/app/.env", b"APP_URL=old\n", 1000, 1000, 0o640);
    let before = guest.snap("/app/.env");
    guest.forge.set(Some((0, 2000, 2000, 0o640)));
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("forged")
            .code,
        "dotenv.ensure_failed"
    );
    let after = guest.snap("/app/.env");
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(
        (after.ino, after.mode, after.uid, after.gid),
        (before.ino, before.mode, before.uid, before.gid)
    );
    assert!(
        pushes(&guest).is_empty(),
        "the forged owner is not a reason to write"
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn a_staged_inode_swapped_before_publication_leaves_the_file() {
    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    let before = guest.snap("/app/.env");
    guest.set_attribute("/app/.env", "user.kept", b"kept");
    guest.swap_staged.set(true);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("staged")
            .code,
        "dotenv.ensure_failed"
    );
    let after = guest.snap("/app/.env");
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(
        (after.ino, after.mode, after.modified, after.uid, after.gid),
        (
            before.ino,
            before.mode,
            before.modified,
            before.uid,
            before.gid
        )
    );
    assert_eq!(
        guest.attribute("/app/.env", "user.kept").as_deref(),
        Some(b"kept".as_slice())
    );
    assert_eq!(
        pushes(&guest).len(),
        1,
        "the copy is staged before its name changes"
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn a_sibling_swapped_in_before_rename_is_refused() {
    let guest = Guest::new();
    guest.accounts("u:x:1000:1000::/home/u:/bin/sh\n", "u:x:1000:\n");
    guest.file("/app/.env", b"APP_URL=old\n", 1000, 1000, 0o640);
    // The second owner read is the staged copy. The live name is replaced only then, with the same owner and mode.
    guest.swap.set(Some((1, Swap::Kept)));
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("swapped")
            .code,
        "dotenv.ensure_failed"
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("kept"),
        b"KEPT=1\n"
    );
    assert_eq!(
        pushes(&guest).len(),
        1,
        "the original inode was staged before the name changed"
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn a_staged_name_swapped_after_the_check_publishes_the_opened_copy() {
    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    guest.set_attribute("/app/.env", "user.kept", b"kept");
    // The live-file attribute read is after the staged name was verified. The sibling changes only then.
    guest.swap_on_xattr.set(true);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")])),
        Ok(1)
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=next\n"
    );
    assert_eq!(
        guest.attribute("/app/.env", "user.kept").as_deref(),
        Some(b"kept".as_slice())
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
    assert!(!guest.swap_on_xattr.get(), "the staged name changed after the check");
}

#[test]
fn a_last_link_is_restored_when_replacement_fails_after_the_name_is_removed() {
    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    guest.set_attribute("/app/.env", "user.kept", b"kept");
    let before = guest.snap("/app/.env");
    let live = guest.guest("/app/.env");
    assert_eq!(
        std::fs::metadata(&live).expect("meta").nlink(),
        1,
        "the original name is the inode's only directory entry"
    );
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let replaced = live.clone();
    // Publication has renamed the new inode over the only name. A different inode there fails the check.
    // The original bytes can come back only while another link still holds that inode.
    crate::dotenv::arm_after_rename(move || {
        flag.store(true, Ordering::SeqCst);
        std::fs::remove_file(&replaced).expect("the published name");
        std::fs::write(&replaced, b"LOST=1\n").expect("a different inode");
    });
    let _clear = ClearAfterRename;
    let failure = dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")])).expect_err("replacement");
    assert_eq!(failure.code, "dotenv.ensure_failed");
    assert!(
        failure.detail.contains("does not match"),
        "the check runs after the original name is removed"
    );
    assert!(ran.load(Ordering::SeqCst), "replacement failed after the name was removed");
    let after = guest.snap("/app/.env");
    assert_eq!(after.bytes, before.bytes, "the original bytes are still at the path");
    assert_eq!(after.ino, before.ino, "the original inode is back at the path");
    assert_eq!((after.uid, after.gid, after.mode), (before.uid, before.gid, before.mode));
    assert_eq!(guest.attribute("/app/.env", "user.kept").as_deref(), Some(b"kept".as_slice()));
    assert_eq!(std::fs::metadata(&live).expect("meta").nlink(), 1);
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn the_open_files_host_ids_are_translated_back_to_the_guest() {
    let guest = Guest::new();
    guest.accounts("u:x:2000:2750::/home/u:/bin/sh\n", "u:x:2750:\n");
    guest.write_proc("/proc/4242/uid_map", b"0 100000 65536\n");
    guest.write_proc("/proc/4242/gid_map", b"0 200000 65536\n");
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")])),
        Ok(1)
    );
    let snap = guest.snap("/app/.env");
    assert_eq!(snap.bytes, b"APP_URL=next\n");
    assert_eq!((snap.uid, snap.gid, snap.mode), (2000, 2750, 0o640));
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn an_edit_keeps_the_access_list_and_the_other_attributes() {
    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    let before = guest.snap("/app/.env");
    guest.set_attribute("/app/.env", "user.kept", b"kept");
    let list = access_list();
    guest.set_attribute("/app/.env", "system.posix_acl_access", &list);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")])),
        Ok(1)
    );
    let after = guest.snap("/app/.env");
    assert_ne!(after.ino, before.ino, "the replacement is a new inode");
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=next\n"
    );
    assert_eq!((after.uid, after.gid, after.mode), (2000, 2750, 0o640));
    assert_eq!(
        guest.attribute("/app/.env", "user.kept").as_deref(),
        Some(b"kept".as_slice())
    );
    assert_eq!(
        guest
            .attribute("/app/.env", "system.posix_acl_access")
            .as_deref(),
        Some(list.as_slice())
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn attributes_that_cannot_be_copied_leave_the_file() {
    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    let before = guest.snap("/app/.env");
    guest.set_attribute("/app/.env", "user.kept", b"kept");
    guest.block_attribute.set(true);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("attributes")
            .code,
        "dotenv.ensure_failed"
    );
    let after = guest.snap("/app/.env");
    assert_eq!(after.ino, before.ino);
    assert_eq!(after.bytes, before.bytes);
    assert_eq!(
        guest.attribute("/app/.env", "user.kept").as_deref(),
        Some(b"kept".as_slice())
    );
    assert_eq!(guest.names("/app"), [".env".to_owned()]);
}

#[test]
fn an_attribute_past_the_output_bound_is_refused_before_a_push() {
    let guest = Guest::new();
    guest.file("/app/.env", b"APP_URL=old\n", 2000, 2750, 0o640);
    guest.set_attribute("/app/.env", "user.kept", b"kept");
    guest.inflate.set(true);
    assert_eq!(
        dotenv_ensure(&guest, &order("u", &[("APP_URL", "next")]))
            .expect_err("bound")
            .code,
        "dotenv.ensure_failed"
    );
    assert!(
        pushes(&guest).is_empty(),
        "the bound is the read of the verified inode, before a push"
    );
    assert_eq!(
        std::fs::read(guest.guest("/app/.env")).expect("env"),
        b"APP_URL=old\n"
    );
    assert_eq!(
        guest.attribute("/app/.env", "user.kept").as_deref(),
        Some(b"kept".as_slice())
    );
}

fn pushes(guest: &Guest) -> Vec<Vec<String>> {
    guest
        .calls()
        .into_iter()
        .filter(|argv| argv.get(4).map(String::as_str) == Some("push"))
        .collect()
}

/// A list whose mask matches mode `0640`, plus one named user entry.
fn access_list() -> Vec<u8> {
    let entry = |tag: u16, perm: u16, id: u32| {
        let mut bytes = Vec::new();
        bytes.extend(tag.to_le_bytes());
        bytes.extend(perm.to_le_bytes());
        bytes.extend(id.to_le_bytes());
        bytes
    };
    let mut bytes = 2_u32.to_le_bytes().to_vec();
    let undefined = u32::MAX;
    bytes.extend(entry(1, 6, undefined));
    bytes.extend(entry(2, 4, 1000));
    bytes.extend(entry(4, 4, undefined));
    bytes.extend(entry(0x10, 4, undefined));
    bytes.extend(entry(0x20, 0, undefined));
    bytes
}
