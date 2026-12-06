use std::fs;
use std::net::Ipv4Addr;
use std::os::unix::fs::symlink;
use std::path::Path;

use serde_json::{json, Value};

use super::{
    cgroup_busy_read, tcp_listen_read, user_tty_read, CgroupBusy, Failure, Listener, System,
    TcpListen, TtyActivity,
};

const MOUNT: &str =
    "36 25 0:30 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw\n";
const CGROUP: &str = "/sys/fs/cgroup/system.slice/web.service";
const SECRET_CMDLINE: &str = "SECRET_CMDLINE";
const SECRET_ENV: &str = "SECRET_ENV";

struct Scratch(tempfile::TempDir);

impl Scratch {
    fn new() -> Self {
        let scratch = Self(tempfile::tempdir().expect("root"));
        scratch.file("proc/7/mountinfo", MOUNT);
        symlink("7", scratch.path("proc/self")).expect("self");
        scratch
    }

    fn file(&self, path: &str, content: &str) {
        self.bytes(path, content.as_bytes());
    }

    fn bytes(&self, path: &str, content: &[u8]) {
        let dest = self.path(path);
        fs::create_dir_all(dest.parent().expect("parent")).expect("dir");
        fs::write(&dest, content).expect("write");
    }

    fn link(&self, path: &str, target: &str) {
        let dest = self.path(path);
        fs::create_dir_all(dest.parent().expect("parent")).expect("dir");
        symlink(target, dest).expect("link");
    }
}

impl System for Scratch {
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunClean)
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("ran {argv:?}"))
    }

    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("ran {argv:?}"))
    }

    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("ran {argv:?}"))
    }

    fn run_clean(&self, _: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("ran {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("read blob {sha256}"))
    }
}

fn member(scratch: &Scratch, pid: u32, session: u32, tty: u32, cgroup: &str) {
    scratch.file(&format!("proc/{pid}/cgroup"), &format!("0::{cgroup}\n"));
    scratch.file(
        &format!("proc/{pid}/stat"),
        &format!("{pid} (name) S 1 {pid} {session} {tty} {pid}\n"),
    );
    scratch.file(&format!("proc/{pid}/cmdline"), SECRET_CMDLINE);
    scratch.file(&format!("proc/{pid}/environ"), SECRET_ENV);
}

fn encode_tty(major: u32, minor: u32) -> u32 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

fn tcp_line(ip: Ipv4Addr, port: u16, state: u8, inode: u64) -> String {
    let octets = ip.octets();
    format!("   0: {:02X}{:02X}{:02X}{:02X}:{port:04X} 00000000:0000 {state:02X} 00000000:00000000 00:00000000 00000000 0 0 {inode} 1 0 100 0 0 10 0\n", octets[3], octets[2], octets[1], octets[0])
}

fn listen(ip: Ipv4Addr, port: u16, inode: u64) -> String {
    tcp_line(ip, port, 0x0a, inode)
}

fn cgroup_input() -> Value {
    json!({"path": CGROUP})
}

fn no_secret(value: &impl serde::Serialize) {
    let text = serde_json::to_string(value).expect("json");
    assert!(!text.contains(SECRET_CMDLINE), "{text}");
    assert!(!text.contains(SECRET_ENV), "{text}");
}

fn code(result: Result<impl std::fmt::Debug, Failure>) -> &'static str {
    result.expect_err("invalid").code
}

#[test]
fn a_cgroup_with_a_live_member_is_busy() {
    let scratch = Scratch::new();
    let tty = encode_tty(136, 0);
    member(&scratch, 42, 42, tty, "/system.slice/web.service");
    scratch.file(&format!("{CGROUP}/cgroup.procs"), "42\n");
    let answer = cgroup_busy_read(&scratch, &cgroup_input()).expect("read");
    assert_eq!(answer, CgroupBusy::Busy);
    assert_eq!(
        cgroup_busy_read(&scratch, &cgroup_input()).expect("repeat"),
        answer
    );
    no_secret(&answer);
}

#[test]
fn a_cgroup_with_no_member_is_idle() {
    let scratch = Scratch::new();
    scratch.file(&format!("{CGROUP}/cgroup.procs"), "\n");
    assert_eq!(
        cgroup_busy_read(&scratch, &cgroup_input()).expect("read"),
        CgroupBusy::Idle
    );
}

#[test]
fn a_cgroup_member_that_has_disappeared_is_idle() {
    let scratch = Scratch::new();
    scratch.file(&format!("{CGROUP}/cgroup.procs"), "42\n");
    assert_eq!(
        cgroup_busy_read(&scratch, &cgroup_input()).expect("read"),
        CgroupBusy::Idle,
        "a listed pid with no process is not busy"
    );
}

#[test]
fn a_member_under_a_subtree_bind_is_busy() {
    let scratch = Scratch::new();
    scratch.file(
        "proc/7/mountinfo",
        "36 25 0:30 /system.slice/web.service /run/service rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw\n",
    );
    member(&scratch, 42, 42, 0, "/system.slice/web.service");
    scratch.file("/run/service/cgroup.procs", "42\n");
    assert_eq!(
        cgroup_busy_read(&scratch, &json!({"path": "/run/service"})).expect("root"),
        CgroupBusy::Busy,
        "the mount root is the cgroup path, not the mount point"
    );
    member(&scratch, 42, 42, 0, "/system.slice/web.service/extra");
    scratch.file("/run/service/extra/cgroup.procs", "42\n");
    assert_eq!(
        cgroup_busy_read(&scratch, &json!({"path": "/run/service/extra"})).expect("child"),
        CgroupBusy::Busy,
        "a path under the bind keeps the mounted subtree root"
    );
    member(&scratch, 42, 42, 0, "/system.slice/other.service");
    assert_eq!(
        cgroup_busy_read(&scratch, &json!({"path": "/run/service"})).expect("moved"),
        CgroupBusy::Idle,
        "a member outside the mounted subtree has moved"
    );
}

#[test]
fn a_process_that_moved_to_another_cgroup_is_idle() {
    let scratch = Scratch::new();
    member(&scratch, 42, 42, 0, "/system.slice/other.service");
    scratch.file(&format!("{CGROUP}/cgroup.procs"), "42\n");
    assert_eq!(
        cgroup_busy_read(&scratch, &cgroup_input()).expect("read"),
        CgroupBusy::Idle
    );
}

#[test]
fn a_path_that_is_not_the_cgroup_is_absent() {
    let scratch = Scratch::new();
    member(&scratch, 42, 42, 0, "/system.slice/web.service");
    scratch.file("/var/not-a-cgroup/cgroup.procs", "42\n");
    let answer = cgroup_busy_read(&scratch, &json!({"path": "/var/not-a-cgroup"})).expect("read");
    assert_eq!(answer, CgroupBusy::Absent);
    scratch.link("/sys/fs/cgroup/system.slice/alias.service", "web.service");
    assert_eq!(
        cgroup_busy_read(
            &scratch,
            &json!({"path": "/sys/fs/cgroup/system.slice/alias.service"})
        )
        .expect("link"),
        CgroupBusy::Absent
    );
}

#[test]
fn a_listener_a_process_still_holds_is_reported() {
    let scratch = Scratch::new();
    let line = listen(Ipv4Addr::LOCALHOST, 80, 100);
    scratch.file("proc/7/net/tcp", &format!("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n{line}"));
    scratch.link("proc/42/fd/3", "socket:[100]");
    scratch.file("proc/42/cmdline", SECRET_CMDLINE);
    scratch.file("proc/42/environ", SECRET_ENV);
    let answer = tcp_listen_read(&scratch, &json!({"port": 80})).expect("read");
    assert_eq!(
        answer,
        TcpListen::Listening {
            listeners: vec![Listener {
                init_owned: None,
                address: "127.0.0.1".to_owned(),
                port: 80
            }]
        }
    );
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"address": "127.0.0.1:80"})).expect("address"),
        answer
    );
    no_secret(&answer);
}

#[test]
fn an_ipv6_listener_a_process_still_holds_is_reported() {
    let scratch = Scratch::new();
    // ::1 in /proc/net/tcp6, little-endian words.
    let line = "   0: 00000000000000000000000001000000:0050 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 200 1 0 100 0 0 10 0\n";
    scratch.file("proc/7/net/tcp6", line);
    scratch.link("proc/42/fd/4", "socket:[200]");
    let answer = tcp_listen_read(&scratch, &json!({"address": "[::1]:80"})).expect("read");
    assert_eq!(
        answer,
        TcpListen::Listening {
            listeners: vec![Listener {
                init_owned: None,
                address: "::1".to_owned(),
                port: 80
            }]
        }
    );
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"port": 80})).expect("port"),
        answer
    );
}

#[test]
fn a_port_with_no_listener_is_idle() {
    let scratch = Scratch::new();
    let established = tcp_line(Ipv4Addr::LOCALHOST, 80, 0x01, 100);
    scratch.file("proc/7/net/tcp", &established);
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"port": 80})).expect("read"),
        TcpListen::Idle
    );
}

#[test]
fn a_listener_whose_process_has_disappeared_is_idle() {
    let scratch = Scratch::new();
    scratch.file("proc/7/net/tcp", &listen(Ipv4Addr::LOCALHOST, 80, 100));
    scratch.file("proc/42/cmdline", SECRET_CMDLINE);
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"port": 80})).expect("read"),
        TcpListen::Idle,
        "a table row with no holder is not a listener"
    );
}

#[test]
fn the_wrong_port_or_address_is_idle() {
    let scratch = Scratch::new();
    scratch.file("proc/7/net/tcp", &listen(Ipv4Addr::LOCALHOST, 80, 100));
    scratch.link("proc/42/fd/3", "socket:[100]");
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"port": 9})).expect("port"),
        TcpListen::Idle
    );
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"address": "10.0.0.1:80"})).expect("address"),
        TcpListen::Idle
    );
}

#[test]
fn missing_tcp_tables_are_absent() {
    let scratch = Scratch::new();
    assert_eq!(
        tcp_listen_read(&scratch, &json!({"port": 80})).expect("read"),
        TcpListen::Absent
    );
}

#[test]
fn an_active_session_or_tty_is_reported() {
    let scratch = Scratch::new();
    let tty = encode_tty(136, 0);
    member(&scratch, 42, 7, tty, "/system.slice/web.service");
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 7})).expect("session"),
        TtyActivity::Active
    );
    let answer = user_tty_read(&scratch, &json!({"tty": "pts/0"})).expect("tty");
    assert_eq!(answer, TtyActivity::Active);
    assert_eq!(
        user_tty_read(&scratch, &json!({"tty": "pts/0"})).expect("repeat"),
        answer
    );
    no_secret(&answer);
}

#[test]
fn a_non_utf8_comm_keeps_the_session() {
    let scratch = Scratch::new();
    let tty = encode_tty(136, 0);
    let mut stat = b"42 (na".to_vec();
    stat.push(0xff);
    stat.extend(format!(")me) S 1 42 7 {tty} 42\n").into_bytes());
    scratch.bytes("proc/42/stat", &stat);
    scratch.file("proc/42/cmdline", SECRET_CMDLINE);
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 7})).expect("session"),
        TtyActivity::Active,
        "a non-UTF-8 comm keeps the numeric session"
    );
    assert_eq!(
        user_tty_read(&scratch, &json!({"tty": "pts/0"})).expect("tty"),
        TtyActivity::Active,
        "a non-UTF-8 comm keeps the numeric terminal"
    );
    no_secret(&TtyActivity::Active);
}

#[test]
fn an_oversized_stat_fails_the_read() {
    let scratch = Scratch::new();
    let mut stat = b"42 (".to_vec();
    stat.extend(std::iter::repeat_n(b'a', 9 * 1024));
    stat.extend(b") S 1 42 7 0 42\n");
    scratch.bytes("proc/42/stat", &stat);
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 7}))
            .expect_err("oversized")
            .code,
        "user.tty.read_failed"
    );
}

#[test]
fn an_unreadable_stat_fails_the_read() {
    let scratch = Scratch::new();
    scratch.file("proc/42/stat", "42 (name) not-a-stat\n");
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 7}))
            .expect_err("unreadable")
            .code,
        "user.tty.read_failed",
        "a stat that cannot be parsed is not a disappeared process"
    );
}

#[test]
fn a_session_nobody_holds_is_idle() {
    let scratch = Scratch::new();
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 7})).expect("read"),
        TtyActivity::Idle
    );
    assert_eq!(
        user_tty_read(&scratch, &json!({"tty": "pts/0"})).expect("tty"),
        TtyActivity::Idle
    );
}

#[test]
fn a_process_that_disappears_before_its_stat_is_read_is_idle() {
    let scratch = Scratch::new();
    scratch.file("proc/42/cmdline", SECRET_CMDLINE);
    fs::create_dir_all(scratch.path("proc/42")).expect("pid");
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 42})).expect("read"),
        TtyActivity::Idle,
        "the pid is not assumed to be the session"
    );
}

#[test]
fn the_wrong_session_or_tty_is_idle() {
    let scratch = Scratch::new();
    member(
        &scratch,
        42,
        7,
        encode_tty(136, 0),
        "/system.slice/web.service",
    );
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 99})).expect("session"),
        TtyActivity::Idle
    );
    assert_eq!(
        user_tty_read(&scratch, &json!({"tty": "pts/3"})).expect("tty"),
        TtyActivity::Idle
    );
}

#[test]
fn a_missing_proc_is_absent() {
    let scratch = Scratch(tempfile::tempdir().expect("root"));
    assert_eq!(
        user_tty_read(&scratch, &json!({"session": 7})).expect("read"),
        TtyActivity::Absent
    );
    assert_eq!(
        cgroup_busy_read(&scratch, &cgroup_input()).expect("cgroup"),
        CgroupBusy::Absent
    );
}

#[test]
fn a_refused_input_reads_nothing() {
    let scratch = Scratch::new();
    assert_eq!(
        code(cgroup_busy_read(&scratch, &json!({"path": "relative"}))),
        "host.input_invalid"
    );
    assert_eq!(
        code(cgroup_busy_read(
            &scratch,
            &json!({"path": "/sys/fs/cgroup/../service"})
        )),
        "host.input_invalid"
    );
    assert_eq!(
        code(cgroup_busy_read(
            &scratch,
            &json!(["/sys/fs/cgroup/service"])
        )),
        "host.input_invalid"
    );
    assert_eq!(
        code(cgroup_busy_read(
            &scratch,
            &json!({"path": "/sys/fs/cgroup/service", "extra": true})
        )),
        "host.input_invalid"
    );
    assert_eq!(
        code(tcp_listen_read(&scratch, &json!({"port": 0}))),
        "host.input_invalid"
    );
    assert_eq!(
        code(tcp_listen_read(
            &scratch,
            &json!({"port": 80, "address": "127.0.0.1:80"})
        )),
        "host.input_invalid"
    );
    assert_eq!(
        code(tcp_listen_read(
            &scratch,
            &json!({"address": "localhost:80"})
        )),
        "host.input_invalid"
    );
    assert_eq!(
        code(user_tty_read(
            &scratch,
            &json!({"session": 7, "tty": "pts/0"})
        )),
        "host.input_invalid"
    );
    assert_eq!(
        code(user_tty_read(&scratch, &json!({"tty": "pts/01"}))),
        "host.input_invalid"
    );
    assert_eq!(
        code(user_tty_read(&scratch, &json!({"session": 0}))),
        "host.input_invalid"
    );
}
