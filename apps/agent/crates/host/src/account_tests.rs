//! `account.ensure` against an account database in a scratch root: `/etc/passwd` and `/etc/group` as the files source, lines
//! another NSS source holds beside them, and a `/proc` of process statuses. The change commands edit the files as the shadow
//! tools do.

use std::cell::RefCell;
use std::fs;
use std::path::Path;

use serde_json::json;

use super::*;

#[derive(Default)]
struct Script {
    /// Passwd and group lines that only another source, such as LDAP, answers.
    remote: (Vec<String>, Vec<String>),
    /// A change program that fails.
    fail: Option<&'static str>,
    /// A change program that answers success and changes nothing.
    ignore: Option<&'static str>,
    /// A name another source resolves to a canonical one, such as a case-folded directory name.
    alias: Option<(&'static str, &'static str)>,
    /// Names NSS answers no entry for, as a source that fails silently does, although the files hold them.
    broken: Vec<&'static str>,
    /// Names that a change command breaks the same way once it ran.
    break_after: Vec<&'static str>,
    /// Whether `useradd` adds subordinate ids whatever its options.
    grant_subids: bool,
}

struct Db {
    root: tempfile::TempDir,
    script: RefCell<Script>,
    /// Every change command, as it ran.
    changed: RefCell<Vec<Vec<String>>>,
}

impl Db {
    fn new() -> Self {
        let db = Self { root: tempfile::tempdir().expect("a scratch root"), script: RefCell::default(), changed: RefCell::default() };
        fs::create_dir_all(db.path("/proc/1")).expect("proc");
        fs::write(db.path("/proc/1/status"), "Name:\tinit\nUid:\t0\t0\t0\t0\n").expect("init");
        db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin"]);
        db.write("group", &["root:x:0:", "www-data:x:33:"]);
        db.write("subuid", &["root:100000:65536"]);
        db.write("subgid", &["root:100000:65536"]);
        db
    }

    fn lines(&self, database: &str) -> Vec<String> {
        fs::read_to_string(self.path(&format!("/etc/{database}"))).expect("database").lines().map(str::to_owned).collect()
    }

    fn write(&self, database: &str, lines: &[&str]) {
        fs::create_dir_all(self.path("/etc")).expect("etc");
        fs::write(self.path(&format!("/etc/{database}")), lines.iter().flat_map(|line| [*line, "\n"]).collect::<String>()).expect("database");
    }

    fn edit(&self, database: &str, edit: impl FnOnce(&mut Vec<Vec<String>>)) {
        let mut rows: Vec<Vec<String>> = self.lines(database).iter().map(|line| line.split(':').map(str::to_owned).collect()).collect();
        edit(&mut rows);
        let lines: Vec<String> = rows.iter().map(|row| row.join(":")).collect();
        self.write(database, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    }

    fn process(&self, pid: u32, uid: u32) {
        fs::create_dir_all(self.path(&format!("/proc/{pid}"))).expect("proc");
        fs::write(self.path(&format!("/proc/{pid}/status")), format!("Name:\tphp\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n")).expect("status");
    }

    fn apply(&self, program: &str, argv: &[String], name: String) -> Result<(), String> {
        match program {
            "/usr/sbin/groupadd" => {
                let gid = assigned(self, argv, "--gid", "--system", "group");
                self.edit("group", |rows| rows.push(vec![name, "x".into(), gid, String::new()]));
            }
            "/usr/sbin/groupmod" => {
                let gid = value(argv, "--gid").to_owned();
                let mut old = String::new();
                self.edit("group", |rows| rows.iter_mut().filter(|row| row[0] == name).for_each(|row| old = std::mem::replace(&mut row[2], gid.clone())));
                self.edit("passwd", |rows| rows.iter_mut().filter(|row| row[3] == old).for_each(|row| row[3] = gid.clone()));
            }
            "/usr/sbin/useradd" => {
                let uid = assigned(self, argv, "--uid", "--system", "passwd");
                let gid = value(argv, "--gid");
                if gid.is_empty() {
                    return Err("useradd names the primary gid".to_owned());
                }
                let row = vec![name.clone(), "x".into(), uid, gid.into(), String::new(), value(argv, "--home-dir").into(), value(argv, "--shell").into()];
                self.edit("passwd", |rows| rows.push(row));
                if self.script.borrow().grant_subids || !argv.iter().any(|arg| arg == "SUB_UID_COUNT=0") {
                    self.edit("subuid", |rows| rows.push(vec![name, "165536".into(), "65536".into()]));
                }
            }
            "/usr/sbin/usermod" => self.edit("passwd", |rows| {
                for row in rows.iter_mut().filter(|row| row[0] == name) {
                    for (flag, at) in [("--uid", 2), ("--gid", 3), ("--home", 5), ("--shell", 6)] {
                        if let Some(at_flag) = argv.iter().position(|arg| arg == flag) {
                            row[at].clone_from(&argv[at_flag + 1]);
                        }
                    }
                }
            }),
            "/usr/sbin/userdel" => {
                self.edit("passwd", |rows| rows.retain(|row| row[0] != name));
                // USERGROUPS_ENAB: the user's own group goes with it when it lists no member.
                self.edit("group", |rows| rows.retain(|row| row[0] != name || !row[3].is_empty()));
            }
            "/usr/sbin/groupdel" => self.edit("group", |rows| rows.retain(|row| row[0] != name)),
            other => return Err(format!("not a change program: {other}")),
        }
        Ok(())
    }
}

/// The id after `flag`, or the lowest free id from 100 when `system` is set and the flag is absent.
fn assigned(db: &Db, argv: &[String], flag: &str, system: &str, database: &str) -> String {
    let given = value(argv, flag);
    if !given.is_empty() {
        return given.to_owned();
    }
    assert!(argv.iter().any(|arg| arg == system), "{flag} is omitted only with {system}");
    let used: std::collections::HashSet<u32> = db.lines(database).iter().filter_map(|line| line.split(':').nth(2)?.parse().ok()).collect();
    (100..1000).find(|id| !used.contains(id)).expect("a free system id").to_string()
}

/// The value after `flag` in `argv`.
fn value<'a>(argv: &'a [String], flag: &str) -> &'a str {
    argv.iter().position(|arg| arg == flag).map_or("", |at| argv[at + 1].as_str())
}

impl System for Db {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("account.ensure runs no plain command: {argv:?}"))
    }

    fn run_clean(&self, _limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("account.ensure runs no plain command: {argv:?}"))
    }

    #[expect(clippy::panic_in_result_fn, reason = "an argv without `--` before the name fails the test")]
    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.changed.borrow_mut().push(argv.to_vec());
        let [program, .., dashes, name] = argv else { return Err("no name".to_owned()) };
        assert_eq!(dashes, "--", "the name follows `--`");
        assert!(!argv.iter().any(|arg| ["--create-home", "-m", "--remove", "-r", "--move-home"].contains(&arg.as_str())), "no home folder change: {argv:?}");
        let script = self.script.borrow();
        if script.fail == Some(program.as_str()) {
            return Err("scripted failure".to_owned());
        }
        let ignore = script.ignore == Some(program.as_str());
        drop(script);
        if !ignore {
            self.apply(program, argv, name.clone())?;
        }
        let mut script = self.script.borrow_mut();
        let late = std::mem::take(&mut script.break_after);
        script.broken.extend(late);
        Ok(String::new())
    }

    #[expect(clippy::panic_in_result_fn, reason = "a getent argv other than the fixed one fails the test")]
    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        let script = self.script.borrow();
        let remote = |database: &str| if database == "passwd" { script.remote.0.clone() } else { script.remote.1.clone() };
        if let [program, dashes, database] = argv {
            assert_eq!((program.as_str(), dashes.as_str(), database.as_str()), ("/usr/bin/getent", "--", "passwd"));
            let all: Vec<String> = self.lines("passwd").into_iter().chain(remote("passwd")).collect();
            return Ok((Some(0), all.iter().flat_map(|line| [line.as_str(), "\n"]).collect::<String>().into_bytes()));
        }
        let [program, dashes, database, key] = argv else { return Err("not a getent call".to_owned()) };
        assert_eq!((program.as_str(), dashes.as_str()), ("/usr/bin/getent", "--"));
        if script.broken.contains(&key.as_str()) {
            return Ok((Some(2), Vec::new()));
        }
        let key = script.alias.filter(|(alias, _)| database == "passwd" && alias == key).map_or_else(|| key.clone(), |(_, name)| name.to_owned());
        let numeric = key.bytes().all(|byte| byte.is_ascii_digit());
        let found = self.lines(database).into_iter().chain(remote(database)).find(|line| line.split(':').nth(if numeric { 2 } else { 0 }) == Some(key.as_str()));
        Ok(found.map_or((Some(2), Vec::new()), |line| (Some(0), format!("{line}\n").into_bytes())))
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }
}

fn app() -> serde_json::Value {
    json!({"state": "present", "user": "app", "uid": 2001, "group": "app", "gid": 2001, "home": "/srv/app", "shell": "/bin/bash"})
}

fn with(mut input: serde_json::Value, key: &str, value: serde_json::Value) -> serde_json::Value {
    input[key] = value;
    input
}

fn gone() -> serde_json::Value {
    json!({"state": "absent", "user": "app", "group": "app"})
}

fn code(db: &Db, input: &serde_json::Value) -> &'static str {
    account_ensure(db, input).expect_err("refused").code
}

#[test]
fn account_ensure_creates_the_group_and_the_account_with_fixed_argv_and_no_home() {
    let db = Db::new();
    assert_eq!(account_ensure(&db, &app()).expect("created"), 2);
    assert_eq!(*db.changed.borrow(), [
        strings(&["/usr/sbin/groupadd", "--gid", "2001", "--", "app"]),
        strings(&["/usr/sbin/useradd", "--uid", "2001", "--gid", "2001", "--no-user-group", "--home-dir", "/srv/app", "--shell", "/bin/bash", "--no-create-home", "--key", "SUB_UID_COUNT=0", "--key", "SUB_GID_COUNT=0", "--", "app"]),
    ]);
    assert!(!db.path("/srv/app").exists(), "no home folder");
    assert_eq!(
        account_read(&db, &json!({"user": "app"})).expect("read"),
        Account::Present {
            user: "app".into(),
            uid: 2001,
            gid: 2001,
            group: "app".into(),
            home: "/srv/app".into(),
            memberships: None
        }
    );
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &app()).expect("repeat"), 0);
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_grants_no_subordinate_ids_and_fails_when_useradd_does() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    assert_eq!(db.lines("subuid"), ["root:100000:65536"]);
    assert_eq!(db.lines("subgid"), ["root:100000:65536"]);
    let db = Db::new();
    db.script.borrow_mut().grant_subids = true;
    assert_eq!(code(&db, &app()), "account.ensure_failed");
}

#[test]
fn account_ensure_changes_only_the_fields_that_differ_and_never_the_home_folder() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &with(app(), "shell", json!("/usr/sbin/nologin"))).expect("shell"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/usermod", "--shell", "/usr/sbin/nologin", "--", "app"])]);
    db.changed.borrow_mut().clear();
    let moved = with(with(app(), "shell", json!("/usr/sbin/nologin")), "home", json!("/srv/other"));
    assert_eq!(account_ensure(&db, &moved).expect("home"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/usermod", "--home", "/srv/other", "--", "app"])]);
    assert!(!db.path("/srv/other").exists());
}

#[test]
fn account_ensure_takes_any_home_field_passwd_holds() {
    for home in ["/", "/srv/app/", "/srv//app", "/srv/../app"] {
        let db = Db::new();
        let input = with(app(), "home", json!(home));
        assert_eq!(account_ensure(&db, &input).expect(home), 2, "{home}");
        assert_eq!(account_ensure(&db, &input).expect(home), 0, "{home}: a converged account answers 0");
    }
}

#[test]
fn account_ensure_changes_a_uid_or_gid_only_when_allowed_and_no_home_folder_exists() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    assert_eq!(code(&db, &with(app(), "uid", json!(2002))), "account.id_change_refused");
    assert_eq!(code(&db, &with(app(), "gid", json!(2002))), "account.id_change_refused");
    // usermod --uid re-owns the home folder, so an existing one refuses.
    fs::create_dir_all(db.path("/srv/app")).expect("home");
    let renumbered = with(with(app(), "uid", json!(2002)), "allow_id_change", json!(true));
    assert_eq!(code(&db, &renumbered), "account.home_exists");
    assert!(db.changed.borrow().is_empty(), "a refusal changes nothing");
    fs::remove_dir(db.path("/srv/app")).expect("no home");
    assert_eq!(account_ensure(&db, &renumbered).expect("uid"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/usermod", "--uid", "2002", "--", "app"])]);
    db.changed.borrow_mut().clear();
    // The group's gid changes with groupmod, and the account's primary gid follows it.
    let regrouped = with(with(renumbered, "gid", json!(2003)), "allow_id_change", json!(true));
    assert_eq!(account_ensure(&db, &regrouped).expect("gid"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupmod", "--gid", "2003", "--", "app"])]);
    assert_eq!(account_ensure(&db, &with(with(app(), "uid", json!(2002)), "gid", json!(2003))).expect("repeat"), 0);
}

#[test]
fn account_ensure_refuses_a_uid_or_gid_another_account_or_group_holds() {
    let db = Db::new();
    assert_eq!(code(&db, &with(app(), "uid", json!(33))), "account.id_taken");
    assert_eq!(code(&db, &with(app(), "gid", json!(33))), "account.id_taken");
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_repairs_a_missing_primary_group_of_the_requested_gid() {
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "app:x:2001:2001::/srv/app:/bin/bash"]);
    assert_eq!(account_ensure(&db, &app()).expect("repaired"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupadd", "--gid", "2001", "--", "app"])]);
    assert_eq!(account_ensure(&db, &app()).expect("repeat"), 0);
}

#[test]
fn account_ensure_refuses_to_renumber_or_remove_a_group_another_account_uses() {
    for remote in [false, true] {
        let db = Db::new();
        account_ensure(&db, &app()).expect("created");
        let other = "other:x:2002:2001::/srv/other:/bin/sh".to_owned();
        if remote {
            db.script.borrow_mut().remote.0.push(other);
        } else {
            db.edit("passwd", |rows| rows.push(other.split(':').map(str::to_owned).collect()));
        }
        db.changed.borrow_mut().clear();
        assert_eq!(code(&db, &with(with(app(), "gid", json!(2003)), "allow_id_change", json!(true))), "account.group_in_use", "remote {remote}");
        assert_eq!(code(&db, &gone()), "account.group_in_use", "remote {remote}");
        assert!(db.changed.borrow().is_empty(), "remote {remote}: nothing changed");
    }
    let db = Db::new();
    db.write("passwd", &["app:x:2001:2001::/srv/app:/bin/bash", "other:x:2002:2002::/srv/other:/bin/sh"]);
    db.write("group", &["app:x:2001:other", "other:x:2002:"]);
    assert_eq!(code(&db, &gone()), "account.group_in_use");
}

#[test]
fn account_ensure_refuses_to_renumber_a_numbered_group_with_supplementary_members() {
    let db = Db::new();
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:www-data"]);
    let before = (db.lines("passwd"), db.lines("group"));
    let order = json!({"state": "present", "user": "app", "uid": 2001, "group": "env", "gid": 2002, "home": "/srv/app", "shell": "/bin/bash", "allow_id_change": true});
    assert_eq!(code(&db, &order), "account.group_in_use");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());

    // Even when the account itself is listed, another supplementary member still blocks renumbering.
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin", "app:x:2001:2001::/srv/app:/bin/bash"]);
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:app,www-data"]);
    let before = (db.lines("passwd"), db.lines("group"));
    assert_eq!(code(&db, &order), "account.group_in_use");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());

    // Listing only the account itself does not block renumbering.
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin", "app:x:2001:2001::/srv/app:/bin/bash"]);
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:app"]);
    assert_eq!(account_ensure(&db, &order).expect("renumbered"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupmod", "--gid", "2002", "--", "env"])]);
    assert!(db.lines("group").contains(&"env:x:2002:app".to_owned()));
}

#[test]
fn account_ensure_removes_the_account_and_its_group_and_keeps_the_home() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    fs::create_dir_all(db.path("/srv/app")).expect("home");
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &gone()).expect("removed"), 2);
    assert_eq!(db.changed.borrow()[0], strings(&["/usr/sbin/userdel", "--", "app"]));
    assert_eq!(account_read(&db, &json!({"user": "app"})).expect("read"), Account::Absent);
    assert!(db.path("/srv/app").is_dir(), "the home folder stays");
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &gone()).expect("repeat"), 0);
    assert!(db.changed.borrow().is_empty());
    // A group userdel leaves goes with groupdel.
    let db = Db::new();
    db.write("passwd", &["app:x:2001:2001::/srv/app:/bin/bash"]);
    db.write("group", &["app:x:2001:app"]);
    assert_eq!(account_ensure(&db, &gone()).expect("removed"), 2);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/userdel", "--", "app"]), strings(&["/usr/sbin/groupdel", "--", "app"])]);
}

#[test]
fn account_ensure_refuses_to_remove_an_account_that_runs_processes_or_has_another_group() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.process(4242, 2001);
    db.changed.borrow_mut().clear();
    assert_eq!(code(&db, &gone()), "account.in_use");
    let db = Db::new();
    db.write("passwd", &["app:x:2001:33::/srv/app:/bin/bash"]);
    assert_eq!(code(&db, &gone()), "account.group_conflict");
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_changes_only_an_account_whose_local_records_match_nss() {
    let db = Db::new();
    db.script.borrow_mut().remote.0.push("app:x:2001:2001::/srv/app:/bin/bash".into());
    db.script.borrow_mut().remote.1.push("app:x:2001:".into());
    // An account another source holds answers 0 when it holds the input, and refuses any change.
    assert_eq!(account_ensure(&db, &app()).expect("matches"), 0);
    assert_eq!(code(&db, &with(app(), "shell", json!("/bin/sh"))), "account.not_local");
    assert_eq!(code(&db, &gone()), "account.not_local");
    // An alias that resolves to another canonical name.
    let db = Db::new();
    db.script.borrow_mut().remote.0.push("app-ad:x:2001:2001::/srv/app:/bin/bash".into());
    db.script.borrow_mut().remote.1.push("app:x:2001:".into());
    db.script.borrow_mut().alias = Some(("app", "app-ad"));
    assert_eq!(code(&db, &app()), "account.not_local");
    assert_eq!(code(&db, &gone()), "account.not_local");
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_refuses_a_local_record_whose_ids_differ_from_what_nss_resolves() {
    // The account and group records in the files hold other ids than the source NSS answers first.
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "app:x:3001:3001::/srv/app:/bin/bash"]);
    db.write("group", &["root:x:0:", "app:x:3001:"]);
    // NSS reads the scratch database; the primitive's own reads of the files see the records kept apart.
    let nss_passwd = "app:x:2001:2001::/srv/app:/bin/bash";
    let nss_group = "app:x:2001:";
    let files = (db.lines("passwd"), db.lines("group"));
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", nss_passwd]);
    db.write("group", &["root:x:0:", nss_group]);
    let mismatch = LocalMismatch { db, files };
    assert_eq!(account_ensure(&mismatch, &with(app(), "shell", json!("/bin/sh"))).expect_err("passwd").code, "account.not_local");
    assert_eq!(account_ensure(&mismatch, &gone()).expect_err("passwd").code, "account.not_local");
    assert_eq!(account_ensure(&mismatch, &with(with(app(), "gid", json!(2005)), "allow_id_change", json!(true))).expect_err("group").code, "account.not_local");
    assert!(mismatch.db.changed.borrow().is_empty());
}

/// NSS answers the scratch database, while the primitive's own reads of `/etc/passwd` and `/etc/group` see other records.
struct LocalMismatch {
    db: Db,
    files: (Vec<String>, Vec<String>),
}

impl System for LocalMismatch {
    fn root(&self) -> &Path {
        self.db.root()
    }

    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.db.run(seconds, argv)
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.db.change(seconds, argv)
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.db.run_clean(limit, argv)
    }

    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.db.status(seconds, argv)
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.db.blob(sha256)
    }

    fn path(&self, value: &str) -> std::path::PathBuf {
        let (file, lines) = match value {
            "/etc/passwd" => ("files-passwd", &self.files.0),
            "/etc/group" => ("files-group", &self.files.1),
            _ => return self.db.path(value),
        };
        let path = self.db.path(&format!("/etc/{file}"));
        fs::write(&path, lines.iter().flat_map(|line| [line.as_str(), "\n"]).collect::<String>()).expect("files copy");
        path
    }
}

#[test]
fn account_ensure_refuses_when_nss_does_not_resolve_what_the_files_hold() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    // A source that fails silently answers exit 2 for a name the files hold: never proof of absence.
    db.script.borrow_mut().broken = vec!["app"];
    assert_eq!(code(&db, &app()), "account.unresolved");
    assert_eq!(code(&db, &gone()), "account.unresolved");
    assert!(db.changed.borrow().is_empty(), "nothing changed");
    // The same at the read-back: the account the change made does not resolve.
    let db = Db::new();
    db.script.borrow_mut().break_after = vec!["app"];
    assert_eq!(code(&db, &app()), "account.unresolved");
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.script.borrow_mut().ignore = Some("/usr/sbin/userdel");
    db.script.borrow_mut().break_after = vec!["app"];
    assert_eq!(code(&db, &gone()), "account.unresolved");
}

#[test]
fn account_ensure_takes_only_its_typed_input() {
    let db = Db::new();
    let mut bad = vec![
        json!(["app"]),
        json!("app"),
        json!({}),
        with(app(), "argv", json!(["/bin/sh"])),
        with(app(), "create_home", json!(true)),
        with(gone(), "remove_home", json!(true)),
        with(app(), "state", json!("locked")),
        with(gone(), "uid", json!(2001)),
        with(app(), "uid", json!(u32::MAX)),
        with(app(), "uid", json!(-1)),
    ];
    for user in ["-app", "--help", "App", "a b", "a:b", ""] {
        bad.push(with(app(), "user", json!(user)));
        bad.push(with(app(), "group", json!(user)));
        bad.push(with(gone(), "user", json!(user)));
    }
    for path in ["srv/app", "", "/srv/a:b", "/srv/app\n", "/srv/\0"] {
        bad.push(with(app(), "home", json!(path)));
        bad.push(with(app(), "shell", json!(path)));
    }
    let mut missing = app();
    missing.as_object_mut().expect("object").remove("shell");
    bad.push(missing);
    for input in bad {
        assert_eq!(code(&db, &input), "host.input_invalid", "{input}");
    }
    assert!(db.changed.borrow().is_empty(), "a refused input changes nothing");
}

#[test]
fn account_ensure_fails_a_change_or_a_read_back_that_does_not_hold() {
    let db = Db::new();
    db.script.borrow_mut().fail = Some("/usr/sbin/useradd");
    assert_eq!(code(&db, &app()), "account.ensure_failed");
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.script.borrow_mut().ignore = Some("/usr/sbin/usermod");
    assert_eq!(code(&db, &with(app(), "shell", json!("/bin/sh"))), "account.ensure_failed");
}

#[test]
fn the_node_runs_a_change_command_in_a_clean_environment() {
    let system = NodeSystem::new("/nonexistent");
    let env = system.change(10, &strings(&["/usr/bin/env"])).expect("env runs");
    assert_eq!(env, "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n");
}

#[test]
fn account_ensure_refuses_a_gid_only_renumbering_while_the_home_folder_exists() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    fs::create_dir_all(db.path("/srv/app")).expect("home");
    db.changed.borrow_mut().clear();
    // groupmod moves the account's primary gid and leaves the home folder on the old one.
    let regrouped = with(with(app(), "gid", json!(2003)), "allow_id_change", json!(true));
    assert_eq!(code(&db, &regrouped), "account.home_exists");
    assert!(db.changed.borrow().is_empty(), "neither groupmod nor usermod ran");
}

#[test]
fn account_ensure_refuses_a_renumbering_that_moves_an_account_without_a_matching_local_record() {
    // The group is local; the account whose primary group it is lives only in another source.
    let db = Db::new();
    db.write("group", &["root:x:0:", "app:x:2001:"]);
    db.script.borrow_mut().remote.0.push("app:x:2001:2001::/srv/app:/bin/bash".into());
    let regrouped = with(with(app(), "gid", json!(2003)), "allow_id_change", json!(true));
    assert_eq!(code(&db, &regrouped), "account.not_local");
    // A local record with other ids than NSS resolves refuses the same way.
    let db = Db::new();
    db.write("group", &["root:x:0:", "app:x:2001:"]);
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "app:x:2001:2001::/srv/app:/bin/bash"]);
    let files = (vec!["app:x:2001:2009::/srv/app:/bin/bash".to_owned()], db.lines("group"));
    let mismatch = LocalMismatch { db, files };
    assert_eq!(account_ensure(&mismatch, &regrouped).expect_err("mismatch").code, "account.not_local");
    assert!(mismatch.db.changed.borrow().is_empty(), "neither groupmod nor usermod ran");
}

#[test]
fn account_ensure_refuses_an_account_nss_hides_after_the_group_change() {
    // The account is local with gid 2001 and its group is missing; once groupadd ran, NSS no longer resolves the account.
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "app:x:2001:2001::/srv/app:/bin/sh"]);
    db.script.borrow_mut().break_after = vec!["app"];
    assert_eq!(code(&db, &app()), "account.unresolved");
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupadd", "--gid", "2001", "--", "app"])], "no useradd or usermod ran");
}

#[test]
fn account_ensure_reads_back_a_hidden_group_as_unresolved() {
    // Hidden by gid: the new group stops resolving by its gid once it was added.
    let db = Db::new();
    db.script.borrow_mut().break_after = vec!["2001"];
    assert_eq!(code(&db, &app()), "account.unresolved");
    // Hidden by name: the account's group, named apart from the account, stops resolving after the shell change.
    let db = Db::new();
    let staff = with(app(), "group", json!("staff"));
    account_ensure(&db, &staff).expect("created");
    db.script.borrow_mut().break_after = vec!["staff"];
    assert_eq!(code(&db, &with(staff, "shell", json!("/bin/sh"))), "account.unresolved");
}

fn unrelated(db: &Db) -> (Vec<String>, Vec<String>) {
    let keep = |lines: Vec<String>| lines.into_iter().filter(|line| line.starts_with("root:") || line.starts_with("www-data:")).collect();
    (keep(db.lines("passwd")), keep(db.lines("group")))
}

#[test]
fn account_ensure_assigns_a_system_uid_and_gid_and_keeps_unrelated_accounts() {
    let db = Db::new();
    let before = unrelated(&db);
    let order = json!({"state": "present", "user": "app", "group": "app", "home": "/srv/app", "shell": "/bin/bash", "assign": true});
    assert_eq!(account_ensure(&db, &order).expect("assigned"), 2);
    assert_eq!(db.changed.borrow()[0], strings(&["/usr/sbin/groupadd", "--system", "--", "app"]));
    let useradd = db.changed.borrow()[1].clone();
    assert_eq!(useradd[0], "/usr/sbin/useradd");
    assert!(
        useradd.iter().any(|arg| arg == "--system"),
        "the omitted uid is assigned"
    );
    assert!(
        !useradd.iter().any(|arg| arg == "--uid"),
        "no uid from the order"
    );
    let Account::Present {
        user,
        uid,
        gid,
        group,
        home,
        ..
    } = account_read(&db, &json!({"user": "app"})).expect("read")
    else {
        panic!("present")
    };
    assert_eq!(
        (user.as_str(), group.as_str(), home.as_str()),
        ("app", "app", "/srv/app")
    );
    let group_gid: u32 = db
        .lines("group")
        .iter()
        .find(|line| line.starts_with("app:"))
        .expect("group")
        .split(':')
        .nth(2)
        .expect("gid")
        .parse()
        .expect("gid");
    assert_eq!(
        gid, group_gid,
        "the account's primary gid is the group's assigned gid"
    );
    assert_ne!(uid, 0);
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &order).expect("repeat"), 0, "existing");
    assert!(db.changed.borrow().is_empty());
    let again = account_read(&db, &json!({"user": "app"})).expect("read");
    assert_eq!(
        again,
        Account::Present {
            user: "app".into(),
            uid,
            gid,
            group: "app".into(),
            home: "/srv/app".into(),
            memberships: None
        }
    );
    assert_eq!(unrelated(&db), before, "root and www-data stay");
}

#[test]
fn account_ensure_reads_the_account_again_after_an_assigned_group_renumber() {
    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    // `usermod` would fail, and the requested gid already holds after `groupmod`.
    db.script.borrow_mut().fail = Some("/usr/sbin/usermod");
    let renumber = json!({"state": "present", "user": "app", "group": "app", "gid": 2003, "home": "/srv/app", "shell": "/bin/bash", "assign": true, "allow_id_change": true});
    assert_eq!(account_ensure(&db, &renumber).expect("gid follows the group"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupmod", "--gid", "2003", "--", "app"])]);
    assert!(db.lines("passwd").contains(&"app:x:2001:2003::/srv/app:/bin/bash".to_owned()));
    assert!(db.lines("group").contains(&"app:x:2003:".to_owned()));

    let db = Db::new();
    account_ensure(&db, &app()).expect("created");
    db.changed.borrow_mut().clear();
    let shell = json!({"state": "present", "user": "app", "group": "app", "gid": 2003, "home": "/srv/app", "shell": "/bin/sh", "assign": true, "allow_id_change": true});
    assert_eq!(account_ensure(&db, &shell).expect("shell"), 2);
    assert_eq!(*db.changed.borrow(), [
        strings(&["/usr/sbin/groupmod", "--gid", "2003", "--", "app"]),
        strings(&["/usr/sbin/usermod", "--shell", "/bin/sh", "--", "app"]),
    ]);
}

#[test]
fn account_ensure_refuses_to_renumber_an_assigned_group_with_supplementary_members() {
    let db = Db::new();
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:www-data"]);
    let before = (db.lines("passwd"), db.lines("group"));
    let order = json!({"state": "present", "user": "app", "group": "env", "gid": 2002, "home": "/srv/app", "shell": "/bin/bash", "assign": true, "allow_id_change": true});
    assert_eq!(code(&db, &order), "account.group_in_use");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());

    // Even when the account itself is listed, another supplementary member still blocks renumbering.
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin", "app:x:2001:2001::/srv/app:/bin/bash"]);
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:app,www-data"]);
    let before = (db.lines("passwd"), db.lines("group"));
    assert_eq!(code(&db, &order), "account.group_in_use");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());

    // Without other members, the assigned order renumbers the group and creates the account.
    let db = Db::new();
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:"]);
    assert_eq!(account_ensure(&db, &order).expect("renumbered and created"), 2);
    assert_eq!(db.changed.borrow()[0], strings(&["/usr/sbin/groupmod", "--gid", "2002", "--", "env"]));
    assert!(db.lines("group").contains(&"env:x:2002:".to_owned()));
}

#[test]
fn account_ensure_keeps_an_existing_group_id_when_the_order_omits_it() {
    let db = Db::new();
    db.write("group", &["root:x:0:", "www-data:x:33:", "app:x:2001:"]);
    let order = json!({"state": "present", "user": "app", "group": "app", "home": "/srv/app", "shell": "/bin/bash", "assign": true});
    assert_eq!(account_ensure(&db, &order).expect("user"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/useradd", "--system", "--gid", "2001", "--no-user-group", "--home-dir", "/srv/app", "--shell", "/bin/bash", "--no-create-home", "--key", "SUB_UID_COUNT=0", "--key", "SUB_GID_COUNT=0", "--", "app"])]);
    assert!(db.lines("group").contains(&"app:x:2001:".to_owned()), "the group's gid stays");
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &order).expect("existing"), 0);
}

#[test]
fn account_ensure_refuses_an_assigned_order_that_also_names_both_ids_or_neither_flag() {
    let db = Db::new();
    let before = (db.lines("passwd"), db.lines("group"));
    assert_eq!(code(&db, &with(app(), "assign", json!(true))), "host.input_invalid");
    let omitted = json!({"state": "present", "user": "app", "group": "app", "home": "/srv/app", "shell": "/bin/bash"});
    assert_eq!(code(&db, &omitted), "host.input_invalid");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_refuses_a_present_null_or_non_number_instead_of_omitting_the_id() {
    let db = Db::new();
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:"]);
    let before = (db.lines("passwd"), db.lines("group"));
    let assigned = json!({"state": "present", "user": "app", "group": "app", "home": "/srv/app", "shell": "/bin/bash", "assign": true});
    for input in [
        with(assigned.clone(), "uid", json!(null)),
        with(assigned.clone(), "gid", json!(null)),
        with(assigned.clone(), "uid", json!("100")),
        with(assigned, "gid", json!(true)),
        json!({"state": "group", "group": "env", "presence": "absent", "gid": null}),
        json!({"state": "group", "group": "env", "presence": "present", "gid": null}),
    ] {
        assert_eq!(code(&db, &input), "host.input_invalid", "{input}");
    }
    assert_eq!((db.lines("passwd"), db.lines("group")), before, "a null gid neither assigns nor removes");
    assert!(db.changed.borrow().is_empty(), "no account command ran");
}

#[test]
fn account_ensure_reports_a_conflict_when_the_assigned_uid_is_taken() {
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin", "other:x:2001:33::/srv/other:/bin/sh"]);
    let order = json!({"state": "present", "user": "app", "uid": 2001, "group": "app", "home": "/srv/app", "shell": "/bin/bash", "assign": true});
    assert_eq!(code(&db, &order), "account.id_taken");
    assert!(db.changed.borrow().is_empty(), "the conflict changes nothing");
    assert!(db.lines("passwd").iter().any(|line| line.starts_with("other:")), "the other account stays");
}

#[test]
fn account_ensure_adds_and_removes_a_standalone_group_and_leaves_other_accounts() {
    let db = Db::new();
    let before = unrelated(&db);
    let present = json!({"state": "group", "group": "env", "presence": "present"});
    assert_eq!(account_ensure(&db, &present).expect("absent group created"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupadd", "--system", "--", "env"])]);
    assert!(db.lines("group").iter().any(|line| line.starts_with("env:")), "the group exists");
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &present).expect("existing"), 0);
    assert!(db.changed.borrow().is_empty());
    let absent = json!({"state": "group", "group": "env", "presence": "absent"});
    assert_eq!(account_ensure(&db, &absent).expect("removed"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupdel", "--", "env"])]);
    assert!(!db.lines("group").iter().any(|line| line.starts_with("env:")));
    db.changed.borrow_mut().clear();
    assert_eq!(account_ensure(&db, &absent).expect("already absent"), 0);
    assert_eq!(unrelated(&db), before);
}

#[test]
fn account_ensure_refuses_to_renumber_a_standalone_group_used_only_as_a_supplementary_group() {
    let db = Db::new();
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "other:x:2002:2002::/srv/other:/bin/sh"]);
    db.write("group", &["root:x:0:", "other:x:2002:", "env:x:2001:other"]);
    let renumber = json!({"state": "group", "group": "env", "presence": "present", "gid": 2003, "allow_id_change": true});
    assert_eq!(code(&db, &renumber), "account.group_in_use");
    assert!(db.changed.borrow().is_empty(), "groupmod did not run");
    assert!(db.lines("group").contains(&"env:x:2001:other".to_owned()), "the old gid stays");
    let absent = json!({"state": "group", "group": "env", "presence": "absent"});
    assert_eq!(code(&db, &absent), "account.group_in_use");

    db.write("group", &["root:x:0:", "other:x:2002:", "env:x:2001:"]);
    assert_eq!(account_ensure(&db, &renumber).expect("unused group renumbered"), 1);
    assert_eq!(*db.changed.borrow(), [strings(&["/usr/sbin/groupmod", "--gid", "2003", "--", "env"])]);
}

#[test]
fn account_ensure_refuses_a_standalone_group_that_another_account_uses() {
    let db = Db::new();
    let before = (db.lines("passwd"), db.lines("group"));
    let absent = json!({"state": "group", "group": "www-data", "presence": "absent"});
    assert_eq!(code(&db, &absent), "account.group_in_use");
    let taken = json!({"state": "group", "group": "env", "presence": "present", "gid": 33});
    assert_eq!(code(&db, &taken), "account.id_taken");
    let numbered = json!({"state": "group", "group": "env", "presence": "absent", "gid": 2001});
    assert_eq!(code(&db, &numbered), "host.input_invalid");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_refuses_to_renumber_a_standalone_group_with_supplementary_members() {
    let db = Db::new();
    db.write(
        "group",
        &["root:x:0:", "www-data:x:33:", "env:x:2001:www-data"],
    );
    let before = (db.lines("passwd"), db.lines("group"));
    let renumber = json!({
        "state": "group",
        "group": "env",
        "presence": "present",
        "gid": 2002,
        "allow_id_change": true
    });
    assert_eq!(code(&db, &renumber), "account.group_in_use");
    assert_eq!((db.lines("passwd"), db.lines("group")), before);
    assert!(db.changed.borrow().is_empty());

    // An unused standalone group can still be renumbered when allowed.
    let db = Db::new();
    db.write("group", &["root:x:0:", "www-data:x:33:", "env:x:2001:"]);
    assert_eq!(account_ensure(&db, &renumber).expect("renumbered"), 1);
    assert_eq!(
        *db.changed.borrow(),
        [strings(&[
            "/usr/sbin/groupmod",
            "--gid",
            "2002",
            "--",
            "env"
        ])]
    );
    assert!(db.lines("group").contains(&"env:x:2002:".to_owned()));
}

#[test]
fn account_read_resolves_a_standalone_group_without_an_account() {
    let db = Db::new();
    db.write("group", &["env:x:2002:"]);
    assert_eq!(
        account_read(&db, &json!({"group": "env"})).expect("read group"),
        Account::Group { group: "env".into(), gid: 2002 }
    );
    assert_eq!(
        account_read(&db, &json!({"group": "missing"})).expect("absent group"),
        Account::Absent
    );
    for input in [
        json!({"group": "env", "user": "root"}),
        json!({"group": "--help"}),
        json!({"group": null}),
    ] {
        assert_eq!(account_read(&db, &input).unwrap_err().code, "host.input_invalid");
    }
    assert!(db.changed.borrow().is_empty());
}

#[test]
fn account_ensure_takes_a_hidden_uid_or_gid_holder_as_unresolved_never_free() {
    let db = Db::new();
    db.write("group", &["root:x:0:", "other:x:2005:"]);
    db.write("passwd", &["root:x:0:0:root:/root:/bin/bash", "other:x:2006:2005::/srv/other:/bin/sh"]);
    db.script.borrow_mut().broken = vec!["2005", "2006"];
    assert_eq!(code(&db, &with(app(), "gid", json!(2005))), "account.unresolved");
    assert_eq!(code(&db, &with(app(), "uid", json!(2006))), "account.unresolved");
    assert!(db.changed.borrow().is_empty(), "nothing is created over a holder NSS hides");
}
