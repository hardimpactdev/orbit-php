//! `file.read` `seal_to` and `filesystem`, and `hostname.ensure` with `at`, acting inside a verified local container: a scratch root holds the container's `/proc/<pid>` (its `cgroup`, `ns/mnt`, `ns/uts` and `root`) and the
//! executor's `/proc/self/ns`, and `incus query` answers the instance, the server and the state.

use std::cell::RefCell;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{file_read, hostname_ensure, strings, Exit, System};

const PID: u32 = 4242;

/// What a test runs on one state query.
type Hook = fn(&Box);
type CommandAnswer = fn(&Box, &[String]) -> Result<Exit, String>;


struct Box {
    root: tempfile::TempDir,
    calls: RefCell<Vec<Vec<String>>>,
    /// What `incus query` answers: the instance's `type` and `location`, the server's name and whether it is clustered.
    kind: &'static str,
    location: &'static str,
    clustered: bool,
    status: &'static str,
    config: Value,
    /// One pid per state query; the last stays.
    pids: RefCell<Vec<u32>>,
    /// The kernel name in the init's UTS namespace; `lost` drops a set.
    uts: RefCell<String>,
    lost: bool,
    /// The inode of each UTS namespace descriptor the kernel name was read or set through.
    joined: RefCell<Vec<u64>>,
    /// The state queries so far, and what runs on the `n`th, before it answers.
    states: std::cell::Cell<usize>,
    hook: std::cell::Cell<Option<(usize, Hook)>>,
    command: Option<CommandAnswer>,
    invocation: std::cell::Cell<u8>,
    /// The `incus query` calls that went through the CLI (`run_clean` with `local:`), not the REST API.
    cli_queries: std::cell::Cell<usize>,
}

/// The Node's own Incus as the native path reaches it: a query answers as `incus query` would, and an exec reaches the
/// test's command as `incus exec` with the account's flags and `--native` in place of `--disable-stdin`, so the fakes
/// read both alike.
struct Native<'a>(&'a Box);

impl crate::LocalIncus for Native<'_> {
    fn query(&self, path: &str, _limit: Duration) -> Result<String, String> {
        self.0.run(0, &strings(&["/usr/bin/incus", "query", path]))
    }

    fn exec(&self, project: &str, name: &str, command: &orbit_executor_incus::LocalCommand<'_>, _limit: Duration) -> Result<Exit, String> {
        if command.argv.get(..2) != Some(strings(&["/usr/bin/env", "-i"]).as_slice()) {
            return Err("a guest call without an empty environment".to_owned());
        }
        let mut argv = strings(&["/usr/bin/incus", "--project", project, "exec", "--user", &command.uid.to_string(),
            "--group", &command.gid.to_string(), "--cwd", command.cwd, "--native", &format!("local:{name}"), "--"]);
        argv.extend(command.argv.iter().cloned());
        let answer = self.0.exec(0, &argv, command.stdin)?;
        if answer.stdout.len() > command.max_output {
            return Err("output over the bound".to_owned());
        }
        Ok(answer)
    }
}

impl Box {
    fn new() -> Self {
        let made = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            calls: RefCell::default(),
            kind: "container",
            location: "none",
            clustered: false,
            status: "Running",
            config: json!({}),
            pids: RefCell::new(vec![PID]),
            uts: RefCell::new("old".to_owned()),
            lost: false,
            joined: RefCell::default(),
            states: std::cell::Cell::new(0),
            hook: std::cell::Cell::new(None),
            command: None,
            invocation: std::cell::Cell::new(1),
            cli_queries: std::cell::Cell::new(0),
        };
        made.write("/proc/sys/kernel/random/boot_id", b"9d77ff10-6606-44f4-b5c3-927934dc8301\n");
        for process in ["self", "4242", "5151"] {
            for kind in ["mnt", "uts"] {
                made.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
        }
        for process in ["4242", "5151"] {
            made.write(&format!("/proc/{process}/cgroup"), b"0::/lxc.payload.copies_copy-1/init.scope\n");
            let stat = format!("{process} (init ) guest) S{} 98765\n", " 0".repeat(18));
            made.write(&format!("/proc/{process}/stat"), stat.as_bytes());
        }
        for folder in ["etc", "run/key", "srv"] {
            std::fs::create_dir_all(made.guest(&format!("/{folder}"))).expect("a folder");
        }
        made
    }

    fn path(&self, path: &str) -> PathBuf {
        System::path(self, path)
    }

    /// A path inside the container, as this host sees it.
    fn guest(&self, path: &str) -> PathBuf {
        self.path(&format!("/proc/{PID}/root{path}"))
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent");
        std::fs::write(path, bytes).expect("write");
    }

    fn queries(&self) -> usize {
        self.calls.borrow().len()
    }
}

impl System for Box {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        // A file listing through the REST API reaches the same command table as the CLI's `incus query local:…` did.
        if let [incus, query, path] = argv {
            if query == "query" && path.contains("/files?") {
                let exit = self.exec_bounded(30, &[incus.clone(), query.clone(), format!("local:{path}")], 2 * 1024 * 1024)?;
                return if exit.code == Some(0) {
                    String::from_utf8(exit.stdout).map_err(|error| error.to_string())
                } else {
                    Err("not found".to_owned())
                };
            }
        }
        self.calls.borrow_mut().push(argv.to_vec());
        if argv == strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1?project=copies"]) {
            return Ok(json!({"type": self.kind, "status": self.status, "location": self.location, "expanded_config": self.config}).to_string());
        }
        if argv == strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(json!({"environment": {"server_name": "beast", "server_clustered": self.clustered}}).to_string());
        }
        if argv != strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1/state?project=copies"]) {
            return Err(format!("unexpected {argv:?}"));
        }
        self.states.set(self.states.get() + 1);
        if let Some((_, hook)) = self.hook.get().filter(|(at, _)| *at == self.states.get()) {
            hook(self);
        }
        let mut pids = self.pids.borrow_mut();
        let pid = if pids.len() > 1 { pids.remove(0) } else { pids[0] };
        Ok(json!({"status": self.status, "pid": pid}).to_string())
    }

    fn uts_hostname(&self, namespace: std::os::fd::BorrowedFd<'_>, name: Option<&str>) -> Result<String, String> {
        self.joined.borrow_mut().push(rustix::fs::fstat(namespace).map_err(|error| error.to_string())?.st_ino);
        if let Some(name) = name.filter(|_| !self.lost) {
            name.clone_into(&mut self.uts.borrow_mut());
        }
        Ok(self.uts.borrow().clone())
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        if let [program, query, path] = argv {
            if let Some(path) = path.strip_prefix("local:") {
                self.cli_queries.set(self.cli_queries.get() + 1);
                return self.run(0, &[program.clone(), query.clone(), path.to_owned()]);
            }
        }
        self.exec(0, argv, None).and_then(|answer| {
            if answer.code == Some(0) {
                String::from_utf8(answer.stdout).map_err(|error| error.to_string())
            } else {
                Err("guest command failed".to_owned())
            }
        })
    }

    fn exec(&self, _seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        if argv.last().map(String::as_str) == Some("http://127.0.0.1:8080/api/auth/session")
            && stdin != Some(b"Authorization: Bearer disposable-session-token\n".as_slice())
        {
            return Err("wrong session authorization input".to_owned());
        }
        let command = self.command.ok_or_else(|| format!("no incus exec call may run: {argv:?}"))?;
        self.calls.borrow_mut().push(argv.to_vec());
        command(self, argv)
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        std::boxed::Box::new(Native(self))
    }
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

#[test]
fn guarded_guest_file_replaces_and_deletes_only_the_admitted_revision() {
    let guest = Box::new();
    let path = guest.guest("/etc/live.conf");
    std::fs::write(&path, "original").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    guest.write("/proc/4242/uid_map", format!("0 {} 1\n", meta.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("0 {} 1\n", meta.gid()).as_bytes());
    guest.write("/candidate", b"desired");
    let revision = |bytes| json!({"sha256": crate::sha256(bytes), "uid": 0, "gid": 0, "mode": "0644"});
    let mut write = json!({
        "state": "file", "at": at(), "path": "/etc/live.conf", "content": {"node_file": "/candidate"},
        "owner": {"uid": 0, "gid": 0, "mode": "0644"}, "from_revision": revision(b"foreign"),
    });
    assert_eq!(crate::file_ensure(&guest, &write).unwrap_err().code, "owned_revision_conflict");
    assert_eq!(std::fs::read(&path).unwrap(), b"original");
    write["from_revision"] = revision(b"original");
    assert_eq!(crate::file_ensure(&guest, &write), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &write), Ok(0));
    let mut delete = json!({"state": "absent", "at": at(), "path": "/etc/live.conf", "from_revision": revision(b"original")});
    assert_eq!(crate::file_ensure(&guest, &delete).unwrap_err().code, "owned_revision_conflict");
    delete["from_revision"] = revision(b"desired");
    assert_eq!(crate::file_ensure(&guest, &delete), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &delete), Ok(0));
    let fields = write.as_object_mut().unwrap();
    fields.remove("from_revision");
    fields.insert("expect_absent".to_owned(), true.into());
    std::os::unix::fs::symlink("/candidate", &path).unwrap();
    assert_eq!(crate::file_ensure(&guest, &write).unwrap_err().code, "owned_revision_conflict");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(crate::file_ensure(&guest, &write), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &write), Ok(0));
}

#[test]
fn guest_service_file_prefix_reports_only_metadata() {
    let guest = Box::new();
    let path = guest.guest("/etc/live.conf");
    let bytes = b"# Marker\nkey=private-value\n";
    std::fs::write(&path, bytes).unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    guest.write("/proc/4242/uid_map", format!("0 {} 1\n", meta.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("0 {} 1\n", meta.gid()).as_bytes());
    let answer = file_read(&guest, &json!({"at": at(), "path": "/etc/live.conf", "prefix": "# Marker\n"})).unwrap();
    let answer = serde_json::to_value(answer).unwrap();
    assert_eq!(answer["prefix_matches"], true);
    assert_eq!(answer["sha256"], crate::sha256(bytes));
    assert!(!answer.to_string().contains("private-value"));
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/other", path).unwrap();
    let answer = file_read(&guest, &json!({"at": at(), "path": "/etc/live.conf", "prefix": "# Marker\n"})).unwrap();
    let answer = serde_json::to_value(answer).unwrap();
    assert_eq!(answer["type"], "symlink");
    assert_eq!(answer["prefix_matches"], false);
    assert!(answer["sha256"].is_null());
}

fn fifo(path: &Path) {
    rustix::fs::mknodat(rustix::fs::CWD, path, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0).expect("a FIFO");
}

/// Every check the container must pass, each failing before any action: neither the file nor the kernel name changes.
#[test]
fn a_container_that_is_not_local_running_and_verified_is_refused_before_any_action() {
    // What a refused order must leave alone: the container's `/etc/hostname` and the kernel name in its UTS namespace.
    let changed = |made: &Box| made.guest("/etc/hostname").symlink_metadata().is_ok() || *made.uts.borrow() != "old";
    // A clustered server: the instance's location must be this server's own name.
    for (location, outcome) in [("beast", Ok(2)), ("other", Err("hostname.ensure_failed")), ("", Err("hostname.ensure_failed"))] {
        let mut made = Box::new();
        made.clustered = true;
        made.location = location;
        assert_eq!(hostname(&made, "copy-1"), outcome, "{location}");
        assert_eq!(changed(&made), outcome.is_ok(), "{location}");
    }
    // A virtual machine, an instance that does not run, and a pid in another instance's payload cgroup, in a cgroup whose
    // name only starts with the payload's, or in the Node's own.
    let mut vm = Box::new();
    vm.kind = "virtual-machine";
    assert_eq!(hostname(&vm, "copy-1"), Err("hostname.ensure_failed"));
    assert_eq!(vm.queries(), 1, "only the instance query");
    let mut stopped = Box::new();
    stopped.status = "Stopped";
    assert_eq!(hostname(&stopped, "copy-1"), Err("hostname.ensure_failed"));
    assert!(!changed(&stopped));
    for cgroup in ["0::/lxc.payload.copies_other/init.scope\n", "0::/lxc.payload.copies_copy-10/init.scope\n", "0::/system.slice/sshd.service\n", "0::/lxc.payload.copy-1/init.scope\n", ""] {
        let made = Box::new();
        made.write("/proc/4242/cgroup", cgroup.as_bytes());
        assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"), "{cgroup}");
        assert!(!changed(&made), "{cgroup}");
    }
    // An init that shares the executor's mount or UTS namespace.
    for kind in ["mnt", "uts"] {
        let made = Box::new();
        std::fs::remove_file(made.path(&format!("/proc/4242/ns/{kind}"))).expect("rm");
        std::fs::hard_link(made.path(&format!("/proc/self/ns/{kind}")), made.path(&format!("/proc/4242/ns/{kind}"))).expect("the same namespace");
        assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"), "{kind}");
        assert!(!changed(&made), "{kind}");
    }
    // An init that changed during the call fails it.
    let made = Box::new();
    *made.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"));
}

#[test]
fn the_payload_cgroup_is_project_qualified_outside_the_default_project() {
    let made = Box::new();
    made.write("/proc/4242/cgroup", b"0::/lxc.payload.copy-1/init.scope\n");
    let order = json!({"hostname": "copy-1", "at": {"instance": {"project": "default", "name": "copy-1"}}});
    // The fake answers only the `copies` project, so the call fails on its query; the cgroup rule itself is checked here.
    assert_eq!(hostname_ensure(&made, &order).map_err(|failure| failure.code), Err("hostname.ensure_failed"));
    assert!(crate::guest::payload_cgroup(b"0::/lxc.payload.copy-1/init.scope\n", "lxc.payload.copy-1"));
    assert!(crate::guest::payload_cgroup(b"0::/lxc.payload.copies_copy-1\n", "lxc.payload.copies_copy-1"));
    assert!(!crate::guest::payload_cgroup(b"0::/lxc.monitor.copy-1\n", "lxc.payload.copy-1"));
    assert!(!crate::guest::payload_cgroup(b"1:name=systemd:/lxc.payload.copy-1\n", "lxc.payload.copy-1"));
}

#[test]
fn file_read_sealed_at_reads_only_a_plain_file_through_the_verified_parent() {
    let made = Box::new();
    let key = super::row2_tests::recipient();
    let sealed = |path: &str| json!({"path": path, "at": at(), "content": {"offset": 0, "length": 32768}, "seal_to": key});
    let read = |path: &str| file_read(&made, &sealed(path)).map(|read| serde_json::to_string(&read).expect("JSON")).map_err(|failure| (failure.code, failure.detail));
    let secret = "DB_PASSWORD=marker-7f3a\n";
    std::fs::write(made.guest("/srv/.env"), secret).expect("the file");
    // The instance maps its uid and gid 1000 to the file's host owner.
    let meta = std::fs::metadata(made.guest("/srv/.env")).expect("the file");
    made.write("/proc/4242/uid_map", format!("1000 {} 1\n", meta.uid()).as_bytes());
    made.write("/proc/4242/gid_map", format!("1000 {} 1\n", meta.gid()).as_bytes());
    let answer = read("/srv/.env").expect("sealed");
    assert!(answer.contains("\"sealed\":") && !answer.contains("marker-7f3a") && !answer.contains("base64"), "{answer}");
    let opened = super::row2_tests::open(&answer);
    assert_eq!(opened, secret.as_bytes());
    // The answer names the file's owner and group as the instance sees them, and its mode, so a caller can require the owner
    // as a Node guard does.
    let fields: serde_json::Value = serde_json::from_str(&answer).expect("JSON");
    assert_eq!((fields["uid"].as_u64(), fields["gid"].as_u64()), (Some(1000), Some(1000)), "{answer}");
    assert_eq!(fields["mode"], format!("{:04o}", meta.mode() & 0o7777));
    assert_eq!(read("/srv/missing"), Ok(json!({"state": "absent"}).to_string()));
    // A link at the path, to a file inside or out, a folder, a FIFO and a file past 1 MiB are refused, quoting nothing.
    std::os::unix::fs::symlink("/srv/.env", made.guest("/srv/linked")).expect("a link");
    std::fs::create_dir(made.guest("/srv/dir")).expect("a folder");
    fifo(&made.guest("/srv/fifo"));
    std::fs::write(made.guest("/srv/large"), vec![b'x'; 1024 * 1024 + 1]).expect("large");
    for path in ["/srv/linked", "/srv/dir", "/srv/fifo", "/srv/large"] {
        let (code, detail) = read(path).expect_err(path);
        assert_eq!((code, detail.as_str()), ("file.read_failed", "the sealed read failed at the guest read"), "{path}");
    }
    // A link on the way is never followed.
    std::os::unix::fs::symlink("/srv", made.guest("/run/up")).expect("a link");
    assert_eq!(read("/run/up/.env").map_err(|(code, _)| code), Err("file.read_failed"));
    // Exactly 1 MiB is read.
    std::fs::write(made.guest("/srv/edge"), vec![b'x'; 1024 * 1024]).expect("edge");
    assert!(read("/srv/edge").is_ok());
}

#[test]
fn file_read_sealed_at_never_opens_a_fifo_for_reading() {
    // A FIFO with no writer would block an open for reading: the read answers at once because only its `O_PATH` is opened.
    let made = Box::new();
    fifo(&made.guest("/srv/.env"));
    let key = super::row2_tests::recipient();
    let started = std::time::Instant::now();
    let read = file_read(&made, &json!({"path": "/srv/.env", "at": at(), "content": {"offset": 0, "length": 8}, "seal_to": key}));
    assert_eq!(read.map_err(|failure| failure.code).err(), Some("file.read_failed"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn file_read_at_answers_a_socket_and_a_fifo_from_their_path_descriptor_without_opening_them() {
    let made = Box::new();
    let _listener = std::os::unix::net::UnixListener::bind(made.guest("/run/x.sock")).expect("a socket");
    std::fs::set_permissions(made.guest("/run/x.sock"), std::fs::Permissions::from_mode(0o660)).expect("mode");
    fifo(&made.guest("/run/pipe"));
    let meta = std::fs::symlink_metadata(made.guest("/run/x.sock")).expect("meta");
    made.write("/proc/4242/uid_map", format!("0 {} 1\n", meta.uid()).as_bytes());
    made.write("/proc/4242/gid_map", format!("0 {} 1\n", meta.gid()).as_bytes());
    let read = |input: Value| file_read(&made, &input).map(|read| serde_json::to_value(read).expect("JSON")).map_err(|failure| failure.code);
    let started = std::time::Instant::now();
    assert_eq!(read(json!({"path": "/run/x.sock", "at": at()})), Ok(json!({"state": "present", "type": "socket", "uid": 0, "gid": 0, "mode": "0660"})));
    // A FIFO with no writer would block an open for reading.
    assert_eq!(read(json!({"path": "/run/pipe", "at": at()})), Ok(json!({"state": "present", "type": "fifo", "uid": 0, "gid": 0, "mode": "0600"})));
    for path in ["/run/x.sock", "/run/pipe"] {
        assert_eq!(read(json!({"path": path, "at": at(), "content": {"offset": 0, "length": 1}})), Err("file.read_failed"), "{path}");
    }
    assert!(started.elapsed() < Duration::from_secs(5), "nothing is opened for reading");
    // A host id with no mapping reads as the overflow id, as `stat` inside the instance shows it.
    made.write("/proc/4242/uid_map", b"0 1000000 65536\n");
    made.write("/proc/4242/gid_map", b"0 1000000 65536\n");
    assert_eq!(read(json!({"path": "/run/x.sock", "at": at()})), Ok(json!({"state": "present", "type": "socket", "uid": 65534, "gid": 65534, "mode": "0660"})));
}

#[test]
fn file_read_filesystem_at_crosses_no_link_and_reads_the_entry_itself() {
    let made = Box::new();
    let read = |path: &str| file_read(&made, &json!({"path": path, "filesystem": true, "at": at()})).map(|read| serde_json::to_value(read).expect("JSON")).map_err(|failure| failure.code);
    assert!(read("/run/key").expect("present")["filesystem"].is_string());
    assert_eq!(read("/run/missing"), Ok(json!({"state": "absent"})));
    std::os::unix::fs::symlink("/run/key", made.guest("/run/link")).expect("a link");
    assert_eq!(read("/run/link"), Ok(json!({"state": "present", "type": "symlink"})));
    assert_eq!(read("/run/link/x"), Err("file.read_failed"));
}

fn hostname(made: &Box, name: &str) -> Result<u32, &'static str> {
    hostname_ensure(made, &json!({"hostname": name, "at": at()})).map_err(|failure| failure.code)
}

#[test]
fn hostname_at_writes_a_fresh_entry_renamed_over_etc_hostname_and_leaves_other_links_of_the_old_file() {
    let made = Box::new();
    let file = made.guest("/etc/hostname");
    std::fs::write(&file, b"old\n").expect("the file");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).expect("mode");
    std::fs::hard_link(&file, made.guest("/srv/other-name")).expect("a hard link");
    assert_eq!(hostname(&made, "copy-1"), Ok(2));
    assert_eq!(std::fs::read(&file).expect("new"), b"copy-1\n");
    assert_eq!(std::fs::metadata(&file).expect("meta").mode() & 0o7777, 0o640, "the mode is kept");
    assert_eq!(std::fs::read(made.guest("/srv/other-name")).expect("other"), b"old\n", "another hard link is never written");
    assert_eq!(*made.uts.borrow(), "copy-1");
    let theirs = std::fs::metadata(made.path("/proc/4242/ns/uts")).expect("the init's namespace").ino();
    assert!(made.joined.borrow().iter().all(|ino| *ino == theirs), "only through the init's pinned namespace");
    // Converged: nothing changes.
    assert_eq!(hostname(&made, "copy-1"), Ok(0));
    // A missing file is made with the owner of `/etc` and 0644; nothing is left under a temporary name.
    std::fs::remove_file(&file).expect("rm");
    assert_eq!(hostname(&made, "copy-1"), Ok(1));
    let meta = std::fs::metadata(&file).expect("made");
    let etc = std::fs::metadata(made.guest("/etc")).expect("etc");
    assert_eq!((meta.uid(), meta.gid(), meta.mode() & 0o7777), (etc.uid(), etc.gid(), 0o644));
    let left: Vec<_> = std::fs::read_dir(made.guest("/etc")).expect("etc").filter_map(Result::ok).map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with('.')).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn hostname_at_refuses_a_link_a_folder_a_fifo_or_a_large_file_at_etc_hostname_before_any_change() {
    let made = Box::new();
    let file = made.guest("/etc/hostname");
    std::fs::write(made.guest("/srv/target"), b"kept\n").expect("target");
    for setup in ["link", "folder", "fifo", "large"] {
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&file);
        match setup {
            "link" => std::os::unix::fs::symlink("/srv/target", &file).expect("a link"),
            "folder" => std::fs::create_dir(&file).expect("a folder"),
            "fifo" => fifo(&file),
            _ => std::fs::write(&file, vec![b'a'; 257]).expect("large"),
        }
        assert_eq!(hostname(&made, "copy-1"), Err("hostname.state_ambiguous"), "{setup}");
        assert_eq!(*made.uts.borrow(), "old", "{setup}: the kernel name is unchanged");
    }
    assert_eq!(std::fs::read(made.guest("/srv/target")).expect("kept"), b"kept\n");
}

#[test]
fn hostname_at_refuses_an_etc_reached_through_a_link_and_fails_a_lost_kernel_name_or_a_changed_init() {
    let made = Box::new();
    std::fs::create_dir_all(made.guest("/srv/etc")).expect("elsewhere");
    std::fs::rename(made.guest("/etc"), made.guest("/srv/real-etc")).expect("move");
    std::os::unix::fs::symlink("srv/etc", made.guest("/etc")).expect("a link");
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"));
    assert!(made.guest("/srv/etc/hostname").symlink_metadata().is_err());
    assert_eq!(*made.uts.borrow(), "old");
    let mut lost = Box::new();
    lost.lost = true;
    assert_eq!(hostname(&lost, "copy-1"), Err("hostname.not_converged"));
    let changed = Box::new();
    *changed.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(hostname(&changed, "copy-1"), Err("hostname.ensure_failed"));
}

/// Neither the file nor the kernel name changed: no write ran.
fn unwritten(made: &Box) {
    assert!(made.guest("/etc/hostname").symlink_metadata().is_err(), "/etc/hostname is not written");
    assert_eq!(*made.uts.borrow(), "old", "the kernel name is not set");
    let left: Vec<_> = std::fs::read_dir(made.guest("/etc")).expect("etc").filter_map(Result::ok).map(|entry| entry.file_name()).collect();
    assert!(left.is_empty(), "nothing is staged: {left:?}");
}

/// The init's pid that changed between the verification and the first write, or a pinned process that left the payload
/// cgroup, is refused before any write: the check runs before each write, through the pinned `/proc` folder.
#[test]
fn hostname_at_refuses_a_changed_pid_or_a_left_cgroup_before_any_write() {
    // The first state query verifies the init; the second, before the first write, names another pid.
    let changed = Box::new();
    *changed.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(hostname(&changed, "copy-1"), Err("hostname.ensure_failed"));
    unwritten(&changed);
    assert_eq!(changed.states.get(), 2, "refused at the check before the first write");
    // The same pid, but the process the pinned folder names is no longer in the payload cgroup.
    let moved = Box::new();
    moved.hook.set(Some((2, |made: &Box| made.write("/proc/4242/cgroup", b"0::/system.slice/sshd.service\n"))));
    assert_eq!(hostname(&moved, "copy-1"), Err("hostname.ensure_failed"));
    unwritten(&moved);
}

/// A pinned UTS namespace that is the executor's own is refused before any `setns`: at the verification, before each write,
/// and in the production thread itself.
#[test]
fn hostname_at_refuses_the_executor_s_own_uts_namespace_and_leaves_the_host_name() {
    // The executor's namespace becomes the one the pinned descriptor names after the verification, before the first write.
    let made = Box::new();
    made.hook.set(Some((2, |made: &Box| {
        std::fs::remove_file(made.path("/proc/self/ns/uts")).expect("rm");
        std::fs::hard_link(made.path("/proc/4242/ns/uts"), made.path("/proc/self/ns/uts")).expect("the same namespace");
    })));
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"));
    unwritten(&made);
    // The production `setns` thread refuses the executor's own namespace before it joins it: the Node's name is unchanged.
    let before = rustix::system::uname().nodename().to_owned();
    let own = std::fs::File::open("/proc/self/ns/uts").expect("the executor's own namespace");
    let refused = System::uts_hostname(&crate::NodeSystem::new("/nonexistent"), std::os::fd::AsFd::as_fd(&own), Some("renamed-node"));
    assert_eq!(refused, Err("the UTS namespace is the executor's own".to_owned()));
    assert_eq!(rustix::system::uname().nodename().to_owned(), before);
}

/// The staged entry is created exclusively: a name that is there, another hard link of a file or a link, fails and the file
/// it names is never written.
#[test]
fn a_staged_entry_never_reuses_a_name_that_is_there() {
    let made = Box::new();
    std::fs::write(made.guest("/srv/victim"), b"kept").expect("victim");
    std::fs::hard_link(made.guest("/srv/victim"), made.guest("/etc/.hostname.staged")).expect("a hard link");
    std::os::unix::fs::symlink("/srv/victim", made.guest("/etc/.hostname.linked")).expect("a link");
    let etc = rustix::fs::open(made.guest("/etc"), rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY, rustix::fs::Mode::empty()).expect("etc");
    let (uid, gid) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
    for name in [".hostname.staged", ".hostname.linked"] {
        assert!(crate::guest::stage(&made, &etc, name, b"evil\n", crate::Ids { uid, gid, mode: 0o644 }, None).is_err(), "{name}");
    }
    assert_eq!(std::fs::read(made.guest("/srv/victim")).expect("kept"), b"kept");
    assert!(crate::guest::stage(&made, &etc, ".hostname.fresh", b"new\n", crate::Ids { uid, gid, mode: 0o600 }, None).is_ok());
    assert_eq!(std::fs::metadata(made.guest("/etc/.hostname.fresh")).expect("fresh").mode() & 0o7777, 0o600);
}

/// Runs [`leaf_mounts_in_a_namespace`] in a new mount namespace, as `acl_hard_links` does: a user namespace first, else root
/// through `sudo -n`. A host with neither fails: the mount proof is never skipped.
#[test]
fn a_regular_file_bind_mounted_at_the_leaf_is_refused_by_the_sealed_read_and_the_hostname() {
    use std::fmt::Write as _;
    let test = std::env::current_exe().expect("the test binary");
    let inner = ["--exact", "guest_tests::leaf_mounts_in_a_namespace", "--ignored", "--nocapture", "--test-threads=1"];
    let mut tried = String::new();
    for launcher in [&["unshare", "--user", "--map-root-user", "--mount", "--"][..], &["sudo", "-n", "unshare", "--mount", "--propagation", "private", "--"][..]] {
        let held = std::process::Command::new(launcher[0]).args(&launcher[1..]).arg(&test).args(inner).output().expect("a launcher");
        let (out, err) = (String::from_utf8_lossy(&held.stdout), String::from_utf8_lossy(&held.stderr));
        if out.contains("bind mounts made") {
            assert!(held.status.success() && out.contains("1 passed"), "{launcher:?}: {out}{err}");
            return;
        }
        let _ = writeln!(tried, "{launcher:?}: {out}{err}");
    }
    panic!("no launcher could make the bind mounts:\n{tried}");
}

/// A regular file outside the container bind-mounted at `/srv/.env` and at `/etc/hostname`: neither is opened, read or
/// replaced.
#[test]
#[ignore = "runs inside the namespace that a_regular_file_bind_mounted_at_the_leaf_is_refused_by_the_sealed_read_and_the_hostname makes"]
fn leaf_mounts_in_a_namespace() {
    let made = Box::new();
    made.write("/outside", b"DB_PASSWORD=outside-marker\n");
    std::fs::write(made.guest("/srv/.env"), b"inner\n").expect("the leaf");
    std::fs::write(made.guest("/etc/hostname"), b"old\n").expect("the leaf");
    for point in ["/srv/.env", "/etc/hostname"] {
        assert!(std::process::Command::new("mount").arg("--bind").arg(made.path("/outside")).arg(made.guest(point)).status().expect("mount").success(), "{point}");
    }
    println!("bind mounts made");
    let key = super::row2_tests::recipient();
    let read = file_read(&made, &json!({"path": "/srv/.env", "at": at(), "content": {"offset": 0, "length": 64}, "seal_to": key}));
    assert_eq!(read.map_err(|failure| failure.code).err(), Some("file.read_failed"));
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.state_ambiguous"));
    assert_eq!(*made.uts.borrow(), "old", "the kernel name is unchanged");
    assert_eq!(std::fs::read(made.path("/outside")).expect("outside"), b"DB_PASSWORD=outside-marker\n");
    for point in ["/srv/.env", "/etc/hostname"] {
        assert!(std::process::Command::new("umount").arg(made.guest(point)).status().expect("umount").success(), "{point}");
    }
}

#[test]
fn guarded_guest_restart_requires_the_active_invocation_and_recovers_without_restarting_twice() {
    fn systemctl(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        let stdout = if argv.iter().any(|arg| arg == "--property=ControlGroup") {
            "/system.slice/test.service\n".to_owned()
        } else if argv.ends_with(&strings(&["/usr/bin/cat", "--",
            "/sys/fs/cgroup/system.slice/test.service/cgroup.stat",
            "/sys/fs/cgroup/system.slice/test.service/cgroup.procs"])) {
            "nr_descendants 0\nnr_dying_descendants 0\n4\n5\n".to_owned()
        } else if argv.iter().any(|arg| arg == "show") {
            format!("LoadState=loaded\nActiveState=active\nInvocationID={:032x}\nActiveEnterTimestampMonotonic=50\nMainPID=4\n", guest.invocation.get())
        } else if argv.ends_with(&strings(&["/usr/bin/systemctl", "try-restart", "--no-block", "--", "test.service"])) {
            guest.invocation.set(guest.invocation.get() + 1);
            String::new()
        } else {
            return Err("unexpected guest command".to_owned());
        };
        Ok(Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(systemctl);
    let note = RefCell::new(None);
    let store = |value: &Value| {
        note.replace(Some(value.clone()));
        Ok(())
    };
    let mut input = json!({"at": at(), "unit": "test.service", "expect_invocation": format!("{:032x}", 2), "budget_ms": 5000});
    assert_eq!(crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &store).err().map(|error| error.code), Some("unit.invocation_changed"));
    assert!(note.borrow().is_none());

    input["expect_invocation"] = json!(format!("{:032x}", 1));
    let before_commit = |_record: &Value| {
        guest.invocation.set(2);
        Ok(())
    };
    assert_eq!(crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &before_commit).err().map(|error| error.code), Some("unit.invocation_changed"));

    guest.invocation.set(1);
    input["expect_members"] = json!([4]);
    let busy = crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &store);
    assert_eq!(busy.err().map(|error| error.code), Some("unit.members_changed"));
    assert_eq!(guest.invocation.get(), 1);
    input["expect_members"] = json!([4, 5]);
    let result = crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &store).expect("restart");
    assert_eq!(serde_json::from_str::<Value>(&result).expect("JSON")["state"], "restarted");
    let result = crate::unit_restart(&guest, &input, crate::Attempt::Recovered(note.borrow().as_ref()), &|_| Err("no new note".to_owned())).expect("recover");
    assert_eq!(serde_json::from_str::<Value>(&result).expect("JSON")["state"], "recovered");
    assert_eq!(guest.invocation.get(), 2);

    let replaced = format!("4242 (init) S{} 98766\n", " 0".repeat(18));
    guest.write("/proc/4242/stat", replaced.as_bytes());
    let reused_pid = crate::unit_restart(&guest, &input, crate::Attempt::Recovered(note.borrow().as_ref()), &store);
    assert_eq!(reused_pid.err().map(|error| error.code), Some("unit.restart_unresolved"));

    std::fs::create_dir(guest.path("/proc/5151/root")).expect("replacement guest root");
    *guest.pids.borrow_mut() = vec![5151];
    let outcome = crate::unit_restart(&guest, &input, crate::Attempt::Recovered(note.borrow().as_ref()), &store);
    assert_eq!(outcome.err().map(|error| error.code), Some("unit.restart_unresolved"));
}

#[test]
fn guest_process_facts_are_bound_to_the_same_active_invocation() {
    fn systemctl(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        let stdout = if argv.iter().any(|arg| arg == "--property=ControlGroup") {
            "/system.slice/test.service\n".to_owned()
        } else if argv.iter().any(|arg| arg == "/usr/bin/cat") {
            "nr_descendants 0\nnr_dying_descendants 0\n4\n5\n".to_owned()
        } else if argv.ends_with(&strings(&["/usr/bin/ps", "ww", "-o", "pid=,ppid=,sid=,tty=,comm=", "-p", "4,5"])) {
            if guest.invocation.get() == 2 {
                guest.invocation.set(3);
            }
            "4 1 4 ? server\n5 4 5 pts/0 worker\n".to_owned()
        } else if argv.iter().any(|arg| arg == "show") {
            format!("LoadState=loaded\nActiveState=active\nInvocationID={:032x}\nMainPID=4\n", guest.invocation.get())
        } else {
            return Err("unexpected guest command".to_owned());
        };
        Ok(Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(systemctl);
    let mut input = json!({"unit": "test.service", "processes": true, "budget_ms": 5000});
    assert_eq!(crate::unit_read(&guest, &input).unwrap_err().code, "host.input_invalid");
    input["at"] = at();
    let result: Value = serde_json::from_str(&crate::unit_read(&guest, &input).expect("facts")).expect("JSON");
    assert_eq!(result, json!({"invocation_id": format!("{:032x}", 1), "main_pid": 4, "processes": [
        {"pid":4,"ppid":1,"sid":4,"tty":"?","comm":"server"},
        {"pid":5,"ppid":4,"sid":5,"tty":"pts/0","comm":"worker"}
    ]}));
    guest.invocation.set(2);
    assert_eq!(crate::unit_read(&guest, &input).unwrap_err().code, "unit.members_unreadable");
}

#[test]
fn guest_file_stat_reports_exact_change_time_and_lstat_size() {
    let guest = Box::new();
    guest.write("/proc/4242/root/srv/source", b"fixture");
    let source = guest.guest("/srv/source");
    let link = guest.guest("/srv/link");
    std::os::unix::fs::symlink("source", &link).expect("a link");
    let mut input = json!({"at": at(), "revision": true, "path": "/srv/source"});
    let read = |input: &Value| serde_json::to_value(crate::file_stat(&guest, input).expect("stat")).expect("json");
    for (name, path, kind) in [
        ("/srv/source", source, "file"),
        ("/srv/link", link, "symlink"),
        ("/srv", guest.guest("/srv"), "directory"),
    ] {
        input["path"] = json!(name);
        let expected = path.symlink_metadata().expect("metadata");
        assert_eq!(read(&input), json!({
            "status": "revision", "kind": kind, "ctime_unix_seconds": expected.ctime(),
            "ctime_nanoseconds": expected.ctime_nsec(), "size": expected.len(),
        }));
    }

    input["path"] = json!("/srv/missing");
    assert_eq!(read(&input), json!({"status": "absent"}));
    input["path"] = json!("/srv/missing/source");
    assert_eq!(crate::file_stat(&guest, &input).unwrap_err().code, "file.stat_failed");
}

#[test]
fn guest_archive_publication_replaces_only_an_admitted_empty_workspace() {
    let guest = Box::new();
    let owner = std::fs::metadata(guest.guest("/srv")).expect("guest parent");
    guest.write("/proc/4242/uid_map", format!("1000 {} 1\n", owner.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("1001 {} 1\n", owner.gid()).as_bytes());
    guest.write("/source/marker", b"checkout bytes");
    let source = serde_json::to_value(crate::directory_read(&guest, &json!({"path": "/source"})).unwrap()).unwrap();
    let mut pack = json!({
        "source": "/source", "archive": "/checkout.tar", "format": "tar", "mode": "0600",
        "source_identity": source["identity"]
    });
    pack["source_identity"]["inode"] = json!(0);
    assert_eq!(crate::archive_pack(&guest, &pack).unwrap_err().code, "archive.pack_failed");
    assert!(!guest.path("/checkout.tar").exists());
    pack["source_identity"] = source["identity"].clone();
    let packed = crate::archive_pack(&guest, &pack).expect("pack fixture");
    let input = json!({
        "at": {"instance": {"project": "copies", "name": "copy-1"}},
        "archive": "/checkout.tar", "sha256": packed.sha256, "format": "tar",
        "destination": "/srv/workspace", "owner": {"uid": 1000, "gid": 1001, "mode": "0770"}
    });
    let mut bad = input.clone();
    bad["sha256"] = json!("0".repeat(64));
    assert_eq!(crate::archive_unpack_new(&guest, &bad).unwrap_err().code, "archive.digest_mismatch");
    assert!(!guest.guest("/srv/workspace").exists());
    let placeholder = guest.guest("/srv/workspace");
    std::fs::create_dir(&placeholder).expect("image workspace");
    let placeholder_inode = std::fs::metadata(&placeholder).unwrap().ino();
    assert_eq!(crate::archive_unpack_new(&guest, &input).unwrap_err().code, "archive.destination_occupied");
    let mut input = input;
    input["replace_empty"] = json!(true);
    {
        let _interrupt = crate::archive::Interrupt::before_commit();
        assert_eq!(crate::archive_unpack_new(&guest, &input).unwrap_err().code, "archive.unpack_failed");
        assert_eq!(std::fs::metadata(&placeholder).unwrap().ino(), placeholder_inode);
        assert_eq!(std::fs::read_dir(guest.guest("/srv")).unwrap().count(), 1);
    }
    let result = crate::archive_unpack_new(&guest, &input).expect("install archive");
    let evidence = serde_json::to_value(result).unwrap();
    assert_eq!(std::fs::read(guest.guest("/srv/workspace/marker")).unwrap(), b"checkout bytes");
    let installed = std::fs::metadata(guest.guest("/srv/workspace")).unwrap();
    assert_eq!(installed.permissions().mode() & 0o777, 0o770);
    assert_eq!(evidence["identity"]["inode"], installed.ino());
    assert_ne!(installed.ino(), placeholder_inode);
    assert_eq!(crate::archive_unpack_new(&guest, &input).unwrap_err().code, "archive.destination_occupied");
}

#[test]
fn guest_file_move_uses_the_admitted_account_and_verifies_publication() {
    fn move_file(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        if argv.get(4..10)
            != Some(strings(&["--user", "1000", "--group", "1001", "--cwd", "/"]).as_slice())
            || argv.get(11).map(String::as_str) != Some("local:copy-1")
            || !argv.ends_with(&strings(&[
                "/usr/bin/mv",
                "--no-copy",
                "-T",
                "--",
                "/srv/pending",
                "/srv/current",
            ]))
        {
            return Err(format!("unexpected guest move: {argv:?}"));
        }
        std::fs::rename(guest.guest("/srv/pending"), guest.guest("/srv/current"))
            .map_err(|error| error.to_string())?;
        Ok(Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(move_file);
    guest.write("/proc/4242/root/srv/pending", b"v2");
    guest.write("/proc/4242/root/srv/current", b"v1");
    let info = guest.guest("/srv/pending").metadata().expect("metadata");
    guest.write("/proc/4242/uid_map", format!("1000 {} 1\n", info.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("1001 {} 1\n", info.gid()).as_bytes());
    let mut input = json!({"at": at(), "state": "move", "path": "/srv/current", "staged": "/srv/pending",
        "sha256": crate::sha256(b"v2"), "uid": 1000, "gid": 1001});

    input["sha256"] = json!(crate::sha256(b"wrong"));
    assert_eq!(crate::file_ensure(&guest, &input).unwrap_err().code, "file.guest_move_failed");
    assert_eq!(std::fs::read(guest.guest("/srv/current")).expect("old live"), b"v1");

    input["sha256"] = json!(crate::sha256(b"v2"));
    assert_eq!(crate::file_ensure(&guest, &input).expect("publish"), 1);
    assert_eq!(std::fs::read(guest.guest("/srv/current")).expect("new live"), b"v2");
    assert!(!guest.guest("/srv/pending").exists());
    assert_eq!(crate::file_ensure(&guest, &input).expect("replay"), 0);
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "/usr/bin/mv")).count(), 1);
}

#[test]
fn guest_session_uses_the_admitted_account_and_returns_only_a_sealed_token() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use crypto_box::SecretKey;

    const TOKEN: &str = "disposable-session-token";
    fn conn(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        if argv.iter().any(|arg| arg == "/usr/bin/curl") {
            if !argv.iter().any(|arg| arg == "@-")
                || argv
                    .iter()
                    .any(|arg| arg.contains(TOKEN) || arg == "--disable-stdin")
                || argv.last().map(String::as_str) != Some("http://127.0.0.1:8080/api/auth/session")
            {
                return Err("unexpected guest session probe".to_owned());
            }
            let body = json!({"authenticated": guest.invocation.get() != 4,
                "expiresAt": "2026-12-02T15:12:05.038Z", "scopes": ["access:read"]});
            return Ok(Exit { code: Some(0), stdout: body.to_string().into_bytes(), stderr: Vec::new() });
        }
        if argv.get(4..10) != Some(strings(&["--user", "1000", "--group", "1001", "--cwd", "/"]).as_slice()) ||
            argv.get(11).map(String::as_str) != Some("local:copy-1") ||
            !argv.ends_with(&strings(&["--base-dir", "/home/test"])) {
            return Err("wrong execution account or state home".to_owned());
        }
        if argv.windows(2).any(|pair| pair == ["project", "add"]) {
            guest.write("/proc/4242/root/home/test/userdata/projects.json",
                br#"[{"workspaceRoot":"/srv","title":"Create fixture"}]"#);
            return Ok(Exit { code: Some(0), stdout: b"Added project project:fixture (Create fixture) at /srv\n".to_vec(), stderr: Vec::new() });
        }
        let stdout = if argv.iter().any(|arg| arg == "list") {
            if guest.invocation.get() == 2 { json!([{"subject": "request-1"}]) } else { json!([]) }
        } else if argv.iter().any(|arg| arg == "issue") {
            let subject = if guest.invocation.get() == 3 { "different-request" } else { "request-1" };
            guest.invocation.set(2);
            json!({"sessionId": "9d77ff10-6606-44f4-b5c3-927934dc8301", "token": TOKEN, "scopes": ["access:read"], "expiresAt": "2026-12-02T15:12:05.038Z", "subject": subject})
        } else {
            return Err("unexpected guest command".to_owned());
        };
        Ok(Exit { code: Some(0), stdout: stdout.to_string().into_bytes(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(conn);
    let binary = guest.guest("/opt/conn-server");
    std::fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary directory");
    std::fs::write(&binary, b"fixture").expect("binary");
    for path in [&binary, binary.parent().expect("binary parent")] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("trusted permissions");
    }
    let meta = binary.metadata().expect("metadata");
    guest.write("/proc/4242/uid_map", format!("0 {} 1\n1000 {} 1\n", meta.uid(), meta.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("0 {} 1\n1001 {} 1\n", meta.gid(), meta.gid()).as_bytes());
    guest.write("/proc/4242/root/home/test/userdata/environment-id", b"fixture-env\n");
    let key = SecretKey::from([9; 32]);
    let input = json!({"at": at(), "binary": "/opt/conn-server", "home": "/home/test", "uid": 1000, "gid": 1001, "environment_id": "fixture-env", "verify_port": 8080,
        "session": {"label": "test", "subject": "request-1", "scopes": ["access:read"], "ttl": "30d",
            "seal_to": STANDARD.encode(key.public_key().as_bytes())}});
    let session = crate::guest_session_issue(&guest, &input).expect("issue");
    assert_eq!(session.session_id, "9d77ff10-6606-44f4-b5c3-927934dc8301");
    assert!(!serde_json::to_string(&session).expect("receipt").contains(TOKEN));
    let opening = key.unseal(&STANDARD.decode(session.sealed).expect("base64")).expect("decrypt");
    assert_eq!(serde_json::from_slice::<Value>(&opening).expect("JSON"), json!({"token": TOKEN, "expires_at": "2026-12-02T15:12:05.038Z"}));
    let project = json!({"at": at(), "workspace":"/srv", "title":"Create fixture", "marker":"/home/test/userdata/t3-project",
        "server":{"binary":"/opt/conn-server", "home":"/home/test", "uid":1000, "gid":1001, "environment_id":"fixture-env"}});
    assert_eq!(crate::project_ensure(&guest, &project), Ok(1));
    assert_eq!(crate::project_ensure(&guest, &project), Ok(0));
    assert_eq!(std::fs::read(guest.guest("/home/test/userdata/t3-project")).expect("marker"),
        b"Added project project:fixture (Create fixture) at /srv\n");
    let second = crate::guest_session_issue(&guest, &input);
    assert_eq!(second.err().map(|error| error.code), Some("conn.session_issued"));

    let wrong = { let mut input = input.clone(); input["environment_id"] = json!("another-env"); input };
    let failed = crate::guest_session_issue(&guest, &wrong);
    assert_eq!(failed.err().map(|error| error.code), Some("conn.environment_changed"));

    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o666)).expect("make untrusted");
    let bad = crate::guest_session_issue(&guest, &input);
    assert_eq!(bad.err().map(|error| error.code), Some("conn.binary_untrusted"));
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "issue")).count(), 1);

    std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).expect("restore trusted permissions");
    guest.invocation.set(3);
    let wrong_subject = crate::guest_session_issue(&guest, &input).expect_err("wrong subject was issued");
    assert_eq!(wrong_subject.code, "conn.issue_outcome_unknown");
    assert!(!wrong_subject.detail.contains(TOKEN));
    assert_eq!(guest.cli_queries.get(), 0, "the guest lookup goes through the REST API only");
    assert!(guest.calls.borrow().iter().filter(|argv| argv.get(3).map(String::as_str) == Some("exec"))
        .all(|argv| argv.contains(&"--native".to_owned())), "every guest call goes through the exec API");
}

#[test]
fn stopped_guest_links_and_inventory_use_only_file_api() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        let success = |stdout: Vec<u8>| Ok(Exit { code: Some(0), stdout, stderr: Vec::new() });
        let error = |detail: String| Ok(Exit { code: Some(1), stdout: Vec::new(), stderr: detail.into_bytes() });
        let argv = if argv.first().is_some_and(|arg| arg == "/usr/bin/prlimit") {
            &argv[3..]
        } else {
            argv
        };
        let argv = argv.iter().map(String::as_str).collect::<Vec<_>>();
        let guest_path = |target: &str| guest.guest(target.strip_prefix("copy-1").expect("target"));
        match argv.as_slice() {
            ["/usr/bin/incus", "query", "local:/1.0/instances/copy-1/files?project=copies&path=%2Fsrv"] => {
                success(serde_json::to_vec(&["zeta", "link", "alpha"]).expect("names"))
            }
            ["/usr/bin/incus", "--project", "copies", "file", "pull", "--archive", target, dest] => {
                let source = guest_path(target);
                let metadata = match std::fs::symlink_metadata(&source) {
                    Ok(metadata) => metadata,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return error("Error: file does not exist".into()),
                    Err(err) => return Err(err.to_string()),
                };
                if metadata.is_dir() {
                    return error(format!("Error: mkdir {dest}: no such file"));
                }
                if metadata.is_symlink() {
                    if dest.contains("/none/held") {
                        return error(format!("Error: symlink local {dest}: no such file"));
                    }
                    std::os::unix::fs::symlink(std::fs::read_link(source).expect("source target"), dest)
                        .map_err(|err| err.to_string())?;
                    return success(Vec::new());
                }
                error(format!("Error: open {dest}: no such file"))
            }
            ["/usr/bin/incus", "--project", "copies", "file", "create", "--type=symlink", rest @ ..] => {
                let [target, link] = match rest {
                    ["--", target, link] => [target, link],
                    ["--force", "--", target, link] => {
                        std::fs::remove_file(guest_path(target)).map_err(|err| err.to_string())?;
                        [target, link]
                    }
                    _ => return Err("unexpected link operands".into()),
                };
                std::os::unix::fs::symlink(link, guest_path(target)).map_err(|err| err.to_string())?;
                success(Vec::new())
            }
            _ => Err("unexpected file API call".into()),
        }
    }

    let mut guest = Box::new();
    guest.status = "Stopped";
    guest.command = Some(command);
    std::fs::create_dir(guest.path("/tmp")).expect("scratch directory");
    let mut input = json!({"at":at(),"state":"link","path":"/srv/link","target":"../not-followed"});
    assert_eq!(crate::file_ensure(&guest, &input), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &input), Ok(0));
    input["target"] = json!("next");
    assert_eq!(crate::file_ensure(&guest, &input), Ok(1));

    let read = |path, entries: Value| {
        let mut entries = entries;
        entries["allow_stopped"] = json!(true);
        let input = json!({"at":at(),"path":path,"entries":entries});
        serde_json::to_value(crate::file_read(&guest, &input).expect("inventory")).expect("json")
    };
    assert_eq!(read("/srv/link", json!({"limit":1})), json!({"state":"present","type":"symlink",
        "listing":{"state":"target","target":"next"}}));
    assert_eq!(read("/srv", json!({"limit":1,"after":"alpha"})), json!({"state":"present","type":"directory",
        "listing":{"state":"names","names":["link"],"truncated":true}}));
    assert_eq!(read("/srv", json!({"limit":1,"after":"link"})), json!({"state":"present","type":"directory",
        "listing":{"state":"names","names":["zeta"],"truncated":false}}));
    assert_eq!(guest.states.get(), 0, "inventory and links need no running guest");
}

#[test]
fn guest_metadata_changes_only_the_observed_inode_and_preserves_its_content() {
    let guest = Box::new();
    guest.write("/proc/4242/root/srv/source", b"fixture");
    let path = guest.guest("/srv/source");
    let before = path.metadata().unwrap();
    guest.write("/proc/4242/uid_map", format!("2750 {} 2\n", before.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("33 {} 1\n", before.gid()).as_bytes());
    let read = |path| {
        let input = json!({"at": at(), "revision": true, "metadata": true, "path": path});
        json!(crate::file_stat(&guest, &input).unwrap())["metadata"].clone()
    };
    let original = read("/srv/source");
    assert_eq!(original["uid"], 2750);
    assert_eq!(original["gid"], 33);
    assert_eq!(original["revision"]["inode"], before.ino());
    let mut order = json!({"at": at(), "state": "metadata", "path": "/srv/source", "mode": "0610",
        "from_revision": original["revision"]});
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), b"fixture");
    let after = path.metadata().unwrap();
    assert_eq!(after.ino(), before.ino());

    let updated = read("/srv/source");
    assert_eq!(updated["mode"], "0610");
    order["from_revision"] = updated["revision"].clone();
    // Two changes can share a filesystem clock tick. Supply a distinct ctime on the same inode.
    let mut stale = order.clone();
    stale["from_revision"]["ctime_nanoseconds"] = json!(after.ctime_nsec() ^ 1);
    for mode in [&updated["mode"], &original["mode"]] {
        stale["mode"] = mode.clone();
        let error = crate::file_ensure(&guest, &stale).expect_err("stale ctime");
        assert_eq!(error.code, "owned_revision_conflict");
    }
    assert_eq!(path.metadata().unwrap().mode(), after.mode());
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 0);

    std::fs::hard_link(&path, guest.guest("/srv/hard")).unwrap();
    let linked = read("/srv/source");
    assert_eq!(linked["links"], 2);
    order["from_revision"] = linked["revision"].clone();
    order["uid"] = json!(2751);
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");

    std::os::unix::fs::symlink("source", guest.guest("/srv/link")).unwrap();
    let link = read("/srv/link");
    order["from_revision"] = link["revision"].clone();
    order["path"] = json!("/srv/link");
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "host.input_invalid");
    assert_eq!(read("/srv/source")["mode"], "0610");

    let _socket = std::os::unix::net::UnixListener::bind(guest.guest("/srv/socket")).unwrap();
    order["path"] = json!("/srv/socket");
    order["from_revision"] = read("/srv/socket")["revision"].clone();
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "host.input_invalid");

    order["path"] = json!("/srv/source");
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");
}

#[test]
fn tcp_connect_at_refuses_a_guest_that_shares_the_hosts_network_namespace() {
    let rig = Box::new();
    rig.write("/proc/self/ns/net", b"host namespace identity");
    std::fs::hard_link(rig.path("/proc/self/ns/net"), rig.path("/proc/4242/ns/net"))
        .expect("shared namespace identity");
    let input = json!({
        "source": "127.0.0.1",
        "destination": "127.0.0.1:99",
        "budget_ms": 5000,
        "connect_ms": 1000,
        "at": {"instance": {"project": "copies", "name": "copy-1"}},
    });
    let failure = crate::tcp_connect_read(&rig, &input).expect_err("shared namespace");
    assert_eq!(failure.code, "tcp.connect.read_failed");
    assert_eq!(rig.queries(), 3);
}

#[test]
fn dotenv_names_match_the_sync_helpers_assignment_rule() {
    let names = crate::read::dotenv_names(b"A=1\n  export B = 2\n\tC\t=3\n# D=4\nexportE=5\n1F=6\nG\nH =\nA=again\n x y=1\n");
    assert_eq!(names, ["A", "B", "C", "H", "exportE"]);
}

#[test]
fn file_read_dotenv_keys_at_answers_names_owner_and_mode_but_no_value() {
    let made = Box::new();
    std::fs::write(made.guest("/srv/.env"), "SECRET=marker-7f3a\nexport APP_URL=x\n").expect("the file");
    let meta = std::fs::metadata(made.guest("/srv/.env")).expect("the file");
    made.write("/proc/4242/uid_map", format!("1000 {} 1\n", meta.uid()).as_bytes());
    made.write("/proc/4242/gid_map", format!("1000 {} 1\n", meta.gid()).as_bytes());
    let read = |path: &str| file_read(&made, &json!({"path": path, "at": at(), "dotenv_keys": true}))
        .map(|read| serde_json::to_value(read).expect("JSON")).map_err(|failure| failure.code);
    let answer = read("/srv/.env").expect("read");
    assert!(!answer.to_string().contains("marker-7f3a"), "{answer}");
    assert_eq!(answer, json!({"state": "present", "type": "file", "uid": 1000, "gid": 1000,
        "mode": format!("{:04o}", meta.mode() & 0o7777), "sha256": crate::sha256(b"SECRET=marker-7f3a\nexport APP_URL=x\n"),
        "keys": ["APP_URL", "SECRET"]}));
    assert_eq!(read("/srv/missing"), Ok(json!({"state": "absent"})));
    std::fs::create_dir(made.guest("/srv/dir")).expect("a folder");
    std::os::unix::fs::symlink("/srv/.env", made.guest("/srv/linked")).expect("a link");
    for path in ["/srv/dir", "/srv/linked"] {
        assert_eq!(read(path), Err("file.read_failed"), "{path}");
    }
    assert_eq!(file_read(&made, &json!({"path": "/srv/.env", "dotenv_keys": true})).unwrap_err().code, "host.input_invalid");
}

