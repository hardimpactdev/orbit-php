//! The git family (ADR 0271 N3): primitives on one Git repository or work tree on this host.
//!
//! - [`fetch`] (`git.fetch`): one ref fetched into one repository, from an https URL or from a bundle file.
//! - [`checkout`] (`git.checkout`): the branch of one work tree, checked out, renamed, reset or cleaned, or one detached revision or linked work tree.
//! - [`ref_ensure`] (`git.ref.ensure`): one ref, set only from an expected old value, or absent.
//! - [`worktree_read`] (`git.worktree.read`): the state of one work tree, read only.
//! - [`bundle_ensure`] (`git.bundle.ensure`): one bundle file of one ref, written from a repository on the Node.
//! - [`history_read`] (`git.history.read`): answers about one repository's commit graph, read only.
//! - [`config_ensure`] (`git.config.ensure`): one key of the `at` user's global Git configuration inside an instance, present or absent, or one key's values removed from a file.
//! - [`export_scan`] (`git.export.scan`): whether one repository's outgoing objects hold a named source value or a private key, read only.
//!
//! An order may name `at`: one Incus instance on this host and a non-root user in it. Git then runs inside that instance,
//! as that user, through `incus exec` with the same Git argument list; `/usr/bin/git` is the guest's own binary there.
//!
//! Every path, ref, URL and credential reference comes from the order; none is an Orbit name. Git runs as
//! `/usr/bin/git` with an argument list fixed here, never through a shell, in a cleared environment, and with `--` or
//! `--end-of-options` before each operand where Git takes it. Every operand is checked first, so none can read as an option.
//! A repository whose own configuration could redirect a transport or run a program is refused before anything runs, unless
//! a fixed setting of the same key overrides that configuration on every call.

mod blob;
mod bundle;
mod checkout;
mod config;
mod cleanup;
pub use cleanup::cleanup_entry;
mod export;
mod fetch;
mod history;
mod push;
mod read;
mod merge;
pub use merge::{tree_export, worktree_commit, worktree_merge, Committed, MergeFacts, Merged};
mod snapshot;
pub use snapshot::{worktree_snapshot, Snapshot};
mod ref_move;
mod reference;
#[cfg(test)]
mod tests;

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;

pub use blob::blob_read;
pub use bundle::bundle_ensure;
pub use checkout::checkout;
pub use config::{config_ensure, config_read, IdentityPresent};
pub use export::{bind_export, export_scan};
mod tree;

pub use fetch::{fetch, fetch_with_private};
pub use history::{history_read, history_shape_refused};
pub use push::ref_push;
pub use read::worktree_read;
pub use ref_move::guarded_branch_rename;
pub use reference::ref_ensure;
pub use tree::tree_read;

const GIT: &str = "/usr/bin/git";
const HEAD_PROGRAM: &str = "/usr/bin/head";
const TIMEOUT: &str = "/usr/bin/timeout";
const INCUS: &str = "/usr/bin/incus";
const RUNUSER: &str = "/usr/sbin/runuser";
const ENV: &str = "/usr/bin/env";
const FIND: &str = "/usr/bin/find";
const GETENT: &str = "/usr/bin/getent";
const REALPATH: &str = "/usr/bin/realpath";
const CAT: &str = "/usr/bin/cat";
/// `timeout`'s signal under a budget, so a Git that ignores TERM still ends at the deadline.
const KILL: &str = "--signal=KILL";
/// A local call's bound; a remote call has its own.
const LOCAL_SECONDS: u32 = 60;
/// What a capped read says when standard output passes its limit. Callers map it to their own code.
pub(crate) const OUTPUT_LIMIT: &str = "output exceeds the scan limit";
const REMOTE_SECONDS: u32 = 120;

/// A typed failure: the code goes to the Gateway, the detail only to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The stable failure code.
    pub code: &'static str,
    /// Set when a guest path probe found that the path does not resolve, which [`NodeSystem::exists`] answers as `false`.
    pub(crate) unresolved: bool,
    /// What went wrong, for the log only. It never holds a credential: URL user information is masked.
    pub detail: String,
}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            unresolved: false,
            detail: redact(&detail.into(), &[]),
        }
    }

    /// A temporary helper bind could not be changed under its verified guest identity.
    pub fn from_guest_bind() -> Self {
        Self::new("git.checkout_refused", "could not change the guarded rename helper device")
    }

    fn unresolved(mut self) -> Self {
        self.unresolved = true;
        self
    }

    /// The same failure with every given secret masked in its detail.
    pub(crate) fn without(mut self, secrets: &[&str]) -> Self {
        self.detail = redact(&self.detail, secrets);
        self
    }
}

/// Masks each secret and the user information of every URL in a text.
pub(crate) fn redact(text: &str, secrets: &[&str]) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret, "***");
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find("://") {
        out.push_str(&rest[..at + 3]);
        rest = &rest[at + 3..];
        let end = rest
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(rest.len());
        if let Some(user) = rest[..end].rfind('@') {
            out.push_str("***");
            rest = &rest[user..];
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn invalid(detail: impl Into<String>) -> Failure {
    Failure::new("git.input_invalid", detail)
}

/// A non-root identity for a Git command on the Node.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostUser {
    uid: u32,
    gid: u32,
}

impl HostUser {
    pub(crate) fn apply(&self, system: &NodeSystem, at: Option<&At>) -> Result<NodeSystem, Failure> {
        if at.is_some() || self.uid == 0 || self.gid == 0 {
            return Err(invalid("user names one non-root account on the Node and takes no at"));
        }
        Ok(system.as_user(self.uid, self.gid))
    }
}

/// The host this family runs on: Git itself and the executor's blob cache.
#[derive(Debug, Clone)]
pub struct NodeSystem {
    blobs: PathBuf,
    /// The instance Git runs in, when the order names `at`.
    guest: Option<Guest>,
    guest_bind: Option<GuestBind>,
    /// The order's budget: every call is stopped at it, with its whole process group (`git.read_timeout`).
    deadline: Option<Instant>,
    /// Settings an order adds to every call it makes, such as `core.excludesFile=<path>`; empty unless an option asks.
    settings: Vec<String>,
    /// The `at` user's home directory, as the guest's own user database names it, when an action works on that user's
    /// global Git configuration: Git then runs with this `HOME` and reads its global file, never `/dev/null`.
    home: Option<String>,
    /// The account Git and a file read run as, when the order names one. Empty means the executor's own account.
    pub(crate) identity: Option<(u32, u32)>,
    /// The most standard-output bytes one call keeps. Past this the call is killed and answers [`OUTPUT_LIMIT`].
    stdout_limit: Option<usize>,
    /// The most standard-error bytes one call keeps. Past this the call is killed and answers [`OUTPUT_LIMIT`].
    stderr_limit: Option<usize>,
    /// The index file Git uses instead of the repository's own (`GIT_INDEX_FILE`), for a snapshot that must not touch it.
    index_file: Option<String>,
    /// The admitted directory. Git and a file read open beneath it, never by a path that can be swapped for another.
    root: Option<PathBuf>,
    /// That directory, opened once. Repository, source, discovery and body reads use this handle.
    opened: Option<Arc<OwnedFd>>,
    #[cfg(test)]
    pub(crate) script: Option<tests::Script>,
    /// A test's clock: once the read reaches the named phase, every later reading of the clock is an hour ahead.
    #[cfg(test)]
    pub(crate) expire_at: Option<(&'static str, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    /// A test's log of `(relative_path, identity)` passed to [`Self::read_beneath`].
    #[cfg(test)]
    pub(crate) read_identities: Option<Arc<std::sync::Mutex<Vec<ReadRecord>>>>,
    /// When set, [`Self::reading`] fails at this phase and leaves the clock alone, so a missing check there can still answer.
    #[cfg(test)]
    pub(crate) fail_at: Option<&'static str>,
}

/// One [`NodeSystem::read_beneath`] call recorded in a test: the relative path and the account it ran as.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadRecord {
    pub(crate) relative: PathBuf,
    pub(crate) identity: Option<(u32, u32)>,
}

/// A host checkout account, pinned by its current passwd entry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostAccount {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
}

/// `at` in an order: one Incus instance on this host and a non-root user in it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct At {
    instance: AtInstance,
    user: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AtInstance {
    project: String,
    name: String,
}

/// A checked `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Guest {
    project: String,
    name: String,
    user: String,
}

/// An Incus project name as Incus 7.0.2 admits it (`IsAPIName` and `projectValidateName`): at most 64 bytes that start
/// and end with an ASCII letter or digit, with no Unicode white space (so no U+00A0 or U+2003), no `_`, and none of
/// `$ ? & + * /`, quote or backquote. Any other byte passes as Incus lets it, `:`, U+0001 and DEL included. NUL alone is refused for
/// another reason: an argument list cannot carry it.
fn project_name(value: &str) -> bool {
    let edge = |byte: Option<u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric());
    value.len() <= 64
        && edge(value.bytes().next())
        && edge(value.bytes().last())
        && !value.contains('\0')
        && !value.chars().any(char::is_whitespace)
        && !value.contains(['_', '$', '?', '&', '+', '"', '\'', '`', '*', '/'])
}

/// An Incus instance name as Incus admits it (`IsHostname`): 1 to 63 ASCII letters, digits and `-`, neither starting nor
/// ending with `-`, and not a number.
fn instance_name(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value.parse::<u64>().is_err()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// A user name `[a-z_][a-z0-9_-]{0,31}`, never `root`.
fn user_name(value: &str) -> bool {
    value != "root"
        && value.len() <= 32
        && value
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

/// A field that may be left out but, when given, holds a value: an explicit `null` refuses, so `"at": null` never selects
/// the Node and `"budget_ms": null` never means no bound.
pub(crate) fn given<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// `find`'s reason for a path that is not there.
const MISSING: &str = "No such file or directory";
/// `find`'s reasons for a path that does not resolve: below a regular file, or through a link loop.
const UNRESOLVED: [&str; 2] = ["Not a directory", "Too many levels of symbolic links"];

/// The reason `find` gave for the one path it was asked about, read without parsing the path: `find` escapes a path's
/// apostrophes, backslashes and non-ASCII bytes, but always puts the reason after it. So standard error must be exactly
/// one line that ends with `: <reason>` for a known reason; text inside the path can never stand at the line's end in its
/// place, and a path holding a newline makes more than one line. Any other message, or none, answers `None`.
fn find_reason(stderr: &str) -> Option<&'static str> {
    let line = stderr.strip_suffix('\n')?;
    if line.contains('\n') {
        return None;
    }
    std::iter::once(MISSING).chain(UNRESOLVED).find(|reason| {
        line.strip_suffix(reason)
            .is_some_and(|rest| rest.ends_with(": "))
    })
}

/// A path as a `find -path` pattern that matches only itself.
fn glob_escaped(path: &str) -> String {
    path.chars().fold(String::new(), |mut out, c| {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

/// A query value with every byte but an unreserved one percent-encoded, so a project name such as `a#b` stays one value.
fn query_value(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
        }
        out
    })
}

/// A budget in milliseconds, 1 to 10,000.
pub(crate) fn budget(value: u64) -> Result<u64, Failure> {
    if (1..=10_000).contains(&value) {
        Ok(value)
    } else {
        Err(invalid("budget_ms is not 1 to 10000"))
    }
}

impl At {
    pub(crate) fn checked(&self) -> Result<Guest, Failure> {
        if !project_name(&self.instance.project) || !instance_name(&self.instance.name) {
            return Err(invalid("at names no valid Incus project and instance"));
        }
        if !user_name(&self.user) {
            return Err(invalid("at names no valid non-root user"));
        }
        Ok(Guest {
            project: self.instance.project.clone(),
            name: self.instance.name.clone(),
            user: self.user.clone(),
        })
    }
}

/// Settings every call takes: no hook, no filesystem monitor, no program Git could start for a credential, diff, pager or
/// SSH, no untracked cache to write, and no remote protocol unless a fetch allows one.
const FIXED: [&str; 12] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.untrackedCache=false",
    "core.pager=cat",
    "core.sshCommand=/bin/false",
    "core.askPass=/bin/false",
    "diff.external=",
    "credential.helper=",
    "protocol.allow=never",
    "http.followRedirects=false",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
];

/// A folder inside an instance as [`NodeSystem::children`] read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Children {
    /// Nothing is at the folder's path.
    Missing,
    /// A folder, and the asked names it holds, each a name of one entry in it, whatever that entry is.
    Folder(Vec<Vec<u8>>),
}

/// What a path holds, without following a final link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    Missing,
    Folder,
    /// A plain file.
    File,
    /// A link, FIFO, socket or device.
    Other,
}

/// Bytes of one plain file, or the fact that the path is missing, a link, or not a file.
#[derive(Debug)]
pub(crate) enum PlainRead {
    Bytes(Vec<u8>),
    Unreadable,
}

impl Entry {
    fn of(kind: std::fs::FileType) -> Self {
        if kind.is_dir() {
            Self::Folder
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }
}

/// Bytes read beneath an admitted directory, or why the path was not a plain file.
#[derive(Debug)]
pub(crate) enum Beneath {
    /// The file's bytes, at most the asked limit.
    Bytes(Vec<u8>),
    /// Nothing is at the path.
    Missing,
    /// A link, a directory, or anything but a plain file.
    NotPlain,
}

/// What one Git call answered.
#[derive(Debug)]
pub(crate) struct Ran {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

/// Conditionally update the temporary read-only device for a verified guest.
pub type GuestBind = fn(&serde_json::Value, &serde_json::Value) -> Result<u32, Failure>;

impl NodeSystem {
    /// A system that reads blobs from this cache folder.
    #[must_use]
    pub fn new(blobs: impl Into<PathBuf>) -> Self {
        Self {
            blobs: blobs.into(),
            guest: None,
            guest_bind: None,
            deadline: None,
            settings: Vec::new(),
            home: None,
            identity: None,
            stdout_limit: None,
            stderr_limit: None,
            index_file: None,
            root: None,
            opened: None,
            #[cfg(test)]
            script: None,
            #[cfg(test)]
            expire_at: None,
            #[cfg(test)]
            read_identities: None,
            #[cfg(test)]
            fail_at: None,
        }
    }

    /// The same system with Git reading and writing `file` as its index instead of the repository's own.
    pub(crate) fn with_index(&self, file: &str) -> Self {
        let mut system = self.clone();
        system.index_file = Some(file.to_owned());
        system
    }

    /// Runs one fixed program, not Git, inside the order's instance as its user, with `PATH` alone in the environment.
    pub(crate) fn guest_program(&self, at: &Path, argv: &[&str]) -> Result<Ran, Failure> {
        let guest = self.guest.as_ref().ok_or_else(|| invalid("the program runs only inside an instance"))?;
        let mut tail = vec!["PATH=/usr/bin:/bin".to_owned(), TIMEOUT.to_owned(), LOCAL_SECONDS.to_string()];
        tail.extend(argv.iter().map(|arg| (*arg).to_owned()));
        self.in_instance(guest, at, tail)
    }

    /// Permit the fixed guarded-rename helper to mount its verified executable.
    #[must_use]
    pub fn with_guest_bind(mut self, bind: GuestBind) -> Self {
        self.guest_bind = Some(bind);
        self
    }

    /// The same system, stopped at `deadline`: every Git call, and any check that reads [`Self::within_budget`].
    #[must_use]
    pub fn until(&self, deadline: Instant) -> Self {
        let mut system = self.clone();
        system.deadline = Some(deadline);
        system
    }

    /// The same system, running Git and a file read as `uid` and `gid` rather than as the executor.
    pub(crate) fn as_user(&self, uid: u32, gid: u32) -> Self {
        let mut system = self.clone();
        system.identity = Some((uid, gid));
        system
    }

    /// The same system, opening Git and file reads beneath `root`.
    #[must_use]
    pub(crate) fn beneath(&self, root: impl Into<PathBuf>) -> Self {
        let mut system = self.clone();
        system.root = Some(root.into());
        system
    }

    /// The same system, keeping `directory` open for every later read beneath [`Self::root`].
    #[must_use]
    pub(crate) fn hold(&self, directory: OwnedFd) -> Self {
        let mut system = self.clone();
        system.opened = Some(Arc::new(directory));
        system
    }

    /// The admitted directory opened once. A system that already holds it keeps that handle.
    ///
    /// # Errors
    ///
    /// `git.run_failed` when the directory cannot be opened, or `git.input_invalid` when the path is not a normal directory.
    pub(crate) fn pin_directory(&self, root: &Path) -> Result<Self, Failure> {
        if self.opened.is_some() {
            return Ok(self.clone());
        }
        let mut system = self.clone();
        system.opened = Some(Arc::new(open_directory(root)?));
        Ok(system)
    }

    /// The admitted directory, when the scan was bound to one.
    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// The same system, keeping at most `limit` bytes of one call's standard error.
    pub(crate) fn limit_stderr(&self, limit: usize) -> Self {
        let mut system = self.clone();
        system.stderr_limit = Some(limit);
        system
    }

    /// The same system, keeping at most `limit` bytes of one call's standard output.
    pub(crate) fn capped(&self, limit: usize) -> Self {
        let mut system = self.clone();
        system.stdout_limit = Some(limit);
        system
    }

    /// Reads at most `limit` bytes of `relative` beneath `root`, as [`Self::as_user`] when the order named an account.
    ///
    /// The directory is opened first. The file is opened from that handle after any account drop, and `head` reads that
    /// same handle, so a later change to the path cannot point the read somewhere else.
    ///
    /// # Errors
    ///
    /// `git.read_timeout` when the order's budget is spent, `git.read_failed` when the open or the read fails for another reason.
    pub(crate) fn read_beneath(
        &self,
        root: &Path,
        relative: &Path,
        limit: usize,
    ) -> Result<Beneath, Failure> {
        use std::os::unix::process::CommandExt as _;
        self.within_budget()?;
        #[cfg(test)]
        if let Some(log) = &self.read_identities {
            log.lock().expect("read log").push(ReadRecord {
                relative: relative.to_path_buf(),
                identity: self.identity,
            });
        }
        let parts = path_cstrings(relative)?;
        if parts.is_empty() {
            return Ok(Beneath::NotPlain);
        }
        let directory = match &self.opened {
            Some(opened) => opened
                .try_clone()
                .map_err(|_| Failure::new("git.read_failed", "the file could not be read"))?,
            None => open_directory(root)?,
        };
        inheritable(&directory)?;
        let root_fd = directory.as_raw_fd();
        let target = if root_fd == 42 { 43 } else { 42 };
        let uid_gid = self.identity;
        let count = limit.to_string();
        let handle = format!("/proc/self/fd/{target}");
        let bound = self.bound(LOCAL_SECONDS)?;
        let mut command = Command::new(TIMEOUT);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .arg(KILL)
            .arg(&bound)
            .arg(HEAD_PROGRAM)
            .args(["-c", &count, "--", &handle])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // SAFETY: `pre_exec` runs in the child after `fork` and before `exec`. When an account is set it drops to it,
        // then opens `relative` from the inherited directory and leaves that file on `target` for `head`.
        unsafe {
            command.pre_exec(move || open_for_head(uid_gid, root_fd, &parts, target));
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return opened_error(&error),
        };
        let exceeded = Arc::new(AtomicBool::new(false));
        let stdout = drain(child.stdout.take(), Some(limit), Arc::clone(&exceeded));
        let status = child
            .wait()
            .map_err(|_| Failure::new("git.read_failed", "the file could not be read"))?;
        if exceeded.load(Ordering::Relaxed) {
            return Err(Failure::new("git.read_failed", OUTPUT_LIMIT));
        }
        // The read itself can outlast the order. A spent budget answers here, before the bytes are a verdict.
        self.within_budget()?;
        if !status.success() {
            return Err(Failure::new(
                "git.read_failed",
                "the file could not be read",
            ));
        }
        Ok(Beneath::Bytes(stdout.join().unwrap_or_default()))
    }

    /// The same system with `core.excludesFile` set to an order's absolute path on every call, or unchanged without one.
    pub(crate) fn excluding(&self, excludes_file: Option<&Path>) -> Self {
        let mut system = self.clone();
        if let Some(file) = excludes_file {
            system
                .settings
                .push(format!("core.excludesFile={}", file.display()));
        }
        system
    }

    /// Inside an instance, the order's user's home directory as the guest's own `getent passwd` answers it: an absolute
    /// normal path, or `git.config_failed`. Nothing comes from the order but the user's name.
    pub(crate) fn home(&self) -> Result<PathBuf, Failure> {
        const CODE: &str = "git.config_failed";
        let Some(guest) = &self.guest else {
            return Err(invalid("a home directory is read only inside an instance"));
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                &bound,
                GETENT,
                "passwd",
                "--",
                &guest.user,
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(
                CODE,
                format!("getent passwd: {}", ran.stderr.trim()),
            ));
        }
        let line = String::from_utf8(ran.stdout)
            .map_err(|_| Failure::new(CODE, "getent answered no UTF-8"))?;
        let fields: Vec<&str> = line.trim_end_matches('\n').split(':').collect();
        match fields.as_slice() {
            [name, _, _, _, _, home, _] if *name == guest.user => path(home, "the user's home")
                .map_err(|_| Failure::new(CODE, "the user's home is not an absolute normal path")),
            _ => Err(Failure::new(
                CODE,
                "getent answered no single passwd entry for the user",
            )),
        }
    }

    /// The same system with Git's global configuration as the user at `home` has it: `HOME` is `home`, and
    /// `GIT_CONFIG_GLOBAL` is unset, so Git finds `$HOME/.gitconfig` and `$HOME/.config/git/config` itself.
    pub(crate) fn with_home(&self, home: &Path) -> Self {
        let mut system = self.clone();
        system.home = Some(home.display().to_string());
        system
    }

    /// Whether Git runs inside an instance.
    pub(crate) fn in_guest(&self) -> bool {
        self.guest.is_some()
    }

    /// The system an order's calls take: on the Node, or inside the instance `at` names once it is checked to run, and
    /// bounded by the order's budget from now. Every operand of `at` is checked before anything runs.
    pub(crate) fn targeted(
        &self,
        at: Option<&At>,
        budget_ms: Option<u64>,
    ) -> Result<Self, Failure> {
        self.targeted_since(at, budget_ms, Instant::now())
    }

    pub(crate) fn checkout_account(
        &self,
        account: Option<&HostAccount>,
        at: Option<&At>,
    ) -> Result<Self, Failure> {
        let Some(account) = account else { return Ok(self.clone()) };
        let valid = !account.name.is_empty() && account.name.len() <= 32
            && !account.name.starts_with('-')
            && account.name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if at.is_some() || !valid || [0, u32::MAX].contains(&account.uid) || [0, u32::MAX].contains(&account.gid) {
            return Err(invalid("checkout account"));
        }
        path(&account.home, "checkout account home")?;
        let argv = [TIMEOUT, "5", GETENT, "passwd", "--", account.name.as_str()]
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        let held = self.capped(4096).limit_stderr(1024).exec(&argv, &[], &[])?;
        let passwd = std::str::from_utf8(&held.stdout).ok().filter(|_| held.code == Some(0));
        let fields = passwd.map(|line| line.trim_end_matches('\n').split(':').collect::<Vec<_>>());
        let Some(fields) = fields.filter(|fields| fields.len() == 7) else {
            return Err(Failure::new("git.account_changed", "the pinned host checkout account was not found"));
        };
        if fields[0] != account.name || fields[2].parse::<u32>().ok() != Some(account.uid)
            || fields[3].parse::<u32>().ok() != Some(account.gid) || fields[5] != account.home
        {
            return Err(Failure::new("git.account_changed", "the pinned host checkout account changed"));
        }
        Ok(self.as_user(account.uid, account.gid))
    }

    /// [`Self::targeted`], with the budget counted from `since`: the moment the order's work began.
    pub(crate) fn targeted_since(
        &self,
        at: Option<&At>,
        budget_ms: Option<u64>,
        since: Instant,
    ) -> Result<Self, Failure> {
        let guest = at.map(At::checked).transpose()?;
        let budget_ms = budget_ms.map(budget).transpose()?;
        let mut system = self.clone();
        if let Some(ms) = budget_ms {
            system.deadline = Some(since + Duration::from_millis(ms));
        }
        if let Some(guest) = &guest {
            let url = format!(
                "/1.0/instances/{}/state?project={}",
                guest.name,
                query_value(&guest.project)
            );
            let argv = vec![INCUS.to_owned(), "query".to_owned(), url];
            let ran = system.exec(&argv, &[], &[])?;
            if ran.code != Some(0) {
                return Err(Failure::new(
                    "git.instance_unreachable",
                    format!("incus query: {}", ran.stderr.trim()),
                ));
            }
            let state: serde_json::Value = serde_json::from_slice(&ran.stdout)
                .map_err(|_| Failure::new("git.instance_unreachable", "incus answered no state"))?;
            if state.get("status").and_then(serde_json::Value::as_str) != Some("Running") {
                return Err(Failure::new(
                    "git.instance_unavailable",
                    format!("{} does not run", guest.name),
                ));
            }
        }
        system.guest = guest;
        Ok(system)
    }

    /// `git.read_timeout` once the order's budget is spent, so work done after the last call never answers late.
    pub(crate) fn within_budget(&self) -> Result<(), Failure> {
        if self.deadline.is_some_and(|deadline| self.now() >= deadline) {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        Ok(())
    }

    /// The clock the budget rules of `git.history.read` read.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "only a test's clock reads the system")
    )]
    pub(crate) fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some((_, expired)) = &self.expire_at {
            if expired.load(std::sync::atomic::Ordering::SeqCst) {
                return Instant::now() + Duration::from_secs(3600);
            }
        }
        Instant::now()
    }

    /// Marks that a read reached a phase; only a test's clock acts on it.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "a phase mark acts only on a test's clock"
        )
    )]
    pub(crate) fn mark(&self, phase: &'static str) {
        #[cfg(test)]
        if let Some((at, expired)) = &self.expire_at {
            if *at == phase {
                expired.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        #[cfg(not(test))]
        let _ = phase;
    }

    /// `mark` then the budget. A test's [`Self::fail_at`] fails this phase without moving the clock.
    ///
    /// # Errors
    ///
    /// `git.read_timeout` when the order's budget is spent, or when a test named this phase.
    pub(crate) fn reading(&self, phase: &'static str) -> Result<(), Failure> {
        self.mark(phase);
        #[cfg(test)]
        if self.fail_at == Some(phase) {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        self.within_budget()
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        std::fs::read(self.blobs.join(sha256)).map_err(|error| error.to_string())
    }

    /// The admitted directory and the repository, opened from the handle kept at bind. `None` when this system has no
    /// admitted directory. The paths are the handle's live names, so a renamed ancestor stays the directory that was opened.
    fn admit(&self, at: &Path) -> Result<Option<(PathBuf, PathBuf, OwnedFd)>, Failure> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        if let Some(opened) = &self.opened {
            let relative = at
                .strip_prefix(root)
                .map_err(|_| invalid("repository is outside the admitted directory"))?;
            let repo = open_directory_at(opened, relative)?;
            inheritable(&repo)?;
            return Ok(Some((live_path(opened)?, live_path(&repo)?, repo)));
        }
        let root = std::fs::canonicalize(root)
            .map_err(|_| Failure::new("git.run_failed", "the admitted directory is not there"))?;
        let at = std::fs::canonicalize(at)
            .map_err(|_| Failure::new("git.run_failed", "the repository is not there"))?;
        if at != root && !at.starts_with(&root) {
            return Err(invalid("repository is outside the admitted directory"));
        }
        let opened = open_directory(&at)?;
        inheritable(&opened)?;
        Ok(Some((root, at, opened)))
    }

    /// Runs Git on one folder with the fixed settings, a cleared environment and a time limit. `secret` holds environment
    /// entries that carry a credential, never in the argument list that other users can read. Answers the exit
    /// code (`None` for a signal), standard output as bytes and standard error.
    pub(crate) fn run(
        &self,
        seconds: u32,
        at: &Path,
        settings: &[String],
        secret: &[(String, String)],
        args: &[&str],
    ) -> Result<Ran, Failure> {
        // When the scan named an admitted directory, Git runs in the directory handle opened beneath it. The handle stays
        // open across the spawn, so `-C` names that handle and not a path that could be replaced.
        let admitted = if self.guest.is_none() {
            self.admit(at)?
        } else {
            None
        };
        let (directory, cwd, ceiling) = match admitted.as_ref() {
            Some((root, canonical, opened)) => (
                canonical.display().to_string(),
                format!("/proc/self/fd/{}", opened.as_raw_fd()),
                root.display().to_string(),
            ),
            // Discovery stops at the named folder, so a path that is no repository never resolves to one above it.
            None => (
                at.display().to_string(),
                at.display().to_string(),
                at.parent().unwrap_or(at).display().to_string(),
            ),
        };
        let bound = self.bound(seconds)?;
        let mut git: Vec<String> = vec![TIMEOUT.to_owned()];
        // Under a budget `timeout` kills, so a Git that ignores TERM still ends at the deadline.
        if self.deadline.is_some() {
            git.push(KILL.to_owned());
        }
        git.extend([bound, GIT.to_owned(), "--no-optional-locks".to_owned()]);
        // Inside an instance, or as an account the order names, that account need not own the repository, and no system
        // or global configuration is read: the one folder the call runs in, the order's own path, is trusted on the
        // command line, never `*`.
        let trusted = (self.guest.is_some() || self.identity.is_some())
            .then(|| format!("safe.directory={directory}"));
        // Every call has `protocol.allow=never`; only a fetch adds the one transport its order names, so no other call, such
        // as a checkout that would fetch a promisor's missing objects, reaches any transport.
        for setting in FIXED
            .iter()
            .map(|setting| (*setting).to_owned())
            .chain(trusted)
            .chain(self.settings.iter().cloned())
            .chain(settings.iter().cloned())
        {
            git.push("-c".to_owned());
            git.push(setting);
        }
        git.push("-C".to_owned());
        git.push(cwd);
        git.extend(args.iter().map(|arg| (*arg).to_owned()));
        // Without a home every call reads no global configuration; with one, Git reads that user's global file.
        let env: Vec<(&str, &str)> = [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", self.home.as_deref().unwrap_or("/nonexistent")),
            ("LC_ALL", "C"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]
        .into_iter()
        .chain(
            self.home
                .is_none()
                .then_some(("GIT_CONFIG_GLOBAL", "/dev/null")),
        )
        .chain([
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_ASKPASS", "/bin/false"),
            ("GIT_CEILING_DIRECTORIES", ceiling.as_str()),
        ])
        .chain(self.index_file.as_deref().map(|file| ("GIT_INDEX_FILE", file)))
        .collect();
        let Some(guest) = &self.guest else {
            // A credentialed fetch replaces `GIT_ASKPASS` and adds the answers it reads; nothing else enters the environment.
            let mut env: Vec<(String, String)> = env
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect();
            env.extend(secret.iter().cloned());
            return self.expired(self.exec(&git, &env, &[])?);
        };
        // Inside the instance the environment is the fixed `env -i` list; a secret never goes there, as an argument list
        // is readable by every user of the Node.
        if !secret.is_empty() {
            return Err(invalid("a credential cannot go into an instance"));
        }
        let mut tail: Vec<String> = env
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        tail.extend(git);
        let ran = self.in_instance(guest, at, tail)?;
        self.expired(ran)
    }

    /// `timeout`'s bound for one call: the call's own seconds, or what is left of the order's budget to the millisecond, so
    /// the bound stops the work where it runs, inside an instance too. A spent budget is `git.read_timeout`.
    fn bound(&self, seconds: u32) -> Result<String, Failure> {
        let Some(deadline) = self.deadline else {
            return Ok(seconds.to_string());
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        let left = left.min(Duration::from_secs(u64::from(seconds)));
        Ok(format!(
            "{}.{:03}",
            left.as_secs(),
            left.subsec_millis().max(u32::from(left.as_secs() == 0))
        ))
    }

    /// Under a budget a call answers `git.read_timeout` only once the deadline has passed, measured on the Node. A call that
    /// `timeout` or anything else killed before then (124, or 137 for `KILL`) is no timeout: it fails `git.read_failed`.
    fn expired(&self, ran: Ran) -> Result<Ran, Failure> {
        let Some(deadline) = self.deadline else {
            return Ok(ran);
        };
        if Instant::now() >= deadline {
            return Err(Failure::new(
                "git.read_timeout",
                "stopped at the order's budget",
            ));
        }
        if matches!(ran.code, Some(124 | 137) | None) {
            return Err(Failure::new(
                "git.read_failed",
                format!("killed before the deadline: {}", ran.stderr.trim()),
            ));
        }
        Ok(ran)
    }

    /// Runs one fixed program inside the instance as its user, with only the environment `tail` starts with.
    fn in_instance(&self, guest: &Guest, cwd: &Path, tail: Vec<String>) -> Result<Ran, Failure> {
        let cwd = cwd.display().to_string();
        let mut argv: Vec<String> = [
            INCUS,
            "--project",
            &guest.project,
            "exec",
            "--disable-stdin",
            "--cwd",
            &cwd,
            &guest.name,
            "--",
            RUNUSER,
            "-u",
            &guest.user,
            "--",
            ENV,
            "-i",
        ]
        .iter()
        .map(|part| (*part).to_owned())
        .collect();
        argv.extend(tail);
        let ran = self.exec(&argv, &[], &[])?;
        // Incus, `runuser`, `env` and `timeout` speak before Git does; none of their failures is Git's answer.
        if matches!(ran.code, Some(125..=127 | 255))
            || ran.stderr.starts_with("Error: ")
            || ran.stderr.starts_with("runuser: ")
        {
            return Err(Failure::new(
                "git.instance_unreachable",
                format!("incus exec: {}", ran.stderr.trim()),
            ));
        }
        Ok(ran)
    }

    /// What is at a path, never following a final link, and whether the path resolves, following links, to anything.
    /// Inside an instance, the guest's `find` answers it as the order's user, under the order's bound. A failure that is no
    /// typed instance or budget failure fails with `code`.
    pub(crate) fn probe(&self, code: &'static str, path: &Path) -> Result<(Entry, bool), Failure> {
        let Some(guest) = &self.guest else {
            return match std::fs::symlink_metadata(path) {
                Ok(meta) => Ok((Entry::of(meta.file_type()), path.exists())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok((Entry::Missing, false))
                }
                Err(error) => Err(Failure::new(code, error.to_string())),
            };
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &path.display().to_string(),
                "-maxdepth",
                "0",
                "-printf",
                "%y%Y",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        match (ran.code, ran.stdout.as_slice()) {
            (Some(0), [own, followed]) => Ok((
                match own {
                    b'd' => Entry::Folder,
                    b'f' => Entry::File,
                    _ => Entry::Other,
                },
                !matches!(followed, b'N' | b'L'),
            )),
            (Some(1), _) => match find_reason(&ran.stderr) {
                Some(MISSING) => Ok((Entry::Missing, false)),
                // As `Path::exists` on the Node: a path below a file, or through a link loop, does not resolve; what is at
                // it fails as on the Node.
                Some(reason) if UNRESOLVED.contains(&reason) => {
                    Err(Failure::new(code, reason.to_owned()).unresolved())
                }
                _ => Err(Failure::new(code, format!("find: {}", ran.stderr.trim()))),
            },
            _ => Err(Failure::new(code, format!("find: {}", ran.stderr.trim()))),
        }
    }

    /// The canonical path of an existing path, every link resolved, as Git's `real_pathdup` makes it. Inside an instance,
    /// the guest's `realpath -e` answers it as the order's user, under the order's bound. Any failure fails with `code`.
    pub(crate) fn canonical(&self, code: &'static str, path: &Path) -> Result<PathBuf, Failure> {
        let Some(guest) = &self.guest else {
            return std::fs::canonicalize(path)
                .map_err(|error| Failure::new(code, error.to_string()));
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                REALPATH,
                "-e",
                "-z",
                "--",
                &path.display().to_string(),
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        match (ran.code, ran.stdout.split_last()) {
            (Some(0), Some((0, real))) => String::from_utf8(real.to_vec())
                .map(PathBuf::from)
                .map_err(|_| Failure::new(code, "realpath answered no UTF-8 path")),
            _ => Err(Failure::new(
                code,
                format!("realpath: {}", ran.stderr.trim()),
            )),
        }
    }

    /// The bytes of one plain file, never following a final link. A missing path, a link or anything but a plain file is
    /// [`PlainRead::Unreadable`]. Any other failure fails with `code`.
    pub(crate) fn read_file(&self, code: &'static str, path: &Path) -> Result<PlainRead, Failure> {
        if self.probe(code, path)?.0 != Entry::File {
            return Ok(PlainRead::Unreadable);
        }
        let Some(guest) = &self.guest else {
            return std::fs::read(path)
                .map(PlainRead::Bytes)
                .map_err(|error| Failure::new(code, error.to_string()));
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                CAT,
                "--",
                &path.display().to_string(),
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(code, format!("cat: {}", ran.stderr.trim())));
        }
        Ok(PlainRead::Bytes(ran.stdout))
    }

    /// Whether `path` is present beneath the opened admitted directory.
    ///
    /// `Ok(None)` when this system holds no handle. `Ok(Some(false))` is a confirmed absence. `Ok(Some(true))` means an
    /// entry is there.
    ///
    /// # Errors
    ///
    /// `git.read_failed` when the path cannot be stated. An access or I/O error is that failure, not absence.
    fn exists_opened(&self, path: &Path) -> Result<Option<bool>, Failure> {
        let (Some(root), Some(opened)) = (self.root.as_ref(), self.opened.as_ref()) else {
            return Ok(None);
        };
        let Ok(relative) = path.strip_prefix(root) else {
            return Ok(None);
        };
        file_state(opened, relative).map(|state| Some(state.is_some()))
    }

    /// The live path of `at` opened from the admitted directory. `Ok(None)` when this system holds no handle.
    ///
    /// # Errors
    ///
    /// `git.input_invalid` when `at` is outside the directory, or `git.run_failed` when it cannot be opened.
    fn admitted_path(&self, at: &Path) -> Result<Option<PathBuf>, Failure> {
        let (Some(root), Some(opened)) = (self.root.as_ref(), self.opened.as_ref()) else {
            return Ok(None);
        };
        let relative = at
            .strip_prefix(root)
            .map_err(|_| invalid("repository is outside the admitted directory"))?;
        let fd = open_directory_at(opened, relative)?;
        Ok(Some(live_path(&fd)?))
    }

    /// Whether `relative` is a plain file beneath the opened directory. `None` is a confirmed absence. `Some(false)` is a
    /// link, a directory, or anything else that is there.
    ///
    /// # Errors
    ///
    /// `git.read_failed` when the entry cannot be stated, or `git.input_invalid` when `relative` is not a normal path.
    pub(crate) fn plain_file(&self, relative: &Path) -> Result<Option<bool>, Failure> {
        let Some(opened) = &self.opened else {
            return Err(Failure::new(
                "git.read_failed",
                "the file could not be read",
            ));
        };
        file_state(opened, relative)
    }

    /// `relative` opened as a directory from the admitted handle.
    ///
    /// # Errors
    ///
    /// `git.read_failed` on `EACCES` or `EIO`. `git.run_failed` when the handle is missing, the directory is not there
    /// ([`DIRECTORY_MISSING`]), or the open fails for another reason. `git.input_invalid` for a path that is not normal.
    pub(crate) fn open_held(&self, relative: &Path) -> Result<OwnedFd, Failure> {
        let Some(opened) = &self.opened else {
            return Err(Failure::new(
                "git.run_failed",
                "the directory could not be opened",
            ));
        };
        open_directory_at(opened, relative)
    }

    /// Whether a path resolves, following links, to anything, as `Path::exists` answers it on the Node: a path below a regular
    /// file, a dangling link or a link loop does not. Beneath an opened admitted directory the handle answers, not the path.
    /// An access or I/O error from that handle fails the call. It is not reported as absence.
    pub(crate) fn exists(&self, code: &'static str, path: &Path) -> Result<bool, Failure> {
        if self.guest.is_none() {
            if let Some(found) = self.exists_opened(path)? {
                return Ok(found);
            }
            return Ok(path.exists());
        }
        match self.probe(code, path) {
            Ok((_, resolves)) => Ok(resolves),
            Err(failure) if failure.unresolved => Ok(false),
            Err(failure) => Err(failure),
        }
    }

    /// Inside an instance, a folder and which of `names` it holds, from one fixed `find` that reads only the folder itself:
    /// `Some(Children::Missing)` when nothing is at its path, `Some(Children::Folder(..))` when it is a folder (never a link)
    /// that `find` read in full. Any other answer is `None`, as is every answer on the Node: the caller then probes path by
    /// path with [`Self::probe`], which these answers equal.
    pub(crate) fn children(
        &self,
        folder: &Path,
        names: &[&str],
    ) -> Result<Option<Children>, Failure> {
        let Some(guest) = &self.guest else {
            return Ok(None);
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let top = folder.display().to_string();
        let own = glob_escaped(&top);
        let mut tail: Vec<String> = [
            "LC_ALL=C",
            TIMEOUT,
            KILL,
            &bound,
            FIND,
            &top,
            "-maxdepth",
            "1",
            "(",
            "-path",
            &own,
        ]
        .iter()
        .map(|part| (*part).to_owned())
        .collect();
        for name in names {
            tail.extend(["-o".to_owned(), "-name".to_owned(), (*name).to_owned()]);
        }
        tail.extend(
            [")", "-printf", "%d %y %f\\0"]
                .iter()
                .map(|part| (*part).to_owned()),
        );
        let ran = self.expired(self.in_instance(guest, Path::new("/"), tail)?)?;
        match ran.code {
            Some(0) => {
                let mut held = Vec::new();
                let mut folder_seen = false;
                for entry in entries(&ran.stdout) {
                    match entry {
                        [b'0', b' ', b'd', b' ', ..] => folder_seen = true,
                        [b'1', b' ', _, b' ', name @ ..] => held.push(name.to_vec()),
                        _ => return Ok(None),
                    }
                }
                Ok(folder_seen.then_some(Children::Folder(held)))
            }
            Some(1) if ran.stdout.is_empty() && find_reason(&ran.stderr) == Some(MISSING) => {
                Ok(Some(Children::Missing))
            }
            _ => Ok(None),
        }
    }

    /// Inside an instance, whether a Git folder holds a `sharedindex.*` file, read by the guest's `find` alone.
    pub(crate) fn shared_index(&self, code: &'static str, folder: &Path) -> Result<bool, Failure> {
        let Some(guest) = &self.guest else {
            return Err(Failure::new(
                code,
                "a shared index is read on the Node from the index file",
            ));
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &folder.display().to_string(),
                "-maxdepth",
                "1",
                "-name",
                "sharedindex.*",
                "-printf",
                "x",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(code, format!("find: {}", ran.stderr.trim())));
        }
        Ok(!ran.stdout.is_empty())
    }

    /// Inside an instance, every entry below a folder by its relative path and whether it is a folder, from one fixed
    /// `find` that never follows a link; at most `limit` entries. `None` on the Node, where the caller reads the disk.
    pub(crate) fn listing(
        &self,
        folder: &Path,
        limit: usize,
    ) -> Result<Option<std::collections::HashMap<Vec<u8>, bool>>, Failure> {
        let Some(guest) = &self.guest else {
            return Ok(None);
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let top = folder.display().to_string();
        // The folder's own `.git` is pruned, never read: `-path` takes a pattern, so the folder's own `*`, `?`, `[` and `\`
        // are escaped to match only themselves.
        let own = format!("{}/.git", glob_escaped(&top));
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &top,
                "-mindepth",
                "1",
                "-path",
                &own,
                "-prune",
                "-o",
                "-printf",
                "%y %P\\0",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(
                "git.run_failed",
                format!("find: {}", ran.stderr.trim()),
            ));
        }
        let mut held = std::collections::HashMap::new();
        for entry in entries(&ran.stdout) {
            if held.len() >= limit {
                return Err(Failure::new(
                    "git.nested_repository",
                    "the work tree is too large to prove it holds no other repository",
                ));
            }
            if let Some(path) = entry.get(2..) {
                held.insert(path.to_vec(), entry.first() == Some(&b'd'));
            }
        }
        Ok(Some(held))
    }

    /// Names of the entries in `folder`, in directory order, without `.` or `..`. A missing path is empty. Anything that is
    /// not a folder fails with `code`. Inside an instance the guest's `find` answers, so the names are the guest's.
    pub(crate) fn names(&self, code: &'static str, folder: &Path) -> Result<Vec<Vec<u8>>, Failure> {
        match self.probe(code, folder)? {
            (Entry::Missing, _) => return Ok(Vec::new()),
            (Entry::Folder, _) => {}
            _ => {
                return Err(Failure::new(
                    code,
                    format!("{} is not a folder", folder.display()),
                ));
            }
        }
        let Some(guest) = &self.guest else {
            let mut names = Vec::new();
            for entry in
                std::fs::read_dir(folder).map_err(|error| Failure::new(code, error.to_string()))?
            {
                let entry = entry.map_err(|error| Failure::new(code, error.to_string()))?;
                names.push(entry.file_name().as_encoded_bytes().to_vec());
            }
            return Ok(names);
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let top = folder.display().to_string();
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &top,
                "-mindepth",
                "1",
                "-maxdepth",
                "1",
                "-printf",
                "%f\\0",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(code, format!("find: {}", ran.stderr.trim())));
        }
        Ok(entries(&ran.stdout).map(<[u8]>::to_vec).collect())
    }

    /// Runs one fixed argument list with a cleared environment plus `env` (an `incus` call keeps the executor's own), in a
    /// process group of its own. At the order's deadline the whole group is killed: `git.read_timeout`.
    fn exec(
        &self,
        argv: &[String],
        env: &[(String, String)],
        _stdin: &[u8],
    ) -> Result<Ran, Failure> {
        #[cfg(test)]
        if let Some(script) = &self.script {
            return script.answer(argv, env);
        }
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| Failure::new("git.run_failed", "no command"))?;
        self.exec_with_file(program, arguments, env, None)
    }

    fn exec_with_file(
        &self,
        program: &str,
        arguments: &[impl AsRef<std::ffi::OsStr>],
        env: &[(String, String)],
        inherited: Option<&OwnedFd>,
    ) -> Result<Ran, Failure> {
        use std::os::unix::process::CommandExt as _;
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        let mut command = Command::new(program);
        if program != INCUS {
            command.env_clear();
        }
        command
            .envs(
                env.iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .args(arguments)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let identity = self.identity;
        let inherited = inherited.map(AsRawFd::as_raw_fd);
        if inherited.is_some() || identity.is_some() {
            // SAFETY: this changes descriptor flags and identities only in the child before exec.
            unsafe {
                command.pre_exec(move || {
                    if let Some(fd) = inherited {
                        clear_close_on_exec(fd)?;
                    }
                    if let Some((uid, gid)) = identity {
                        drop_to(uid, gid)?;
                    }
                    Ok(())
                });
            }
        }
        let mut child = command.spawn().map_err(|error| {
            let code = if program == INCUS {
                "git.instance_unreachable"
            } else {
                "git.run_failed"
            };
            Failure::new(code, error.to_string())
        })?;
        let exceeded = Arc::new(AtomicBool::new(false));
        let stderr_hit = Arc::new(AtomicBool::new(false));
        let stdout = drain(
            child.stdout.take(),
            self.stdout_limit,
            Arc::clone(&exceeded),
        );
        let stderr = drain(
            child.stderr.take(),
            self.stderr_limit,
            Arc::clone(&stderr_hit),
        );
        let status = loop {
            if exceeded.load(Ordering::Relaxed) || stderr_hit.load(Ordering::Relaxed) {
                if let Ok(group) = libc::pid_t::try_from(child.id()) {
                    // SAFETY: `kill` takes plain integers; the group is the unreaped child's own, so its id names no other process.
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                }
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err(Failure::new("git.read_failed", OUTPUT_LIMIT));
            }
            match child
                .try_wait()
                .map_err(|error| Failure::new("git.run_failed", error.to_string()))?
            {
                Some(status) => break status,
                None if self
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline) =>
                {
                    if let Ok(group) = libc::pid_t::try_from(child.id()) {
                        // SAFETY: `kill` takes plain integers; the group is the unreaped child's own, so its id names no other process.
                        unsafe { libc::kill(-group, libc::SIGKILL) };
                    }
                    let _ = child.wait();
                    return Err(Failure::new(
                        "git.read_timeout",
                        "stopped at the order's budget",
                    ));
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        // `try_wait` can reap the child before the reader has judged its last bytes.
        let stdout = stdout.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr.join().unwrap_or_default()).into_owned();
        if exceeded.load(Ordering::Relaxed) || stderr_hit.load(Ordering::Relaxed) {
            return Err(Failure::new("git.read_failed", OUTPUT_LIMIT));
        }
        Ok(Ran {
            code: status.code(),
            stdout,
            stderr,
        })
    }

    /// Runs Git with no extra settings.
    pub(crate) fn git(&self, seconds: u32, at: &Path, args: &[&str]) -> Result<Ran, Failure> {
        self.run(seconds, at, &[], &[], args)
    }

    /// Runs Git and answers its standard output as bytes, failing with `code` on any exit but 0.
    pub(crate) fn bytes(
        &self,
        code: &'static str,
        at: &Path,
        args: &[&str],
    ) -> Result<Vec<u8>, Failure> {
        let ran = self.git(LOCAL_SECONDS, at, args)?;
        if ran.code != Some(0) {
            return Err(Failure::new(
                code,
                format!("git {}: {}", args.first().unwrap_or(&""), ran.stderr.trim()),
            ));
        }
        Ok(ran.stdout)
    }

    /// Runs Git and answers its standard output as text, failing with `code` on any exit but 0 or on bytes that are not UTF-8.
    pub(crate) fn text(
        &self,
        code: &'static str,
        at: &Path,
        args: &[&str],
    ) -> Result<String, Failure> {
        String::from_utf8(self.bytes(code, at, args)?)
            .map_err(|_| Failure::new(code, "git answered bytes that are not UTF-8"))
    }
}

fn drain(
    pipe: Option<impl std::io::Read + Send + 'static>,
    limit: Option<usize>,
    exceeded: Arc<AtomicBool>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let Some(mut pipe) = pipe else {
            return bytes;
        };
        let mut buf = [0_u8; 8192];
        loop {
            let read = std::io::Read::read(&mut pipe, &mut buf);
            let count = match read {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            if limit.is_some_and(|limit| bytes.len().saturating_add(count) > limit) {
                exceeded.store(true, Ordering::Relaxed);
                break;
            }
            bytes.extend_from_slice(&buf[..count]);
        }
        bytes
    })
}

/// The path the kernel now gives `fd`. A renamed ancestor shows the directory's new name, not the path that was opened.
fn live_path(fd: &OwnedFd) -> Result<PathBuf, Failure> {
    std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
        .map_err(|_| Failure::new("git.run_failed", "the directory could not be opened"))
}

/// Detail of an `openat` that found no directory. A scan may treat this as absence. Access and I/O errors use another code.
pub(crate) const DIRECTORY_MISSING: &str = "the directory is not there";

/// The `openat` that just failed. `EACCES` and `EIO` are `git.read_failed`, so a scan does not treat them as absence.
/// `ENOENT` uses [`DIRECTORY_MISSING`].
fn directory_open_failure() -> Failure {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EACCES | libc::EIO) => {
            Failure::new("git.read_failed", "the directory could not be read")
        }
        Some(libc::ENOENT) => Failure::new("git.run_failed", DIRECTORY_MISSING),
        _ => Failure::new("git.run_failed", "the directory could not be opened"),
    }
}

/// Opens `relative` from `root`, refusing a symbolic link on any component. An empty `relative` is `root` itself.
fn open_directory_at(root: &OwnedFd, relative: &Path) -> Result<OwnedFd, Failure> {
    let failed = || Failure::new("git.run_failed", "the directory could not be opened");
    let mut current = root.try_clone().map_err(|_| failed())?;
    for part in path_cstrings(relative)? {
        // SAFETY: `openat` takes an open directory and one path component.
        let next = unsafe {
            libc::openat(
                current.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return Err(directory_open_failure());
        }
        // SAFETY: `next` is a new descriptor. Replacing `current` closes the previous one.
        current = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(current)
}

/// `Ok(Some(true))` is a plain file. `Ok(Some(false))` is another entry that is there. `Ok(None)` is absent.
fn file_state(root: &OwnedFd, relative: &Path) -> Result<Option<bool>, Failure> {
    let failed = || Failure::new("git.read_failed", "the file could not be read");
    let parts = path_cstrings(relative)?;
    let Some((last, parents)) = parts.split_last() else {
        return Ok(Some(false));
    };
    let mut current = root.try_clone().map_err(|_| failed())?;
    for part in parents {
        // SAFETY: `openat` takes an open directory and one path component.
        let next = unsafe {
            libc::openat(
                current.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return stated();
        }
        // SAFETY: `next` is a new descriptor. Replacing `current` closes the previous one.
        current = unsafe { OwnedFd::from_raw_fd(next) };
    }
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstatat` with `AT_SYMLINK_NOFOLLOW` stats the last component itself.
    let rc = unsafe {
        libc::fstatat(
            current.as_raw_fd(),
            last.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc < 0 {
        return stated();
    }
    // SAFETY: `fstatat` succeeded, so `stat` is initialized.
    let stat = unsafe { stat.assume_init() };
    Ok(Some(stat.st_mode & libc::S_IFMT == libc::S_IFREG))
}

/// The errno of the `openat` or `fstatat` that just failed.
fn stated() -> Result<Option<bool>, Failure> {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ENOENT) => Ok(None),
        Some(libc::ELOOP | libc::ENOTDIR) => Ok(Some(false)),
        _ => Err(Failure::new(
            "git.read_failed",
            "the file could not be read",
        )),
    }
}

/// Opens `path` as a directory, refusing a symbolic link on any component.
pub(crate) fn open_directory(path: &Path) -> Result<OwnedFd, Failure> {
    let failed = || Failure::new("git.run_failed", "the directory could not be opened");
    // SAFETY: `open` of `/` takes a constant path and the directory flag.
    let mut fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(failed());
    }
    for part in path.components() {
        let name = match part {
            std::path::Component::RootDir => continue,
            std::path::Component::Normal(name) => name,
            _ => {
                // SAFETY: `close` takes the descriptor this function opened.
                unsafe { libc::close(fd) };
                return Err(invalid("the path is not a normal directory"));
            }
        };
        let Ok(name) = CString::new(name.as_encoded_bytes()) else {
            // SAFETY: `close` takes the descriptor this function opened.
            unsafe { libc::close(fd) };
            return Err(invalid("the path is not a normal directory"));
        };
        // SAFETY: `openat` takes the descriptor this function owns and one component.
        let next = unsafe {
            libc::openat(
                fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        // SAFETY: `close` takes the descriptor this function opened, before it is replaced.
        unsafe { libc::close(fd) };
        if next < 0 {
            return Err(failed());
        }
        fd = next;
    }
    // SAFETY: `fd` is open and owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Lets a child inherit `fd`. The caller keeps it open until that child has started.
fn clear_close_on_exec(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: F_SETFD takes an integer argument and reports invalid descriptors as errors.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn inheritable(fd: &OwnedFd) -> Result<(), Failure> {
    let raw = fd.as_raw_fd();
    // SAFETY: `fcntl` reads the descriptor flags of an open file.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
    if flags < 0 {
        return Err(Failure::new(
            "git.run_failed",
            "the directory could not be opened",
        ));
    }
    // SAFETY: `fcntl` clears the close-on-exec flag so the child inherits the descriptor.
    if unsafe { libc::fcntl(raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(Failure::new(
            "git.run_failed",
            "the directory could not be opened",
        ));
    }
    Ok(())
}

fn path_cstrings(path: &Path) -> Result<Vec<CString>, Failure> {
    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            std::path::Component::Normal(name) => {
                let name = CString::new(name.as_encoded_bytes())
                    .map_err(|_| invalid("the path is not a normal file"))?;
                parts.push(name);
            }
            std::path::Component::CurDir => {}
            _ => return Err(invalid("the path is not a normal file")),
        }
    }
    Ok(parts)
}

/// Opens `parts` from `root`, the last one as a file and the others as directories. A link is not followed.
fn open_relative(root: i32, parts: &[CString]) -> std::io::Result<i32> {
    let mut current = root;
    let mut close_current = false;
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        let flags = if last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        // SAFETY: `openat` takes an open directory and one path component.
        let next = unsafe { libc::openat(current, part.as_ptr(), flags) };
        if close_current {
            // SAFETY: `close` takes a descriptor this function opened.
            unsafe { libc::close(current) };
        }
        if next < 0 {
            return Err(std::io::Error::last_os_error());
        }
        current = next;
        close_current = true;
    }
    Ok(current)
}

fn regular_file(fd: i32) -> std::io::Result<bool> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` writes into `stat` for an open descriptor.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so `stat` is initialized.
    let stat = unsafe { stat.assume_init() };
    Ok(stat.st_mode & libc::S_IFMT == libc::S_IFREG)
}

fn open_for_head(
    uid_gid: Option<(u32, u32)>,
    root: i32,
    parts: &[CString],
    target: i32,
) -> std::io::Result<()> {
    if let Some((uid, gid)) = uid_gid {
        drop_to(uid, gid)?;
    }
    let opened = open_relative(root, parts)?;
    if !regular_file(opened)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a plain file",
        ));
    }
    // SAFETY: `dup2` places the opened file on `target` for the program that follows.
    if unsafe { libc::dup2(opened, target) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fcntl` reads the flags of the descriptor just placed.
    let flags = unsafe { libc::fcntl(target, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fcntl` keeps `target` open across `exec`.
    if unsafe { libc::fcntl(target, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn opened_error(error: &std::io::Error) -> Result<Beneath, Failure> {
    match error.raw_os_error() {
        Some(libc::ENOENT) => Ok(Beneath::Missing),
        Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR) => Ok(Beneath::NotPlain),
        _ if error.kind() == std::io::ErrorKind::InvalidData => Ok(Beneath::NotPlain),
        _ if error.kind() == std::io::ErrorKind::NotFound => Ok(Beneath::Missing),
        _ => Err(Failure::new(
            "git.read_failed",
            "the file could not be read",
        )),
    }
}

/// Clears the supplementary groups, then sets the group and the user. A process that already is that account, and cannot
/// clear groups, stays that account: a test runs as the copy user, and the executor as root can drop.
fn drop_to(uid: u32, gid: u32) -> std::io::Result<()> {
    // SAFETY: a count of 0 clears the list and does not read the pointer.
    let cleared = unsafe { libc::setgroups(0, std::ptr::null()) };
    if cleared != 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: `geteuid` returns this process's effective user id.
        let user = unsafe { libc::geteuid() };
        // SAFETY: `getegid` returns this process's effective group id.
        let group = unsafe { libc::getegid() };
        if !(user == uid && group == gid && error.raw_os_error() == Some(libc::EPERM)) {
            return Err(error);
        }
    }
    // SAFETY: `setgid` takes the order's group id, before the user id drops privilege.
    if unsafe { libc::setgid(gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `setuid` takes the order's user id.
    if unsafe { libc::setuid(uid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A blob reference in an order: `{"blob": {"sha256": "…"}}`. The executor fetched and hash-checked it before the run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobRef {
    pub(crate) blob: BlobDigest,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobDigest {
    pub(crate) sha256: String,
}

impl BlobRef {
    /// The blob's bytes, checked against its reference again; a blob that is not cached or no longer hashes to it fails
    /// with `missing`.
    pub(crate) fn bytes(
        &self,
        system: &NodeSystem,
        missing: &'static str,
    ) -> Result<Vec<u8>, Failure> {
        use sha2::Digest as _;
        if self.blob.sha256.len() != 64
            || !self
                .blob
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid("blob reference"));
        }
        let bytes = system
            .blob(&self.blob.sha256)
            .map_err(|_| Failure::new(missing, "the blob is not cached"))?;
        let digest = sha2::Sha256::digest(&bytes)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
                hex
            });
        if digest != self.blob.sha256 {
            return Err(Failure::new(
                missing,
                "the blob does not hash to its reference",
            ));
        }
        Ok(bytes)
    }
}

/// Parses an order's input into its typed form; an unknown field refuses. Serde's message is dropped: it can echo a value,
/// and a value may be a secret someone put in the wrong field.
pub(crate) fn parse<T: serde::de::DeserializeOwned>(
    input: &serde_json::Value,
) -> Result<T, Failure> {
    serde_json::from_value(input.clone())
        .map_err(|_| invalid("the input does not match the action's typed shape"))
}

/// An absolute, normal path: no `.` or `..` part, no empty part, no control byte, no trailing slash.
pub(crate) fn path(value: &str, what: &str) -> Result<PathBuf, Failure> {
    let normal = value.starts_with('/')
        && value.len() > 1
        && !value.ends_with('/')
        && !value.bytes().any(|byte| byte.is_ascii_control())
        && value[1..]
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if normal {
        Ok(PathBuf::from(value))
    } else {
        Err(invalid(format!("{what} is not an absolute normal path")))
    }
}

/// With `at`, every Git call trusts the order's path as `safe.directory`, where `*` trusts every repository and a final `/*`
/// every one below it. So a path with a `*` component refuses (`git.input_invalid`) before anything runs; on the Node no
/// call trusts a path, and nothing changes.
pub(crate) fn trustable(at: Option<&At>, path: &Path) -> Result<(), Failure> {
    if at.is_some() && path.components().any(|part| part.as_os_str() == "*") {
        return Err(invalid(
            "with at, a path has no `*` component, which safe.directory reads as a wildcard",
        ));
    }
    Ok(())
}

/// A full ref name Git accepts (`git check-ref-format` rules) under `refs/`, which cannot read as an option.
pub(crate) fn full_ref(value: &str) -> Result<&str, Failure> {
    if value.strip_prefix("refs/").is_some_and(branch_name)
        && value.split('/').all(|part| !part.starts_with('.'))
    {
        Ok(value)
    } else {
        Err(invalid("ref is not a full ref name under refs/"))
    }
}

/// A branch name Git accepts that cannot read as an option or leave `refs/heads`.
pub(crate) fn branch_name(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 255
        && !branch.starts_with(['-', '/', '.'])
        && !branch.ends_with(['/', '.'])
        && !Path::new(branch)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.contains("/.")
        && !branch.contains(".lock/")
        && !branch.contains("@{")
        && branch != "@"
        && !branch
            .bytes()
            .any(|byte| byte.is_ascii_control() || b" ~^:?*[\\".contains(&byte))
}

/// A branch given by its short name.
pub(crate) fn branch(value: &str) -> Result<&str, Failure> {
    if branch_name(value) {
        Ok(value)
    } else {
        Err(invalid("branch is not a branch name"))
    }
}

/// A full object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits, never the null id.
pub(crate) fn commit(value: &str) -> Result<&str, Failure> {
    if matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && value.bytes().any(|byte| byte != b'0')
    {
        Ok(value)
    } else {
        Err(invalid("commit is not a full, non-null object id"))
    }
}

/// The object a full ref names, or `None` when the repository has no such ref. A symbolic ref refuses
/// (`git.ref_symbolic`): no primitive acts on, or answers for, the ref it points to. Any other error fails with `code`.
pub(crate) fn resolve(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    reference: &str,
) -> Result<Option<String>, Failure> {
    let symbolic = system.git(
        LOCAL_SECONDS,
        at,
        &["symbolic-ref", "--quiet", "--", reference],
    )?;
    match symbolic.code {
        Some(0) => {
            return Err(Failure::new(
                "git.ref_symbolic",
                format!("{reference} is a symbolic ref"),
            ))
        }
        Some(1) => {}
        _ => {
            return Err(Failure::new(
                code,
                format!("symbolic-ref: {}", symbolic.stderr.trim()),
            ))
        }
    }
    let ran = system.git(
        LOCAL_SECONDS,
        at,
        &["show-ref", "--verify", "--hash", "--", reference],
    )?;
    match ran.code {
        Some(0) => Ok(Some(String::from_utf8_lossy(&ran.stdout).trim().to_owned())),
        Some(1 | 128) if ran.stderr.contains("not a valid ref") => Ok(None),
        _ => Err(Failure::new(
            code,
            format!("show-ref: {}", ran.stderr.trim()),
        )),
    }
}

/// What a named folder must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A work tree's top folder.
    WorkTree,
    /// A bare repository, or a work tree whose `.git` is the repository.
    Repository,
    /// A bare repository, or the top of any work tree of one, a linked work tree's root included: what the actions this
    /// family added later read, which no older contract binds.
    Root,
}

/// Configuration a repository may not hold, by lowercase key prefix and suffix: each can redirect a transport, start a
/// program, or make a read write. Git applies the repository's own value where no fixed `-c` covers every name (a
/// `protocol.<name>.allow`, a `url.<base>.insteadOf`, a filter or merge driver), so such a repository is refused instead.
/// The four keys of [`OVERRIDDEN`] alone are let through.
const REFUSED: [(&str, &str); 22] = [
    ("url.", ".insteadof"),
    ("url.", ".pushinsteadof"),
    ("protocol.", ""),
    ("credential.", ""),
    ("http.", ""),
    ("filter.", ""),
    ("merge.", ".driver"),
    ("diff.", ".command"),
    ("diff.", ".textconv"),
    ("diff.external", ""),
    ("remote.", ".uploadpack"),
    ("remote.", ".receivepack"),
    ("remote.", ".proxy"),
    ("core.fsmonitor", ""),
    ("core.hookspath", ""),
    ("core.sshcommand", ""),
    ("core.askpass", ""),
    ("core.gitproxy", ""),
    ("core.worktree", ""),
    ("include", ""),
    ("uploadpack.", ""),
    // A bundle list, which a fetch downloads before it asks the remote and which no protocol setting covers.
    ("bundle.", ""),
];

/// Keys a repository may set, matched exactly once lowercased: a [`FIXED`] setting of the same key overrides each on every
/// call, and Git takes the command line's value last, so the repository's value never takes effect (feature
/// `git.at_overridden_keys`). Any longer name under the same prefix, such as `core.fsmonitorhookversion`, stays refused.
const OVERRIDDEN: [&str; 4] = [
    "core.hookspath",
    "core.fsmonitor",
    "core.sshcommand",
    "core.askpass",
];

/// Keys a repository may not hold, matched exactly once lowercased: a fetch downloads `fetch.bundleuri` whatever the
/// protocol settings say, `promisor.acceptfromserver` lets a server add promisor remotes, and
/// `core.alternaterefscommand` runs a program.
const REFUSED_EXACT: [&str; 3] = [
    "fetch.bundleuri",
    "promisor.acceptfromserver",
    "core.alternaterefscommand",
];

/// The repository's own top folder: the named path must be the work tree (or the bare repository) itself, and its own
/// configuration must hold no refused key. On the Node the folder is compared first and the configuration second, as
/// before `at` existed. Inside an instance the configuration is read before any other Git call, so no refused key ever
/// takes effect there (the guest's work tree and Git folder are then compared as exact bytes).
pub(crate) fn require_repository(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<(), Failure> {
    identified(system, code, at, kind).map(drop)
}

/// What the identity check of a repository inside an instance already read, so the read asks Git for it no second time.
#[derive(Debug, Default)]
pub(crate) struct Identity {
    /// The repository's object format as `rev-parse --show-object-format` prints it, trimmed: read for [`Kind::Root`].
    pub(crate) format: Option<String>,
    /// The Git folder as `rev-parse --absolute-git-dir` prints it, its line terminator dropped: read for [`Kind::WorkTree`].
    pub(crate) git_dir: Option<PathBuf>,
}

/// [`require_repository`], answering what an instance's identity check read on the way. On the Node it reads nothing more.
pub(crate) fn identified(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<Identity, Failure> {
    if system.in_guest() {
        refuse_configuration(system, code, at)?;
        return guest_identity(system, code, at, kind);
    }
    let work_tree = kind == Kind::WorkTree;
    let flag = if work_tree {
        "--show-toplevel"
    } else {
        "--absolute-git-dir"
    };
    let top = PathBuf::from(system.text(code, at, &["rev-parse", flag])?.trim());
    let named = if let Some(path) = system.admitted_path(at)? {
        path
    } else {
        std::fs::canonicalize(at).map_err(|error| Failure::new(code, error.to_string()))?
    };
    let bare = !work_tree
        && system
            .text(code, at, &["rev-parse", "--is-bare-repository"])?
            .trim()
            == "true";
    let held = if work_tree || bare {
        top == named
    } else if kind == Kind::Root {
        Path::new(
            system
                .text(code, at, &["rev-parse", "--show-toplevel"])?
                .trim(),
        ) == named
    } else {
        top == named.join(".git")
    };
    if !held {
        return Err(Failure::new(
            code,
            format!("{} is not a repository's own folder", at.display()),
        ));
    }
    refuse_configuration(system, code, at)?;
    Ok(Identity::default())
}

/// The identity check of [`require_repository`] inside an instance: the guest's Git resolves the path, which is compared as
/// the exact bytes Git printed, its line terminator dropped. A work tree and a root take one `rev-parse` that asks every
/// flag at once; an answer of any other shape is asked again flag by flag, as [`guest_identity_apart`] does.
fn guest_identity(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<Identity, Failure> {
    let named = at.as_os_str().as_encoded_bytes();
    let not_own = || {
        Failure::new(
            code,
            format!("{} is not a repository's own folder", at.display()),
        )
    };
    match kind {
        Kind::WorkTree => {
            // Git prints each path on a line of its own. Only an answer of exactly two lines is read: then neither path
            // holds a line break, and each is complete. A path with one, such as a folder reached through a link whose name
            // holds a line break, is asked again flag by flag, where the complete top folder is compared and refuses.
            let printed = system.bytes(
                code,
                at,
                &["rev-parse", "--show-toplevel", "--absolute-git-dir"],
            )?;
            let lines: Vec<&[u8]> = printed
                .strip_suffix(b"\n")
                .unwrap_or_default()
                .split(|byte| *byte == b'\n')
                .collect();
            let [top, git_dir] = lines.as_slice() else {
                return guest_identity_apart(system, code, at, kind).map(|()| Identity::default());
            };
            if *top != named {
                return Err(not_own());
            }
            Ok(Identity {
                format: None,
                git_dir: Some(PathBuf::from(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(git_dir),
                )),
            })
        }
        Kind::Root => {
            // `--show-toplevel` comes last: in a bare repository it alone fails, after the other three printed.
            let ran = system.git(
                LOCAL_SECONDS,
                at,
                &[
                    "rev-parse",
                    "--is-bare-repository",
                    "--show-object-format",
                    "--absolute-git-dir",
                    "--show-toplevel",
                ],
            )?;
            let lines: Vec<&[u8]> = ran
                .stdout
                .strip_suffix(b"\n")
                .unwrap_or_default()
                .split(|byte| *byte == b'\n')
                .collect();
            let top = match (ran.code, lines.as_slice()) {
                (Some(0), [b"false", _, _, top]) => *top,
                (Some(exit), [b"true", _, git_dir]) if exit != 0 => *git_dir,
                _ => {
                    return guest_identity_apart(system, code, at, kind)
                        .map(|()| Identity::default())
                }
            };
            if top != named {
                return Err(not_own());
            }
            Ok(Identity {
                format: Some(String::from_utf8_lossy(lines[1]).trim().to_owned()),
                git_dir: None,
            })
        }
        Kind::Repository => {
            guest_identity_apart(system, code, at, kind).map(|()| Identity::default())
        }
    }
}

/// The identity check inside an instance, one `rev-parse` per flag.
fn guest_identity_apart(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<(), Failure> {
    let printed = |flag: &str| -> Result<PathBuf, Failure> {
        Ok(line_path(&system.bytes(code, at, &["rev-parse", flag])?))
    };
    let bare = kind != Kind::WorkTree
        && system
            .text(code, at, &["rev-parse", "--is-bare-repository"])?
            .trim()
            == "true";
    let (top, named) = match (kind, bare) {
        (Kind::WorkTree, _) | (Kind::Root, false) => {
            (printed("--show-toplevel")?, at.to_path_buf())
        }
        (_, true) => (printed("--absolute-git-dir")?, at.to_path_buf()),
        (Kind::Repository, false) => (printed("--absolute-git-dir")?, at.join(".git")),
    };
    if top.as_os_str().as_encoded_bytes() != named.as_os_str().as_encoded_bytes() {
        return Err(Failure::new(
            code,
            format!("{} is not a repository's own folder", at.display()),
        ));
    }
    Ok(())
}

/// A path Git printed on one line: only its line terminator is dropped, every other byte is kept.
pub(crate) fn line_path(printed: &[u8]) -> PathBuf {
    let printed = printed.strip_suffix(b"\n").unwrap_or(printed);
    PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(printed))
}

/// Refuses (`git.repository_refused`) a repository whose own configuration sets a refused key, on the Node and inside an
/// instance alike: inside one the repository's configuration could otherwise rewrite a URL to `ext::`, start a filter or
/// a diff program, or redirect a transport, as the order's user.
fn refuse_configuration(system: &NodeSystem, code: &'static str, at: &Path) -> Result<(), Failure> {
    let listed = system.bytes(
        code,
        at,
        &["config", "--list", "--null", "--show-scope", "--includes"],
    )?;
    let mut fields = listed.split(|byte| *byte == 0);
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        if scope == b"command" {
            continue;
        }
        let key = entry
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let key = String::from_utf8_lossy(&key);
        if OVERRIDDEN.contains(&key.as_ref()) {
            continue;
        }
        if REFUSED
            .iter()
            .any(|(prefix, suffix)| key.starts_with(prefix) && key.ends_with(suffix))
            || REFUSED_EXACT.contains(&key.as_ref())
            || partial_clone(&key)
        {
            return Err(Failure::new(
                "git.repository_refused",
                format!("the repository's configuration sets {key}"),
            ));
        }
    }
    Ok(())
}

/// Whether a lowercased key makes the repository a partial clone, which fetches missing objects from its promisor remote
/// during a checkout or a read: exactly `extensions.partialclone`, or `remote.<name>.promisor` or
/// `remote.<name>.partialclonefilter` with a non-empty remote name, which may hold dots. A key that only looks alike, such as
/// `extensions.partialclonebackup` or `remote.promisor`, is no partial clone.
fn partial_clone(key: &str) -> bool {
    if key == "extensions.partialclone" {
        return true;
    }
    // A remote's name may itself hold dots: `remote.a.b.promisor` names the remote `a.b`.
    key.strip_prefix("remote.").is_some_and(|rest| {
        [".promisor", ".partialclonefilter"].iter().any(|suffix| {
            rest.strip_suffix(suffix)
                .is_some_and(|name| !name.is_empty())
        })
    })
}

/// Paths a NUL-separated Git listing names, as raw bytes; a trailing `/` (a folder Git collapsed) is kept.
pub(crate) fn entries(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
}

/// The branch `HEAD` names itself, one level only: `HEAD` that names a symbolic branch refuses (`git.ref_symbolic`), so no
/// primitive acts on or certifies the branch an alias points to. `None` when `HEAD` is detached.
pub(crate) fn head_branch(
    system: &NodeSystem,
    code: &'static str,
    tree: &Path,
) -> Result<Option<String>, Failure> {
    head_branch_decoded(system, code, tree, Decoding::Exact)
}

/// How a name Git answers as bytes becomes text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Decoding {
    /// Exactly: a name that is not UTF-8 fails.
    #[default]
    Exact,
    /// As UTF-8 with U+FFFD for each invalid sequence.
    Lossy,
}

/// [`head_branch`]; with [`Decoding::Lossy`], a ref name that is not UTF-8 reads with U+FFFD instead of failing. Such a
/// name is not resolved by its decoded text, which would name another ref: the caller's own listing of `refs/heads/`
/// refuses it when it is symbolic.
pub(crate) fn head_branch_decoded(
    system: &NodeSystem,
    code: &'static str,
    tree: &Path,
    decoding: Decoding,
) -> Result<Option<String>, Failure> {
    let ran = system.git(
        LOCAL_SECONDS,
        tree,
        &["symbolic-ref", "--quiet", "--no-recurse", "HEAD"],
    )?;
    match ran.code {
        Some(0) => {
            let named = match String::from_utf8(ran.stdout) {
                Ok(named) => named,
                Err(raw) if decoding == Decoding::Lossy => {
                    // The raw name cannot be passed to `symbolic-ref --quiet -- <ref>` as text, so the ref is checked by
                    // Git itself: `HEAD` resolved through every level names the same ref only when the one it names is
                    // not symbolic, existing or dangling.
                    let resolved =
                        system.git(LOCAL_SECONDS, tree, &["symbolic-ref", "--quiet", "HEAD"])?;
                    if resolved.code != Some(0) || resolved.stdout != raw.as_bytes() {
                        return Err(Failure::new(
                            "git.ref_symbolic",
                            "HEAD names a symbolic ref",
                        ));
                    }
                    let raw = raw.into_bytes();
                    let raw = raw.strip_suffix(b"\n").unwrap_or(&raw);
                    let branch = raw
                        .strip_prefix(b"refs/heads/")
                        .ok_or_else(|| Failure::new(code, "HEAD names a ref outside refs/heads"))?;
                    return Ok(Some(String::from_utf8_lossy(branch).into_owned()));
                }
                Err(_) => return Err(Failure::new(code, "HEAD names a ref that is not UTF-8")),
            };
            let named = named.trim_end_matches('\n');
            let branch = named
                .strip_prefix("refs/heads/")
                .ok_or_else(|| Failure::new(code, "HEAD names a ref outside refs/heads"))?;
            resolve(system, code, tree, named)?;
            Ok(Some(branch.to_owned()))
        }
        Some(1) => Ok(None),
        _ => Err(Failure::new(
            code,
            format!("symbolic-ref: {}", ran.stderr.trim()),
        )),
    }
}

/// Every folder above a relative path, nearest last.
pub(crate) fn ancestors(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'/')
        .map(move |(at, _)| &path[..at])
}

/// A relative path of a listing below a folder.
pub(crate) fn below(folder: &Path, relative: &[u8]) -> PathBuf {
    folder.join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(relative))
}

/// The optional inputs that this family's actions take, each with its block of the capability report and the wire name of the
/// action that takes it: the report (`features`) names those of the enabled actions, block by block, and the Gateway sends an
/// input only to a Node that names it. The work tree read's block (6) comes before the docker family's (7), and the history
/// read's and the fetch's (8) after it, as the report has always listed them.
#[must_use]
pub fn features() -> &'static [(u8, &'static str, &'static [&'static str])] {
    &[
        // `git.worktree.read` takes `renames`: a staged rename reads as one path, as `git status --porcelain=v1` lists it. And
        // `counts_only`: `HEAD`, its branch, the top folder and the counts, with no path or other branch named. And
        // `lossy_names`, `untracked_except`, `heads_bound` and `stashes_except`: names as U+FFFD, untracked paths left out,
        // bounded branch and stash lists, and stash entries left out.
        (6, "git.fetch", &["git.host_account"]),
        (6, "git.checkout", &["git.checkout.lock_worktree", "git.checkout.guard_head"]),
        (6, "git.worktree.read", &["git.worktree.renames", "git.worktree.counts_only", "git.worktree.others_page", "git.worktree.index_flags", "git.worktree.head_tree", "git.worktree.lossy_names", "git.worktree.untracked_except", "git.worktree.heads_bound", "git.worktree.stashes_except"]),
        // `git.history.read` takes the queries `ref`, `common_paths`, `count_set` and `reached`, and `reachable` takes
        // `not_remotes`, `skip`, and `tips_refs` with blob lists.
        (8, "git.history.read", &["git.history.ref", "git.history.common_paths", "git.history.count_set", "git.history.reached", "git.history.reachable_not_remotes", "git.history.reachable_skip", "git.history.reachable_sets"]),
        // `git.fetch` takes a bundle source without `into`: it imports the ref's objects and writes no ref.
        (8, "git.fetch", &["git.fetch.objects_only"]),
        (8, "git.bundle.ensure", &["git.bundle.from_guest"]),
        (8, "git.ref.push", &["git.ref.push_stable_base"]),
        // Every Git call of the family with `at` trusts the folder it runs in (`safe.directory`), so a repository the order's
        // user does not own reads as it does on the Node.
        (8, "git.worktree.read", &["git.at_safe_directory"]),
        // `git.checkout` takes `recreate` and `excludes_file` on a clean; `git.worktree.read` takes `excludes_file`.
        (8, "git.checkout", &["git.checkout.recreate", "git.checkout.clean_excludes"]),
        (8, "git.worktree.read", &["git.worktree.excludes_file", "git.worktree.source_identity", "git.worktree.host_user"]),
        // `git.checkout` takes `detach`, and `add` or `remove` for one linked work tree.
        (8, "git.checkout", &["git.checkout.detach", "git.checkout.worktree"]),
        (8, "git.checkout", &["git.checkout.guarded_rename"]),
        // `git.fetch` with `create` takes `layout: worktree` and makes a non-bare repository.
        (8, "git.fetch", &["git.fetch.init", "git.fetch.host_user", "git.fetch.private_credential", "git.fetch.tracking_heads"]),
        (8, "git.checkout", &["git.checkout.host_user"]),
        // `git.config.ensure` takes `scope: file` and removes one key's values from that file.
        (8, "git.config.ensure", &["git.config.file", "git.config.file_origin"]),
        // Every Git call of the family reads a repository whose configuration sets a key that a fixed setting overrides on
        // every call (`core.hooksPath`, `core.fsmonitor`, `core.sshCommand`, `core.askPass`) instead of refusing it.
        (8, "git.worktree.read", &["git.at_overridden_keys"]),
        // `git.worktree.read` takes `tracked`: whether the index holds each of up to 16 named paths, and nothing else.
        (8, "git.worktree.read", &["git.worktree.tracked"]),
    ]
}

/// An exclusive `flock` on a descriptor, released when the guard drops.
///
/// Closing our descriptor alone does not release the lock while a process forked by another thread
/// still shares it before exec, so the guard unlocks explicitly.
#[derive(Debug)]
pub(crate) struct Flock<T: AsRawFd>(T);

impl<T: AsRawFd> Flock<T> {
    /// Takes the lock without waiting.
    pub(crate) fn try_new(held: T) -> std::io::Result<Self> {
        // SAFETY: the live descriptor is owned by `held`, which the guard keeps.
        if unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(held))
    }
}

impl<T: AsRawFd> std::ops::Deref for Flock<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: AsRawFd> Drop for Flock<T> {
    fn drop(&mut self) {
        // SAFETY: the descriptor stays open until the field drops after this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}
