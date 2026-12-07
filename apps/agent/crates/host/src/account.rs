//! `account.read`: the canonical name, uid, primary group and home of one account, read only through the host's NSS. It runs
//! the host's `getent` with a fixed argv, so every source `nsswitch.conf` names answers in its order (files, systemd, sss,
//! ldap). It never answers a password or shadow data.
//!
//! `getent` exits 2 both for a user NSS does not hold and for a source that fails without saying so, such as an
//! `/etc/passwd` it cannot read: it writes nothing to standard error, and glibc's own lookups report the same. So absent
//! means "not resolvable now", and a flow must refuse on it, never remove or replace anything.
//!
//! With `at`, it reads the account files of one Incus instance on the Node instead, `/etc/passwd` and `/etc/group` through
//! `incus file pull`, and runs nothing inside it ([`crate::at`]). Only these files are its source there.

use serde::{Deserialize, Serialize};

use crate::at::At;
use crate::{invalid, parse, strings, Failure, System, NAME};

const GETENT: &str = "/usr/bin/getent";
/// `getent`'s exit code when NSS answers no entry for the key: the only answer that makes an account absent.
const MISSING: i32 = 2;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    user: String,
    at: Option<At>,
    #[serde(default)]
    memberships: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInput {
    group: String,
}

/// What the account database holds for one user name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Account {
    /// NSS has no such user.
    Absent,
    /// NSS resolves a standalone group.
    Group {
        /// The canonical name answered by NSS.
        group: String,
        /// The numeric id answered by NSS.
        gid: u32,
    },
    /// The user exists.
    Present {
        /// The name NSS answers, which may differ from the name asked for, such as a case-folded directory name.
        user: String,
        /// The user id.
        uid: u32,
        /// The primary group id.
        gid: u32,
        /// The primary group's name.
        group: String,
        /// The home folder, as NSS answers it, byte for byte.
        home: String,
        /// Supplemental group names, when a bounded guest membership read was requested.
        #[serde(skip_serializing_if = "Option::is_none")]
        memberships: Option<Vec<String>>,
    },
}

/// Reads one account by name: `getent -- passwd <user>`, then `getent -- group <gid>`. With `at`, the line of that name in
/// the instance's `/etc/passwd`, then the line of its gid in its `/etc/group`. For a standalone host group, reads
/// `getent -- group <group>`. Changes nothing.
///
/// # Errors
///
/// `host.input_invalid` for an input other than `{"user": "<name>"}` with an optional `at` or `{"group": "<name>"}`.
/// `account.read_failed` for a lookup that fails, times out or answers a line it cannot parse or that is not UTF-8,
/// and for a primary group NSS cannot resolve. A missing user or standalone group answers absent.
pub fn account_read(system: &impl System, input: &serde_json::Value) -> Result<Account, Failure> {
    if input.get("group").is_some() {
        let GroupInput { group } = parse(input)?;
        if !NAME.is_match(&group) {
            return Err(invalid("group"));
        }
        return group_entry(system, &group)
            .map(|entry| match entry {
                Some((group, gid)) => Account::Group { group, gid },
                None => Account::Absent,
            })
            .map_err(|detail| Failure::new("account.read_failed", format!("{group}: {detail}")));
    }
    if !crate::at::objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("input"));
    }
    let input: Input = parse(input)?;
    if !NAME.is_match(&input.user) || input.at.as_ref().is_some_and(|at| !at.valid()) {
        return Err(invalid("user"));
    }
    let failed =
        |detail: String| Failure::new("account.read_failed", format!("{}: {detail}", input.user));
    let (entry, memberships) = match &input.at {
        Some(at) if input.memberships || at.pinned() => {
            guest_account(system, at, &input.user).map_err(failed)?
        }
        Some(at) => (
            user_in(system, at, &input.user).map_err(failed)?,
            Vec::new(),
        ),
        None if input.memberships => return Err(invalid("memberships requires a guest")),
        None => (user(system, &input.user).map_err(failed)?, Vec::new()),
    };
    Ok(match entry {
        None => Account::Absent,
        Some(entry) => Account::Present {
            user: entry.user,
            uid: entry.uid,
            gid: entry.gid,
            group: entry.group,
            home: entry.home,
            memberships: input.memberships.then_some(memberships),
        },
    })
}

pub(crate) fn guest_account(
    system: &impl System,
    at: &At,
    user: &str,
) -> Result<(Option<Entry>, Vec<String>), String> {
    let guest = at.guest(system)?;
    let etc = guest.folder("/etc")?.ok_or("the guest has no /etc")?;
    let read = |name| -> Result<String, String> {
        let file = crate::guest::open_regular(&etc, name, 1024 * 1024)?
            .ok_or("missing guest account file")?;
        String::from_utf8(file.bytes).map_err(|_| "the guest account file is not UTF-8".to_owned())
    };
    let users = read("passwd")?;
    let groups = read("group")?;
    at.still(system, &guest)?;
    guest_account_entry(&users, &groups, user)
}

fn guest_account_entry(
    users: &str,
    groups: &str,
    user: &str,
) -> Result<(Option<Entry>, Vec<String>), String> {
    let Some(line) = users
        .lines()
        .find(|line| line.split(':').next() == Some(user))
    else {
        return Ok((None, Vec::new()));
    };
    let (user, uid, gid, home, shell) = passwd(line).ok_or("an unreadable passwd entry")?;
    let mut primary = None;
    let mut memberships = Vec::new();
    for line in groups.lines() {
        let Some((name, id)) = group(line) else {
            continue;
        };
        if id == gid {
            primary.get_or_insert_with(|| name.clone());
        } else if line
            .split(':')
            .nth(3)
            .is_some_and(|members| members.split(',').any(|member| member == user))
        {
            if memberships.len() >= 128 {
                return Err("too many supplemental groups".to_owned());
            }
            memberships.push(name);
        }
    }
    let group = primary.ok_or_else(|| format!("no group {gid}"))?;
    Ok((
        Some(Entry {
            user,
            uid,
            gid,
            group,
            home,
            shell,
        }),
        memberships,
    ))
}

/// One account as NSS resolves it: what `account.read` answers, and the login shell `account.ensure` also converges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) user: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) group: String,
    pub(crate) home: String,
    pub(crate) shell: String,
}

/// `account.read`'s lookup: `getent -- passwd <user>`, then `getent -- group <gid>`; `None` only when the first exits 2.
pub(crate) fn user(system: &impl System, user: &str) -> Result<Option<Entry>, String> {
    let Some(Passwd { user: name, uid, gid, home, shell }) = passwd_entry(system, user)? else {
        return Ok(None);
    };
    let line = getent(system, "group", &gid.to_string())?.ok_or_else(|| format!("no group {gid}"))?;
    let (group, _) = group(&line).filter(|(_, id)| *id == gid).ok_or_else(|| "an unreadable group entry".to_owned())?;
    Ok(Some(Entry { user: name, uid, gid, group, home, shell }))
}

/// The passwd entry for `user` in the instance's `/etc/passwd`; `None` when it holds no line of that name. A missing file,
/// one that is not UTF-8, or a matching line that cannot be parsed fails.
pub(crate) fn passwd_in(system: &impl System, at: &At, user: &str) -> Result<Option<Passwd>, String> {
    let bytes = at.pull(system, "/etc/passwd")?.ok_or_else(|| "/etc/passwd is missing".to_owned())?;
    let users = String::from_utf8(bytes).map_err(|_| "/etc/passwd holds bytes that are not UTF-8".to_owned())?;
    let Some(line) = users.lines().find(|line| line.split(':').next() == Some(user)) else {
        return Ok(None);
    };
    let (name, uid, gid, home, shell) = passwd(line).ok_or_else(|| "an unreadable passwd entry".to_owned())?;
    Ok(Some(Passwd { user: name, uid, gid, home, shell }))
}

/// The account `user` in the instance's own files; `None` when its `/etc/passwd` holds no line of that name. A missing file,
/// one that is not UTF-8, a line of the name or of its gid that cannot be parsed, or no group line of its gid fails.
pub(crate) fn user_in(system: &impl System, at: &At, user: &str) -> Result<Option<Entry>, String> {
    let Some(Passwd { user: name, uid, gid, home, shell }) = passwd_in(system, at, user)? else {
        return Ok(None);
    };
    let bytes = at.pull(system, "/etc/group")?.ok_or_else(|| "/etc/group is missing".to_owned())?;
    let groups = String::from_utf8(bytes).map_err(|_| "/etc/group holds bytes that are not UTF-8".to_owned())?;
    let line = groups.lines().find(|line| line.split(':').nth(2).and_then(|id| id.parse::<u32>().ok()) == Some(gid)).ok_or_else(|| format!("no group {gid}"))?;
    let (group, _) = group(line).ok_or_else(|| "an unreadable group entry".to_owned())?;
    Ok(Some(Entry { user: name, uid, gid, group, home, shell }))
}

/// One passwd entry as NSS resolves it, before its primary group is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passwd {
    pub(crate) user: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: String,
    pub(crate) shell: String,
}

/// `getent -- passwd <key>` alone; `None` when it exits 2.
pub(crate) fn passwd_entry(system: &impl System, key: &str) -> Result<Option<Passwd>, String> {
    let Some(line) = getent(system, "passwd", key)? else {
        return Ok(None);
    };
    let (user, uid, gid, home, shell) = passwd(&line).ok_or_else(|| "an unreadable passwd entry".to_owned())?;
    Ok(Some(Passwd { user, uid, gid, home, shell }))
}

/// The names of every account NSS enumerates whose primary group is `gid`: `getent -- passwd` with no key. A source that
/// does not enumerate, such as sss by default, lists none of its accounts.
pub(crate) fn primaries(system: &impl System, gid: u32) -> Result<Vec<String>, String> {
    let (code, out) = system.status(10, &strings(&[GETENT, "--", "passwd"]))?;
    if code != Some(0) {
        return Err(format!("getent passwd enumeration exited {code:?}"));
    }
    let out = String::from_utf8(out).map_err(|_| "getent passwd answered bytes that are not UTF-8".to_owned())?;
    Ok(out.lines().map(|line| line.split(':').collect::<Vec<_>>()).filter(|fields| fields.len() == 7 && fields[3].parse() == Ok(gid)).map(|fields| fields[0].to_owned()).collect())
}

/// The canonical name and gid of one group by name or gid, `getent -- group <key>`; `None` when it exits 2.
pub(crate) fn group_entry(system: &impl System, key: &str) -> Result<Option<(String, u32)>, String> {
    getent(system, "group", key)?.map(|line| group(&line).ok_or_else(|| "an unreadable group entry".to_owned())).transpose()
}

/// The canonical name of the account that holds `uid`, `getent -- passwd <uid>`; `None` when it exits 2.
pub(crate) fn uid_owner(system: &impl System, uid: u32) -> Result<Option<String>, String> {
    getent(system, "passwd", &uid.to_string())?.map(|line| passwd(&line).map(|entry| entry.0).ok_or_else(|| "an unreadable passwd entry".to_owned())).transpose()
}

/// The argv that looks up one key: `--` comes first, so `getent` reads `database` and `key` as operands also under
/// `POSIXLY_CORRECT`, which ends option parsing at the first operand.
pub(crate) fn getent_argv(database: &str, key: &str) -> Vec<String> {
    strings(&[GETENT, "--", database, key])
}

/// The one line `getent -- <database> <key>` answers, or `None` when it exits 2. Output that is not UTF-8 fails rather than
/// change a byte.
fn getent(system: &impl System, database: &str, key: &str) -> Result<Option<String>, String> {
    let (code, out) = system.status(10, &getent_argv(database, key))?;
    match code {
        Some(0) => String::from_utf8(out).map(Some).map_err(|_| format!("getent {database} answered bytes that are not UTF-8")),
        Some(MISSING) => Ok(None),
        Some(code) => Err(format!("getent {database} exited {code}")),
        None => Err(format!("getent {database} was killed")),
    }
}

/// The canonical name, uid, gid, home and shell of a passwd line: `name:password:uid:gid:gecos:home:shell`. The name is the
/// one NSS answers; a source may resolve the asked name to another, canonical one.
pub(crate) fn passwd(out: &str) -> Option<(String, u32, u32, String, String)> {
    let fields = only_line(out)?.split(':').collect::<Vec<_>>();
    let [name, _, uid, gid, _, home, shell] = fields.as_slice() else { return None };
    (!name.is_empty()).then_some(())?;
    Some(((*name).to_owned(), uid.parse().ok()?, gid.parse().ok()?, (*home).to_owned(), (*shell).to_owned()))
}

/// The name and gid of a group line: `name:password:gid:members`.
fn group(out: &str) -> Option<(String, u32)> {
    let fields = only_line(out)?.split(':').collect::<Vec<_>>();
    let [name, _, id, _] = fields.as_slice() else { return None };
    (!name.is_empty()).then_some(())?;
    Some(((*name).to_owned(), id.parse().ok()?))
}

/// The output's single line, without its line break.
fn only_line(out: &str) -> Option<&str> {
    let line = out.strip_suffix('\n').unwrap_or(out);
    (!line.is_empty() && !line.contains('\n')).then_some(line)
}

/// Resolve a local account with the host's libc, without exposing passwd data to a child.
pub(crate) fn native_passwd(name: &str) -> std::io::Result<Option<Passwd>> {
    use std::{ffi::{CStr, CString}, io, mem::MaybeUninit, ptr};

    let name = CString::new(name)?;
    let mut buffer = vec![0_u8; 16_384];
    let mut result = ptr::null_mut();
    let mut entry = MaybeUninit::<libc::passwd>::uninit();
    // SAFETY: libc owns no output storage. Its pointers refer to buffer until we copy them below.
    let code = unsafe {
        libc::getpwnam_r(name.as_ptr(), entry.as_mut_ptr(), buffer.as_mut_ptr().cast(), buffer.len(), &raw mut result)
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    if result.is_null() {
        return Ok(None);
    }
    // SAFETY: A non-null result on success has initialized the record and its C strings.
    let entry = unsafe { entry.assume_init() };
    let string = |value| {
        // SAFETY: These passwd fields are NUL-terminated per getpwnam_r.
        unsafe { CStr::from_ptr(value) }.to_str().map(str::to_owned).map_err(io::Error::other)
    };
    Ok(Some(Passwd { user: string(entry.pw_name)?, uid: entry.pw_uid, gid: entry.pw_gid,
        home: string(entry.pw_dir)?, shell: string(entry.pw_shell)? }))
}

pub(crate) fn native_gid(name: &str) -> std::io::Result<Option<u32>> {
    use std::{ffi::CString, io, mem::MaybeUninit, ptr};

    let name = CString::new(name)?;
    let mut buffer = vec![0_u8; 16_384];
    let mut result = ptr::null_mut();
    let mut entry = MaybeUninit::<libc::group>::uninit();
    // SAFETY: libc writes the record and uses buffer for its variable-length fields.
    let code = unsafe {
        libc::getgrnam_r(name.as_ptr(), entry.as_mut_ptr(), buffer.as_mut_ptr().cast(), buffer.len(), &raw mut result)
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    // SAFETY: A non-null result on success has initialized the record.
    Ok((!result.is_null()).then(|| unsafe { entry.assume_init() }.gr_gid))
}
