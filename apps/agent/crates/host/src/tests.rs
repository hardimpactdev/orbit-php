use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use serde_json::json;

use super::*;

mod acl_hard_links;
mod conditional;
mod json;
mod process_environment;
mod identity_network;
mod transient;

/// What a command answers: its exit code, `None` for a signal, and its output bytes.
type Answer = (Option<i32>, Vec<u8>);

/// An observer run before a scripted command answers, to inspect on-disk state while it runs.
type OnRun = Box<dyn Fn(&[String])>;

/// A scratch root: every user and group is the test's own, blobs live in a map, and commands are recorded and answered
/// by the first rule whose program they run.
struct Fake {
    root: tempfile::TempDir,
    blobs: BTreeMap<String, Vec<u8>>,
    fail: RefCell<Vec<&'static str>>,
    /// The error a scripted failure returns. `None` keeps the short default.
    fail_detail: RefCell<Option<String>>,
    answers: RefCell<Vec<(&'static str, String)>>,
    ran: RefCell<Vec<Vec<String>>>,
    /// The `set_xattr` call that fails, counted from 1.
    fail_set: std::cell::Cell<Option<usize>>,
    /// The `set_xattr` call after which the next attribute read fails, counted from 1.
    fail_read_after: std::cell::Cell<Option<usize>>,
    sets: std::cell::Cell<usize>,
    fail_next_read: std::cell::Cell<bool>,
    /// The test unit: enabled, running; `None` when systemd cannot be read.
    unit: RefCell<Option<(bool, bool)>>,
    /// An `ActiveState` systemd reports instead, such as a unit stuck `activating`.
    transition: RefCell<Option<&'static str>>,
    /// A program whose run stops the action, as a crash would.
    stop: RefCell<Option<&'static str>>,
    /// A program after whose run a folder turns read-only, so the next write in it fails.
    seal: RefCell<Option<(&'static str, std::path::PathBuf)>>,
    /// A destination and a file that it becomes a hard link to on the next user lookup, which a primitive makes between
    /// reading its input and changing the destination.
    relink: RefCell<Option<(std::path::PathBuf, std::path::PathBuf)>>,
    /// What `getent -- <database> <key>` answers, by `<database> <key>`: its exit code and output bytes. A key it does not hold
    /// exits 2.
    getent: RefCell<BTreeMap<String, Answer>>,
    /// The kernel's host name, the `set_hostname` calls made, and whether the next one fails or is ignored.
    kernel: RefCell<String>,
    hostname_sets: std::cell::Cell<usize>,
    hostname_fault: std::cell::Cell<Option<HostnameFault>>,
    /// Whether user and group lookups fail, as with no NSS, and the folders synced.
    lookups_down: std::cell::Cell<bool>,
    synced: RefCell<Vec<std::path::PathBuf>>,
    /// The groups the test's own account is in instead of its group, for an owner guard.
    own_groups: RefCell<Option<Vec<u32>>>,
    /// A path whose attribute reads fail with this error number, as on a file system without ACLs.
    unsupported: RefCell<Option<(&'static str, i32)>>,
    /// An observer run before a command answers.
    on_run: RefCell<Option<OnRun>>,
}

/// How the fake's next `set_hostname` misbehaves.
#[derive(Debug, Clone, Copy)]
enum HostnameFault {
    /// It fails, as a missing `CAP_SYS_ADMIN` would.
    Fail,
    /// It answers success and changes nothing.
    Ignore,
}

impl Fake {
    fn new() -> Self {
        Self { root: tempfile::tempdir().expect("a scratch root"), blobs: BTreeMap::new(), fail: RefCell::default(), fail_detail: RefCell::default(), answers: RefCell::default(), ran: RefCell::default(), fail_set: std::cell::Cell::default(), fail_read_after: std::cell::Cell::default(), sets: std::cell::Cell::default(), fail_next_read: std::cell::Cell::default(), unit: RefCell::new(Some((true, true))), transition: RefCell::default(), stop: RefCell::default(), seal: RefCell::default(), relink: RefCell::default(), getent: RefCell::default(), kernel: RefCell::new("before".to_owned()), hostname_sets: std::cell::Cell::default(), hostname_fault: std::cell::Cell::default(), lookups_down: std::cell::Cell::default(), synced: RefCell::default(), own_groups: RefCell::default(), unsupported: RefCell::default(), on_run: RefCell::default() }
    }

    fn put(&mut self, content: &[u8]) -> serde_json::Value {
        let digest = sha256(content);
        self.blobs.insert(digest.clone(), content.to_vec());
        json!({"blob": {"sha256": digest}})
    }

    fn write(&self, path: &str, content: &[u8]) {
        let dest = self.path(path);
        fs::create_dir_all(dest.parent().expect("a parent")).expect("parent folder");
        fs::write(&dest, content).expect("write");
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).expect("mode");
    }

    fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.path(path)).expect("read")
    }

    /// Turns the sealed folder read-only once its program runs.
    fn seal_after(&self, argv: &[String]) {
        if let Some((_, folder)) = self.seal.borrow().as_ref().filter(|(program, _)| argv.iter().any(|arg| arg == program)) {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).expect("seal");
        }
    }

    fn ran(&self, program: &str) -> usize {
        self.ran.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == program)).count()
    }
}

/// The test's own user and group: it owns its scratch files.
fn me() -> (u32, u32) {
    let own = tempfile::tempfile().expect("a file").metadata().expect("meta");
    (own.uid(), own.gid())
}

impl System for Fake {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunClean)
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunClean)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    #[expect(clippy::panic_in_result_fn, reason = "a scripted stop stands for a crash of the executor")]
    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push(argv.to_vec());
        if let Some(observe) = self.on_run.borrow().as_ref() {
            observe(argv);
        }
        assert!(!self.stop.borrow().is_some_and(|program| argv.iter().any(|arg| arg == program)), "the executor stopped");
        self.seal_after(argv);
        if self.fail.borrow().iter().any(|program| argv.iter().any(|arg| arg == program)) {
            return Err(self.fail_detail.borrow().clone().unwrap_or_else(|| "scripted failure".to_owned()));
        }
        if let Some((_, out)) = self.answers.borrow().iter().find(|(program, _)| argv.iter().any(|arg| arg == program)) {
            return Ok(out.clone());
        }
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        match words.iter().find(|arg| arg.starts_with('/') && (arg.ends_with("systemctl") || arg.ends_with("update-ca-certificates") || arg.ends_with("openssl"))) {
            Some(&"/usr/bin/systemctl") => {
                let mut unit = self.unit.borrow_mut();
                let Some((enabled, running)) = unit.as_mut() else { return Err("Failed to connect to bus".to_owned()) };
                let active = self.transition.borrow().unwrap_or(if *running { "active" } else { "inactive" });
                match words[1] {
                    "show" => Ok(format!("LoadState=loaded\nActiveState={active}\nUnitFileState={}\n", if *enabled { "enabled" } else { "disabled" })),
                    "enable" => { *enabled = true; Ok(String::new()) }
                    "disable" => { *enabled = false; Ok(String::new()) }
                    "start" => { *running = true; Ok(String::new()) }
                    "stop" => { *running = false; Ok(String::new()) }
                    _ => Ok(String::new()),
                }
            }
            Some(&"/usr/bin/openssl") => {
                let file = words.last().expect("a file");
                let file = if file.starts_with(&*self.root().to_string_lossy()) { Path::new(file).to_path_buf() } else { self.path(file) };
                // `verify -CAfile <bundle> <file>`: trusted when the bundle holds the file's certificate.
                if words.contains(&"verify") {
                    let squash = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).split_whitespace().collect::<String>().replace("-----BEGINCERTIFICATE-----", "").replace("-----ENDCERTIFICATE-----", "");
                    let held = squash(fs::read(&file).unwrap_or_default());
                    let named = words[words.iter().position(|arg| *arg == "-CAfile").expect("-CAfile") + 1];
                    let bundle = squash(fs::read(named).unwrap_or_default());
                    return if !held.is_empty() && bundle.contains(&held) { Ok(format!("{}: OK\n", file.display())) } else { Err(format!("error 20 at 0 depth lookup: unable to get local issuer certificate\nerror {}: verification failed", file.display())) };
                }
                match fs::read(file) {
                    Ok(bytes) if bytes.starts_with(b"-----BEGIN CERTIFICATE-----") => Ok(format!("{}\n", &sha256(&bytes)[..8])),
                    _ => Err("unable to load certificate".to_owned()),
                }
            }
            Some(&"/usr/sbin/update-ca-certificates") => {
                // Name links `<stem>.pem`, subject-hash links `<hash>.0` (the fake hash is the content's), and the bundle built
                // from every name link. `--fresh` drops every link first.
                let store = self.path("/usr/local/share/ca-certificates");
                let links = self.path("/etc/ssl/certs");
                fs::create_dir_all(&links).expect("links");
                for link in fs::read_dir(&links).expect("links") {
                    let link = link.expect("link").path();
                    let is_link = fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink());
                    if is_link && (words.contains(&"--fresh") || fs::metadata(&link).is_err()) { fs::remove_file(&link).expect("stale link"); }
                }
                let mut bundle = Vec::new();
                let mut certs: Vec<_> = fs::read_dir(&store).expect("store").map(|cert| cert.expect("cert").path()).collect();
                certs.sort();
                for cert in certs {
                    let name = cert.file_name().expect("name").to_string_lossy().into_owned();
                    if let Some(stem) = name.strip_suffix(".crt").filter(|stem| !stem.starts_with('.')) {
                        let bytes = fs::read(&cert).expect("cert");
                        let link = links.join(format!("{stem}.pem"));
                        if fs::symlink_metadata(&link).is_err() { std::os::unix::fs::symlink(&cert, &link).expect("link"); }
                        let hashed = links.join(format!("{}.0", &sha256(&bytes)[..8]));
                        if fs::symlink_metadata(&hashed).is_err() { std::os::unix::fs::symlink(&link, &hashed).expect("hash link"); }
                        bundle.extend_from_slice(&bytes);
                    }
                }
                fs::write(links.join("ca-certificates.crt"), bundle).expect("bundle");
                Ok(String::new())
            }
            _ => Ok(String::new()),
        }
    }

    fn status_input(&self, seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<(Option<i32>, Vec<u8>), String> {
        Ok(self.run(seconds, argv).map_or((Some(22), Vec::new()), |out| (Some(0), out.into_bytes())))
    }

    fn user(&self, name: &str) -> Result<u32, String> {
        if let Some((dest, source)) = self.relink.borrow_mut().take() {
            fs::remove_file(&dest).expect("remove the destination");
            fs::hard_link(source, dest).expect("relink");
        }
        if self.lookups_down.get() {
            return Err("lookups unavailable".to_owned());
        }
        Ok(match name {
            "ghost" => return Err("no user ghost".to_owned()),
            "web" => WEB,
            "other" => OTHER_USER,
            _ => me().0,
        })
    }

    fn groups(&self, name: &str) -> Result<Vec<u32>, String> {
        match name {
            "ghost" => Err("no user ghost".to_owned()),
            "other" => Ok(vec![TEAM, STAFF]),
            _ => Ok(self.own_groups.borrow().clone().unwrap_or_else(|| vec![me().1])),
        }
    }

    fn group(&self, name: &str) -> Result<u32, String> {
        if self.lookups_down.get() {
            return Err("lookups unavailable".to_owned());
        }
        match name {
            "ghost" => Err("no group ghost".to_owned()),
            "team" => Ok(TEAM),
            _ => Ok(me().1),
        }
    }

    fn xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        if self.fail_next_read.replace(false) {
            return Err(std::io::Error::other("scripted read failure"));
        }
        let at = fs::read_link(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&fd))).expect("descriptor path");
        if let Some((path, errno)) = self.unsupported.borrow().as_ref() {
            if at == self.path(path) {
                return Err(std::io::Error::from_raw_os_error(*errno));
            }
        }
        acl::read_xattr(fd, name)
    }

    fn set_xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
        self.sets.set(self.sets.get() + 1);
        if self.fail_set.get() == Some(self.sets.get()) {
            return Err(std::io::Error::other("scripted write failure"));
        }
        acl::write_xattr(fd, name, value)?;
        if self.fail_read_after.get() == Some(self.sets.get()) {
            self.fail_next_read.set(true);
        }
        Ok(())
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.run(seconds, argv)
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.ran.borrow_mut().push(argv.to_vec());
        let [program, dashes, database, key] = argv else { return Err("not a getent call".to_owned()) };
        if (program.as_str(), dashes.as_str()) != ("/usr/bin/getent", "--") {
            return Err("not a fixed getent argv".to_owned());
        }
        Ok(self.getent.borrow().get(&format!("{database} {key}")).cloned().unwrap_or((Some(2), Vec::new())))
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.run(u32::try_from(limit.as_secs()).unwrap_or(u32::MAX), argv)
    }

    fn root_ids(&self) -> (u32, u32) {
        me()
    }

    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.synced.borrow_mut().push(path.to_path_buf());
        fs::File::open(path)?.sync_all()
    }

    fn hostname(&self) -> Result<String, String> {
        Ok(self.kernel.borrow().clone())
    }

    fn set_hostname(&self, name: &str) -> Result<(), String> {
        self.hostname_sets.set(self.hostname_sets.get() + 1);
        match self.hostname_fault.take() {
            Some(HostnameFault::Fail) => Err("Operation not permitted".to_owned()),
            Some(HostnameFault::Ignore) => Ok(()),
            None => {
                name.clone_into(&mut self.kernel.borrow_mut());
                Ok(())
            }
        }
    }

    fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
        self.blobs.get(digest).cloned().ok_or_else(|| "missing".to_owned())
    }
}

fn owner() -> serde_json::Value {
    json!({"user": "someone", "group": "someone", "mode": "0644"})
}

fn apply(fake: &mut Fake, desired: &[u8], from: &[u8], validators: &serde_json::Value) -> Result<u32, Failure> {
    let content = fake.put(desired);
    let input = json!({
        "lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(from), "owner": owner()}],
        "validators": validators,
        "units": [{"unit": "web.service", "load": "reload"}],
    });
    config_apply(fake, &input)
}

fn lock_folder(fake: &Fake) {
    fs::create_dir_all(fake.path("/tmp-lock")).expect("lock folder");
}

#[test]
fn config_apply_writes_validates_and_reloads_then_repeats_without_change() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    assert_eq!(apply(&mut fake, b"new\n", b"old\n", &validators), Ok(1));
    assert_eq!(fake.read("/conf/site.conf"), b"new\n");
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o644);
    assert_eq!(fake.ran("validate"), 1);
    assert_eq!(fake.ran("reload"), 1);
    // A repeat finds the desired bytes, changes nothing, and still validates and reloads.
    assert_eq!(apply(&mut fake, b"new\n", b"old\n", &validators), Ok(0));
    assert_eq!(fake.ran("reload"), 2);
    // The lock file is the one the input names.
    assert!(fake.path("/tmp-lock/given.lock").exists());
}

#[test]
fn config_apply_refuses_a_file_that_holds_neither_digest() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"changed by someone else\n");
    let failure = apply(&mut fake, b"new\n", b"old\n", &json!([])).expect_err("a conflict");
    assert_eq!(failure.code, "owned_revision_conflict");
    assert_eq!(fake.read("/conf/site.conf"), b"changed by someone else\n");
    assert_eq!(fake.ran("reload"), 0);
}

#[test]
fn config_apply_puts_back_the_exact_prior_bytes_when_the_validator_fails() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("/usr/sbin/php-fpm8.4");
    let failure = apply(&mut fake, b"new\n", b"old\n", &json!([{"kind": "php-fpm", "version": "8.4", "fpm_config": "/conf/fpm.conf", "ini_scan_dir": ["/a", "/b"]}])).expect_err("a failed validation");
    assert_eq!(failure.code, "config.validate_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(fake.ran("reload"), 0);
    let argv = fake.ran.borrow().iter().find(|argv| argv.iter().any(|arg| arg == "/usr/sbin/php-fpm8.4")).cloned().expect("the validator ran");
    assert_eq!(argv, strings(&["/usr/bin/env", "PHP_INI_SCAN_DIR=/a:/b", "/usr/sbin/php-fpm8.4", "-t", "--fpm-config", "/conf/fpm.conf"]));
}

#[test]
fn config_apply_rolls_back_and_reloads_the_old_file_when_the_reload_fails() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("web.service");
    let failure = apply(&mut fake, b"new\n", b"old\n", &json!([{"kind": "dnsmasq", "conf_file": "/conf/dnsmasq.conf", "conf_dir": "/conf/dnsmasq.d", "skip_suffixes": [".dpkg-dist"]}])).expect_err("a failed reload");
    // The unit fails its recovery reload too, and the failure says so.
    assert_eq!(failure.code, "config.restore_failed");
    // The old bytes are back, and the unit loads them again.
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert_eq!(fake.ran("web.service"), 2);
    assert_eq!(fake.ran("/usr/sbin/dnsmasq"), 1);
    assert!(fake.ran.borrow().iter().any(|argv| argv == &strings(&["/usr/sbin/dnsmasq", "--test", "--conf-file=/conf/dnsmasq.conf", "--conf-dir=/conf/dnsmasq.d,.dpkg-dist"])), "dnsmasq checks the configuration the service loads");
}

#[test]
fn config_apply_checks_sudoers_with_visudo_keeps_the_prior_file_and_bounds_the_error() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/etc/sudoers.d/rule", b"old\n");
    let validator = json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"});
    let input = sudoers_order(&mut fake, b"root ALL=(ALL) NOPASSWD: ALL\n", Some(b"old\n"), &validator);
    assert_eq!(config_apply(&fake, &input), Ok(1));
    assert_eq!(fake.read("/etc/sudoers.d/rule"), b"root ALL=(ALL) NOPASSWD: ALL\n");
    assert_eq!(fs::metadata(fake.path("/etc/sudoers.d/rule")).expect("meta").mode() & 0o7777, 0o440);
    let ran = fake.ran.borrow().iter().find(|argv| argv.first().map(String::as_str) == Some("/usr/sbin/visudo")).cloned().expect("visudo ran");
    assert_eq!(&ran[..3], &strings(&["/usr/sbin/visudo", "-c", "-f"]));
    assert_eq!(ran.len(), 4);
    let staged = Path::new(&ran[3]);
    assert_ne!(staged, fake.path("/etc/sudoers.d/rule"));
    assert!(staged.starts_with(fake.path("/recovery")), "visudo checks a staged copy under recovery_dir");
    assert!(!staged.exists(), "the staged copy is removed after validation");
    // A repeat of the same settings changes nothing. The check still runs.
    assert_eq!(config_apply(&fake, &input), Ok(0));
    assert_eq!(fake.read("/etc/sudoers.d/rule"), b"root ALL=(ALL) NOPASSWD: ALL\n");
    assert_eq!(fake.ran("/usr/sbin/visudo"), 2);

    let mut refused = Fake::new();
    lock_folder(&refused);
    refused.write("/etc/sudoers.d/rule", b"old\n");
    for validator in [
        json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule", "command": "/bin/true"}),
        json!({"kind": "sudoers", "file": "rule"}),
        json!({"kind": "sudoers", "argv": ["-c"]}),
        json!({"kind": "sudoers", "file": "/etc/sudoers.d/other"}),
    ] {
        let order = sudoers_order(&mut refused, b"root ALL=(ALL) NOPASSWD: ALL\n", Some(b"old\n"), &validator);
        assert_eq!(config_apply(&refused, &order).expect_err("a caller command or a bad file").code, "host.input_invalid");
    }
    assert_eq!(refused.read("/etc/sudoers.d/rule"), b"old\n");
    assert!(refused.ran.borrow().is_empty(), "a refused order runs nothing");

    let mut invalid = Fake::new();
    lock_folder(&invalid);
    invalid.write("/etc/sudoers.d/rule", b"old\n");
    let noise = "syntax error near line 1\n".repeat(80);
    invalid.fail.borrow_mut().push("/usr/sbin/visudo");
    invalid.fail_detail.replace(Some(noise.clone()));
    let order = sudoers_order(&mut invalid, b"not sudoers\n", Some(b"old\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    let failure = config_apply(&invalid, &order).expect_err("visudo rejects the file");
    assert_eq!(failure.code, "config.validate_failed");
    assert_eq!(failure.detail, format!("{} [truncated]", &noise[..512]));
    assert!(!failure.detail.contains("not sudoers"));
    assert_eq!(invalid.read("/etc/sudoers.d/rule"), b"old\n");
    assert_eq!(fs::metadata(invalid.path("/etc/sudoers.d/rule")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(invalid.ran("/usr/sbin/visudo"), 1);
    assert!(fs::read_dir(invalid.path("/recovery")).expect("recovery").next().is_none());
}

#[test]
fn config_apply_never_writes_rejected_sudoers_to_the_live_path() {
    use std::rc::Rc;

    // Replacing an existing rule: while visudo runs, the live file still holds the working policy and same inode.
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/etc/sudoers.d/rule", b"old\n");
    let live = fake.path("/etc/sudoers.d/rule");
    let recovery = fake.path("/recovery");
    let dir_during = fake.path("/etc/sudoers.d");
    let before_ino = fs::metadata(&live).expect("meta").ino();
    let observed = Rc::new(std::cell::Cell::new(false));
    let seen = Rc::clone(&observed);
    let live_during = live.clone();
    let recovery_during = recovery.clone();
    *fake.on_run.borrow_mut() = Some(Box::new(move |argv| {
        if argv.first().map(String::as_str) == Some("/usr/sbin/visudo") {
            seen.set(true);
            assert_eq!(&argv[..3], &strings(&["/usr/sbin/visudo", "-c", "-f"]));
            assert_eq!(argv.len(), 4);
            let staged = Path::new(&argv[3]);
            assert_ne!(staged, live_during);
            assert!(staged.starts_with(&recovery_during), "staged file lives under recovery_dir");
            assert_eq!(fs::read(staged).expect("staged bytes"), b"not sudoers\n");
            assert_eq!(fs::metadata(staged).expect("staged meta").mode() & 0o7777, 0o600);
            assert_eq!(fs::read(&live_during).expect("live bytes"), b"old\n", "live file is untouched while visudo runs");
            let meta = fs::metadata(&live_during).expect("live meta");
            assert_eq!(meta.mode() & 0o7777, 0o640);
            assert_eq!(meta.ino(), before_ino, "live file was never replaced");
            let entries: Vec<_> = fs::read_dir(&dir_during).expect("sudoers.d").map(|entry| entry.expect("entry").file_name()).collect();
            assert_eq!(entries, vec![std::ffi::OsString::from("rule")], "nothing is staged beside the live sudoers file");
        }
    }));
    fake.fail.borrow_mut().push("/usr/sbin/visudo");
    let order = sudoers_order(&mut fake, b"not sudoers\n", Some(b"old\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    let failure = config_apply(&fake, &order).expect_err("visudo rejects invalid sudoers");
    assert_eq!(failure.code, "config.validate_failed");
    assert!(observed.get(), "visudo ran on the staged copy");
    assert_eq!(fake.read("/etc/sudoers.d/rule"), b"old\n");
    assert_eq!(fs::metadata(&live).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(fs::metadata(&live).expect("meta").ino(), before_ino, "live file was never replaced or restored");
    assert!(fs::read_dir(&recovery).expect("recovery").next().is_none(), "staged copy is cleaned up");

    // Creating a brand-new rule: rejected content never appears at the live path.
    let mut created = Fake::new();
    lock_folder(&created);
    fs::create_dir_all(created.path("/etc/sudoers.d")).expect("sudoers.d");
    let missing_live = created.path("/etc/sudoers.d/rule");
    let created_seen = Rc::new(std::cell::Cell::new(false));
    let seen_flag = Rc::clone(&created_seen);
    let missing_during = missing_live.clone();
    *created.on_run.borrow_mut() = Some(Box::new(move |argv| {
        if argv.first().map(String::as_str) == Some("/usr/sbin/visudo") {
            seen_flag.set(true);
            assert!(!missing_during.exists(), "rejected new sudoers file never exists at the live path");
            assert_eq!(fs::read(&argv[3]).expect("staged bytes"), b"not sudoers\n");
        }
    }));
    created.fail.borrow_mut().push("/usr/sbin/visudo");
    let new_order = sudoers_order(&mut created, b"not sudoers\n", None, &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    assert_eq!(config_apply(&created, &new_order).expect_err("rejected").code, "config.validate_failed");
    assert!(created_seen.get());
    assert!(!missing_live.exists());
    assert!(fs::read_dir(created.path("/recovery")).expect("recovery").next().is_none());

    // Interruption during visudo leaves the live file untouched and blocks no later order.
    let mut stopped = Fake::new();
    lock_folder(&stopped);
    stopped.write("/etc/sudoers.d/rule", b"old\n");
    let stopped_live = stopped.path("/etc/sudoers.d/rule");
    let stopped_ino = fs::metadata(&stopped_live).expect("meta").ino();
    *stopped.stop.borrow_mut() = Some("/usr/sbin/visudo");
    let bad = sudoers_order(&mut stopped, b"not sudoers\n", Some(b"old\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(&stopped, &bad))).is_err());
    assert_eq!(stopped.read("/etc/sudoers.d/rule"), b"old\n");
    assert_eq!(fs::metadata(&stopped_live).expect("meta").ino(), stopped_ino);
    *stopped.stop.borrow_mut() = None;
    let good = sudoers_order(&mut stopped, b"root ALL=(ALL) NOPASSWD: ALL\n", Some(b"old\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    assert_eq!(config_apply(&stopped, &good), Ok(1));
    assert_eq!(stopped.read("/etc/sudoers.d/rule"), b"root ALL=(ALL) NOPASSWD: ALL\n");
    assert!(fs::read_dir(stopped.path("/recovery")).expect("recovery").next().is_none());
}

#[test]
fn config_apply_checks_sudoers_includes_against_the_candidate_set() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/etc/sudoers.d/rule", b"old rule\n");
    fake.write("/etc/sudoers.d/other", b"old other\n");
    let rule = b"@include other\n";
    let other = b"root ALL=(ALL) NOPASSWD: ALL\n";
    let order = sudoers_files(&mut fake, &[SudoersFile { path: "/etc/sudoers.d/rule", bytes: rule, from: Some(b"old rule\n") }, SudoersFile { path: "/etc/sudoers.d/other", bytes: other, from: Some(b"old other\n") }], &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    let saw = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = std::rc::Rc::clone(&saw);
    *fake.on_run.borrow_mut() = Some(Box::new(move |argv| {
        if argv.first().map(String::as_str) == Some("/usr/sbin/visudo") {
            flag.set(true);
            let staged = Path::new(&argv[3]);
            assert_eq!(fs::read(staged).expect("staged rule"), b"@include other\n");
            assert_eq!(fs::read(staged.parent().expect("dir").join("other")).expect("staged sibling"), b"root ALL=(ALL) NOPASSWD: ALL\n");
        }
    }));
    assert_eq!(config_apply(&fake, &order), Ok(2));
    assert!(saw.get(), "visudo ran on the staged rule");
    assert_eq!(fake.read("/etc/sudoers.d/rule"), rule);
    assert_eq!(fake.read("/etc/sudoers.d/other"), other);

    // An absolute include names the other managed file. visudo is pointed at the staged copy; the sibling's proposed
    // bytes are staged at the same relative place, which the mount shows at the absolute path.
    let mut absolute = Fake::new();
    lock_folder(&absolute);
    absolute.write("/etc/sudoers.d/rule", b"old rule\n");
    absolute.write("/etc/sudoers.d/other", b"old other\n");
    let rule = b"@include /etc/sudoers.d/other\n";
    let proposed = b"root ALL=(ALL) NOPASSWD: /bin/ls\n";
    let during = std::rc::Rc::new(std::cell::Cell::new(false));
    let during_flag = std::rc::Rc::clone(&during);
    let live_rule = absolute.path("/etc/sudoers.d/rule");
    let live_other = absolute.path("/etc/sudoers.d/other");
    *absolute.on_run.borrow_mut() = Some(Box::new(move |argv| {
        if argv.first().map(String::as_str) == Some("/usr/sbin/visudo") {
            during_flag.set(true);
            let staged = Path::new(&argv[3]);
            assert_eq!(fs::read(staged).expect("staged rule"), b"@include /etc/sudoers.d/other\n");
            assert_eq!(fs::read(staged.parent().expect("dir").join("other")).expect("staged other"), b"root ALL=(ALL) NOPASSWD: /bin/ls\n");
            assert_eq!(fs::read(&live_rule).expect("live rule"), b"old rule\n");
            assert_eq!(fs::read(&live_other).expect("live other"), b"old other\n");
        }
    }));
    let order = sudoers_files(&mut absolute, &[SudoersFile { path: "/etc/sudoers.d/rule", bytes: rule, from: Some(b"old rule\n") }, SudoersFile { path: "/etc/sudoers.d/other", bytes: proposed, from: Some(b"old other\n") }], &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    assert_eq!(config_apply(&absolute, &order), Ok(2));
    assert!(during.get());
}

#[test]
fn config_apply_refuses_a_sudoers_include_outside_the_candidate_set() {
    let mut escaped = Fake::new();
    lock_folder(&escaped);
    escaped.write("/etc/sudoers.d/rule", b"old rule\n");
    for rule in [b"@include other\n".as_slice(), b"@include /etc/sudoers.d/other\n".as_slice(), b"#include /etc/passwd\n".as_slice(), b"@include \"unterminated\n".as_slice()] {
        let order = sudoers_order(&mut escaped, rule, Some(b"old rule\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
        let failure = config_apply(&escaped, &order).expect_err("an include outside the candidate set");
        assert_eq!(failure.code, "config.validate_failed", "{rule:?} -> {failure:?}");
    }
    assert_eq!(escaped.read("/etc/sudoers.d/rule"), b"old rule\n");
    assert_eq!(escaped.ran("/usr/sbin/visudo"), 0, "an escaping include is refused before visudo");
    assert_eq!(fs::metadata(escaped.path("/etc/sudoers.d/rule")).expect("meta").mode() & 0o7777, 0o640);

    // A comment that mentions include is not a directive. `#include` with a leading blank is a comment too.
    let mut comment = Fake::new();
    lock_folder(&comment);
    comment.write("/etc/sudoers.d/rule", b"old rule\n");
    let text = b"# @include /etc/passwd\n  #include /etc/passwd\nroot ALL=(ALL) NOPASSWD: ALL\n";
    let order = sudoers_order(&mut comment, text, Some(b"old rule\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    assert_eq!(config_apply(&comment, &order), Ok(1));
    assert_eq!(comment.ran("/usr/sbin/visudo"), 1);

    // `@includedir` reads every eligible file. One that the order does not name is outside the set.
    let mut directory = Fake::new();
    lock_folder(&directory);
    directory.write("/etc/sudoers.d/rule", b"old rule\n");
    directory.write("/etc/sudoers.d/extra", b"root ALL=(ALL) NOPASSWD: /bin/true\n");
    let order = sudoers_order(&mut directory, b"@includedir /etc/sudoers.d\n", Some(b"old rule\n"), &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}));
    let failure = config_apply(&directory, &order).expect_err("includedir reads extra");
    assert_eq!(failure.code, "config.validate_failed");
    assert!(failure.detail.contains("/etc/sudoers.d/extra"), "{}", failure.detail);
    assert_eq!(directory.read("/etc/sudoers.d/extra"), b"root ALL=(ALL) NOPASSWD: /bin/true\n");
    assert_eq!(directory.ran("/usr/sbin/visudo"), 0);

    // The same directory is closed when every eligible file is in the order. A backup name is not eligible.
    let mut closed = Fake::new();
    lock_folder(&closed);
    closed.write("/etc/sudoers.d/rule", b"old rule\n");
    closed.write("/etc/sudoers.d/rule.bak", b"not sudoers\n");
    closed.write("/etc/sudoers.d/other", b"old other\n");
    let order = sudoers_files(
        &mut closed,
        &[
            SudoersFile { path: "/etc/sudoers.d/rule", bytes: b"@includedir /etc/sudoers.d\n", from: Some(b"old rule\n") },
            SudoersFile { path: "/etc/sudoers.d/other", bytes: b"root ALL=(ALL) NOPASSWD: ALL\n", from: Some(b"old other\n") },
        ],
        &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}),
    );
    assert_eq!(config_apply(&closed, &order), Ok(2));
    assert_eq!(closed.ran("/usr/sbin/visudo"), 1);
    assert_eq!(closed.read("/etc/sudoers.d/rule.bak"), b"not sudoers\n");

    let host = short_host(&closed.hostname().expect("host"));
    let named = format!("/etc/sudoers.d/other.{host}");
    let mut expanded = Fake::new();
    lock_folder(&expanded);
    expanded.write("/etc/sudoers.d/rule", b"old rule\n");
    expanded.write(&named, b"old other\n");
    let order = sudoers_files(
        &mut expanded,
        &[
            SudoersFile { path: "/etc/sudoers.d/rule", bytes: b"@include other.%h\n", from: Some(b"old rule\n") },
            SudoersFile { path: &named, bytes: b"root ALL=(ALL) NOPASSWD: ALL\n", from: Some(b"old other\n") },
        ],
        &json!({"kind": "sudoers", "file": "/etc/sudoers.d/rule"}),
    );
    assert_eq!(config_apply(&expanded, &order), Ok(2), "percent-h names the managed sibling");
}

#[test]
fn visudo_reads_the_staged_sibling_and_the_proposed_absolute_include() {
    if !Path::new("/usr/sbin/visudo").is_file() {
        return;
    }
    // visudo refuses a sudoers directory that is not owned by root. The executor runs as root. A
    // non-root runner, including CI, re-enters this test through sudo, so the staged directory is
    // root-owned and both the relative include and the absolute include still run.
    let root_owned = rustix::process::geteuid().as_raw() == 0;
    if !root_owned {
        let output = std::process::Command::new("sudo")
            .args(["-n", "--"])
            .arg(std::env::current_exe().expect("the test executable"))
            .arg("tests::visudo_reads_the_staged_sibling_and_the_proposed_absolute_include")
            .arg("--exact")
            .output()
            .expect("sudo");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "visudo fixture as root: status {} {text} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = tempfile::tempdir().expect("root");
    let stage = root.path().join("stage/sudoers.d");
    fs::create_dir_all(&stage).expect("stage");
    fs::write(stage.join("other"), b"root ALL=(ALL) NOPASSWD: /bin/ls\n").expect("other");
    fs::write(stage.join("rule"), b"@include other\n").expect("rule");
    let relative = config::run_visudo_mounted(30, &stage.join("rule"), &[]);
    assert!(relative.is_ok(), "relative include beside -f: {relative:?}");

    let live_dir = root.path().join("live/sudoers.d");
    fs::create_dir_all(&live_dir).expect("live");
    let live_other = live_dir.join("other");
    fs::write(&live_other, b"root ALL=(ALL) NOPASSWD: /bin/old\n").expect("live other");
    let layout = root.path().join("layout");
    let staged_other = layout.join("live/sudoers.d/other");
    fs::create_dir_all(staged_other.parent().expect("parent")).expect("upper");
    fs::write(&staged_other, b"not sudoers\n").expect("staged other");
    let staged_rule = layout.join("live/sudoers.d/rule");
    fs::write(&staged_rule, format!("@include {}\n", live_other.display())).expect("staged rule");
    let overlays = config::sudoers_overlays(root.path(), &layout, std::slice::from_ref(&live_other)).expect("overlays");
    let rejected = config::run_visudo_mounted(30, &staged_rule, &overlays);
    assert!(rejected.is_err(), "absolute include must read the proposed invalid file, not the live one");
    assert_eq!(fs::read(&live_other).expect("unchanged"), b"root ALL=(ALL) NOPASSWD: /bin/old\n");

    fs::write(&live_other, b"not sudoers\n").expect("live now invalid");
    fs::write(&staged_other, b"root ALL=(ALL) NOPASSWD: /bin/new\n").expect("staged now valid");
    let accepted = config::run_visudo_mounted(30, &staged_rule, &overlays);
    assert!(accepted.is_ok(), "absolute include must read the proposed valid file: {accepted:?}");
    assert_eq!(fs::read(&live_other).expect("still unchanged"), b"not sudoers\n");
}

struct SudoersFile<'a> {
    path: &'a str,
    bytes: &'a [u8],
    from: Option<&'a [u8]>,
}

fn sudoers_files(fake: &mut Fake, files: &[SudoersFile<'_>], validator: &serde_json::Value) -> serde_json::Value {
    let files = files.iter().map(|file| {
        json!({"path": file.path, "content": fake.put(file.bytes), "from_sha256": file.from.map(sha256), "owner": {"user": "someone", "group": "someone", "mode": "0440"}})
    }).collect::<Vec<_>>();
    json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": files, "validators": [validator]})
}

fn short_host(name: &str) -> String {
    name.split('.').next().unwrap_or(name).replace('/', "_")
}

fn sudoers_order(fake: &mut Fake, desired: &[u8], from: Option<&[u8]>, validator: &serde_json::Value) -> serde_json::Value {
    let content = fake.put(desired);
    json!({
        "lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/etc/sudoers.d/rule", "content": content, "from_sha256": from.map(sha256), "owner": {"user": "someone", "group": "someone", "mode": "0440"}}],
        "validators": [validator],
    })
}

#[test]
fn config_apply_refuses_a_validator_outside_the_list_and_a_relative_lock() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    for validator in [json!({"kind": "sh", "command": "true"}), json!({"kind": "caddy", "config": "/x", "user": "web", "argv": ["x"]})] {
        let failure = apply(&mut fake, b"new\n", b"old\n", &json!([validator])).expect_err("an unknown validator");
        assert_eq!(failure.code, "host.input_invalid");
    }
    let content = fake.put(b"new\n");
    let relative = json!({"lock": "given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}]});
    assert_eq!(config_apply(&fake, &relative).expect_err("a relative lock").code, "host.input_invalid");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert!(fake.ran.borrow().is_empty());
}

#[test]
fn config_apply_waits_on_the_lock_the_input_names() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    let held = fs::File::create(fake.path("/tmp-lock/given.lock")).expect("lock file");
    held.lock().expect("held by another writer");
    fs::create_dir_all(fake.path("/conf")).expect("conf folder");
    let content = fake.put(b"new\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}]});
    // The fake's clock does not wait: the real budget elapses through sleep; take a short lock wait through the helper.
    let failure = lock::exclusive(&fake, "/tmp-lock/given.lock", std::time::Duration::from_millis(300)).expect_err("busy");
    assert_eq!(failure.code, "host.lock_busy");
    drop(held);
    assert_eq!(config_apply(&fake, &input), Ok(1));
}

#[test]
fn file_ensure_places_a_file_and_repeats_without_change() {
    let mut fake = Fake::new();
    let content = fake.put(b"hello\n");
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let input = json!({"state": "file", "path": "/srv/a.txt", "content": content, "owner": owner()});
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    assert_eq!(file_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.read("/srv/a.txt"), b"hello\n");
}

#[test]
fn file_ensure_refuses_a_guarded_file_that_changed() {
    let mut fake = Fake::new();
    fake.write("/srv/a.txt", b"someone else\n");
    let content = fake.put(b"hello\n");
    let input = json!({"state": "file", "path": "/srv/a.txt", "content": content, "owner": owner(), "from_sha256": sha256(b"old\n")});
    assert_eq!(file_ensure(&fake, &input).expect_err("conflict").code, "owned_revision_conflict");
    assert_eq!(fake.read("/srv/a.txt"), b"someone else\n");
}

#[test]
fn file_ensure_converges_links_folders_and_absence() {
    let fake = Fake::new();
    let folder = json!({"state": "directory", "path": "/srv/d/e", "owner": {"user": "u", "group": "g", "mode": "0750"}});
    assert!(file_ensure(&fake, &folder).expect("folder") >= 1);
    assert_eq!(file_ensure(&fake, &folder), Ok(0));
    let link = json!({"state": "link", "path": "/srv/d/current", "target": "e", "user": "u", "group": "g"});
    assert_eq!(file_ensure(&fake, &link), Ok(1));
    assert_eq!(file_ensure(&fake, &link), Ok(0));
    let absent = json!({"state": "absent", "path": "/srv/d", "recursive": true});
    assert_eq!(file_ensure(&fake, &absent), Ok(1));
    assert_eq!(file_ensure(&fake, &absent), Ok(0));
    assert_eq!(file_ensure(&fake, &json!({"state": "absent", "path": "/srv/../etc"})).expect_err("dots").code, "host.input_invalid");
}

#[test]
fn guarded_link_replaces_only_the_observed_owned_selector() {
    let fake = Fake::new();
    let path = "/srv/current";
    fs::create_dir(fake.path("/srv")).expect("parent directory");
    std::os::unix::fs::symlink("previous", fake.path(path)).expect("previous link");
    let mut input = json!({"state": "link", "path": path, "target": "candidate", "user": "u", "group": "g",
        "guard": {"link_sha256": sha256(b"unrelated"), "lock": "/srv/publication.lock"}});
    assert_eq!(file_ensure(&fake, &input).expect_err("stale predecessor").code, "owned_revision_conflict");
    assert_eq!(fs::read_link(fake.path(path)).expect("preserved link"), Path::new("previous"));

    input["guard"]["link_sha256"] = json!(sha256(b"previous"));
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    assert_eq!(file_ensure(&fake, &input), Ok(0));
    assert_eq!(fs::read_link(fake.path(path)).expect("candidate link"), Path::new("candidate"));

    input["target"] = json!("previous");
    input["guard"]["link_sha256"] = json!(sha256(b"candidate"));
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    fake.write("/srv/hostile-lock", b"do not replace");
    std::os::unix::fs::symlink("hostile-lock", fake.path("/srv/other.lock")).expect("foreign lock path");
    input["guard"]["lock"] = json!("/srv/other.lock");
    assert_eq!(file_ensure(&fake, &input).expect_err("refuse linked lock").code, "host.lock_invalid");
    assert_eq!(fake.read("/srv/hostile-lock"), b"do not replace");
}

fn copy(source: &str, dest: &str, mode: &str) -> serde_json::Value {
    json!({"state": "file", "path": dest, "source_path": source, "owner": {"user": "someone", "group": "someone", "mode": mode}})
}

fn mode_of(fake: &Fake, path: &str) -> u32 {
    fs::symlink_metadata(fake.path(path)).expect("meta").mode() & 0o7777
}

#[test]
fn file_ensure_copies_a_source_path_and_repeats_without_change() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::set_permissions(fake.path("/src/leaf.key"), fs::Permissions::from_mode(0o600)).expect("mode");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let mut input = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    input["source_sha256"] = json!(sha256(b"key\n"));
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    assert_eq!(file_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.read("/dest/leaf.key"), b"key\n");
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o600);
    assert_eq!(fake.read("/src/leaf.key"), b"key\n", "the source is only read");
    assert_eq!(mode_of(&fake, "/src/leaf.key"), 0o600);
}

#[test]
fn file_ensure_from_a_source_repairs_only_the_mode_of_the_same_content() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fake.write("/dest/leaf.key", b"key\n");
    let before = fs::metadata(fake.path("/dest/leaf.key")).expect("meta").ino();
    assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")), Ok(1));
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o600);
    assert_eq!(fs::metadata(fake.path("/dest/leaf.key")).expect("meta").ino(), before, "the same content is not written again");
    assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")), Ok(0));
}

#[test]
fn file_ensure_refuses_a_source_with_another_digest_before_writing() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"other\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let mut input = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    input["source_sha256"] = json!(sha256(b"key\n"));
    assert_eq!(file_ensure(&fake, &input).expect_err("mismatch").code, "file.source_mismatch");
    assert!(!fake.path("/dest/leaf.key").exists());
    input["source_sha256"] = json!("../../etc/shadow");
    assert_eq!(file_ensure(&fake, &input).expect_err("no digest").code, "host.input_invalid");
}

#[test]
fn file_ensure_refuses_a_source_that_is_a_link_missing_or_a_folder() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/src/leaf.key"), fake.path("/src/link.key")).expect("link");
    fs::create_dir_all(fake.path("/src/folder")).expect("folder");
    for (source, code) in [("/src/link.key", "file.source_link"), ("/src/gone.key", "file.source_missing"), ("/src/folder", "file.source_not_file"), ("/src/./leaf.key", "host.input_invalid"), ("src/leaf.key", "host.input_invalid")] {
        assert_eq!(file_ensure(&fake, &copy(source, "/dest/leaf.key", "0600")).expect_err(source).code, code, "{source}");
        assert!(!fake.path("/dest/leaf.key").exists(), "{source}");
    }
    // A source behind a folder the executor cannot enter is unreadable, never missing.
    fs::set_permissions(fake.path("/src"), fs::Permissions::from_mode(0o000)).expect("seal");
    let unreadable = file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600"));
    fs::set_permissions(fake.path("/src"), fs::Permissions::from_mode(0o755)).expect("unseal");
    // Root enters any folder; the tests run as a normal user (AGENTS.md).
    if me().0 != 0 {
        assert_eq!(unreadable.expect_err("unreadable").code, "file.ensure_failed");
    }
}

#[test]
fn file_ensure_refuses_a_source_that_is_the_destination() {
    let fake = Fake::new();
    fake.write("/dest/leaf.key", b"key\n");
    fs::hard_link(fake.path("/dest/leaf.key"), fake.path("/dest/hard.key")).expect("hard link");
    for source in ["/dest/leaf.key", "/dest/hard.key"] {
        assert_eq!(file_ensure(&fake, &copy(source, "/dest/leaf.key", "0600")).expect_err(source).code, "file.source_alias", "{source}");
    }
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o640, "nothing changed");
}

#[test]
fn file_ensure_refuses_a_destination_that_becomes_the_source_after_the_source_is_read() {
    // Review counterexample: the destination turns into a hard link to the source between the source's read and the
    // destination's open. With owner or mode drift the source itself was repaired; without, the copy reported 0 changes.
    for (source_mode, case) in [(0o644, "mode drift"), (0o600, "no drift")] {
        let fake = Fake::new();
        fake.write("/src/leaf.key", b"key\n");
        fs::set_permissions(fake.path("/src/leaf.key"), fs::Permissions::from_mode(source_mode)).expect("mode");
        fake.write("/dest/leaf.key", b"other\n");
        *fake.relink.borrow_mut() = Some((fake.path("/dest/leaf.key"), fake.path("/src/leaf.key")));
        assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")).expect_err(case).code, "file.source_alias", "{case}");
        assert!(fake.relink.borrow().is_none(), "{case}: the destination changed between the lookups");
        assert_eq!(mode_of(&fake, "/src/leaf.key"), source_mode, "{case}: the source is never changed");
        assert_eq!(fake.read("/src/leaf.key"), b"key\n", "{case}");
    }
}

#[test]
fn file_ensure_from_a_source_replaces_a_destination_link_and_keeps_the_guard() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fake.write("/elsewhere/target", b"keep\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/elsewhere/target"), fake.path("/dest/leaf.key")).expect("link");
    let mut guarded = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    guarded["from_sha256"] = json!(sha256(b"keep\n"));
    assert_eq!(file_ensure(&fake, &guarded).expect_err("a link").code, "file.ensure_failed");
    assert!(fs::symlink_metadata(fake.path("/dest/leaf.key")).expect("link").file_type().is_symlink());
    assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")), Ok(1));
    assert!(fs::symlink_metadata(fake.path("/dest/leaf.key")).expect("file").file_type().is_file());
    assert_eq!(fake.read("/dest/leaf.key"), b"key\n");
    assert_eq!(fake.read("/elsewhere/target"), b"keep\n", "the file behind the link is never written");
    assert_eq!(mode_of(&fake, "/elsewhere/target"), 0o640);
    fake.write("/dest/leaf.key", b"someone else\n");
    assert_eq!(file_ensure(&fake, &guarded).expect_err("conflict").code, "owned_revision_conflict");
    assert_eq!(fake.read("/dest/leaf.key"), b"someone else\n");
}

#[test]
fn file_ensure_takes_exactly_one_of_content_and_source_path() {
    let mut fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let content = fake.put(b"key\n");
    let mut both = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    both["content"] = content.clone();
    let neither = json!({"state": "file", "path": "/dest/leaf.key", "owner": owner()});
    let digest_on_blob = json!({"state": "file", "path": "/dest/leaf.key", "content": content, "source_sha256": sha256(b"key\n"), "owner": owner()});
    for input in [both, neither, digest_on_blob] {
        assert_eq!(file_ensure(&fake, &input).expect_err("one source").code, "host.input_invalid", "{input}");
    }
    assert!(!fake.path("/dest/leaf.key").exists());
}

#[test]
fn dotenv_ensure_sets_the_last_key_and_appends_a_missing_one() {
    let fake = Fake::new();
    fake.write("/app/.env", b"A=1\nAPP_URL=old\nAPP_URL=older\n");
    let input = json!({"path": "/app/.env", "user": "u", "values": [{"key": "APP_URL", "value": "https://x.test"}, {"key": "NEW", "value": "y"}]});
    assert_eq!(dotenv_ensure(&fake, &input), Ok(1));
    assert_eq!(fake.read("/app/.env"), b"A=1\nAPP_URL=old\nAPP_URL=https://x.test\nNEW=y\n");
    assert_eq!(fs::metadata(fake.path("/app/.env")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(dotenv_ensure(&fake, &input), Ok(0));
    let missing = json!({"path": "/app/none.env", "user": "u", "values": [{"key": "A", "value": "1"}]});
    assert_eq!(dotenv_ensure(&fake, &missing).expect_err("missing").code, "dotenv.ensure_failed");
}

#[test]
fn unit_ensure_changes_only_what_differs() {
    let fake = Fake::new();
    let input = json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000});
    assert_eq!(unit_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.ran("start") + fake.ran("enable"), 0);
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})), Ok(2));
    assert_eq!(unit_ensure(&fake, &json!({"unit": "--now.service", "enabled": true, "state": "running", "budget_ms": 1000})).expect_err("flag").code, "host.input_invalid");
}

#[test]
fn unit_ensure_fails_when_systemd_cannot_be_read() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = None;
    // An unread unit is no stopped unit (review counterexample: a read error passed as disabled and stopped).
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})).expect_err("unread").code, "unit.ensure_failed");
}

#[test]
fn trust_ensure_rebuilds_the_bundle_only_on_a_change() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    let certificate = fake.put(b"-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n");
    let input = json!({"state": "present", "name": "a-root.crt", "certificate": certificate, "owner": {"user": "u", "group": "g", "mode": "0640"}});
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), 1);
    assert_eq!(fs::metadata(fake.path("/usr/local/share/ca-certificates/a-root.crt")).expect("cert").mode() & 0o7777, 0o640, "owner and mode come from input");
    // A rebuild that failed left the source without trust: a retry rebuilds (review counterexample: Ok(0)).
    fs::remove_file(fake.path("/etc/ssl/certs/a-root.pem")).expect("trust lost");
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(trust_ensure(&fake, &json!({"state": "absent", "name": "../x.crt", "certificate": certificate})).expect_err("name").code, "host.input_invalid");
    assert_eq!(trust_ensure(&fake, &json!({"state": "absent", "name": "a-root.crt", "certificate": certificate})), Ok(1));
    assert!(fs::symlink_metadata(fake.path("/etc/ssl/certs/a-root.pem")).is_err());
    assert_eq!(trust_ensure(&fake, &json!({"state": "absent", "name": "a-root.crt", "certificate": certificate})), Ok(0));
    // Content openssl does not read never goes in place.
    let junk_text = json!({"state": "present", "name": "c.crt", "certificate": fake.put(b"not pem"), "owner": {"user": "u", "group": "g", "mode": "0644"}});
    assert_eq!(trust_ensure(&fake, &junk_text).expect_err("not a certificate").code, "trust.ensure_failed");
    assert!(!fake.path("/usr/local/share/ca-certificates/c.crt").exists());
}

#[test]
fn probe_waits_for_the_expectation_within_its_budget() {
    let fake = Fake::new();
    fake.answers.borrow_mut().push(("/usr/bin/curl", "{\"a.test\"}".to_owned()));
    let input = json!({"url": "http://127.0.0.1:2019/config/", "budget_ms": 600, "lacks": ["\"a.test\""]});
    assert_eq!(probe(&fake, &input).expect_err("still served").code, "http.probe_unmet");
    assert_eq!(probe(&fake, &json!({"url": "http://127.0.0.1:2019/config/", "budget_ms": 600, "contains": ["a.test"]})), Ok(Probed { output: None }));
    assert_eq!(probe(&fake, &json!({"url": "file:///etc/shadow", "budget_ms": 1000})).expect_err("scheme").code, "host.input_invalid");
}

#[test]
fn config_apply_replay_after_a_stop_restores_the_prior_state_absence_and_metadata_included() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fs::create_dir_all(fake.path("/conf")).expect("conf");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    let stopped = |fake: &Fake, input: &serde_json::Value| {
        *fake.stop.borrow_mut() = Some("validate");
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(fake, input))).is_err());
        *fake.stop.borrow_mut() = None;
        fake.fail.borrow_mut().push("validate");
    };
    // Review counterexample: the first creation stops after install and before validation; the replay must remove it.
    let content = fake.put(b"new\n");
    let created = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}], "validators": validators});
    stopped(&fake, &created);
    assert_eq!(fake.read("/conf/site.conf"), b"new\n", "the stop left the unvalidated file");
    assert_eq!(config_apply(&fake, &created).expect_err("invalid").code, "config.validate_failed");
    assert!(!fake.path("/conf/site.conf").exists(), "the replay restores absence");
    // A change of bytes: the replay restores the rendered-from bytes, never the candidate.
    fake.fail.borrow_mut().clear();
    fake.write("/conf/site.conf", b"old\n");
    fs::set_permissions(fake.path("/conf/site.conf"), fs::Permissions::from_mode(0o644)).expect("mode");
    let changed = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"new\n"), "from_sha256": sha256(b"old\n"), "owner": owner()}], "validators": validators});
    stopped(&fake, &changed);
    assert_eq!(config_apply(&fake, &changed).expect_err("invalid").code, "config.validate_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    // Review counterexample: a change of metadata only; the replay puts the prior mode back.
    fake.fail.borrow_mut().clear();
    fs::set_permissions(fake.path("/conf/site.conf"), fs::Permissions::from_mode(0o600)).expect("mode");
    let metadata = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"old\n"), "from_sha256": null, "owner": owner()}], "validators": validators});
    stopped(&fake, &metadata);
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o644, "the stop left the new mode");
    assert_eq!(config_apply(&fake, &metadata).expect_err("invalid").code, "config.validate_failed");
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o600);
    // A run that ends drops its record.
    fake.fail.borrow_mut().clear();
    assert_eq!(config_apply(&fake, &metadata), Ok(1));
    assert!(fs::read_dir(fake.path("/recovery")).expect("recovery").next().is_none());
}

#[test]
fn config_apply_reloads_on_recovery_only_the_units_it_reached() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("first.service");
    let content = fake.put(b"new\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(b"old\n"), "owner": owner()}],
        "units": [{"unit": "first.service", "load": "reload"}, {"unit": "second.service", "load": "restart"}]});
    let failure = config_apply(&fake, &input).expect_err("a failed load");
    assert_eq!(failure.code, "config.restore_failed", "the recovery reload of the failed unit fails too, and says so");
    assert_eq!(fake.ran("second.service"), 0, "a unit the forward pass never reached is not restarted");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
}

#[test]
fn config_apply_refuses_aliases_and_paths_in_another_spelling() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fs::create_dir_all(fake.path("/conf")).expect("conf");
    let content = fake.put(b"x\n");
    let file = |path: &str| json!({"path": path, "content": content.clone(), "from_sha256": null, "owner": owner()});
    for files in [vec![file("/conf/a"), file("/conf/./a")], vec![file("/conf/a"), file("/conf/b/../a")], vec![file("/conf//a")], vec![file("/tmp-lock/given.lock")]] {
        let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": files});
        assert_eq!(config_apply(&fake, &input).expect_err("an alias").code, "host.input_invalid");
    }
    std::os::unix::fs::symlink(fake.path("/conf"), fake.path("/alias")).expect("alias");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [file("/conf/a"), file("/alias/a")]});
    assert_eq!(config_apply(&fake, &input).expect_err("one file by two names").code, "host.input_invalid");
    assert!(!fake.path("/conf/a").exists());
    assert_eq!(file_ensure(&fake, &json!({"state": "absent", "path": "/.", "recursive": true})).expect_err("root").code, "host.input_invalid");
    assert_eq!(file_ensure(&fake, &json!({"state": "absent", "path": "/", "recursive": true})).expect_err("root").code, "host.input_invalid");
}

#[test]
fn a_blob_must_be_a_digest_whose_bytes_hash_to_it() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let traversal = json!({"state": "file", "path": "/srv/a", "content": {"blob": {"sha256": "../../etc/shadow"}}, "owner": owner()});
    assert_eq!(file_ensure(&fake, &traversal).expect_err("a path").code, "host.input_invalid");
    let digest = sha256(b"promised");
    fake.blobs.insert(digest.clone(), b"something else".to_vec());
    let swapped = json!({"state": "file", "path": "/srv/a", "content": {"blob": {"sha256": digest}}, "owner": owner()});
    assert_eq!(file_ensure(&fake, &swapped).expect_err("other bytes").code, "host.content_missing");
    assert!(!fake.path("/srv/a").exists());
}

#[test]
fn file_ensure_never_changes_a_folder_through_a_link_and_a_guard_needs_the_file() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/srv/real")).expect("folder");
    fs::set_permissions(fake.path("/srv/real"), fs::Permissions::from_mode(0o755)).expect("mode");
    std::os::unix::fs::symlink(fake.path("/srv/real"), fake.path("/srv/link")).expect("link");
    let folder = json!({"state": "directory", "path": "/srv/link", "owner": {"user": "u", "group": "g", "mode": "0700"}});
    assert_eq!(file_ensure(&fake, &folder).expect_err("a link").code, "file.ensure_failed");
    assert_eq!(fs::metadata(fake.path("/srv/real")).expect("real").mode() & 0o7777, 0o755, "the folder behind the link keeps its mode");
    // A guard that names rendered-from bytes fails on a missing file (review counterexample: the file was made).
    let content = fake.put(b"hello\n");
    let guarded = json!({"state": "file", "path": "/srv/gone.txt", "content": content, "owner": owner(), "from_sha256": sha256(b"old\n")});
    assert_eq!(file_ensure(&fake, &guarded).expect_err("absent").code, "owned_revision_conflict");
    assert!(!fake.path("/srv/gone.txt").exists());
}

#[test]
fn dotenv_ensure_refuses_a_key_named_twice() {
    let fake = Fake::new();
    fake.write("/app/.env", b"A=1\n");
    let input = json!({"path": "/app/.env", "user": "u", "values": [{"key": "A", "value": "2"}, {"key": "A", "value": "3"}]});
    assert_eq!(dotenv_ensure(&fake, &input).expect_err("conflict").code, "host.input_invalid");
    assert_eq!(fake.read("/app/.env"), b"A=1\n");
}

#[test]
fn probe_passes_the_url_literally_and_refuses_an_answer_after_its_budget() {
    let fake = Fake::new();
    fake.answers.borrow_mut().push(("/usr/bin/curl", "ok".to_owned()));
    assert_eq!(probe(&fake, &json!({"url": "http://127.0.0.1/{a,b}", "budget_ms": 600, "contains": ["ok"]})), Ok(Probed { output: None }));
    assert!(fake.ran.borrow().iter().all(|argv| argv.contains(&"--globoff".to_owned())));
    let late = Late { fake, reads: RefCell::new(0) };
    assert_eq!(probe(&late, &json!({"url": "http://127.0.0.1/", "budget_ms": 600, "contains": ["ok"]})).expect_err("late").code, "http.probe_unmet");
}

/// A system whose clock jumps past any budget during the first read.
struct Late {
    fake: Fake,
    reads: RefCell<u32>,
}

impl System for Late {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunClean)
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunClean)
    }

    fn root(&self) -> &Path {
        self.fake.root()
    }

    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        *self.reads.borrow_mut() += 1;
        self.fake.run(seconds, argv)
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.fake.change(seconds, argv)
    }

    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.fake.status(seconds, argv)
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.run(u32::try_from(limit.as_secs()).unwrap_or(u32::MAX), argv)
    }

    fn status_input(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<(Option<i32>, Vec<u8>), String> {
        *self.reads.borrow_mut() += 1;
        self.fake.status_input(seconds, argv, stdin)
    }

    fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
        self.fake.blob(digest)
    }

    fn now(&self) -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(u64::from(*self.reads.borrow()) * 3600)
    }
}

#[test]
fn config_apply_checks_dnsmasq_with_the_configuration_it_loads_and_refuses_before_the_restart() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("/usr/sbin/dnsmasq");
    let content = fake.put(b"bad\n");
    let validator = json!({"kind": "dnsmasq", "conf_file": "/conf/dnsmasq.conf", "conf_dir": "/conf", "skip_suffixes": [".bak"]});
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(b"old\n"), "owner": owner()}],
        "validators": [validator], "units": [{"unit": "dnsmasq.service", "load": "restart"}]});
    assert_eq!(config_apply(&fake, &input).expect_err("rejected").code, "config.validate_failed");
    assert!(fake.ran.borrow().iter().any(|argv| argv == &strings(&["/usr/sbin/dnsmasq", "--test", "--conf-file=/conf/dnsmasq.conf", "--conf-dir=/conf,.bak"])), "the folder the service loads, not the one file");
    assert_eq!(fake.ran("restart"), 0, "a rejected set never restarts the service");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    let comma = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": input["files"].clone(), "validators": [{"kind": "dnsmasq", "conf_file": "/conf/dnsmasq.conf", "conf_dir": "/conf,*.x"}]});
    assert_eq!(config_apply(&fake, &comma).expect_err("an extra list item").code, "host.input_invalid");
}

#[test]
fn config_apply_restores_the_last_usable_state_and_never_deletes_a_file_that_existed() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    // Review counterexample: a file already live with the desired bytes and no rendered-from digest, then a failing validator.
    fake.write("/conf/site.conf", b"live\n");
    fake.fail.borrow_mut().push("validate");
    let content = fake.put(b"live\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}], "validators": validators});
    assert_eq!(config_apply(&fake, &input).expect_err("invalid").code, "config.validate_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"live\n", "a file that existed before the run is never deleted");
    // Review counterexample: A→B loads, B→C fails, and a replay of A→B must not meet a false conflict.
    fake.fail.borrow_mut().clear();
    fake.write("/conf/site.conf", b"A\n");
    assert_eq!(apply(&mut fake, b"B\n", b"A\n", &validators), Ok(1));
    fake.fail.borrow_mut().push("validate");
    assert_eq!(apply(&mut fake, b"C\n", b"B\n", &validators).expect_err("invalid").code, "config.validate_failed");
    fake.fail.borrow_mut().clear();
    assert_eq!(apply(&mut fake, b"B\n", b"A\n", &validators), Ok(0));
    assert_eq!(fake.read("/conf/site.conf"), b"B\n");
    assert!(fs::read_dir(fake.path("/conf")).expect("folder").all(|entry| !entry.expect("entry").file_name().to_string_lossy().contains("previous")));
}

#[test]
fn scratch_work_never_touches_a_file_the_executor_did_not_create() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/a", b"old\n");
    let from = sha256(b"old\n");
    // Review counterexample: a file under the old backup name, even with the rendered-from bytes, is someone else's.
    let lookalike = format!("/conf/.a.previous-{from}");
    fake.write(&lookalike, b"old\n");
    let partial = format!("/conf/.a.partial-{}", std::process::id());
    fake.write(&partial, b"mine\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/a", "user": "web"}]);
    let one = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/a", "content": fake.put(b"new\n"), "from_sha256": from, "owner": owner()}], "validators": validators});
    fake.fail.borrow_mut().push("validate");
    assert_eq!(config_apply(&fake, &one).expect_err("invalid").code, "config.validate_failed");
    fake.fail.borrow_mut().clear();
    assert_eq!(config_apply(&fake, &one), Ok(1));
    assert_eq!(fake.read(&lookalike), b"old\n");
    assert_eq!(fake.read(&partial), b"mine\n");
    let mut names: Vec<String> = fs::read_dir(fake.path("/conf")).expect("folder").map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, vec![partial.trim_start_matches("/conf/").to_owned(), lookalike.trim_start_matches("/conf/").to_owned(), "a".to_owned()], "nothing else beside the managed file");
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    fake.write("/usr/local/share/ca-certificates/.r.crt.candidate", b"mine\n");
    let certificate = fake.put(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
    assert_eq!(trust_ensure(&fake, &json!({"state": "present", "name": "r.crt", "certificate": certificate, "owner": owner()})), Ok(1));
    assert_eq!(fake.read("/usr/local/share/ca-certificates/.r.crt.candidate"), b"mine\n");
}

#[test]
fn trust_ensure_reads_back_the_bundle_and_hash_links_after_rotation_and_removal() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    let first = b"-----BEGIN CERTIFICATE-----\nFIRST\n-----END CERTIFICATE-----\n";
    let second = b"-----BEGIN CERTIFICATE-----\nSECOND\n-----END CERTIFICATE-----\n";
    let present = |fake: &mut Fake, bytes: &[u8]| json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
    let bundle = |fake: &Fake| String::from_utf8(fake.read("/etc/ssl/certs/ca-certificates.crt")).expect("text");
    let input = present(&mut fake, first);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    // Review counterexample: a rotation whose rebuild failed left the new file under the old links and the old bundle.
    fake.write("/usr/local/share/ca-certificates/r.crt", second);
    fs::set_permissions(fake.path("/usr/local/share/ca-certificates/r.crt"), fs::Permissions::from_mode(0o644)).expect("mode");
    let input = present(&mut fake, second);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert!(bundle(&fake).contains("SECOND") && !bundle(&fake).contains("FIRST"));
    assert!(fake.path(&format!("/etc/ssl/certs/{}.0", &sha256(second)[..8])).exists(), "the new subject's hash link");
    // Review counterexample: a removal that stopped after the file and its link went, with the bundle still trusting it.
    fs::remove_file(fake.path("/usr/local/share/ca-certificates/r.crt")).expect("file");
    fs::remove_file(fake.path("/etc/ssl/certs/r.pem")).expect("link");
    let absent = json!({"state": "absent", "name": "r.crt", "certificate": fake.put(second)});
    assert_eq!(trust_ensure(&fake, &absent), Ok(1));
    assert!(!bundle(&fake).contains("SECOND"));
    assert_eq!(trust_ensure(&fake, &absent), Ok(0));
}

#[test]
fn trust_ensure_takes_exactly_one_pem_certificate() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    let two = b"-----BEGIN CERTIFICATE-----\nONE\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nTWO\n-----END CERTIFICATE-----\n";
    let der = [0x30_u8, 0x82, 0x01, 0x0a, 0x02, 0x82, 0x01, 0x01];
    for bytes in [two.as_slice(), der.as_slice()] {
        let input = json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
        assert_eq!(trust_ensure(&fake, &input).expect_err("not one PEM certificate").code, "trust.ensure_failed");
        assert!(!fake.path("/usr/local/share/ca-certificates/r.crt").exists());
        assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), 0);
    }
}

#[test]
fn unit_ensure_never_counts_a_transitional_state_as_the_one_asked_for() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, false));
    // Review counterexample: a notify service stuck `activating` reported running.
    *fake.transition.borrow_mut() = Some("activating");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})).expect_err("still activating").code, "unit.ensure_failed");
    *fake.transition.borrow_mut() = Some("deactivating");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})).expect_err("still deactivating").code, "unit.ensure_failed");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped"})).expect_err("no budget").code, "host.input_invalid");
}

#[test]
fn trust_ensure_takes_the_identity_from_input_and_touches_no_other_trust() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    let bytes = b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n";
    let bundle = |fake: &Fake| String::from_utf8(fake.read("/etc/ssl/certs/ca-certificates.crt")).expect("text");
    // Another consumer's working link, outside the store.
    fake.write("/usr/share/ca-certificates/other.crt", b"-----BEGIN CERTIFICATE-----\nOTHER\n-----END CERTIFICATE-----\n");
    fs::create_dir_all(fake.path("/etc/ssl/certs")).expect("links");
    std::os::unix::fs::symlink(fake.path("/usr/share/ca-certificates/other.crt"), fake.path("/etc/ssl/certs/other.pem")).expect("other link");
    // Review counterexample: one certificate under two names; a repeat of either is a repeat.
    let a = json!({"state": "present", "name": "a.crt", "certificate": fake.put(bytes), "owner": owner()});
    let b = json!({"state": "present", "name": "b.crt", "certificate": fake.put(bytes), "owner": owner()});
    assert_eq!(trust_ensure(&fake, &a), Ok(1));
    assert_eq!(trust_ensure(&fake, &b), Ok(1));
    assert_eq!(trust_ensure(&fake, &a), Ok(0));
    assert_eq!(trust_ensure(&fake, &b), Ok(0));
    // Review counterexample: a removal whose update failed; the retry must not answer while the bundle still trusts it.
    for name in ["a.crt", "b.crt"] {
        fs::remove_file(fake.path(&format!("/usr/local/share/ca-certificates/{name}"))).expect("source");
    }
    let absent = json!({"state": "absent", "name": "a.crt", "certificate": fake.put(bytes)});
    assert!(bundle(&fake).contains("CA"));
    assert_eq!(trust_ensure(&fake, &absent), Ok(1));
    assert!(!bundle(&fake).contains("\nCA\n"));
    // Review counterexample: an absent name already gone runs no update, and another consumer's link stays.
    let updates = fake.ran("/usr/sbin/update-ca-certificates");
    assert_eq!(trust_ensure(&fake, &absent), Ok(0));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), updates);
    assert!(fake.ran.borrow().iter().all(|argv| !argv.contains(&"--fresh".to_owned())));
    assert!(fs::metadata(fake.path("/etc/ssl/certs/other.pem")).is_ok(), "the other consumer's trust link stays");
}

#[test]
fn unit_ensure_keeps_its_budget_across_the_whole_action() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, true));
    // Review counterexample: a 20 ms budget is below what a bounded systemctl call can keep.
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 20})).expect_err("below the floor").code, "host.input_invalid");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})), Ok(1));
    assert!(fake.ran.borrow().iter().any(|argv| argv == &strings(&["/usr/bin/systemctl", "stop", "--no-block", "web.service"])), "systemctl never waits past the budget");
}

#[test]
fn config_apply_replay_of_the_same_order_restores_and_reloads_the_units_it_reached() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": fake.put(b"new\n"), "from_sha256": sha256(b"old\n"), "owner": owner()}],
        "units": [{"unit": "first.service", "load": "reload"}, {"unit": "second.service", "load": "restart"}]});
    // The run stops while the second unit restarts: the first already loaded the new file.
    *fake.stop.borrow_mut() = Some("second.service");
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(&fake, &input))).is_err());
    *fake.stop.borrow_mut() = None;
    fake.fail.borrow_mut().push("second.service");
    let before = fake.ran("first.service");
    // Review finding 2: the replay restores the prior file and reloads the units the record reached before it applies again.
    assert_eq!(config_apply(&fake, &input).expect_err("the second unit still fails").code, "config.restore_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert!(fake.ran("first.service") > before, "the reached unit loads the restored file");
}

#[test]
fn config_apply_refuses_another_order_while_a_record_is_pending() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    let first = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"first\n"), "from_sha256": sha256(b"old\n"), "owner": owner()}], "validators": validators});
    *fake.stop.borrow_mut() = Some("validate");
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(&fake, &first))).is_err());
    *fake.stop.borrow_mut() = None;
    // Review finding 1: a later writer changed the file; another order must not restore over it.
    fake.write("/conf/site.conf", b"later writer\n");
    let other = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"other\n"), "from_sha256": sha256(b"later writer\n"), "owner": owner()}]});
    assert_eq!(config_apply(&fake, &other).expect_err("pending").code, "config.recovery_pending");
    assert_eq!(fake.read("/conf/site.conf"), b"later writer\n");
}

#[test]
fn config_apply_takes_its_recovery_folder_from_the_order() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    let file = json!([{"path": "/conf/site.conf", "content": fake.put(b"x\n"), "from_sha256": null, "owner": owner()}]);
    for input in [
        json!({"lock": "/tmp-lock/given.lock", "files": file}),
        json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "recovery", "files": file}),
        json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/conf", "files": file}),
    ] {
        assert_eq!(config_apply(&fake, &input).expect_err("refused").code, "host.input_invalid");
    }
    assert!(!fake.path("/conf/site.conf").exists());
}

#[test]
fn trust_ensure_removes_only_a_source_that_holds_the_given_certificate() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    fake.write("/usr/local/share/ca-certificates/r.crt", b"-----BEGIN CERTIFICATE-----\nTHEIRS\n-----END CERTIFICATE-----\n");
    // Review finding 5: other bytes under the name are not this certificate's source.
    let absent = json!({"state": "absent", "name": "r.crt", "certificate": fake.put(b"-----BEGIN CERTIFICATE-----\nOURS\n-----END CERTIFICATE-----\n")});
    assert_eq!(trust_ensure(&fake, &absent).expect_err("mismatch").code, "trust.source_mismatch");
    assert!(fake.read("/usr/local/share/ca-certificates/r.crt").windows(6).any(|window| window == b"THEIRS"));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), 0);
}

#[test]
fn config_apply_reloads_the_reached_units_when_its_progress_cannot_be_recorded() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"A\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": fake.put(b"B\n"), "from_sha256": sha256(b"A\n"), "owner": owner()}],
        "units": [{"unit": "first.service", "load": "reload"}, {"unit": "second.service", "load": "restart"}]});
    // Review counterexample: the first unit loads B, then the progress record cannot be written before the second.
    let folder = fake.path("/recovery").join(sha256(b"/tmp-lock/given.lock"));
    *fake.seal.borrow_mut() = Some(("first.service", folder.clone()));
    let failure = config_apply(&fake, &input).expect_err("the record cannot be written");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).expect("unseal");
    assert_eq!(failure.code, "config.write_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"A\n");
    assert_eq!(fake.ran("first.service"), 2, "the reached unit loads the restored file again");
    assert_eq!(fake.ran("second.service"), 0, "a unit the record does not know is never loaded");
}

#[test]
fn trust_ensure_counts_only_a_conclusive_answer_from_the_named_bundle() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    let bytes = b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n";
    let present = json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
    let absent = json!({"state": "absent", "name": "r.crt", "certificate": fake.put(bytes)});
    assert_eq!(trust_ensure(&fake, &present), Ok(1));
    // Review counterexample 3: the bundle lost the CA while its hash link stays; only the named bundle counts.
    fs::write(fake.path("/etc/ssl/certs/ca-certificates.crt"), b"").expect("bundle");
    assert_eq!(trust_ensure(&fake, &present), Ok(1), "a bundle without the CA is not trust");
    assert!(fake.ran.borrow().iter().filter(|argv| argv.contains(&"verify".to_owned())).all(|argv| argv.contains(&"-no-CApath".to_owned()) && argv.contains(&"-no-CAstore".to_owned())));
    // Review counterexample 2: a verify that times out is no answer, for removal and for its retry.
    fake.fail.borrow_mut().push("verify");
    assert_eq!(trust_ensure(&fake, &absent).expect_err("no answer").code, "trust.ensure_failed");
    assert_eq!(trust_ensure(&fake, &absent).expect_err("still no answer").code, "trust.ensure_failed");
    assert_eq!(trust_ensure(&fake, &present).expect_err("no answer").code, "trust.ensure_failed");
}

#[test]
fn file_read_answers_absent_only_for_a_missing_path() {
    let fake = Fake::new();
    assert_eq!(file_read(&fake, &json!({"path": "/etc/gone.conf"})).expect("absent"), Read::Absent);
    for path in ["etc/app.conf", "/etc/./app.conf", "/etc/../app.conf", "//", "/etc/"] {
        assert_eq!(file_read(&fake, &json!({"path": path})).expect_err(path).code, "host.input_invalid", "{path}");
    }
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf", "content": true})).expect_err("unknown field").code, "host.input_invalid");
}

#[test]
fn file_read_stats_the_host_root_without_admitting_other_root_operations() {
    let fake = Fake::new();
    assert!(matches!(
        file_read(&fake, &json!({"path": "/"})),
        Ok(Read::Present { kind: "directory", sha256: None, listing: None, .. })
    ));
    for input in [
        json!({"path": "/", "content": {"offset": 0, "length": 1}}),
        json!({"path": "/", "entries": {"limit": 1}}),
        json!({"path": "/", "filesystem": true}),
        json!({"path": "/", "link_revision": true}),
        json!({"path": "/", "at": {"instance": {"project": "test", "name": "guest"}}}),
    ] {
        assert_eq!(file_read(&fake, &input).unwrap_err().code, "host.input_invalid", "{input}");
    }
}

#[test]
fn file_read_resolves_every_component_or_refuses_an_unresolved_chain() {
    let fake = Fake::new();
    fake.write("/srv/releases/1/tool", b"fixture");
    std::os::unix::fs::symlink("releases/1", fake.path("/srv/current")).unwrap();
    std::os::unix::fs::symlink("current", fake.path("/srv/reference")).unwrap();
    assert_eq!(
        file_read(&fake, &json!({"path": "/srv/reference/tool", "resolve": true})),
        Ok(Read::Resolved { resolved_path: "/srv/releases/1/tool".to_owned() }),
    );
    std::os::unix::fs::symlink("missing", fake.path("/srv/dangling")).unwrap();
    std::os::unix::fs::symlink("cycle", fake.path("/srv/cycle")).unwrap();
    for path in ["/srv/missing", "/srv/dangling", "/srv/cycle"] {
        assert_eq!(file_read(&fake, &json!({"path": path, "resolve": true})).unwrap_err().code, "file.read_failed");
    }
    for input in [
        json!({"path": "/srv/current", "resolve": false}),
        json!({"path": "/srv/current", "resolve": null}),
        json!({"path": "/srv/current", "resolve": true, "entries": {"limit": 1}}),
        json!({"path": "/srv/../srv/current", "resolve": true}),
        json!({"path": "/srv/current", "resolve": true, "at": {"instance": {"project": "test", "name": "guest"}}}),
    ] {
        assert_eq!(file_read(&fake, &input).unwrap_err().code, "host.input_invalid", "{input}");
    }
}

#[test]
fn file_read_answers_a_files_digest_owner_and_mode_and_a_repeat_answers_the_same() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    fs::set_permissions(fake.path("/etc/app.conf"), fs::Permissions::from_mode(0o4640)).expect("mode");
    let (uid, gid) = me();
    let expected = Read::Present { kind: "file", sha256: Some(sha256(b"listen = 9000\n")), link_sha256: None, uid, gid, mode: "4640".to_owned(), content: None, size: None, listing: None };
    let first = file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read");
    assert_eq!(first, expected);
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("repeat"), first);
    // It changes nothing, and the answer names no content.
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n");
    assert_eq!(fs::metadata(fake.path("/etc/app.conf")).expect("meta").mode() & 0o7777, 0o4640);
    let wire = serde_json::to_value(&first).expect("json");
    assert_eq!(wire, json!({"state": "present", "type": "file", "sha256": sha256(b"listen = 9000\n"), "uid": uid, "gid": gid, "mode": "4640"}));
    assert_eq!(serde_json::to_value(Read::Absent).expect("json"), json!({"state": "absent"}));
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn guarded_sealed_file_read_checks_owner_type_and_whole_file_size() {
    let fake = Fake::new();
    fake.write("/etc/private", b"private");
    std::os::unix::fs::symlink("private", fake.path("/etc/linked")).expect("link");
    let (uid, _) = me();
    let key = super::row2_tests::recipient();
    let input = |path, uid, max_size| json!({
        "path": path, "seal_to": key, "content": {"offset": 1, "length": 2},
        "guard": {"uid": uid, "max_size": max_size}
    });
    let accepted = file_read(&fake, &input("/etc/private", uid, 7)).expect("guarded read");
    let wire = serde_json::to_value(&accepted).expect("JSON");
    assert_eq!(wire["size"], 7);
    assert_eq!(wire["sha256"], sha256(b"private"));
    assert!(wire["content"].get("base64").is_none());
    assert_eq!(super::row2_tests::open(&wire.to_string()), b"ri");
    for refused in [input("/etc/private", uid ^ 1, 7), input("/etc/private", uid, 6), input("/etc/linked", uid, 7)] {
        assert_eq!(file_read(&fake, &refused).expect_err("guard refusal").code, "file.read_guard_unmet");
    }
    let mut unsealed = input("/etc/private", uid, 7);
    unsealed.as_object_mut().expect("object").remove("seal_to");
    assert_eq!(file_read(&fake, &unsealed).expect_err("unsealed guard").code, "host.input_invalid");
}

#[test]
fn guarded_removal_reads_only_the_owner_marker_and_removes_only_the_observed_link() {
    let fake = Fake::new();
    let (uid, gid) = me();
    let path = "/etc/orbit-schedule-probe.service";
    let marker = "X-Orbit-Schedule-ID=registered";
    let bytes = b"[Unit]\nX-Orbit-Schedule-ID=registered\nprivate text\n";
    fake.write(path, bytes);
    let read = json!({"path": path, "owner_line": marker});
    let facts = serde_json::to_value(file_read(&fake, &read).unwrap()).unwrap();
    assert_eq!(facts["owner_matches"], true);
    assert_eq!(facts["sha256"], sha256(bytes));
    assert!(facts.get("content").is_none());

    fake.write(path, b"X-Orbit-Schedule-ID=registered\nX-Orbit-Schedule-ID=foreign\n");
    let facts = serde_json::to_value(file_read(&fake, &read).unwrap()).unwrap();
    assert_eq!(facts["owner_matches"], false);

    let link = "/etc/timer-link";
    std::os::unix::fs::symlink("foreign.service", fake.path(link)).unwrap();
    let remove = json!({"path": link, "state": "absent", "from_link": {
        "sha256": sha256(path.as_bytes()), "uid": uid, "gid": gid
    }});
    assert!(file_ensure(&fake, &remove).is_err());
    assert_eq!(fs::read_link(fake.path(link)).unwrap(), std::path::Path::new("foreign.service"));
    fs::remove_file(fake.path(link)).unwrap();
    std::os::unix::fs::symlink(path, fake.path(link)).unwrap();
    assert_eq!(file_ensure(&fake, &remove).unwrap(), 1);
    assert_eq!(file_ensure(&fake, &remove).unwrap(), 0);
    assert!(fake.path(path).is_file());
}

#[test]
fn file_read_reports_a_link_and_a_folder_as_themselves() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink(fake.path("/etc/app.conf"), fake.path("/etc/link.conf")).expect("link");
    std::os::unix::fs::symlink(fake.path("/etc/gone.conf"), fake.path("/etc/dangling.conf")).expect("dangling link");
    let (uid, gid) = me();
    for path in ["/etc/link.conf", "/etc/dangling.conf"] {
        // The link itself, never the file it names: no digest, and the link's own mode.
        assert_eq!(file_read(&fake, &json!({"path": path})).expect(path), Read::Present { kind: "symlink", sha256: None, link_sha256: None, uid, gid, mode: "0777".to_owned(), content: None, size: None, listing: None }, "{path}");
    }
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o2750)).expect("mode");
    assert_eq!(file_read(&fake, &json!({"path": "/srv/site"})).expect("folder"), Read::Present { kind: "directory", sha256: None, link_sha256: None, uid, gid, mode: "2750".to_owned(), content: None, size: None, listing: None });
}

#[test]
fn file_read_entries_answers_a_stored_target_and_bounded_directory_names_without_following() {
    let fake = Fake::new();
    let (uid, gid) = me();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink("app.conf", fake.path("/etc/link.conf")).expect("link");
    std::os::unix::fs::symlink("../outside", fake.path("/etc/up.conf")).expect("stored");
    let link = file_read(&fake, &json!({"path": "/etc/link.conf", "entries": {"limit": 4}})).expect("link");
    assert_eq!(link, Read::Present { kind: "symlink", sha256: None, link_sha256: None, uid, gid, mode: "0777".into(), content: None, size: None, listing: Some(super::read::Listing::Target { target: "app.conf".into() }) });
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n", "the target is not opened");
    let up = file_read(&fake, &json!({"path": "/etc/up.conf", "entries": {"limit": 1}})).expect("stored");
    assert!(matches!(up, Read::Present { kind: "symlink", listing: Some(super::read::Listing::Target { target }), .. } if target == "../outside"));
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o755)).expect("mode");
    for name in ["c", "a", "b"] {
        fake.write(&format!("/srv/site/{name}"), b"x");
    }
    let listed = file_read(&fake, &json!({"path": "/srv/site", "entries": {"limit": 2}})).expect("directory");
    assert_eq!(listed, Read::Present { kind: "directory", sha256: None, link_sha256: None, uid, gid, mode: "0755".into(), content: None, size: None, listing: Some(super::read::Listing::Names { names: vec!["a".into(), "b".into()], truncated: true }) });
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf", "entries": {"limit": 1}})).expect("file"), Read::Present { kind: "file", sha256: None, link_sha256: None, uid, gid, mode: "0640".into(), content: None, size: None, listing: Some(super::read::Listing::Absent) });
    assert_eq!(file_read(&fake, &json!({"path": "/srv/gone", "entries": {"limit": 1}})).expect("absent"), Read::Absent);
    for path in ["/etc/../app.conf", "/etc/./app.conf"] {
        assert_eq!(file_read(&fake, &json!({"path": path, "entries": {"limit": 1}})).expect_err(path).code, "host.input_invalid", "{path}");
    }
    assert_eq!(file_read(&fake, &json!({"path": "/srv/site", "entries": {"limit": 0}})).expect_err("limit").code, "host.input_invalid");
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn file_read_entries_continues_after_a_name_and_keeps_the_directory_access_time() {
    let fake = Fake::new();
    let (uid, gid) = me();
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o755)).expect("mode");
    for name in ["c", "a", "b"] {
        fake.write(&format!("/srv/site/{name}"), b"x");
    }
    // An access time older than the change time, so relatime would update it on a plain listing.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
    fs::File::options().read(true).open(fake.path("/srv/site")).expect("open").set_times(fs::FileTimes::new().set_accessed(old)).expect("old atime");
    let before = fs::metadata(fake.path("/srv/site")).expect("meta");
    assert_eq!(before.atime(), 946_684_800);
    let page = file_read(&fake, &json!({"path": "/srv/site", "entries": {"limit": 2}})).expect("page");
    assert_eq!(page, Read::Present { kind: "directory", sha256: None, link_sha256: None, uid, gid, mode: "0755".into(), content: None, size: None, listing: Some(super::read::Listing::Names { names: vec!["a".into(), "b".into()], truncated: true }) });
    assert_eq!(fs::metadata(fake.path("/srv/site")).expect("meta").atime(), before.atime(), "listing does not touch the access time");
    let next = file_read(&fake, &json!({"path": "/srv/site", "entries": {"limit": 2, "after": "b"}})).expect("next");
    assert_eq!(next, Read::Present { kind: "directory", sha256: None, link_sha256: None, uid, gid, mode: "0755".into(), content: None, size: None, listing: Some(super::read::Listing::Names { names: vec!["c".into()], truncated: false }) });
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink("app.conf", fake.path("/etc/link.conf")).expect("link");
    assert_eq!(file_read(&fake, &json!({"path": "/etc/link.conf", "entries": {"limit": 1, "after": "b"}})).expect_err("after on a link").code, "host.input_invalid");
    for after in ["", ".", "..", "a/b"] {
        assert_eq!(file_read(&fake, &json!({"path": "/srv/site", "entries": {"limit": 1, "after": after}})).expect_err(after).code, "host.input_invalid", "{after}");
    }
    assert_eq!(file_read(&fake, &json!({"path": "/srv/site", "entries": {"limit": 1, "after": null}})).expect_err("null").code, "host.input_invalid");
}

#[test]
fn file_read_entries_stops_before_the_relay_bound_when_a_name_needs_escaping() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path("/srv/wide")).expect("folder");
    for index in 0..64 {
        let name = format!("{index:02}{}", "\"".repeat(250));
        fs::write(fake.path(&format!("/srv/wide/{name}")), b"x").expect("name");
    }
    let read = file_read(&fake, &json!({"path": "/srv/wide", "entries": {"limit": 64}})).expect("wide");
    let Read::Present { listing: Some(super::read::Listing::Names { names, truncated: true }), .. } = &read else { panic!("cut listing: {read:?}") };
    assert!(!names.is_empty() && names.len() < 64, "{names:?}");
    let line = serde_json::json!(&read).to_string();
    assert!(orbit_executor_core::relay::output_fits(&line), "{} bytes", line.len());
    let last = names.last().expect("one name").clone();
    let rest = file_read(&fake, &json!({"path": "/srv/wide", "entries": {"limit": 8, "after": last}})).expect("rest");
    let Read::Present { listing: Some(super::read::Listing::Names { names: more, .. }), .. } = &rest else { panic!("rest: {rest:?}") };
    assert!(!more.is_empty() && more[0].as_str() > last.as_str());
    assert!(orbit_executor_core::relay::output_fits(&serde_json::json!(&rest).to_string()));
}

#[test]
fn file_read_fails_a_read_error_and_never_answers_absent() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // A plain file where a folder must be is a read error, also for root.
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf/child"})).expect_err("not a folder").code, "file.read_failed");
    fs::set_permissions(fake.path("/etc/app.conf"), fs::Permissions::from_mode(0o000)).expect("seal file");
    let unreadable_file = file_read(&fake, &json!({"path": "/etc/app.conf"}));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o000)).expect("seal folder");
    let unreadable_folder = file_read(&fake, &json!({"path": "/etc/app.conf"}));
    let behind_folder = file_read(&fake, &json!({"path": "/etc/gone.conf"}));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o755)).expect("unseal");
    // Root reads any file and enters any folder; the tests run as a normal user (AGENTS.md).
    if me().0 != 0 {
        assert_eq!(unreadable_file.expect_err("unreadable file").code, "file.read_failed");
        assert_eq!(unreadable_folder.expect_err("unreadable folder").code, "file.read_failed");
        assert_eq!(behind_folder.expect_err("a missing file behind a sealed folder is unknown").code, "file.read_failed");
    }
}

#[test]
fn file_read_leaves_the_access_time_as_it_was() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // An access time older than the change time, so relatime would update it on a plain read.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
    fs::File::options().write(true).open(fake.path("/etc/app.conf")).expect("open").set_times(fs::FileTimes::new().set_accessed(old)).expect("old atime");
    let before = fs::symlink_metadata(fake.path("/etc/app.conf")).expect("meta");
    assert_eq!(before.atime(), 946_684_800);
    assert!(matches!(file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read"), Read::Present { kind: "file", .. }));
    let after = fs::symlink_metadata(fake.path("/etc/app.conf")).expect("meta");
    assert_eq!((after.atime(), after.atime_nsec()), (before.atime(), before.atime_nsec()), "the read wrote the access time");
    assert_eq!((after.mtime(), after.mtime_nsec()), (before.mtime(), before.mtime_nsec()));
}

/// A file's bytes that no text encoding reads, of `length` bytes.
fn noise(length: usize, seed: u8) -> Vec<u8> {
    (0..length).map(|at| u8::try_from((at * 131 + at / 251) % 256).expect("a byte") ^ seed).collect()
}

/// The bytes of a `content` answer, and the answer's digest and size.
fn range_of(read: &Read) -> (Vec<u8>, String, u64) {
    let Read::Present { kind: "file", sha256: Some(sha256), content: Some(content), size: Some(size), .. } = read else { panic!("a range: {read:?}") };
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, content.base64.as_deref().expect("clear bytes")).expect("base64");
    assert_eq!(usize::try_from(content.length).expect("length"), bytes.len(), "length counts the bytes");
    (bytes, sha256.clone(), *size)
}

#[test]
fn file_read_answers_a_large_file_in_ranges_that_join_to_its_one_digest() {
    let fake = Fake::new();
    // beast's Caddyfile is 164,319 bytes: six ranges of 32 KiB, the last 479 bytes.
    let file = noise(164_319, 0);
    fake.write("/etc/caddy/Caddyfile", &file);
    let mut joined = Vec::new();
    for at in 0..6u64 {
        let read = file_read(&fake, &json!({"path": "/etc/caddy/Caddyfile", "content": {"offset": at * 32_768, "length": 32_768}})).expect("range");
        let (bytes, digest, size) = range_of(&read);
        assert_eq!((digest.as_str(), size), (sha256(&file).as_str(), 164_319), "range {at}: the whole file's digest and length");
        let Read::Present { content: Some(content), .. } = &read else { unreachable!() };
        assert_eq!(content.offset, at * 32_768);
        assert_eq!(bytes.len(), if at == 5 { 479 } else { 32_768 });
        joined.extend(bytes);
        // The answer holds its fields alone, and a full range fits one reply with room to spare.
        let wire = serde_json::to_value(&read).expect("json");
        let mut keys: Vec<&str> = wire.as_object().expect("object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["content", "gid", "mode", "sha256", "size", "state", "type", "uid"]);
        let mut range_keys: Vec<&str> = wire["content"].as_object().expect("range").keys().map(String::as_str).collect();
        range_keys.sort_unstable();
        assert_eq!(range_keys, ["base64", "length", "offset"]);
        let line = wire.to_string();
        assert!(line.len() < 48 * 1024 && orbit_executor_core::relay::output_fits(&line), "range {at}: {} bytes", line.len());
    }
    assert_eq!(joined, file, "the ranges join to the file");
    assert_eq!(fake.read("/etc/caddy/Caddyfile"), file, "it changes nothing");
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn file_read_ranges_of_a_file_rewritten_between_them_answer_different_digests() {
    let fake = Fake::new();
    let before = noise(65_536, 0);
    fake.write("/etc/caddy/Caddyfile", &before);
    let range = |offset: u64| json!({"path": "/etc/caddy/Caddyfile", "content": {"offset": offset, "length": 32_768}});
    let (_, first, _) = range_of(&file_read(&fake, &range(0)).expect("first range"));
    // The same length, written in place through the same inode, as a writer that truncates and writes would.
    let after = noise(65_536, 0x5a);
    fs::write(fake.path("/etc/caddy/Caddyfile"), &after).expect("rewrite in place");
    let (bytes, second, size) = range_of(&file_read(&fake, &range(32_768)).expect("second range"));
    assert_eq!((first.as_str(), size), (sha256(&before).as_str(), 65_536));
    assert_eq!(second, sha256(&after), "the second range carries the new file's digest");
    assert_ne!(first, second, "a join of the two ranges fails its digest check");
    assert_eq!(bytes, after[32_768..], "each range comes from the file its digest names");
    // Replaced by a rename, a new inode, the next range also names the new file's digest.
    fake.write("/etc/caddy/Caddyfile.new", &before);
    fs::rename(fake.path("/etc/caddy/Caddyfile.new"), fake.path("/etc/caddy/Caddyfile")).expect("replace");
    assert_eq!(range_of(&file_read(&fake, &range(32_768)).expect("third range")).1, sha256(&before));
}

#[test]
fn file_read_answers_fewer_bytes_at_the_end_of_a_file_and_none_at_or_past_it() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    fake.write("/etc/empty.conf", b"");
    let read = |path: &str, offset: u64, length: u32| range_of(&file_read(&fake, &json!({"path": path, "content": {"offset": offset, "length": length}})).expect("range"));
    let digest = sha256(b"listen = 9000\n");
    assert_eq!(read("/etc/app.conf", 0, 32_768), (b"listen = 9000\n".to_vec(), digest.clone(), 14));
    assert_eq!(read("/etc/app.conf", 9, 100), (b"9000\n".to_vec(), digest.clone(), 14), "fewer at the end");
    assert_eq!(read("/etc/app.conf", 9, 2), (b"90".to_vec(), digest.clone(), 14), "inside the file");
    for offset in [14, 15, u64::MAX - 1, u64::MAX] {
        assert_eq!(read("/etc/app.conf", offset, 32_768), (Vec::new(), digest.clone(), 14), "offset {offset}");
    }
    assert_eq!(read("/etc/empty.conf", 0, 1), (Vec::new(), sha256(b""), 0));
    let wire = serde_json::to_value(file_read(&fake, &json!({"path": "/etc/app.conf", "content": {"offset": 14, "length": 1}})).expect("past")).expect("json");
    assert_eq!(wire["content"], json!({"offset": 14, "length": 0, "base64": ""}));
    assert_eq!(wire["size"], json!(14));
}

#[test]
fn file_read_content_of_anything_but_a_plain_file_fails_and_a_missing_file_answers_absent() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink(fake.path("/etc/app.conf"), fake.path("/etc/link.conf")).expect("link");
    assert!(std::process::Command::new("mkfifo").arg(fake.path("/etc/pipe")).status().expect("mkfifo").success(), "mkfifo");
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    let range = json!({"offset": 0, "length": 32_768});
    for path in ["/etc/link.conf", "/etc/pipe", "/srv/site"] {
        assert_eq!(file_read(&fake, &json!({"path": path, "content": range})).expect_err(path).code, "file.read_failed", "{path}");
        // Without content each still answers what it is.
        assert!(matches!(file_read(&fake, &json!({"path": path})).expect(path), Read::Present { sha256: None, content: None, size: None, .. }), "{path}");
    }
    assert_eq!(file_read(&fake, &json!({"path": "/etc/gone.conf", "content": range})).expect("absent"), Read::Absent);
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n");
}

#[test]
fn file_read_answers_the_type_owner_and_mode_of_a_socket_without_opening_it() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path("/run")).expect("run");
    let _listener = std::os::unix::net::UnixListener::bind(fake.path("/run/x.sock")).expect("socket");
    fs::set_permissions(fake.path("/run/x.sock"), fs::Permissions::from_mode(0o660)).expect("mode");
    let meta = fs::symlink_metadata(fake.path("/run/x.sock")).expect("meta");
    assert_eq!(
        file_read(&fake, &json!({"path": "/run/x.sock"})).expect("socket"),
        Read::Present { kind: "socket", sha256: None, link_sha256: None, uid: meta.uid(), gid: meta.gid(), mode: "0660".to_owned(), content: None, size: None, listing: None },
    );
    let range = json!({"offset": 0, "length": 1});
    assert_eq!(file_read(&fake, &json!({"path": "/run/x.sock", "content": range})).expect_err("content").code, "file.read_failed");
}

#[test]
fn file_read_refuses_a_content_length_outside_one_to_32_kib_and_any_other_shape() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    for length in [1, 32_768] {
        assert!(file_read(&fake, &json!({"path": "/etc/app.conf", "content": {"offset": 0, "length": length}})).is_ok(), "{length}");
    }
    let refused = [
        json!({"offset": 0, "length": 0}),
        json!({"offset": 0, "length": 32_769}),
        json!({"offset": 0, "length": 4_294_967_296_u64}),
        json!({"offset": 0, "length": -1}),
        json!({"offset": -1, "length": 1}),
        json!({"offset": 1.5, "length": 1}),
        json!({"offset": 0}),
        json!({"length": 1}),
        json!({"offset": 0, "length": 1, "end": 1}),
        json!({"offset": "0", "length": 1}),
        json!([0, 1]),
        json!(null),
        json!(true),
        json!("0-1"),
    ];
    for content in refused {
        assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf", "content": content})).expect_err("refused").code, "host.input_invalid", "{content}");
    }
    // A bad range on a missing path refuses too, before any open.
    assert_eq!(file_read(&fake, &json!({"path": "/etc/gone.conf", "content": {"offset": 0, "length": 0}})).expect_err("refused").code, "host.input_invalid");
    // A positional order holds the path alone, as before content existed.
    assert!(matches!(file_read(&fake, &json!(["/etc/app.conf"])).expect("positional"), Read::Present { content: None, size: None, .. }));
    assert_eq!(file_read(&fake, &json!(["/etc/app.conf", {"offset": 0, "length": 1}])).expect_err("positional range").code, "host.input_invalid");
}

#[test]
fn file_read_without_content_answers_the_same_bytes_as_before() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    let (uid, gid) = me();
    let answer = serde_json::json!(file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read")).to_string();
    // The executor's line, `json!(answer)`, as main encodes it with and without preserve_order.
    let main = json!({"state": "present", "type": "file", "sha256": sha256(b"listen = 9000\n"), "uid": uid, "gid": gid, "mode": "0640"}).to_string();
    assert_eq!(answer, main);
    assert!(!answer.contains("size") && !answer.contains("content"), "{answer}");
}

const WEB: u32 = 40_001;
const OTHER_USER: u32 = 40_002;
const TEAM: u32 = 40_003;
/// A second group of the `other` account.
const STAFF: u32 = 40_004;
const NONE: u32 = u32::MAX;

/// A path's list as `(tag, id, perm)`, read straight from its attribute: `None` when it has none.
fn listed(fake: &Fake, path: &str, attribute: &str) -> Option<Vec<(u16, u32, u16)>> {
    let file = fs::File::open(fake.path(path)).expect("open");
    let bytes = acl::read_xattr(std::os::fd::AsFd::as_fd(&file), attribute).expect("read")?;
    assert_eq!(bytes[..4], [2, 0, 0, 0], "version 2");
    Some(bytes[4..].chunks(8).map(|entry| (u16::from_le_bytes([entry[0], entry[1]]), u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]), u16::from_le_bytes([entry[2], entry[3]]))).collect())
}

/// Writes a path's list from `(tag, id, perm)` entries, encoded here by hand.
fn put(fake: &Fake, path: &str, attribute: &str, entries: &[(u16, u32, u16)]) {
    let mut bytes = vec![2, 0, 0, 0];
    for (tag, id, perm) in entries {
        bytes.extend(tag.to_le_bytes());
        bytes.extend(perm.to_le_bytes());
        bytes.extend(id.to_le_bytes());
    }
    let file = fs::File::open(fake.path(path)).expect("open");
    acl::write_xattr(std::os::fd::AsFd::as_fd(&file), attribute, Some(&bytes)).expect("write");
}

/// One list entry as `(tag, id, perm)`.
type Entry = (u16, u32, u16);

/// What each path of `paths` holds: both lists and the mode.
type Entries = Option<Vec<(u16, u32, u16)>>;

fn snapshot(fake: &Fake, paths: &[&str]) -> Vec<(Entries, Entries, u32)> {
    paths.iter().map(|path| (listed(fake, path, acl::ACCESS), fs::metadata(fake.path(path)).expect("meta").is_dir().then(|| listed(fake, path, acl::DEFAULT)).flatten(), mode_of(fake, path))).collect()
}

fn changes(acl: Result<Acl, Failure>) -> u32 {
    acl.expect("applied").changes
}

/// A folder tree: `/srv/app` with `a/b`, a plain file, an executable and a file in the deepest folder, all 0755 or 0644.
fn app_tree(fake: &Fake) -> Vec<&'static str> {
    fs::create_dir_all(fake.path("/srv/app/a/b")).expect("folders");
    for (path, mode) in [("/srv/app/top.txt", 0o644), ("/srv/app/a/run.sh", 0o755), ("/srv/app/a/b/file", 0o644)] {
        fs::write(fake.path(path), "x").expect("file");
        fs::set_permissions(fake.path(path), fs::Permissions::from_mode(mode)).expect("mode");
    }
    for folder in ["/srv/app", "/srv/app/a", "/srv/app/a/b"] {
        fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(0o755)).expect("mode");
    }
    vec!["/srv/app", "/srv/app/a", "/srv/app/a/b", "/srv/app/top.txt", "/srv/app/a/run.sh", "/srv/app/a/b/file"]
}

#[test]
fn acl_ensure_path_scope_sets_one_entry_on_one_path_and_repeats_with_zero() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-x"});
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { changes: 1, ..Acl::default() }));
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS), Some(vec![(1, NONE, 7), (2, WEB, 5), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]));
    assert!(paths[1..].iter().all(|path| listed(&fake, path, acl::ACCESS).is_none()), "nothing below the path changes");
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/missing", "user": "web", "perms": "r-x", "optional": true}))), 0);
    for bad in [json!({"path": "/srv/app", "user": "web", "perms": "rwxa"}), json!({"path": "/srv/app", "user": "web", "group": "team", "perms": "r-x"}), json!({"path": "/srv/app", "perms": "r-x"}), json!({"path": "/srv/app", "user": "web", "perms": "r-x", "run_as": "app"}), json!({"path": "/srv/app", "user": "web", "perms": "r-x", "scope": "recursive"})] {
        assert_eq!(acl_ensure(&fake, &bad).expect_err("invalid").code, "host.input_invalid", "{bad}");
    }
}

#[test]
fn acl_ensure_compares_exact_effective_permissions() {
    let fake = Fake::new();
    app_tree(&fake);
    // `--x` is not `---`, and a mask that cuts the entry is a difference too.
    put(&fake, "/srv/app/top.txt", acl::ACCESS, &[(1, NONE, 6), (2, WEB, 1), (4, NONE, 4), (0x10, NONE, 1), (0x20, NONE, 4)]);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/top.txt", "user": "web", "perms": "---"}))), 1);
    put(&fake, "/srv/app/a", acl::ACCESS, &[(1, NONE, 7), (2, WEB, 5), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 5)]);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/a", "user": "web", "perms": "r-x"}))), 1);
    assert_eq!(listed(&fake, "/srv/app/a", acl::ACCESS), Some(vec![(1, NONE, 7), (2, WEB, 5), (4, NONE, 4), (0x10, NONE, 5), (0x20, NONE, 5)]));
    // `X` is search on a folder and an executable, nothing on a plain file.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/a/b/file", "user": "web", "perms": "r-X"}))), 1);
    assert_eq!(listed(&fake, "/srv/app/a/b/file", acl::ACCESS).expect("acl")[1], (2, WEB, 4));
}

#[test]
fn acl_ensure_path_scope_refuses_a_mask_that_widens_another_entry() {
    let fake = Fake::new();
    app_tree(&fake);
    let start = [(1, NONE, 7), (2, OTHER_USER, 6), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 5)];
    put(&fake, "/srv/app", acl::ACCESS, &start);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r--"}))), 1);
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS).expect("acl")[4], (0x10, NONE, 4), "the mask stays");
    put(&fake, "/srv/app", acl::ACCESS, &start);
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rw-"})).expect_err("would widen").code, "acl.ensure_failed");
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS), Some(start.to_vec()));
}

#[test]
fn acl_ensure_tree_converges_one_entry_on_every_folder_and_file() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"});
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { tree: true, changes: 6, ..Acl::default() }));
    for path in &paths {
        let search = !["/srv/app/top.txt", "/srv/app/a/b/file"].contains(path);
        assert_eq!(listed(&fake, path, acl::ACCESS).expect("acl")[1], (2, WEB, if search { 5 } else { 4 }), "{path}");
    }
    assert_eq!(changes(acl_ensure(&fake, &input)), 0, "a repeat changes nothing");
    put(&fake, "/srv/app/a/b", acl::ACCESS, &[(1, NONE, 7), (2, WEB, 7), (4, NONE, 5), (0x10, NONE, 7), (0x20, NONE, 5)]);
    assert_eq!(changes(acl_ensure(&fake, &input)), 1, "only the drifted path changes");
}

#[test]
fn acl_ensure_tree_takes_a_group_subject_for_access_and_default_entries() {
    let fake = Fake::new();
    app_tree(&fake);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "group": "team", "perms": "r-X", "scope": "tree"}))), 6);
    assert_eq!(listed(&fake, "/srv/app/top.txt", acl::ACCESS), Some(vec![(1, NONE, 6), (4, NONE, 4), (8, TEAM, 4), (0x10, NONE, 4), (0x20, NONE, 4)]));
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "group": "team", "perms": "r-x", "default": true, "scope": "tree"}))), 3);
    assert_eq!(listed(&fake, "/srv/app/a", acl::DEFAULT), Some(vec![(1, NONE, 7), (4, NONE, 5), (8, TEAM, 5), (0x10, NONE, 5), (0x20, NONE, 5)]));
}

#[test]
fn acl_ensure_tree_skips_links_and_never_follows_them() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::create_dir_all(fake.path("/outside/deep")).expect("outside");
    fs::write(fake.path("/outside/secret"), "s").expect("secret");
    std::os::unix::fs::symlink(fake.path("/outside"), fake.path("/srv/app/to-folder")).expect("link");
    std::os::unix::fs::symlink(fake.path("/outside/secret"), fake.path("/srv/app/a/to-file")).expect("link");
    std::os::unix::fs::symlink("../../outside", fake.path("/srv/app/a/relative")).expect("link");
    std::os::unix::fs::symlink("/", fake.path("/srv/app/to-root")).expect("link");
    let outside = snapshot(&fake, &["/outside", "/outside/deep", "/outside/secret"]);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rwX", "scope": "tree"}))), 6, "four links skipped");
    assert_eq!(snapshot(&fake, &["/outside", "/outside/deep", "/outside/secret"]), outside, "nothing a link points to changes");
    // A root that is a link is skipped; a link among the root's ancestors refuses.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/to-folder", "user": "web", "perms": "rwX", "scope": "tree"}))), 0);
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app/to-folder/deep", "user": "web", "perms": "rwX", "scope": "tree"})).expect_err("ancestor link").code, "acl.ensure_failed");
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app/to-folder/deep", "user": "web", "perms": "rwX"})).expect_err("ancestor link").code, "acl.ensure_failed");
    assert_eq!(snapshot(&fake, &["/outside", "/outside/deep", "/outside/secret"]), outside);
}

#[test]
fn acl_ensure_tree_refuses_the_root_its_aliases_and_a_plain_file() {
    let fake = Fake::new();
    app_tree(&fake);
    for root in ["/", "//", "/.", "/..", "/./", "/srv/..", "/srv/../", "/srv/./..", "srv", ""] {
        assert_eq!(acl_ensure(&fake, &json!({"path": root, "user": "web", "perms": "r-x", "scope": "tree"})).expect_err(root).code, "host.input_invalid", "{root}");
    }
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app/top.txt", "user": "web", "perms": "r-x", "scope": "tree"})).expect_err("file").code, "host.input_invalid");
    assert!(listed(&fake, "/srv/app/top.txt", acl::ACCESS).is_none());
}

#[test]
fn acl_ensure_tree_grant_may_widen_the_mask_but_never_owner_or_other_bits() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    for path in &paths {
        put(&fake, path, acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 6), (4, NONE, 4), (8, TEAM, 5), (0x10, NONE, 4), (0x20, NONE, 1)]);
    }
    let before: Vec<u32> = paths.iter().map(|path| mode_of(&fake, path)).collect();
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rw-", "scope": "tree"}))), 6);
    for (path, mode) in paths.iter().zip(before) {
        let held = listed(&fake, path, acl::ACCESS).expect("acl");
        // As `setfacl -R -m` does, the mask widens so the entry takes effect; every other entry keeps its own bits.
        assert_eq!(held, vec![(1, NONE, 7), (2, WEB, 6), (2, OTHER_USER, 6), (4, NONE, 4), (8, TEAM, 5), (0x10, NONE, 6), (0x20, NONE, 1)], "{path}");
        assert_eq!(mode_of(&fake, path) & 0o7707, mode & 0o7707, "{path}: owner and other bits");
    }
}

#[test]
fn acl_ensure_tree_sets_a_default_entry_on_folders_only() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "---", "default": true, "scope": "tree"});
    assert_eq!(changes(acl_ensure(&fake, &input)), 3, "three folders, no file");
    for folder in &paths[..3] {
        // The first default entry seeds the default list from the access list.
        assert_eq!(listed(&fake, folder, acl::DEFAULT), Some(vec![(1, NONE, 7), (2, WEB, 0), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]), "{folder}");
        assert!(listed(&fake, folder, acl::ACCESS).is_none(), "{folder}: no access entry");
    }
    assert!(paths[3..].iter().all(|file| listed(&fake, file, acl::ACCESS).is_none()));
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    // The access entry of the same tree reaches the files too and leaves the default lists as they are.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "---", "scope": "tree"}))), 6);
    assert_eq!(listed(&fake, "/srv/app/a", acl::DEFAULT).expect("default")[1], (2, WEB, 0));
}

#[test]
fn acl_ensure_tree_rolls_every_change_back_when_a_read_fails() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    fs::create_dir_all(fake.path("/srv/app/z-closed/inner")).expect("closed");
    let before = snapshot(&fake, &paths);
    fs::set_permissions(fake.path("/srv/app/z-closed"), fs::Permissions::from_mode(0o000)).expect("close");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-x", "scope": "tree", "optional": true});
    let failure = acl_ensure(&fake, &input).expect_err("unreadable folder");
    fs::set_permissions(fake.path("/srv/app/z-closed"), fs::Permissions::from_mode(0o755)).expect("open");
    assert_eq!(failure.code, "acl.ensure_failed");
    assert!(failure.detail.contains("/srv/app/z-closed"), "{}", failure.detail);
    assert_eq!(snapshot(&fake, &paths), before, "the paths written before the failure are put back");
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/none", "user": "web", "perms": "r-x", "scope": "tree"})).expect_err("missing").code, "acl.ensure_failed");
}

#[test]
fn acl_ensure_tree_rolls_back_a_failed_write_and_a_failed_read_back() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    put(&fake, "/srv/app/a", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 4), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]);
    let before = snapshot(&fake, &paths);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"});
    fake.fail_set.set(Some(4));
    assert_eq!(acl_ensure(&fake, &input).expect_err("write").code, "acl.ensure_failed");
    assert_eq!(snapshot(&fake, &paths), before, "a failed write leaves no write behind");
    fake.fail_set.set(None);
    fake.sets.set(0);
    fake.fail_read_after.set(Some(5));
    let failure = acl_ensure(&fake, &input).expect_err("read-back");
    assert_eq!(failure.code, "acl.ensure_failed");
    assert!(failure.detail.contains("scripted read failure"), "{}", failure.detail);
    assert_eq!(snapshot(&fake, &paths), before, "a failed read-back leaves no write behind");
    fake.fail_read_after.set(None);
    assert_eq!(changes(acl_ensure(&fake, &input)), 6);
}

#[test]
fn acl_ensure_tree_leaves_hard_linked_files_and_keeps_raw_names() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::create_dir_all(fake.path("/outside")).expect("outside");
    fs::write(fake.path("/outside/shared"), "s").expect("shared");
    fs::hard_link(fake.path("/outside/shared"), fake.path("/srv/app/shared")).expect("hard link");
    let raw = fake.path("/srv/app").join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    fs::write(&raw, "x").expect("non-UTF-8 name");
    fs::write(fake.path("/srv/app/back\\slash"), "x").expect("backslash name");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r--", "scope": "tree"});
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { tree: true, changes: 8, skipped_hard_links: 1, skipped: vec![Skipped { path: "/srv/app/shared".to_owned(), reason: Reason::HardLink }], ..Acl::default() }));
    assert!(listed(&fake, "/outside/shared", acl::ACCESS).is_none(), "a file with a name outside the tree is left as it is");
    let file = fs::File::open(&raw).expect("open");
    assert!(acl::read_xattr(std::os::fd::AsFd::as_fd(&file), acl::ACCESS).expect("read").is_some());
    assert!(listed(&fake, "/srv/app/back\\slash", acl::ACCESS).is_some());
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { tree: true, changes: 0, skipped_hard_links: 1, skipped: vec![Skipped { path: "/srv/app/shared".to_owned(), reason: Reason::HardLink }], ..Acl::default() }));
}

#[test]
fn acl_ensure_tree_keep_mask_records_an_entry_a_restrictive_mask_cuts_as_setfacl_n_does() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::write(fake.path("/srv/app/secret"), "s").expect("file");
    fs::set_permissions(fake.path("/srv/app/secret"), fs::Permissions::from_mode(0o600)).expect("mode 0600");
    let narrow = [(1, NONE, 7), (2, OTHER_USER, 7), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)];
    put(&fake, "/srv/app/a", acl::ACCESS, &narrow);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "rwX", "scope": "tree", "mask": "keep"});
    assert_eq!(changes(acl_ensure(&fake, &input)), 7);
    // `setfacl -n` records `rw-` and gives a list without a mask the group's bits: a 0600 file leaves the entry `---`.
    assert_eq!(listed(&fake, "/srv/app/secret", acl::ACCESS), Some(vec![(1, NONE, 6), (2, WEB, 6), (4, NONE, 0), (0x10, NONE, 0), (0x20, NONE, 0)]));
    assert_eq!(mode_of(&fake, "/srv/app/secret"), 0o600);
    assert_eq!(listed(&fake, "/srv/app/a", acl::ACCESS), Some(vec![(1, NONE, 7), (2, WEB, 7), (2, OTHER_USER, 7), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]), "the mask stays");
    assert_eq!(listed(&fake, "/srv/app/top.txt", acl::ACCESS), Some(vec![(1, NONE, 6), (2, WEB, 6), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 4)]));
    assert_eq!(changes(acl_ensure(&fake, &input)), 0, "a cut entry is converged");
}

#[test]
fn acl_ensure_default_entries_set_the_default_mask_as_setfacl_does() {
    let fake = Fake::new();
    app_tree(&fake);
    for folder in ["/srv/app", "/srv/app/a"] {
        fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(0o750)).expect("mode");
        put(&fake, folder, acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 7), (4, NONE, 5), (0x10, NONE, 7), (0x20, NONE, 0)]);
    }
    // `setfacl -d -m` starts a default list from the owner, group and other entries, and its mask is the union.
    let input = json!({"path": "/srv/app", "user": "web", "perms": "rwx", "default": true, "scope": "tree", "mask": "recalculate"});
    put(&fake, "/srv/app/a", acl::DEFAULT, &[(1, NONE, 7), (2, OTHER_USER, 7), (4, NONE, 5), (0x10, NONE, 0), (0x20, NONE, 0)]);
    assert_eq!(changes(acl_ensure(&fake, &input)), 3);
    assert_eq!(listed(&fake, "/srv/app", acl::DEFAULT), Some(vec![(1, NONE, 7), (2, WEB, 7), (4, NONE, 5), (0x10, NONE, 7), (0x20, NONE, 0)]));
    assert_eq!(listed(&fake, "/srv/app/a", acl::DEFAULT), Some(vec![(1, NONE, 7), (2, WEB, 7), (2, OTHER_USER, 7), (4, NONE, 5), (0x10, NONE, 7), (0x20, NONE, 0)]), "a cut mask is recalculated");
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    // With `-n` a new default list takes the group's bits as its mask.
    fs::create_dir(fake.path("/srv/c")).expect("folder");
    fs::set_permissions(fake.path("/srv/c"), fs::Permissions::from_mode(0o750)).expect("mode");
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/c", "user": "web", "perms": "rwx", "default": true, "scope": "tree", "mask": "keep"}))), 1);
    assert_eq!(listed(&fake, "/srv/c", acl::DEFAULT), Some(vec![(1, NONE, 7), (2, WEB, 7), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 0)]));
}

#[test]
fn acl_ensure_recalculated_mask_never_refuses_a_passage() {
    let fake = Fake::new();
    app_tree(&fake);
    put(&fake, "/srv/app", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 7), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 5)]);
    let passage = json!({"path": "/srv/app", "user": "web", "perms": "--x"});
    assert_eq!(acl_ensure(&fake, &passage).expect_err("would widen").code, "acl.ensure_failed");
    // `setfacl -m u:web:--x` recalculates the mask from every group-class entry and accepts the change.
    let passage = json!({"path": "/srv/app", "user": "web", "perms": "--x", "mask": "recalculate"});
    assert_eq!(changes(acl_ensure(&fake, &passage)), 1);
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS), Some(vec![(1, NONE, 7), (2, WEB, 1), (2, OTHER_USER, 7), (4, NONE, 4), (0x10, NONE, 7), (0x20, NONE, 5)]));
    assert_eq!(mode_of(&fake, "/srv/app"), 0o775, "the group bits show the mask; owner and other stay");
    assert_eq!(changes(acl_ensure(&fake, &passage)), 0);
}

#[test]
fn acl_ensure_tree_reports_each_skip_by_reason_and_never_changes_a_name_outside_the_tree() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::create_dir_all(fake.path("/outside")).expect("outside");
    fs::write(fake.path("/outside/shared"), "s").expect("shared");
    fs::hard_link(fake.path("/outside/shared"), fake.path("/srv/app/shared")).expect("hard link");
    assert!(std::process::Command::new("mkfifo").arg(fake.path("/srv/app/a/pipe")).status().expect("mkfifo").success());
    std::os::unix::fs::symlink(fake.path("/outside"), fake.path("/srv/app/to-folder")).expect("link");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"});
    let skipped = |path: &str, reason| Skipped { path: path.to_owned(), reason };
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!((held.changes, held.skipped_hard_links, held.skipped_special_files, held.skipped_links), (6, 1, 1, 1));
    assert_eq!(held.skipped, vec![skipped("/srv/app/a/pipe", Reason::SpecialFile), skipped("/srv/app/shared", Reason::HardLink), skipped("/srv/app/to-folder", Reason::Link)]);
    let output: serde_json::Value = serde_json::from_str(&serde_json::to_string(&held).expect("json")).expect("parse");
    assert_eq!(output["skipped"][1], json!({"path": "/srv/app/shared", "reason": "hard_link"}));
    // Special files change when asked; a file or FIFO with a name outside the tree never does, and a link is never followed.
    assert!(std::process::Command::new("mkfifo").arg(fake.path("/outside/fifo")).status().expect("mkfifo").success());
    fs::hard_link(fake.path("/outside/fifo"), fake.path("/srv/app/fifo")).expect("hard-linked fifo");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "walk": {"special_files": true}});
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!((held.changes, held.skipped_hard_links, held.skipped_links), (1, 2, 1));
    assert_eq!(held.skipped, vec![skipped("/srv/app/fifo", Reason::HardLink), skipped("/srv/app/shared", Reason::HardLink), skipped("/srv/app/to-folder", Reason::Link)]);
    assert!(listed(&fake, "/outside/shared", acl::ACCESS).is_none(), "the outside name of a file stays untouched");
    let fifo = rustix::fs::open(fake.path("/outside/fifo"), rustix::fs::OFlags::PATH | rustix::fs::OFlags::NOFOLLOW, rustix::fs::Mode::empty()).expect("open");
    assert!(acl::read_xattr(std::os::fd::AsFd::as_fd(&fifo), acl::ACCESS).expect("read").is_none(), "the outside name of a FIFO stays untouched");
    // Without special-file traversal the same FIFO is a special file: one reason per path.
    let plain = acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"})).expect("applied");
    assert_eq!((plain.skipped_hard_links, plain.skipped_special_files), (1, 2));
    assert!(plain.skipped.contains(&skipped("/srv/app/fifo", Reason::SpecialFile)));
    let pipe = raw(&fake, "/srv/app/a/pipe");
    assert_eq!((u16::from_le_bytes([pipe[12], pipe[13]]), u32::from_le_bytes([pipe[16], pipe[17], pipe[18], pipe[19]])), (2, WEB));
    assert!(listed(&fake, "/outside", acl::ACCESS).is_none(), "the link is not followed");
    assert_eq!(acl_ensure(&fake, &input).expect("applied").changes, 0);
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "walk": {"hard_links": true}})).expect_err("no such option").code, "host.input_invalid");
    let path_scope = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "walk": {"special_files": true}});
    assert_eq!(acl_ensure(&fake, &path_scope).expect_err("tree only").code, "host.input_invalid");
}

#[test]
fn acl_ensure_owner_guard_leaves_and_reports_foreign_paths_but_walks_their_folders() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    // Every path belongs to the test's user: `other` owns none of them, `app` all of them.
    reachable_root(&fake);
    let foreign = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "owner": "other"});
    let before = snapshot(&fake, &paths);
    let held = acl_ensure(&fake, &foreign).expect("applied");
    assert_eq!((held.changes, held.skipped_foreign_owner), (0, 6), "the walk enters a foreign folder");
    assert_eq!(held.skipped[0], Skipped { path: "/srv/app".to_owned(), reason: Reason::ForeignOwner });
    assert_eq!(snapshot(&fake, &paths), before);
    let own = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "owner": "app"});
    assert_eq!(acl_ensure(&fake, &own), Ok(Acl { tree: true, changes: 6, ..Acl::default() }));
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "owner": "ghost"})).expect_err("no such owner").code, "acl.ensure_failed");
}

#[test]
fn acl_ensure_x_reads_an_execute_bit_the_mask_hides_as_setfacl_does() {
    let fake = Fake::new();
    app_tree(&fake);
    // Each file is 0600 with one entry holding an execute bit that the `---` mask hides; the last has none.
    let lists: [(&str, Vec<Entry>); 5] = [
        ("target", vec![(1, NONE, 6), (2, WEB, 1), (4, NONE, 0), (0x10, NONE, 0), (0x20, NONE, 0)]),
        ("named-user", vec![(1, NONE, 6), (2, OTHER_USER, 1), (4, NONE, 0), (0x10, NONE, 0), (0x20, NONE, 0)]),
        ("named-group", vec![(1, NONE, 6), (4, NONE, 0), (8, TEAM, 1), (0x10, NONE, 0), (0x20, NONE, 0)]),
        ("owning-group", vec![(1, NONE, 6), (2, OTHER_USER, 4), (4, NONE, 1), (0x10, NONE, 0), (0x20, NONE, 0)]),
        ("plain", vec![(1, NONE, 6), (2, OTHER_USER, 4), (4, NONE, 0), (0x10, NONE, 0), (0x20, NONE, 0)]),
    ];
    for (name, list) in &lists {
        let path = format!("/srv/app/a/b/{name}");
        fs::write(fake.path(&path), "x").expect("file");
        fs::set_permissions(fake.path(&path), fs::Permissions::from_mode(0o600)).expect("mode 0600");
        put(&fake, &path, acl::ACCESS, list);
    }
    let held = |name: &str| listed(&fake, &format!("/srv/app/a/b/{name}"), acl::ACCESS).expect("acl").into_iter().find(|(tag, id, _)| (*tag, *id) == (2, WEB)).map(|(_, _, perm)| perm);
    // The default rule reads the mode alone: `r--`.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/a/b", "user": "web", "perms": "r-X", "scope": "tree"}))), 7);
    assert_eq!(held("named-user"), Some(4));
    let input = json!({"path": "/srv/app/a/b", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep"});
    for (name, list) in &lists {
        put(&fake, &format!("/srv/app/a/b/{name}"), acl::ACCESS, list);
    }
    acl_ensure(&fake, &input).expect("applied");
    for name in ["target", "named-user", "named-group", "owning-group"] {
        assert_eq!(held(name), Some(5), "{name}: `X` reads the list");
        assert_eq!(mode_of(&fake, &format!("/srv/app/a/b/{name}")), 0o600, "{name}: the mask stays");
    }
    assert_eq!(held("plain"), Some(4));
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
}

#[test]
fn acl_ensure_owner_guard_walks_only_what_the_account_can_list_and_search() {
    let fake = Fake::new();
    app_tree(&fake);
    for (folder, mode) in [("/srv/app/closed", 0o000), ("/srv/app/search-only", 0o111), ("/srv/app/listed", 0o755)] {
        fs::create_dir(fake.path(folder)).expect("folder");
        fs::write(fake.path(&format!("{folder}/inside")), "x").expect("file");
        fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(mode)).expect("mode");
    }
    let inside = snapshot_inside(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "app"});
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!(held.skipped_inaccessible, 2);
    let reported: Vec<(String, Reason)> = held.skipped.iter().map(|skipped| (skipped.path.clone(), skipped.reason)).collect();
    assert_eq!(reported, vec![("/srv/app/closed".to_owned(), Reason::Inaccessible), ("/srv/app/search-only".to_owned(), Reason::Inaccessible)]);
    // The folders themselves change, as `setfacl` changes a folder before it lists it; nothing inside them does.
    assert!(listed(&fake, "/srv/app/listed/inside", acl::ACCESS).is_some());
    assert_eq!(snapshot_inside(&fake), inside, "nothing below an inaccessible folder changes");
    for folder in ["/srv/app/closed", "/srv/app/search-only"] {
        fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(0o755)).expect("open to read");
    }
    assert_eq!(listed(&fake, "/srv/app/closed", acl::ACCESS).expect("acl")[1], (2, WEB, 5));
    // A foreign folder the account can list and search is walked; one it cannot is reported.
    for folder in ["/srv/app/closed", "/srv/app/search-only"] {
        fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(0o700)).expect("mode 0700");
    }
    reachable_root(&fake);
    let foreign = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "other"});
    let held = acl_ensure(&fake, &foreign).expect("applied");
    assert_eq!((held.changes, held.skipped_inaccessible), (0, 2), "0700 is closed to another account; 0755 folders are walked");
    assert_eq!(held.skipped_foreign_owner, 10);
}

/// What the files inside the test's closed folders hold, read after they are opened.
fn snapshot_inside(fake: &Fake) -> Vec<Option<Vec<(u16, u32, u16)>>> {
    ["/srv/app/closed", "/srv/app/search-only"]
        .iter()
        .map(|folder| {
            let mode = mode_of(fake, folder);
            fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(0o755)).expect("open");
            let held = listed(fake, &format!("{folder}/inside"), acl::ACCESS);
            fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(mode)).expect("close");
            held
        })
        .collect()
}

#[test]
fn acl_ensure_owner_guard_clears_setgid_where_the_account_is_not_in_the_group() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::set_permissions(fake.path("/srv/app/a"), fs::Permissions::from_mode(0o2755)).expect("setgid folder");
    fs::set_permissions(fake.path("/srv/app/a/run.sh"), fs::Permissions::from_mode(0o2755)).expect("setgid file");
    fs::set_permissions(fake.path("/srv/app/top.txt"), fs::Permissions::from_mode(0o2644)).expect("setgid file");
    // `app` is in the test's group: setgid stays.
    let own = json!({"path": "/srv/app/a", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "app"});
    acl_ensure(&fake, &own).expect("applied");
    assert_eq!(mode_of(&fake, "/srv/app/a"), 0o2755);
    // An account outside the group clears it, as the kernel does for its write; its paths are its own here.
    let paths = ["/srv/app", "/srv/app/top.txt", "/srv/app/a", "/srv/app/a/run.sh"];
    fake.own_groups.replace(Some(vec![TEAM]));
    let input = json!({"path": "/srv/app", "user": "other", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "app"});
    acl_ensure(&fake, &input).expect("applied");
    assert_eq!(paths.map(|path| mode_of(&fake, path)), [0o755, 0o644, 0o755, 0o755]);
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    // Without the guard, as for passage, setgid stays.
    fs::set_permissions(fake.path("/srv/app/top.txt"), fs::Permissions::from_mode(0o2644)).expect("setgid file");
    acl_ensure(&fake, &json!({"path": "/srv/app/top.txt", "user": "team", "perms": "r--", "mask": "recalculate"})).expect("applied");
    assert_eq!(mode_of(&fake, "/srv/app/top.txt"), 0o2644);
}

#[test]
fn acl_ensure_reports_a_tree_root_that_is_a_link() {
    let fake = Fake::new();
    app_tree(&fake);
    std::os::unix::fs::symlink(fake.path("/srv/app"), fake.path("/srv/to-app")).expect("link");
    std::os::unix::fs::symlink(fake.path("/srv/gone"), fake.path("/srv/to-gone")).expect("dangling link");
    let before = snapshot(&fake, &["/srv/app"]);
    for root in ["/srv/to-app", "/srv/to-gone"] {
        let held = acl_ensure(&fake, &json!({"path": root, "user": "web", "perms": "r-X", "scope": "tree"})).expect("answered");
        assert_eq!(held, Acl { tree: true, skipped_links: 1, skipped: vec![Skipped { path: root.to_owned(), reason: Reason::Link }], ..Acl::default() }, "{root}");
    }
    assert_eq!(snapshot(&fake, &["/srv/app"]), before, "the link is not followed");
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/to-app", "user": "web", "perms": "r-X"})), Ok(Acl::default()), "path scope as before");
}

#[test]
fn acl_ensure_bounds_the_named_skips_by_their_bytes_in_the_receipt() {
    let fake = Fake::new();
    app_tree(&fake);
    // A deep folder of 250-byte names, then 32 links whose names need escaping.
    let mut deep = String::from("/srv/app");
    for level in 0..12 {
        deep.push('/');
        deep.push_str(&format!("{level:02}").repeat(125));
    }
    fs::create_dir_all(fake.path(&deep)).expect("deep");
    for index in 0..32 {
        let name = format!("{index:02}\"\\\u{1}{}", "q".repeat(200));
        std::os::unix::fs::symlink("/", fake.path(&format!("{deep}/{name}"))).expect("link");
    }
    let held = acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"})).expect("applied");
    assert_eq!(held.skipped_links, 32, "the count is exact");
    assert!(!held.skipped.is_empty() && held.skipped.len() < 32);
    let output = serde_json::to_string(&held).expect("output");
    let receipt = serde_json::to_string(&json!({"output": output})).expect("receipt");
    assert!(receipt.len() < 20_000, "{} bytes", receipt.len());
    let parsed: serde_json::Value = serde_json::from_str(&output).expect("parse");
    assert_eq!(parsed["skipped_links"], json!(32));
    assert_eq!(parsed["skipped"][0]["reason"], json!("link"));
}

#[test]
fn acl_ensure_refuses_tree_only_fields_on_one_path() {
    let fake = Fake::new();
    app_tree(&fake);
    for extra in [json!({"mask": "keep"}), json!({"owner": "app"}), json!({"walk": {}}), json!({"walk": {"special_files": false}})] {
        let mut input = json!({"path": "/srv/app", "user": "web", "perms": "r-X"});
        input.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
        assert_eq!(acl_ensure(&fake, &input).expect_err("tree only").code, "host.input_invalid", "{extra}");
    }
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "--x", "mask": "recalculate"}))), 1, "passage stays");
}

/// Opens the scratch root and `/srv` to every account, as `/` and `/srv` are on a Node.
fn reachable_root(fake: &Fake) {
    for folder in [fake.root().to_path_buf(), fake.path("/srv")] {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).expect("mode 0755");
    }
}

#[test]
fn acl_ensure_owner_guard_reports_a_root_the_account_cannot_search_to_and_changes_nothing() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    reachable_root(&fake);
    let before = snapshot(&fake, &paths);
    // `/srv` is the account's own and 0600: no search, so no path below it is reachable.
    fs::set_permissions(fake.path("/srv"), fs::Permissions::from_mode(0o600)).expect("mode 0600");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "app"});
    let unreachable = Acl { tree: true, skipped_unreachable: 1, skipped: vec![Skipped { path: "/srv/app".to_owned(), reason: Reason::Unreachable }], ..Acl::default() };
    assert_eq!(acl_ensure(&fake, &input), Ok(unreachable));
    fs::set_permissions(fake.path("/srv"), fs::Permissions::from_mode(0o755)).expect("mode 0755");
    assert_eq!(snapshot(&fake, &paths), before, "nothing changed");
    // Search granted to another account by a named entry counts, and the mask cuts it.
    let foreign = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "other"});
    fs::set_permissions(fake.path("/srv"), fs::Permissions::from_mode(0o700)).expect("mode 0700");
    put(&fake, "/srv", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 1), (4, NONE, 0), (0x10, NONE, 0), (0x20, NONE, 0)]);
    let cut = acl_ensure(&fake, &foreign).expect("answered");
    assert_eq!((cut.changes, cut.skipped_unreachable), (0, 1), "the mask cuts the named entry's search");
    put(&fake, "/srv", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 1), (4, NONE, 0), (0x10, NONE, 1), (0x20, NONE, 0)]);
    let held = acl_ensure(&fake, &foreign).expect("answered");
    assert_eq!((held.skipped_unreachable, held.skipped_foreign_owner), (0, 6), "the root is reached and walked");
    // A missing root below a reachable folder keeps its own answer.
    let missing = json!({"path": "/srv/app/gone/deeper", "user": "web", "perms": "r-X", "scope": "tree", "owner": "other", "optional": true});
    assert_eq!(acl_ensure(&fake, &missing), Ok(Acl { tree: true, ..Acl::default() }));
    // Without the guard the privileged order is not bound by the account.
    fs::set_permissions(fake.path("/srv"), fs::Permissions::from_mode(0o700)).expect("mode 0700");
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"}))), 6);
}

#[test]
fn acl_ensure_owner_guard_checks_listing_and_search_each_through_any_group() {
    let fake = Fake::new();
    app_tree(&fake);
    reachable_root(&fake);
    // A folder another account reads through one group and searches through another, never both through one entry.
    fs::create_dir(fake.path("/srv/app/split")).expect("folder");
    fs::write(fake.path("/srv/app/split/inside"), "x").expect("file");
    fs::set_permissions(fake.path("/srv/app/split"), fs::Permissions::from_mode(0o700)).expect("mode");
    put(&fake, "/srv/app/split", acl::ACCESS, &[(1, NONE, 7), (4, NONE, 0), (8, TEAM, 4), (8, STAFF, 1), (0x10, NONE, 5), (0x20, NONE, 0)]);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "other"});
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!(held.skipped_inaccessible, 0, "read and search come from different groups");
    assert!(held.skipped.iter().any(|skipped| skipped.path == "/srv/app/split/inside"), "the walk listed the folder");
    // A mask without search closes it.
    put(&fake, "/srv/app/split", acl::ACCESS, &[(1, NONE, 7), (4, NONE, 0), (8, TEAM, 4), (8, STAFF, 1), (0x10, NONE, 4), (0x20, NONE, 0)]);
    let held = acl_ensure(&fake, &input).expect("applied");
    assert_eq!(held.skipped_inaccessible, 1);
    assert!(held.skipped.iter().any(|skipped| (skipped.path.as_str(), skipped.reason) == ("/srv/app/split", Reason::Inaccessible)));
}

#[test]
fn acl_ensure_owner_guard_reads_the_mode_of_an_ancestor_without_acls() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    reachable_root(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "app"});
    // `/srv` answers "not supported", as ramfs does: its 0755 mode grants search.
    fake.unsupported.replace(Some(("/srv", 95)));
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { tree: true, changes: 6, ..Acl::default() }));
    // Its 0600 mode does not, also with an ACL that a file system without ACLs cannot hold.
    let fresh = Fake::new();
    let fresh_paths = app_tree(&fresh);
    reachable_root(&fresh);
    put(&fresh, "/srv", acl::ACCESS, &[(1, NONE, 7), (4, NONE, 0), (0x20, NONE, 0)]);
    fs::set_permissions(fresh.path("/srv"), fs::Permissions::from_mode(0o600)).expect("mode 0600");
    fresh.unsupported.replace(Some(("/srv", 95)));
    let held = acl_ensure(&fresh, &input).expect("answered");
    assert_eq!((held.changes, held.skipped_unreachable), (0, 1));
    fs::set_permissions(fresh.path("/srv"), fs::Permissions::from_mode(0o755)).expect("mode 0755");
    assert!(fresh_paths.iter().all(|path| listed(&fresh, path, acl::ACCESS).is_none()), "nothing changed");
    // Every other read error fails the order and writes nothing.
    let failing = Fake::new();
    let failing_paths = app_tree(&failing);
    reachable_root(&failing);
    failing.unsupported.replace(Some(("/srv", 5)));
    assert_eq!(acl_ensure(&failing, &input).expect_err("EIO").code, "acl.ensure_failed");
    failing.unsupported.replace(None);
    assert!(failing_paths.iter().all(|path| listed(&failing, path, acl::ACCESS).is_none()));
    assert_eq!(paths.len(), 6);
}

#[test]
fn acl_ensure_owner_guard_searches_as_the_kernel_does_under_an_empty_mask() {
    let fake = Fake::new();
    app_tree(&fake);
    reachable_root(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree", "mask": "keep", "owner": "other"});
    // 0701 with `user:other:--x` and `mask::---`: the empty group bits make the kernel check the mode, and `other` searches.
    put(&fake, "/srv", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 1), (4, NONE, 0), (0x10, NONE, 0), (0x20, NONE, 1)]);
    assert_eq!(mode_of(&fake, "/srv"), 0o701);
    let held = acl_ensure(&fake, &input).expect("answered");
    assert_eq!((held.skipped_unreachable, held.skipped_foreign_owner), (0, 6), "the root is reached");
    // The control: `mask::r--` makes the kernel read the list, and the masked named entry denies search.
    put(&fake, "/srv", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 1), (4, NONE, 0), (0x10, NONE, 4), (0x20, NONE, 1)]);
    assert_eq!(mode_of(&fake, "/srv"), 0o741);
    let held = acl_ensure(&fake, &input).expect("answered");
    assert_eq!((held.changes, held.skipped_unreachable, held.skipped_foreign_owner), (0, 1, 0));
}

#[test]
fn acl_ensure_path_scope_answers_the_receipt_it_answered_before_the_walk_counts() {
    let fake = Fake::new();
    app_tree(&fake);
    let held = acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-x"})).expect("applied");
    let output: serde_json::Value = serde_json::from_str(&serde_json::json!(held).to_string()).expect("parse");
    assert_eq!(output, json!({"changes": 1, "skipped_mounts": 0, "skipped_hard_links": 0}));
    let tree = acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r-x", "scope": "tree"})).expect("applied");
    let output: serde_json::Value = serde_json::from_str(&serde_json::json!(tree).to_string()).expect("parse");
    assert_eq!(output["skipped"], json!([]));
    assert_eq!(output["skipped_links"], json!(0));
}

#[test]
fn acl_ensure_tree_walks_a_large_tree_in_bounded_time() {
    let fake = Fake::new();
    for folder in 0..40 {
        fs::create_dir_all(fake.path(&format!("/srv/big/d{folder}/e"))).expect("folder");
        for file in 0..50 {
            fs::write(fake.path(&format!("/srv/big/d{folder}/e/f{file}")), "x").expect("file");
        }
    }
    // Each changed path holds its descriptor until the order ends: raise the default soft limit of 1,024 to the hard limit.
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    rustix::process::setrlimit(rustix::process::Resource::Nofile, rustix::process::Rlimit { current: limit.maximum, maximum: limit.maximum }).expect("raise the open-file limit");
    let input = json!({"path": "/srv/big", "user": "web", "perms": "r-X", "scope": "tree"});
    let start = std::time::Instant::now();
    assert_eq!(changes(acl_ensure(&fake, &input)), 1 + 80 + 2000);
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    assert!(start.elapsed() < std::time::Duration::from_secs(10), "{:?}", start.elapsed());
}

#[test]
fn acl_ensure_leaves_a_no_op_order_without_resolving_its_subject() {
    let fake = Fake::new();
    app_tree(&fake);
    std::os::unix::fs::symlink(fake.path("/srv/app"), fake.path("/srv/link")).expect("link");
    // `ghost` resolves to no account: these orders answer 0 because they never look it up.
    for (input, what) in [
        (json!({"path": "/srv/missing", "user": "ghost", "perms": "r-x", "optional": true}), "an optional missing path"),
        (json!({"path": "/srv/missing", "group": "ghost", "perms": "r-x", "optional": true, "scope": "tree"}), "an optional missing tree"),
        (json!({"path": "/srv/link", "user": "ghost", "perms": "r-x"}), "a final link"),
        (json!({"path": "/srv/link", "user": "ghost", "perms": "r-x", "scope": "tree"}), "a final link as a tree root"),
        (json!({"path": "/srv/app/top.txt", "user": "ghost", "perms": "r-x", "default": true}), "a default entry on a file"),
    ] {
        assert_eq!(changes(acl_ensure(&fake, &input)), 0, "{what}");
    }
    // A path the entry applies to looks the subject up, and an unknown one fails.
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "ghost", "perms": "r-x"})).expect_err("unknown").code, "acl.ensure_failed");
}

#[test]
fn acl_ensure_path_scope_sets_the_access_entry_on_fifos_sockets_and_closed_files() {
    let fake = Fake::new();
    app_tree(&fake);
    let status = std::process::Command::new("mkfifo").arg(fake.path("/srv/app/pipe")).status().expect("mkfifo");
    assert!(status.success(), "mkfifo");
    let _socket = std::os::unix::net::UnixListener::bind(fake.path("/srv/app/sock")).expect("socket");
    fs::set_permissions(fake.path("/srv/app/sock"), fs::Permissions::from_mode(0o644)).expect("socket mode");
    fs::write(fake.path("/srv/app/closed"), "x").expect("file");
    fs::set_permissions(fake.path("/srv/app/closed"), fs::Permissions::from_mode(0o000)).expect("mode 0000");
    for path in ["/srv/app/pipe", "/srv/app/sock", "/srv/app/closed"] {
        assert_eq!(changes(acl_ensure(&fake, &json!({"path": path, "user": "web", "perms": "r-X"}))), 1, "{path}");
        let bytes = raw(&fake, path);
        assert_eq!((u16::from_le_bytes([bytes[12], bytes[13]]), u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]), u16::from_le_bytes([bytes[14], bytes[15]])), (2, WEB, 4), "{path}");
        assert_eq!(changes(acl_ensure(&fake, &json!({"path": path, "user": "web", "perms": "r-X"}))), 0, "{path}: a repeat");
        assert_eq!(changes(acl_ensure(&fake, &json!({"path": path, "user": "web", "perms": "r-x", "default": true}))), 0, "{path}: no default list");
    }
    // The tree scope still converges folders and plain files only, and never opens a FIFO or a socket.
    let before = (raw(&fake, "/srv/app/pipe"), raw(&fake, "/srv/app/sock"));
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rwX", "scope": "tree"}))), 7);
    assert_eq!((raw(&fake, "/srv/app/pipe"), raw(&fake, "/srv/app/sock")), before);
}

/// A path's access attribute as bytes, read through an `O_PATH` descriptor, so a FIFO, socket or closed file reads too.
fn raw(fake: &Fake, path: &str) -> Vec<u8> {
    let fd = rustix::fs::open(fake.path(path), rustix::fs::OFlags::PATH | rustix::fs::OFlags::NOFOLLOW, rustix::fs::Mode::empty()).expect("open");
    acl::read_xattr(std::os::fd::AsFd::as_fd(&fd), acl::ACCESS).expect("read").expect("an access list")
}

#[test]
fn acl_ensure_keeps_prior_lists_in_buffers_of_their_exact_size() {
    let fake = Fake::new();
    app_tree(&fake);
    put(&fake, "/srv/app", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 5), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]);
    let bytes = raw(&fake, "/srv/app");
    assert_eq!((bytes.len(), bytes.capacity()), (4 + 5 * 8, 4 + 5 * 8), "a rollback holds the list's own bytes, not a 64 KiB buffer");
    let file = fs::File::open(fake.path("/srv/app")).expect("open");
    let read = acl::read_xattr(std::os::fd::AsFd::as_fd(&file), acl::ACCESS).expect("read").expect("list");
    assert_eq!(read.capacity(), read.len());
}

/// An account database as `getent` answers it: an ordinary user, and www-data, whose home is not below /home.
fn accounts() -> Fake {
    let fake = Fake::new();
    for (database, key, line) in [
        ("passwd", "alice", "alice:x:1000:1000:Alice:/home/alice:/bin/bash"),
        ("passwd", "www-data", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin"),
        ("group", "1000", "alice:x:1000:"),
        ("group", "33", "www-data:x:33:caddy"),
    ] {
        fake.answer(database, key, Some(0), format!("{line}\n").as_bytes());
    }
    fake
}

impl Fake {
    fn answer(&self, database: &str, key: &str, code: Option<i32>, out: &[u8]) {
        self.getent.borrow_mut().insert(format!("{database} {key}"), (code, out.to_vec()));
    }
}

#[test]
fn account_read_answers_an_existing_users_ids_primary_group_and_home() {
    let fake = accounts();
    let read = account_read(&fake, &json!({"user": "alice"})).expect("read");
    assert_eq!(
        read,
        Account::Present {
            user: "alice".to_owned(),
            uid: 1000,
            gid: 1000,
            group: "alice".to_owned(),
            home: "/home/alice".to_owned(),
            memberships: None
        }
    );
    // The answer holds the ids, the group's name and the home, and nothing else: no password and no shadow data.
    assert_eq!(serde_json::to_value(&read).expect("json"), json!({"state": "present", "user": "alice", "uid": 1000, "gid": 1000, "group": "alice", "home": "/home/alice"}));
    // Two fixed getent calls with `--` first; only the checked name and the gid it read are arguments.
    assert_eq!(*fake.ran.borrow(), [strings(&["/usr/bin/getent", "--", "passwd", "alice"]), strings(&["/usr/bin/getent", "--", "group", "1000"])]);
}

#[test]
fn account_read_answers_the_home_nss_holds() {
    let fake = accounts();
    assert_eq!(
        account_read(&fake, &json!({"user": "www-data"})).expect("read"),
        Account::Present {
            user: "www-data".to_owned(),
            uid: 33,
            gid: 33,
            group: "www-data".to_owned(),
            home: "/var/www".to_owned(),
            memberships: None
        }
    );
}

#[test]
fn account_read_answers_absent_only_when_getent_passwd_has_no_such_user() {
    let fake = accounts();
    let read = account_read(&fake, &json!({"user": "nobody-here"})).expect("absent");
    assert_eq!(read, Account::Absent);
    assert_eq!(serde_json::to_value(read).expect("json"), json!({"state": "absent"}));
    assert_eq!(*fake.ran.borrow(), [strings(&["/usr/bin/getent", "--", "passwd", "nobody-here"])]);
}

#[test]
fn account_read_takes_only_a_user_object() {
    let fake = accounts();
    for user in ["", "Alice", "al ice", "../root", "a\0b", "-alice", "--help", "a:b", "a234567890123456789012345678901234"] {
        assert_eq!(account_read(&fake, &json!({"user": user})).expect_err(user).code, "host.input_invalid", "{user}");
    }
    for input in [json!({"user": "alice", "shadow": true}), json!({}), json!(["www-data"]), json!("www-data"), json!({"user": 33})] {
        assert_eq!(account_read(&fake, &input).expect_err("not a user object").code, "host.input_invalid", "{input}");
    }
    assert!(fake.ran.borrow().is_empty(), "a refused input runs nothing");
}

#[test]
fn account_read_fails_a_primary_group_nss_cannot_resolve() {
    let fake = accounts();
    fake.answer("group", "1000", Some(2), b"");
    assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("no primary group").code, "account.read_failed");
}

#[test]
fn account_read_fails_every_other_getent_answer_and_never_answers_absent() {
    // 1: a bad argument; 3: enumeration unsupported; 124: the time limit; 127: no getent; None: killed by a signal.
    for code in [Some(1), Some(3), Some(124), Some(127), None] {
        let fake = accounts();
        fake.answer("passwd", "alice", code, b"");
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("passwd").code, "account.read_failed", "{code:?}");
        let fake = accounts();
        fake.answer("group", "1000", code, b"");
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("group").code, "account.read_failed", "{code:?}");
    }
}

#[test]
fn account_read_fails_a_line_it_cannot_parse() {
    for line in ["", "garbage\n", "alice:x:1000:1000:Alice:/home/alice\n", "alice:x:1000:1000:A:/home/alice:/bin/sh:extra\n", "alice:x:-1:1000::/home/alice:/bin/sh\n",
        "alice:x:1000:abc::/home/alice:/bin/sh\n", ":x:1000:1000::/home/alice:/bin/sh\n", "alice:x:1000:1000::/home/alice:/bin/sh\nalice:x:1001:1001::/home/a:/bin/sh\n"] {
        let fake = accounts();
        fake.answer("passwd", "alice", Some(0), line.as_bytes());
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err(line).code, "account.read_failed", "{line}");
    }
    for line in ["", "alice\n", "alice:x:1001:\n", ":x:1000:\n", "alice:x:1000\n"] {
        let fake = accounts();
        fake.answer("group", "1000", Some(0), line.as_bytes());
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err(line).code, "account.read_failed", "{line}");
    }
}

#[test]
fn account_read_answers_the_canonical_name_nss_resolves() {
    // A source such as sss or LDAP may resolve an alias or a case-folded name to its canonical account.
    let fake = accounts();
    fake.answer("passwd", "alice-ad", Some(0), b"alice:x:1000:1000:Alice:/home/alice:/bin/bash\n");
    let read = account_read(&fake, &json!({"user": "alice-ad"})).expect("read");
    assert_eq!(
        read,
        Account::Present {
            user: "alice".to_owned(),
            uid: 1000,
            gid: 1000,
            group: "alice".to_owned(),
            home: "/home/alice".to_owned(),
            memberships: None
        }
    );
}

#[test]
fn account_read_fails_bytes_that_are_not_utf8_and_never_changes_them() {
    let fake = accounts();
    fake.answer("passwd", "alice", Some(0), b"alice:x:1000:1000::/home/al\xffice:/bin/sh\n");
    assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("home").code, "account.read_failed");
    let fake = accounts();
    fake.answer("group", "1000", Some(0), b"al\xe9ice:x:1000:\n");
    assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("group").code, "account.read_failed");
    // Valid UTF-8 beyond ASCII passes unchanged.
    let fake = accounts();
    fake.answer("passwd", "alice", Some(0), "alice:x:1000:1000::/home/ali\u{e7}e:/bin/sh\n".as_bytes());
    assert!(matches!(account_read(&fake, &json!({"user": "alice"})).expect("read"), Account::Present { home, .. } if home == "/home/ali\u{e7}e"));
}

#[test]
fn the_getent_argv_queries_one_key_also_under_posixly_correct() {
    // The host's real getent, with and without POSIXLY_CORRECT, which stops option parsing at the first operand.
    let run = |argv: &[String], posix: bool| {
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]).env_remove("POSIXLY_CORRECT");
        if posix {
            command.env("POSIXLY_CORRECT", "1");
        }
        let output = command.output().expect("getent runs");
        (output.status.code(), String::from_utf8(output.stdout).expect("utf-8"))
    };
    for posix in [false, true] {
        let (code, out) = run(&account::getent_argv("passwd", "root"), posix);
        assert_eq!(code, Some(0), "posix {posix}");
        assert_eq!(out.lines().collect::<Vec<_>>().len(), 1, "posix {posix}: {out}");
        assert!(out.starts_with("root:"), "posix {posix}: {out}");
    }
    // The argv with `--` after the database reads `--` as a second key under POSIXLY_CORRECT, and exits 2.
    assert_eq!(run(&strings(&["/usr/bin/getent", "passwd", "--", "root"]), true).0, Some(2));
}

#[test]
fn account_read_repeated_answers_the_same() {
    let fake = accounts();
    for user in ["alice", "www-data", "nobody-here"] {
        let first = account_read(&fake, &json!({"user": user})).expect(user);
        assert_eq!(account_read(&fake, &json!({"user": user})).expect(user), first, "{user}");
    }
}

#[test]
fn account_read_reads_the_hosts_own_account_database() {
    // The Node's system, through the real getent: root's home is /root, not /home/root.
    let system = NodeSystem::new("/nonexistent");
    assert_eq!(
        account_read(&system, &json!({"user": "root"})).expect("root"),
        Account::Present {
            user: "root".to_owned(),
            uid: 0,
            gid: 0,
            group: "root".to_owned(),
            home: "/root".to_owned(),
            memberships: None
        }
    );
    assert_eq!(
        account_read(&system, &json!({"user": "no-such-user-here"})).expect("absent"),
        Account::Absent
    );
}

/// A fake systemd for `systemd.unit.restart` and `systemd.unit.signal`: one unit whose run a restart replaces, a clock the
/// test moves, and every `systemctl` argv it was given. Only the clean runner answers; `run` fails, so a primitive that
/// used the inheriting runner fails its test.
struct Systemd {
    root: tempfile::TempDir,
    load: &'static str,
    active: RefCell<&'static str>,
    invocation: RefCell<u32>,
    entered: RefCell<u64>,
    main_pid: RefCell<u64>,
    /// Reads after a restart before the new run shows; `None` never shows it.
    settle: RefCell<Option<u32>>,
    /// The state the new run settles in.
    settles_as: &'static str,
    pending: RefCell<Option<u32>>,
    calls: RefCell<Vec<Vec<String>>>,
    /// The time limit each call was given.
    limits: RefCell<Vec<std::time::Duration>>,
    /// How long each call takes on the test's clock.
    cost: std::time::Duration,
    /// Each call answers after its full cost, past its time limit, as a command `timeout` could not end at once.
    overrun: bool,
    clock: RefCell<std::time::Instant>,
}

impl Systemd {
    fn new() -> Self {
        Self { root: tempfile::tempdir().expect("a scratch root"), load: "loaded", active: RefCell::new("active"), invocation: RefCell::new(1), entered: RefCell::new(100), main_pid: RefCell::new(42), settle: RefCell::new(Some(2)), settles_as: "active", pending: RefCell::default(), calls: RefCell::default(), limits: RefCell::default(), cost: std::time::Duration::ZERO, overrun: false, clock: RefCell::new(std::time::Instant::now()) }
    }

    fn verbs(&self, verb: &str) -> usize {
        self.calls.borrow().iter().filter(|argv| argv[1] == verb).count()
    }
}

impl System for Systemd {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunClean)
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunClean)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("the inheriting runner".to_owned())
    }

    fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("the changing runner".to_owned())
    }

    fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("no status".to_owned())
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        self.limits.borrow_mut().push(limit);
        *self.clock.borrow_mut() += if self.overrun { self.cost } else { self.cost.min(limit) };
        if self.cost > limit && !self.overrun {
            return Err("timeout ended the call".to_owned());
        }
        if argv[0] != "/usr/bin/systemctl" || argv.iter().position(|arg| arg == "--") != Some(argv.len() - 2) {
            return Err(format!("not a fixed systemctl argv with the unit as the one operand after --: {argv:?}"));
        }
        match argv[1].as_str() {
            "show" => {
                let mut pending = self.pending.borrow_mut();
                if let Some(left) = pending.as_mut() {
                    if *left == 0 {
                        *pending = None;
                        *self.invocation.borrow_mut() += 1;
                        *self.entered.borrow_mut() += 1000;
                        *self.active.borrow_mut() = self.settles_as;
                        *self.main_pid.borrow_mut() += 1;
                    } else {
                        *left -= 1;
                        *self.active.borrow_mut() = "activating";
                    }
                }
                let invocation = *self.invocation.borrow();
                Ok(format!(
                    "LoadState={}\nActiveState={}\nInvocationID={invocation:032x}\nActiveEnterTimestampMonotonic={}\nMainPID={}\n",
                    self.load, self.active.borrow(), self.entered.borrow(), self.main_pid.borrow()
                ))
            }
            "restart" => {
                *self.pending.borrow_mut() = *self.settle.borrow();
                if self.settle.borrow().is_none() {
                    *self.active.borrow_mut() = "activating";
                }
                Ok(String::new())
            }
            "kill" => Ok(String::new()),
            verb => Err(format!("unexpected verb {verb}")),
        }
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }

    fn now(&self) -> std::time::Instant {
        *self.clock.borrow()
    }

    fn sleep(&self, duration: std::time::Duration) {
        *self.clock.borrow_mut() += duration;
    }
}

/// A restart without `parity`, which reads no note and journals none.
fn fresh_restart(system: &Systemd, input: &serde_json::Value) -> Result<String, Failure> {
    unit_restart(system, input, Attempt::Fresh, &|_| Err("no note without parity".to_owned()))
}

#[test]
fn unit_restart_without_parity_refuses_every_parity_field_as_an_unknown_one() {
    let systemd = Systemd::new();
    for field in ["parity", "enabled", "expect_invocation", "call_ms", "polls", "poll_ms"] {
        for value in [json!(false), json!(null), json!(1)] {
            let mut input = json!({"unit": "web.service", "budget_ms": 1000});
            input[field] = value;
            assert_eq!(fresh_restart(&systemd, &input).expect_err(field).code, "host.input_invalid", "{field}");
        }
    }
    assert_eq!(fresh_restart(&systemd, &json!(["web.service", false, 1000, true])).expect_err("positional").code, "host.input_invalid");
    assert!(systemd.calls.borrow().is_empty());
}

#[test]
fn unit_restart_restarts_once_and_reads_back_a_new_active_run() {
    let systemd = Systemd::new();
    let answer = fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 5000})).expect("restarted");
    let answer: serde_json::Value = serde_json::from_str(&answer).expect("json");
    assert_eq!(answer["state"], "restarted");
    assert_eq!(answer["invocation_id"], format!("{:032x}", 2));
    assert_eq!(answer["active_enter_timestamp_monotonic"], 1100);
    assert_eq!(systemd.verbs("restart"), 1);
    let restart = systemd.calls.borrow().iter().find(|argv| argv[1] == "restart").cloned().expect("a restart");
    assert_eq!(restart, strings(&["/usr/bin/systemctl", "restart", "--no-block", "--", "web.service"]));
}

#[test]
fn unit_restart_fails_its_budget_when_no_new_run_shows() {
    let systemd = Systemd::new();
    *systemd.settle.borrow_mut() = None;
    let failure = fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect_err("no new run");
    assert_eq!(failure.code, "unit.restart_timeout");
    assert_eq!(systemd.verbs("restart"), 1, "it never restarts again while it waits");
    // A new run that settles failed is no restart.
    let systemd = Systemd { settles_as: "failed", ..Systemd::new() };
    assert_eq!(fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect_err("failed run").code, "unit.restart_failed");
}

#[test]
fn unit_restart_and_signal_refuse_a_unit_systemd_has_not_loaded() {
    let systemd = Systemd { load: "not-found", ..Systemd::new() };
    assert_eq!(fresh_restart(&systemd, &json!({"unit": "gone.service", "budget_ms": 1000})).expect_err("unloaded").code, "unit.not_loaded");
    assert_eq!(unit_signal(&systemd, &json!({"unit": "gone.service", "signal": "SIGHUP", "budget_ms": 1000})).expect_err("unloaded").code, "unit.not_loaded");
    assert_eq!(systemd.verbs("restart") + systemd.verbs("kill"), 0);
}

#[test]
fn unit_signal_delivers_one_signal_to_the_main_process() {
    let systemd = Systemd::new();
    let answer = unit_signal(&systemd, &json!({"unit": "web.service", "signal": "SIGUSR1", "budget_ms": 1000})).expect("delivered");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&answer).expect("json"), json!({"main_pid": 42, "signal": "SIGUSR1", "state": "delivered"}));
    let kill = systemd.calls.borrow().iter().find(|argv| argv[1] == "kill").cloned().expect("a kill");
    assert_eq!(kill, strings(&["/usr/bin/systemctl", "kill", "--kill-who=main", "--signal=SIGUSR1", "--", "web.service"]));
    // A unit with no main process takes no signal.
    let systemd = Systemd::new();
    *systemd.main_pid.borrow_mut() = 0;
    assert_eq!(unit_signal(&systemd, &json!({"unit": "web.service", "signal": "SIGHUP", "budget_ms": 1000})).expect_err("no main").code, "unit.not_running");
    assert_eq!(systemd.verbs("kill"), 0);
}

#[test]
fn unit_restart_and_signal_refuse_names_signals_and_budgets_outside_their_shape() {
    let systemd = Systemd::new();
    for unit in ["-now.service", "--now.service", ".hidden.service", "../web.service", "/etc/systemd/system/web.service", "web", "web.conf", "web service.service", "worker@1.service", "worker@.service", ""] {
        assert_eq!(fresh_restart(&systemd, &json!({"unit": unit, "budget_ms": 1000})).expect_err(unit).code, "host.input_invalid", "{unit}");
    }
    assert_eq!(fresh_restart(&systemd, &json!({"unit": format!("{}.service", "a".repeat(250)), "budget_ms": 1000})).expect_err("long").code, "host.input_invalid");
    // A template instance passes only when the input admits templates; the bare template never does.
    assert_eq!(fresh_restart(&systemd, &json!({"unit": "worker@.service", "template": true, "budget_ms": 1000})).expect_err("bare").code, "host.input_invalid");
    assert!(fresh_restart(&systemd, &json!({"unit": "worker@1.service", "template": true, "budget_ms": 1000})).is_ok());
    for signal in ["HUP", "SIGSTOP", "9", "sighup"] {
        assert_eq!(unit_signal(&systemd, &json!({"unit": "web.service", "signal": signal, "budget_ms": 1000})).expect_err(signal).code, "host.input_invalid");
    }
    for budget in [0, 999, 300_001] {
        assert_eq!(fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": budget})).expect_err("budget").code, "host.input_invalid");
    }
    assert_eq!(fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000, "argv": ["x"]})).expect_err("unknown field").code, "host.input_invalid");
    assert_eq!(unit_signal(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect_err("no signal").code, "host.input_invalid");
    assert_eq!(systemd.verbs("restart") + systemd.verbs("kill"), 1, "only the admitted template restarted");
}

#[test]
fn unit_restart_and_signal_give_each_call_exactly_the_budget_left_and_never_count_a_late_answer() {
    use std::time::Duration;
    // Each call takes 300 ms of a 1,000 ms budget: the read, the restart and the first read-back get 1000, 700 and 400 ms.
    let systemd = Systemd { cost: Duration::from_millis(300), ..Systemd::new() };
    *systemd.settle.borrow_mut() = Some(0);
    let answer = fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect("in time");
    assert!(answer.contains("restarted"));
    assert_eq!(*systemd.limits.borrow(), [1000, 700, 400].map(Duration::from_millis));

    // At 450 ms a call, the third call has 100 ms left and `timeout` ends it at the deadline: no answer, so no restart counts.
    let systemd = Systemd { cost: Duration::from_millis(450), ..Systemd::new() };
    *systemd.settle.borrow_mut() = Some(0);
    let failure = fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect_err("late");
    assert_eq!(failure.code, "unit.restart_timeout");
    assert_eq!(*systemd.limits.borrow(), [1000, 550, 100].map(Duration::from_millis), "never rounded up to a whole second");
    assert_eq!(systemd.verbs("restart"), 1);

    // A call that answers past the deadline anyway: the new active run it reports at 1,350 ms is no timely restart.
    let systemd = Systemd { cost: Duration::from_millis(450), overrun: true, ..Systemd::new() };
    *systemd.settle.borrow_mut() = Some(0);
    assert_eq!(fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect_err("late answer").code, "unit.restart_timeout");

    // A read that answers after the deadline refuses before any restart.
    let systemd = Systemd { cost: Duration::from_millis(1001), ..Systemd::new() };
    assert_eq!(fresh_restart(&systemd, &json!({"unit": "web.service", "budget_ms": 1000})).expect_err("late read").code, "unit.restart_timeout");
    assert_eq!(systemd.verbs("restart"), 0);

    // A kill that answers after the deadline is no delivered signal.
    let systemd = Systemd { cost: Duration::from_millis(600), ..Systemd::new() };
    let failure = unit_signal(&systemd, &json!({"unit": "web.service", "signal": "SIGHUP", "budget_ms": 1000})).expect_err("late kill");
    assert_eq!(failure.code, "unit.signal_timeout");
    assert_eq!(*systemd.limits.borrow(), [1000, 400].map(Duration::from_millis));
}

#[test]
fn hostname_sets_the_kernel_and_the_file_and_a_repeat_answers_zero() {
    let system = Fake::new();
    fs::create_dir_all(system.path("/etc")).expect("etc");
    let input = json!({"hostname": "copy-7.example.test"});
    assert_eq!(hostname_ensure(&system, &input), Ok(2));
    assert_eq!(system.read("/etc/hostname"), b"copy-7.example.test\n");
    assert_eq!(fs::metadata(system.path("/etc/hostname")).expect("meta").mode() & 0o7777, 0o644);
    assert_eq!(*system.kernel.borrow(), "copy-7.example.test");
    assert_eq!(hostname_ensure(&system, &input), Ok(0));
    assert_eq!(system.hostname_sets.get(), 1, "a repeat sets nothing");
    assert_eq!(system.ran.borrow().len(), 0, "it runs no command");
}

#[test]
fn hostname_changes_only_the_part_that_differs_and_keeps_the_file_owner_and_mode() {
    let system = Fake::new();
    system.write("/etc/hostname", b"old\n");
    *system.kernel.borrow_mut() = "copy".to_owned();
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(1));
    assert_eq!(system.hostname_sets.get(), 0);
    assert_eq!(system.read("/etc/hostname"), b"copy\n");
    assert_eq!(fs::metadata(system.path("/etc/hostname")).expect("meta").mode() & 0o7777, 0o640, "an existing file keeps its mode");

    *system.kernel.borrow_mut() = "drifted".to_owned();
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(1));
    assert_eq!(system.hostname_sets.get(), 1);
    assert_eq!(*system.kernel.borrow(), "copy");
}

#[test]
fn hostname_refuses_anything_but_an_rfc_1123_name_before_any_change() {
    let system = Fake::new();
    system.write("/etc/hostname", b"before\n");
    let long_label = "a".repeat(64);
    let long_name = format!("{}.{}", "a".repeat(32), "b".repeat(32));
    for name in ["", "Copy", "-copy", "copy-", "a..b", "copy.", ".copy", "co py", "co_py", "cöpy", "copy\n", long_label.as_str(), long_name.as_str()] {
        assert_eq!(hostname_ensure(&system, &json!({"hostname": name})).map_err(|failure| failure.code), Err("host.input_invalid"), "{name:?}");
    }
    for input in [json!({}), json!({"hostname": "copy", "file": "/etc/other"}), json!({"hostname": ["copy"]}), json!("copy"), json!(["copy"])] {
        assert_eq!(hostname_ensure(&system, &input).map_err(|failure| failure.code), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(system.read("/etc/hostname"), b"before\n");
    assert_eq!(system.hostname_sets.get(), 0);
    let longest = format!("{}.{}", "a".repeat(31), "b".repeat(32));
    assert_eq!(hostname_ensure(&system, &json!({"hostname": longest})), Ok(2), "64 bytes fit the kernel");
}

#[test]
fn hostname_refuses_a_file_that_is_not_plain_before_any_change() {
    let system = Fake::new();
    system.write("/etc/elsewhere", b"before\n");
    std::os::unix::fs::symlink(system.path("/etc/elsewhere"), system.path("/etc/hostname")).expect("link");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})).map_err(|failure| failure.code), Err("hostname.state_ambiguous"));
    assert!(fs::symlink_metadata(system.path("/etc/hostname")).expect("link").file_type().is_symlink(), "the link stays");
    assert_eq!(system.read("/etc/elsewhere"), b"before\n");
    fs::remove_file(system.path("/etc/hostname")).expect("unlink");
    fs::create_dir(system.path("/etc/hostname")).expect("folder");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})).map_err(|failure| failure.code), Err("hostname.state_ambiguous"));
    assert_eq!(system.hostname_sets.get(), 0);
    assert_eq!(*system.kernel.borrow(), "before");
}

#[test]
fn hostname_retry_after_a_failed_set_converges_and_counts_only_what_it_changed() {
    let system = Fake::new();
    system.write("/etc/hostname", b"before\n");
    system.hostname_fault.set(Some(HostnameFault::Fail));
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})).map_err(|failure| failure.code), Err("hostname.ensure_failed"));
    assert_eq!(system.read("/etc/hostname"), b"copy\n");
    assert_eq!(*system.kernel.borrow(), "before");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(1), "the retry sets only the kernel's name");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(0));
}

#[test]
fn hostname_fails_when_the_kernel_reads_back_another_name() {
    let system = Fake::new();
    system.write("/etc/hostname", b"copy\n");
    system.hostname_fault.set(Some(HostnameFault::Ignore));
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})).map_err(|failure| failure.code), Err("hostname.not_converged"));
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(1));
}

#[test]
fn hostname_creates_the_file_with_no_name_lookup_and_no_process() {
    let system = Fake::new();
    fs::create_dir_all(system.path("/etc")).expect("etc");
    system.lookups_down.set(true);
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(2));
    assert_eq!(system.read("/etc/hostname"), b"copy\n");
    assert_eq!(fs::metadata(system.path("/etc/hostname")).expect("meta").mode() & 0o7777, 0o644);
    assert!(system.ran.borrow().is_empty(), "no process runs");
}

#[test]
fn hostname_syncs_the_folder_after_a_creation_and_a_replace_and_not_on_a_repeat() {
    let system = Fake::new();
    fs::create_dir_all(system.path("/etc")).expect("etc");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "copy"})), Ok(2));
    assert_eq!(*system.synced.borrow(), [system.path("/etc")], "the creation is synced");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "other"})), Ok(2));
    assert_eq!(system.synced.borrow().len(), 2, "the replace is synced");
    assert_eq!(hostname_ensure(&system, &json!({"hostname": "other"})), Ok(0));
    assert_eq!(system.synced.borrow().len(), 2, "a repeat writes and syncs nothing");
}

#[test]
fn metadata_only_file_ensure_keeps_inode_bytes_and_hard_links() {
    let fake = Fake::new();
    fake.write("/etc/shared", b"private bytes");
    let path = fake.path("/etc/shared");
    let link = fake.path("/etc/linked");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("mode");
    fs::hard_link(&path, &link).expect("hard link");
    let before = fs::metadata(&path).expect("before");
    let input = json!({
        "state": "metadata", "path": "/etc/shared",
        "owner": {"user": "someone", "group": "someone", "mode": "0640"}
    });
    assert_eq!(file_ensure(&fake, &input).expect("apply"), 1);
    assert_eq!(file_ensure(&fake, &input).expect("repeat"), 0);
    let after = fs::metadata(&link).expect("after");
    assert_eq!((after.ino(), after.uid(), after.nlink()), (before.ino(), before.uid(), 2));
    assert_eq!(after.mode() & 0o7777, 0o640);
    assert_eq!(fs::read(&link).expect("bytes"), b"private bytes");
    fs::remove_file(&path).expect("unlink");
    std::os::unix::fs::symlink(&link, &path).expect("symlink");
    assert_eq!(file_ensure(&fake, &input).expect_err("refuse link").code, "file.ensure_failed");
}

mod staged_caddy {
    use super::*;
    use std::os::unix::fs::symlink;

    const LIVE: &str = "/etc/caddy/site.conf";
    const LOCK: &str = "/etc/caddy/.publish.lock";

    fn publication(fake: &mut Fake, guard: &serde_json::Value, replace: &str) -> serde_json::Value {
        fs::set_permissions(fake.path("/etc/caddy"), fs::Permissions::from_mode(0o755)).unwrap();
        json!({"caddy_publication":{
            "path":LIVE,"lock":LOCK,"content":fake.put(b"new"),"guard":guard,
            "owner":{"user":"root","group":"caddy","mode":"0640"},
            "validator_user":"caddy","unit":"caddy.service","replace":replace
        }})
    }

    fn inode(fake: &Fake) -> u64 {
        fs::symlink_metadata(fake.path(LIVE)).expect("live file").ino()
    }

    fn candidate(fake: &Fake) -> std::path::PathBuf {
        fake.path(&format!("/etc/caddy/.candidate-{}", sha256(LIVE.as_bytes())))
    }

    #[test]
    fn matching_inode_is_retained_or_replaced_after_validation_and_reload() {
        let mut fake = Fake::new();
        fake.write(LIVE, b"new");
        let before = fs::File::open(fake.path(LIVE)).unwrap();
        let guard = json!({"state":"present","type":"file","sha256":sha256(b"new")});
        let manual = publication(&mut fake, &guard, "always");
        let target = publication(&mut fake, &guard, "if_different");
        assert_eq!(config_apply(&fake, &target), Ok(0));
        assert_eq!(inode(&fake), before.metadata().unwrap().ino());
        assert_eq!(config_apply(&fake, &manual), Ok(1));
        assert_ne!(inode(&fake), before.metadata().unwrap().ino());
        assert!(!candidate(&fake).exists());
        for calls in fake.ran.borrow().as_chunks::<2>().0 {
            assert_eq!(calls[0][..7], ["/usr/sbin/runuser", "-u", "caddy", "--", "/usr/bin/caddy", "validate", "--config"]);
            assert!(calls[0][7].starts_with("/etc/caddy/.candidate-"));
            assert_eq!(calls[1], ["/usr/bin/systemctl", "reload", "caddy.service"]);
        }
        assert_eq!(fake.ran.borrow().len(), 4);
    }

    #[test]
    fn a_guarded_symlink_survives_validation_failure_and_its_referent_survives_promotion() {
        let mut fake = Fake::new();
        fake.write("/etc/caddy/referent", b"referent");
        symlink("referent", fake.path(LIVE)).unwrap();
        let before = inode(&fake);
        let receipt = file_read(&fake, &json!({"path":LIVE,"link_revision":true})).unwrap();
        assert_eq!(serde_json::to_value(receipt).unwrap()["link_sha256"], sha256(b"referent"));
        let wrong = publication(&mut fake, &json!({"state":"present","type":"symlink","link_sha256":sha256(b"other")}), "always");
        assert_eq!(config_apply(&fake, &wrong).unwrap_err().code, "owned_revision_conflict");
        assert!(fake.ran.borrow().is_empty());
        let signed = publication(&mut fake, &json!({"state":"present","type":"symlink","link_sha256":sha256(b"referent")}), "always");
        fake.fail.borrow_mut().push("/usr/sbin/runuser");
        assert_eq!(config_apply(&fake, &signed).unwrap_err().code, "config.validate_failed");
        assert_eq!(inode(&fake), before);
        assert!(fs::symlink_metadata(fake.path(LIVE)).unwrap().is_symlink());
        assert!(!candidate(&fake).exists());
        fake.fail.borrow_mut().clear();
        fake.fail.borrow_mut().push("/usr/bin/systemctl");
        assert_eq!(config_apply(&fake, &signed).unwrap_err().code, "config.load_failed");
        assert_eq!(fake.read(LIVE), b"new");
        assert_eq!(fake.read("/etc/caddy/referent"), b"referent");
        assert_eq!(fs::metadata(fake.path(LIVE)).unwrap().mode() & 0o777, 0o640);
        assert!(!candidate(&fake).exists());
        fake.fail.borrow_mut().clear();
        assert_eq!(config_apply(&fake, &signed), Ok(1));
    }

    #[test]
    fn a_later_attempt_cleans_a_candidate_left_by_an_interrupted_stage() {
        let mut fake = Fake::new();
        fake.write("/etc/caddy/unrelated", b"unrelated");
        fs::write(candidate(&fake), b"unfinished").unwrap();
        fs::set_permissions(candidate(&fake), fs::Permissions::from_mode(0o600)).unwrap();
        let signed = publication(&mut fake, &json!({"state":"absent"}), "always");
        assert_eq!(config_apply(&fake, &signed), Ok(1));
        assert_eq!(fake.read(LIVE), b"new");
        assert_eq!(fake.read("/etc/caddy/unrelated"), b"unrelated");
        assert!(!candidate(&fake).exists());
    }
}


#[test]
fn apt_full_refresh_uses_the_configured_sources_and_fails_on_any_error() {
    let host = Fake::new();
    assert!(apt_index_refresh(&host, &json!({})).is_err());
    assert!(apt_index_refresh(&host, &json!({"source_list": null, "require_package_index": true})).is_err());
    assert!(host.ran.borrow().is_empty());

    assert_eq!(apt_index_refresh(&host, &json!({"source_list": null})).unwrap(), 1);
    assert_eq!(host.ran.borrow()[0], [
        "/usr/bin/env", "LC_ALL=C", "DEBIAN_FRONTEND=noninteractive", "NEEDRESTART_MODE=l",
        "/usr/bin/apt-get", "-o", "APT::Update::Error-Mode=any", "update",
    ]);
    host.fail.borrow_mut().push("/usr/bin/apt-get");
    assert_eq!(apt_index_refresh(&host, &json!({"source_list": null})).unwrap_err().code, "apt.index_refresh_failed");
}

#[test]
fn apt_candidates_install_refuses_apt_errors_and_a_success_below_the_floor() {
    let host = Fake::new();
    host.answers.borrow_mut().push(("/usr/bin/dpkg-query", "caddy\tinstall ok installed\t2.1\n".to_owned()));
    let input = json!({"packages": [
        {"name": "caddy", "minimum_version": "2.2"},
        {"name": "openssl"},
    ]});
    host.fail.borrow_mut().push("/usr/bin/apt-get");
    assert_eq!(apt_candidates_install(&host, &input).unwrap_err().code, "apt.candidates_install_failed");
    assert_eq!(&host.ran.borrow()[0][3..], [
        "NEEDRESTART_MODE=l", "/usr/bin/apt-get", "--no-remove", "install", "--yes",
        "--no-install-recommends", "--", "caddy", "openssl",
    ]);
    assert_eq!(host.ran.borrow().len(), 1);

    host.fail.replace(vec!["/usr/bin/dpkg"]);
    assert_eq!(apt_candidates_install(&host, &input).unwrap_err().code, "apt.minimum_version");
    assert_eq!(host.ran.borrow().last().unwrap(), &[
        "/usr/bin/dpkg", "--compare-versions", "2.1", "ge", "2.2",
    ]);
}

#[test]
fn config_apply_guarded_link_restores_with_the_configuration_and_replays() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"before\n");
    let selector = fake.path("/conf/live");
    std::os::unix::fs::symlink("old-release", &selector).unwrap();
    let (uid, gid) = me();
    let content = fake.put(b"after\n");
    let mut order = json!({
        "lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(b"before\n"), "owner": owner()}],
        "guarded_link": {"path": "/conf/live", "target": "new-release",
            "from_link_sha256": sha256(b"unrelated-release"), "uid": uid, "gid": gid},
        "validators": [{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}],
        "units": [{"unit": "web.service", "load": "reload"}],
    });
    let selected = || fs::read_link(&selector).unwrap();
    assert_eq!(config_apply(&fake, &order).unwrap_err().code, "owned_revision_conflict");
    assert_eq!(fake.read("/conf/site.conf"), b"before\n");
    assert_eq!(selected(), std::path::Path::new("old-release"));

    order["guarded_link"]["from_link_sha256"] = json!(sha256(b"old-release"));
    fake.fail.borrow_mut().push("web.service");
    assert_eq!(config_apply(&fake, &order).unwrap_err().code, "config.restore_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"before\n");
    assert_eq!(selected(), std::path::Path::new("old-release"));

    fake.fail.borrow_mut().clear();
    assert_eq!(config_apply(&fake, &order), Ok(2));
    assert_eq!(fake.read("/conf/site.conf"), b"after\n");
    assert_eq!(selected(), std::path::Path::new("new-release"));
    assert_eq!(config_apply(&fake, &order), Ok(0));
}

#[test]
fn file_overwrite_in_place_keeps_the_inode_and_repeats_as_no_change() {
    let mut fake = Fake::new();
    fake.write("/etc/orbit/metrics/prometheus.yml", b"old\n");
    let content = fake.put(b"new config\n");
    let before = fs::metadata(fake.path("/etc/orbit/metrics/prometheus.yml")).expect("meta").ino();
    let order = json!({"path": "/etc/orbit/metrics/prometheus.yml", "from_sha256": sha256(b"old\n"), "content": content});
    assert_eq!(file_overwrite_in_place(&fake, &order).expect("rewrite"), 1);
    assert_eq!(fake.read("/etc/orbit/metrics/prometheus.yml"), b"new config\n");
    assert_eq!(fs::metadata(fake.path("/etc/orbit/metrics/prometheus.yml")).expect("meta").ino(), before, "the same inode");
    assert_eq!(file_overwrite_in_place(&fake, &order).expect("repeat"), 0, "a repeat changes nothing");
}

#[test]
fn file_overwrite_in_place_refuses_a_changed_file_a_missing_file_and_a_link() {
    let mut fake = Fake::new();
    fake.write("/etc/orbit/metrics/prometheus.yml", b"someone else\n");
    let content = fake.put(b"new\n");
    let order = |path: &str, from: &[u8]| json!({"path": path, "from_sha256": sha256(from), "content": content.clone()});
    let changed = file_overwrite_in_place(&fake, &order("/etc/orbit/metrics/prometheus.yml", b"old\n")).expect_err("changed");
    assert_eq!(changed.code, "file.overwrite_changed");
    assert_eq!(fake.read("/etc/orbit/metrics/prometheus.yml"), b"someone else\n");
    let gone = file_overwrite_in_place(&fake, &order("/etc/orbit/metrics/absent.yml", b"old\n")).expect_err("missing");
    assert_eq!(gone.code, "file.overwrite_missing");
    std::os::unix::fs::symlink(fake.path("/etc/orbit/metrics/prometheus.yml"), fake.path("/etc/orbit/metrics/link.yml")).expect("link");
    let link = file_overwrite_in_place(&fake, &order("/etc/orbit/metrics/link.yml", b"someone else\n")).expect_err("link");
    assert_eq!(link.code, "file.overwrite_missing");
    assert_eq!(fake.read("/etc/orbit/metrics/prometheus.yml"), b"someone else\n", "a link is never followed");
}
