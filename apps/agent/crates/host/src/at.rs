//! `at`: one Incus instance on the Node that `file.ensure`, `file.read`, `account.read` and `dotenv.ensure` act inside instead
//! of the Node. `file.ensure`, `file.read` and `account.read` reach it through `incus file` alone, never `incus exec`, so
//! nothing in the instance runs: the Incus daemon reads and writes the path itself, with the numeric owner and mode the order
//! names. `file.read` `filesystem` and `seal_to`, `hostname.ensure`, `file.line.ensure`, `json.ensure`, and the type check,
//! inode read, owner and rename of `dotenv.ensure` act instead through the verified root of a local container ([`crate::guest`]).
//!
//! `systemd.unit.read` and `systemd.unit.restart` with `at` run their fixed `systemctl` calls inside the instance instead,
//! as root through `incus exec`, after `incus query` has read the instance as running ([`At::exec`], [`At::state`]).

use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::Deserialize;
use serde_json::Value;

use crate::{invalid, sha256, strings, Failure, System};

const INCUS: &str = "/usr/bin/incus";
/// What runs a command inside the instance with an empty environment, and the bound it gets there.
const ENV: &str = "/usr/bin/env";
const TIMEOUT: &str = "/usr/bin/timeout";
/// What bounds the bytes one `incus file pull` may write on the Node: the kernel's file size limit of the client.
const PRLIMIT: &str = "/usr/bin/prlimit";
/// The time limit of one `incus file` call; a pushed file can be large.
const SECONDS: u32 = 300;
/// Where a pulled copy is read on the Node, in a private folder of its own that is removed again.
const SCRATCH: &str = "/tmp";
/// The characters Incus 7.0.2 refuses anywhere in a project name, besides Unicode white space.
const PROJECT_REFUSED: &str = "_/$?&+\"'`*";

/// `{"instance": {"project": "…", "name": "…"}}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct At {
    instance: Instance,
    identity: Option<Identity>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    uuid: String,
    last_used_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    project: String,
    name: String,
}

/// `{"instance": {"project": "…", "name": "…"}, "socket_root": "…", "socket": "…"}`: one instance of an inner Incus, reached
/// through that Incus's exec API at `socket`, resolved under the Node folder `socket_root` (`openat2(RESOLVE_IN_ROOT)`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Nested {
    instance: Instance,
    socket_root: String,
    socket: String,
}

impl Nested {
    /// Whether the names are names Incus admits and both paths are plain: absolute, no empty, `.` or `..` component, and
    /// within the file system's bounds.
    pub(crate) fn valid(&self) -> bool {
        At {
            instance: self.instance.clone(),
            identity: None,
        }
        .valid()
            && crate::bounded(&self.socket_root)
            && crate::bounded(&self.socket)
    }

    /// The inner Incus, its root opened once without following its final component.
    pub(crate) fn open<'s>(&self, system: &'s impl System) -> Result<Box<dyn crate::InnerIncus + 's>, String> {
        system.inner_incus(&self.socket_root, &self.socket)
    }

    /// `/usr/bin/env -i /usr/bin/timeout <limit> <argv…>`: the command the exec API runs, as [`At::exec`] runs it.
    pub(crate) fn command(limit: std::time::Duration, argv: &[String]) -> Vec<String> {
        [ENV.to_owned(), "-i".to_owned(), TIMEOUT.to_owned(), seconds(limit)].into_iter().chain(argv.iter().cloned()).collect()
    }

    /// The instance's status through the inner Incus, such as `Running`, within `limit`.
    pub(crate) fn status(&self, inner: &dyn crate::InnerIncus, limit: std::time::Duration) -> Result<String, String> {
        inner.status(&self.instance.project, &self.instance.name, limit)?.ok_or_else(|| format!("{} is not there", self.instance.name))
    }

    /// Runs the command inside the instance within `limit`: its standard output, or its standard error when it fails.
    pub(crate) fn run(&self, inner: &dyn crate::InnerIncus, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        inner.exec(&self.instance.project, &self.instance.name, limit, &Self::command(limit, argv))
    }
}

/// The order without its `at`, and the nested `at` it named: an `at` that holds `socket_root` names an instance of an inner
/// Incus, else `None` and the order is unchanged.
pub(crate) fn take_nested(input: &Value) -> Result<(Value, Option<Nested>), Failure> {
    let Some(fields) = input.as_object().filter(|fields| fields.get("at").and_then(|at| at.get("socket_root")).is_some()) else {
        return Ok((input.clone(), None));
    };
    if !objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("at is an object"));
    }
    let mut fields = fields.clone();
    let nested: Nested = crate::parse(&fields.remove("at").unwrap_or_default())?;
    if !nested.valid() {
        return Err(invalid("at"));
    }
    Ok((Value::Object(fields), Some(nested)))
}

/// A numeric owner and mode inside the instance, as `incus file` sets them: names there are the instance's own, which
/// `account.read` with `at` resolves.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ids {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    /// Octal, such as `0640`.
    pub(crate) mode: String,
}

impl Ids {
    /// The permission bits, or `None` outside `0`..`07777`.
    pub(crate) fn bits(&self) -> Option<u32> {
        crate::mode(&self.mode)
    }
}

/// What a plain file inside the instance holds: the digest of its bytes, its owner and its permission bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) sha256: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

/// What the entry at a path inside the instance is, itself: a final link is a link, never its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
    Link,
}

/// Whether each member of an order that names a struct is a JSON object, when it is there. serde's derive also fills a struct
/// from a positional array and reads `null` as an omitted option, so only an omitted `at` selects the Node.
pub(crate) fn objects(input: &Value, members: &[&[&str]]) -> bool {
    input.is_object()
        && members.iter().all(|path| {
            let mut value = input;
            for key in *path {
                match value.get(key) {
                    Some(next) => value = next,
                    None => return true,
                }
            }
            value.is_object()
        })
}

/// The order without its `at`, and the `at` it named. Only an omitted `at` selects the Node: an `at` that is not an object
/// of an `instance` object, `null` included, is refused, and a positional order holds no `at`.
pub(crate) fn take(input: &Value) -> Result<(Value, Option<At>), Failure> {
    let Some(fields) = input.as_object().filter(|fields| fields.contains_key("at")) else {
        return Ok((input.clone(), None));
    };
    if !objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("at is an object"));
    }
    let mut fields = fields.clone();
    let at: At = crate::parse(&fields.remove("at").unwrap_or_default())?;
    if !at.valid() {
        return Err(invalid("at"));
    }
    Ok((Value::Object(fields), Some(at)))
}

/// A time limit as `timeout` reads it: whole seconds and milliseconds.
pub(crate) fn seconds(limit: std::time::Duration) -> String {
    let millis = limit.as_millis();
    format!("{}.{:03}", millis / 1000, millis % 1000)
}

impl At {
    pub(crate) fn named(project: &str, name: &str) -> Self {
        Self {
            instance: Instance {
                project: project.to_owned(),
                name: name.to_owned(),
            },
            identity: None,
        }
    }

    /// `incus --project <project> exec --disable-stdin <instance> -- /usr/bin/env -i /usr/bin/timeout <limit> <argv…>`: the
    /// fixed command runs as root inside the instance, with an empty environment and its own bound. `incus exec` answers the
    /// command's exit code.
    pub(crate) fn exec(&self, limit: std::time::Duration, argv: &[String]) -> Vec<String> {
        let head = [INCUS, "--project", &self.instance.project, "exec", "--disable-stdin", &self.instance.name, "--", ENV, "-i", TIMEOUT];
        head.iter().map(|part| (*part).to_owned()).chain([seconds(limit)]).chain(argv.iter().cloned()).collect()
    }

    pub(crate) fn pinned(&self) -> bool {
        self.identity.is_some()
    }

    pub(crate) fn matches_identity(&self, info: &Value) -> bool {
        self.identity.as_ref().is_none_or(|identity| {
            info["config"]["volatile.uuid"] == identity.uuid
                && info["last_used_at"] == identity.last_used_at
        })
    }

    /// Run fixed argv by the local Incus exec API as guest root, after checking the admitted guest identity.
    pub(crate) fn run_rest(
        &self,
        system: &impl System,
        limit: std::time::Duration,
        argv: &[String],
        cwd: &str,
        max_output: usize,
    ) -> Result<crate::Exit, String> {
        let began = std::time::Instant::now();
        let remaining = || {
            limit
                .checked_sub(began.elapsed())
                .ok_or_else(|| "the guest command timed out".to_owned())
        };
        let info = Self::query_local(system, remaining()?, &self.info())?;
        let info: Value = serde_json::from_str(&info).map_err(|error| error.to_string())?;
        if info["type"] != "container"
            || info["status"] != "Running"
            || !self.matches_identity(&info)
        {
            return Err("the admitted guest is no longer running".to_owned());
        }
        let command = orbit_executor_incus::LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd,
            stdin: None,
            max_output,
        };
        system
            .local_incus()
            .exec(self.project(), self.name(), &command, remaining()?)
    }

    /// Runs a fixed primitive as a numeric guest account with no inherited working directory or environment.
    pub(crate) fn exec_account(&self, limit: std::time::Duration, uid: u32, gid: u32, argv: &[String]) -> Vec<String> {
        self.exec_account_in(limit, uid, gid, "/", argv)
    }

    pub(crate) fn exec_account_in(&self, limit: std::time::Duration, uid: u32, gid: u32, cwd: &str, argv: &[String]) -> Vec<String> {
        let mut call = self.exec_local(limit, argv);
        call.splice(4..4, strings(&["--user", &uid.to_string(), "--group", &gid.to_string(), "--cwd", cwd]));
        call
    }

    pub(crate) fn exec_local(&self, limit: std::time::Duration, argv: &[String]) -> Vec<String> {
        let mut call = self.exec(limit, argv);
        call[5] = format!("local:{}", self.instance.name);
        call
    }

    /// What `incus query <path>` printed for `argv` (`[incus, "query", path]`), read from the Node's own Incus through its REST
    /// API ([`System::local_incus`]) within `limit`: no process starts. The metadata comes back as JSON; a request Incus
    /// refuses, such as an instance that is not there, is an error, as the CLI's non-zero exit was.
    pub(crate) fn query_local(system: &impl System, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        let [_, query, path] = argv else {
            return Err("invalid Incus query".to_owned());
        };
        if query != "query" {
            return Err("invalid Incus query".to_owned());
        }
        let path = path.strip_prefix("local:").unwrap_or(path);
        system.local_incus().query(path, limit)
    }

    /// `incus query /1.0/instances/<instance>/state?project=<project>`: `incus query` refuses `--project`, so the project goes
    /// in the request, percent-encoded. It reads and never starts the instance.
    pub(crate) fn state(&self) -> Vec<String> {
        let project = query_value(&self.instance.project);
        [INCUS.to_owned(), "query".to_owned(), format!("/1.0/instances/{}/state?project={project}", self.instance.name)].to_vec()
    }

    /// `incus query /1.0/instances/<instance>?project=<project>`: the instance itself, with its `type`.
    pub(crate) fn info(&self) -> Vec<String> {
        let mut argv = self.state();
        argv[2] = argv[2].replacen("/state?", "?", 1);
        argv
    }

    /// `incus query /1.0`: this host's own Incus server, with its name and whether it is clustered.
    pub(crate) fn server() -> Vec<String> {
        [INCUS, "query", "/1.0"].iter().map(|part| (*part).to_owned()).collect()
    }

    /// The instance's name.
    pub(crate) fn name(&self) -> &str {
        &self.instance.name
    }

    /// The instance's project.
    pub(crate) fn project(&self) -> &str {
        &self.instance.project
    }

    /// The cgroup Incus runs the container's payload in: `lxc.payload.<name>`, or `lxc.payload.<project>_<name>` outside the
    /// `default` project.
    pub(crate) fn payload(&self) -> String {
        if self.instance.project == "default" {
            format!("lxc.payload.{}", self.instance.name)
        } else {
            format!("lxc.payload.{}_{}", self.instance.project, self.instance.name)
        }
    }

    /// Whether the state `incus query` answered is a running instance; else why not.
    pub(crate) fn running(&self, answer: &str) -> Result<(), String> {
        let state: Value = serde_json::from_str(answer).map_err(|error| format!("{}: the state does not read: {error}", self.instance.name))?;
        match state.get("status").and_then(Value::as_str) {
            Some("Running") => Ok(()),
            status => Err(format!("{} is not running: {}", self.instance.name, status.unwrap_or("no status"))),
        }
    }

    /// Whether the project and instance names are names Incus admits, and can travel as one argument each.
    pub(crate) fn valid(&self) -> bool {
        instance_name(&self.instance.name)
            && project_name(&self.instance.project)
            && self.identity.as_ref().is_none_or(|identity| {
                identity.uuid.len() == 36
                    && identity
                        .uuid
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
                    && identity.last_used_at.len() <= 40
                    && chrono::DateTime::parse_from_rfc3339(&identity.last_used_at).is_ok()
            })
            && !self.instance.project.contains('\0')
    }

    /// `incus --project <project> file <args…>`.
    fn argv(&self, args: &[&str]) -> Vec<String> {
        [INCUS, "--project", &self.instance.project, "file"].iter().chain(args).map(|part| (*part).to_owned()).collect()
    }

    /// `<instance><path>`: the path inside the instance as `incus file` names it.
    fn target(&self, path: &str) -> String {
        format!("{}{path}", self.instance.name)
    }

    /// Writes `bytes` to the file at `path` with the owner and mode, from standard input. Incus opens a file that is there
    /// and truncates it in place; a missing parent fails.
    pub(crate) fn push(&self, system: &impl System, path: &str, bytes: &[u8], uid: u32, gid: u32, mode: u32) -> Result<(), String> {
        let (uid, gid, mode) = (uid.to_string(), gid.to_string(), format!("{mode:04o}"));
        self.call(system, &["push", "--uid", &uid, "--gid", &gid, "--mode", &mode, "-", &self.target(path)], Some(bytes)).map(drop)
    }

    /// Makes the folder at `path` with the owner and mode. Incus also makes missing parents and follows a final link, so the
    /// caller makes sure that the path is missing and its parent a folder.
    pub(crate) fn directory(&self, system: &impl System, path: &str, uid: u32, gid: u32, mode: u32) -> Result<(), String> {
        let (uid, gid, mode) = (uid.to_string(), gid.to_string(), format!("{mode:04o}"));
        self.call(system, &["create", "--type", "directory", "--uid", &uid, "--gid", &gid, "--mode", &mode, &self.target(path)], None).map(drop)
    }

    /// Creates or replaces a link using Incus file operations, without guest execution.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "The flags represent independent properties of the request"
    )]
    pub(crate) fn make_link(
        &self,
        system: &impl System,
        path: &str,
        target: &str,
        replace: bool,
    ) -> Result<(), String> {
        let target_path = self.target(path);
        let mut args = vec!["create", "--type=symlink"];
        if replace {
            args.push("--force");
        }
        args.extend(["--", &target_path, target]);
        self.call(system, &args, None).map(drop)
    }

    /// The stored target of a final link. The staged entry is never dereferenced.
    pub(crate) fn link(&self, system: &impl System, path: &str) -> Result<Option<String>, String> {
        let scratch = Scratch::new(system)?;
        let copy = scratch.0.join("held");
        let target = self.target(path);
        let destination = copy.display().to_string();
        let pulled = self.call_within(system, &["pull", "--archive", &target, &destination], None, Some(4097));
        if self.found(pulled)?.is_none() {
            return Ok(None);
        }
        let stored = std::fs::read_link(&copy).map_err(|error| error.to_string())?;
        let stored = stored.into_os_string().into_string().map_err(|_| "the link target is not UTF-8".to_owned())?;
        Ok(Some(stored))
    }

    /// Direct child names from the Incus file API, without guest execution or content reads.
    pub(crate) fn names(&self, system: &impl System, path: &str) -> Result<Vec<String>, String> {
        let request = format!("/1.0/instances/{}/files?project={}&path={}",
            self.instance.name, query_value(&self.instance.project), query_value(path));
        let out = Self::query_local(system, std::time::Duration::from_secs(30), &strings(&[INCUS, "query", &request]))
            .map_err(|_| "the guest directory could not be listed".to_owned())?;
        if out.len() > 2 * 1024 * 1024 {
            return Err("the guest directory could not be listed".into());
        }
        serde_json::from_str(&out)
            .map_err(|_| "the directory listing did not contain names".to_owned())
    }

    /// Removes the file or the link itself at `path` with `incus file delete`; a link's target stays.
    pub(crate) fn delete(&self, system: &impl System, path: &str) -> Result<(), String> {
        self.call(system, &["delete", &self.target(path)], None).map(drop).map_err(|error| format!("{}: {error}", self.instance.name))
    }

    /// Removes the folder at `path` with its tree with `incus file delete --force`. Its client follows a final link, so the
    /// caller uses it only for an entry it read as a folder.
    pub(crate) fn delete_tree(&self, system: &impl System, path: &str) -> Result<(), String> {
        self.call(system, &["delete", "--force", &self.target(path)], None).map(drop).map_err(|error| format!("{}: {error}", self.instance.name))
    }

    /// The bytes of the file at `path`, or `None` when nothing is there. A final link is followed, as a reader would.
    pub(crate) fn pull(&self, system: &impl System, path: &str) -> Result<Option<Vec<u8>>, String> {
        self.found(self.call(system, &["pull", &self.target(path), "-"], None))
    }

    /// What the entry at `path` is, or `None` when nothing is there, and nothing is copied. `incus file pull --archive` keeps
    /// a final link as a link; into a Node folder that does not exist, it fails before it copies anything, on the first local
    /// call its client makes for the entry: `mkdir` for a folder, `symlink` for a link and `open` for anything else. The
    /// client exits 1 for every failure, so its message is the only sign. A device reads as a file.
    pub(crate) fn kind(&self, system: &impl System, path: &str) -> Result<Option<Kind>, String> {
        self.kind_within(system, path, None)
    }

    /// [`At::kind`], with the pull's client limited to writing files of fewer than `bound` bytes when it is set.
    pub(crate) fn kind_within(&self, system: &impl System, path: &str, bound: Option<u64>) -> Result<Option<Kind>, String> {
        let scratch = Scratch::new(system)?;
        let local = scratch.0.join("none").join("held").display().to_string();
        let Err(error) = self.call_within(system, &["pull", "--archive", &self.target(path), &local], None, bound) else {
            return Err(format!("{path}: a copy into a missing folder succeeded"));
        };
        let failed = |call: &str| error.starts_with(&format!("Error: {call} ")) && error.contains(&format!("{local}: "));
        if failed("mkdir") {
            Ok(Some(Kind::Folder))
        } else if failed("symlink") {
            Ok(Some(Kind::Link))
        } else if failed("open") {
            Ok(Some(Kind::File))
        } else {
            self.found(Err(error)).map(|_| None)
        }
    }

    /// The file at `path` as `incus file pull --archive` keeps it, with its owner and mode, in a private folder on the Node
    /// that is removed again; `None` when nothing is there. The caller has read the entry as a file with [`At::kind`].
    pub(crate) fn held(&self, system: &impl System, path: &str) -> Result<Option<Held>, String> {
        self.archived(system, path, None, |copy| {
            let (uid, gid, mode) = system.owner_of(copy)?;
            let bytes = std::fs::read(copy).map_err(|error| error.to_string())?;
            Ok(Held { sha256: sha256(&bytes), uid, gid, mode })
        })
    }

    /// `read` of the plain file at `path` as `incus file pull --archive` copies it, with its owner and mode, into a private
    /// folder on the Node that is removed again; `None` when nothing is there. The caller has read the entry as a file with
    /// [`At::kind`]. With `bound`, the client writes at most `bound` bytes on the Node: a copy that reaches it, from a file that
    /// large or a device that keeps producing bytes, stops there and fails as larger than the read bound, and its partial
    /// copy goes with the private folder.
    pub(crate) fn archived<R>(&self, system: &impl System, path: &str, bound: Option<u64>, read: impl FnOnce(&Path) -> Result<R, String>) -> Result<Option<R>, String> {
        let scratch = Scratch::new(system)?;
        let copy = scratch.0.join("held");
        let pulled = self.call_within(system, &["pull", "--archive", &self.target(path), &copy.display().to_string()], None, bound);
        if bound.is_some_and(|bound| std::fs::symlink_metadata(&copy).is_ok_and(|meta| meta.len() >= bound)) {
            return Err(format!("{path} is larger than the read bound"));
        }
        if self.found(pulled)?.is_none() {
            return Ok(None);
        }
        if !std::fs::symlink_metadata(&copy).map_err(|error| error.to_string())?.file_type().is_file() {
            return Err(format!("{path} is not a plain file"));
        }
        read(&copy).map(Some)
    }

    /// The uid, gid and mode of the folder at `path`, which the caller has just made, so `--archive` copies it empty.
    pub(crate) fn folder(&self, system: &impl System, path: &str) -> Result<(u32, u32, u32), String> {
        let scratch = Scratch::new(system)?;
        let copy = scratch.0.join("held");
        self.call(system, &["pull", "--archive", &self.target(path), &copy.display().to_string()], None).map_err(|error| format!("{}: {error}", self.instance.name))?;
        if !std::fs::symlink_metadata(&copy).map_err(|error| error.to_string())?.file_type().is_dir() {
            return Err(format!("{path} is not a folder"));
        }
        system.owner_of(&copy)
    }

    /// A call's standard output, or its standard error when it fails.
    fn call(&self, system: &impl System, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, String> {
        self.call_within(system, args, stdin, None)
    }

    /// [`At::call`]; with `bound`, under `prlimit --fsize=<bound>`, so the kernel stops the client's write at `bound` bytes.
    fn call_within(&self, system: &impl System, args: &[&str], stdin: Option<&[u8]>, bound: Option<u64>) -> Result<Vec<u8>, String> {
        let command = match bound {
            Some(bound) => [PRLIMIT.to_owned(), format!("--fsize={bound}:{bound}"), "--".to_owned()].into_iter().chain(self.argv(args)).collect(),
            None => self.argv(args),
        };
        let exit = system.exec(SECONDS, &command, stdin)?;
        if exit.code == Some(0) {
            Ok(exit.stdout)
        } else {
            Err(String::from_utf8_lossy(&exit.stderr).trim().to_owned())
        }
    }

    /// `None` for the one failure `incus file` answers for a missing path: the client exits 1 for every failure, so its
    /// message is the only sign.
    fn found(&self, result: Result<Vec<u8>, String>) -> Result<Option<Vec<u8>>, String> {
        match result {
            Ok(out) => Ok(Some(out)),
            Err(error) if error.ends_with("file does not exist") => Ok(None),
            Err(error) => Err(format!("{}: {error}", self.instance.name)),
        }
    }
}

fn query_value(value: &str) -> String {
    use std::fmt::Write as _;
    value.bytes().fold(String::new(), |mut text, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            text.push(char::from(byte));
        } else {
            let _ = write!(text, "%{byte:02X}");
        }
        text
    })
}

/// Whether Incus 7.0.2 admits `name` as an instance name: 1 to 63 ASCII letters, digits or `-`; no `-` at either end; not a
/// decimal number that fits u64.
pub(crate) fn instance_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.parse::<u64>().is_err()
}

/// Whether Incus 7.0.2 admits `name` as a project name: 1 to 64 bytes; ASCII alphanumeric first and last byte; no Unicode
/// white space anywhere; none of `_`, `/`, `$`, `?`, `&`, `+`, `"`, `'`, a backtick or `*`. `:`, control characters and DEL
/// are admitted.
pub(crate) fn project_name(name: &str) -> bool {
    let alphanumeric = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_alphanumeric);
    (1..=64).contains(&name.len())
        && alphanumeric(name.as_bytes().first())
        && alphanumeric(name.as_bytes().last())
        && !name.chars().any(|c| c.is_whitespace() || PROJECT_REFUSED.contains(c))
}

/// A folder only root can enter, removed with what it holds when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(system: &impl System) -> Result<Self, String> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
        let path = system.path(&format!("{SCRATCH}/incus-file-{}-{}-{nanos}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::DirBuilder::new().mode(0o700).create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
