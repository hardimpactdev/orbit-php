//! The two guest writes of a task check that the base runs need (`guest.file.write`, `guest.dir.stage`). Every write runs as
//! the check's own account inside the verified guest, through the Node's Incus exec API, with a fixed argument list and no
//! shell: the executor runs as host root, which cannot create files on the guest's user-namespace mounts, and a guest program
//! run as the account can change only what that account could. Discovery is native and read only, through the guest's root.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::OwnedFd;
use std::time::Duration;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::at::At;
use crate::{invalid, BlobRef, Failure, System};

const LIMIT: Duration = Duration::from_secs(600);

/// One fixed guest program as the account: its folder, its argument list and its stdin.
type Exec<'a> = dyn Fn(&str, &[String], Option<&[u8]>) -> Result<crate::Exit, Failure> + 'a;
/// The most links of the dependency closure the stage rewrites; more refuses.
const LINKS: usize = 10_000;
/// The most paths one guest program takes as arguments.
const BATCH: usize = 500;

fn failed(detail: impl Into<String>) -> Failure {
    Failure::new("guest.stage_failed", detail)
}

/// An absolute path with no `.` or `..` part, no empty part and no control character.
fn absolute(path: &str) -> bool {
    path.len() > 1
        && path.starts_with('/')
        && !path.ends_with('/')
        && !path.chars().any(char::is_control)
        && path[1..].split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A relative path with no `..` part: `.` alone names the folder itself.
fn relative(path: &str) -> bool {
    path == "."
        || (!path.is_empty()
            && !path.starts_with('/')
            && !path.chars().any(char::is_control)
            && path.split('/').all(|part| !part.is_empty() && part != "." && part != ".."))
}

fn account(uid: u32, gid: u32) -> Result<(), Failure> {
    if uid < 1000 || gid < 1000 || [u32::MAX, 65534].contains(&uid) {
        return Err(invalid("account"));
    }
    Ok(())
}

/// One fixed program inside the guest as the account, in `cwd`, with `stdin`; its exit.
fn run(system: &impl System, at: &At, uid: u32, gid: u32, cwd: &str, argv: &[String], stdin: Option<&[u8]>) -> Result<crate::Exit, Failure> {
    let command = orbit_executor_incus::LocalCommand { argv, uid, gid, cwd, stdin, max_output: 4 * 1024 * 1024 };
    system.local_incus().exec(at.project(), at.name(), &command, LIMIT).map_err(failed)
}

fn ran(exit: &crate::Exit, what: &str) -> Result<(), Failure> {
    if exit.code == Some(0) {
        Ok(())
    } else {
        Err(failed(format!("{what}: exit {:?}: {}", exit.code, String::from_utf8_lossy(&exit.stderr).trim())))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    at: At,
    uid: u32,
    gid: u32,
    /// The folder the file must lie in, such as the check's scratch.
    folder: String,
    /// The file's name in that folder.
    name: String,
    content: BlobRef,
}

/// `guest.file.write`: one file of the check, its bytes a content-store blob, written by the account with `dd of=<path>
/// status=none` from stdin. Answers the bytes written.
///
/// # Errors
///
/// The input, the blob or the guest is not what the order names, or the write failed.
pub fn guest_file_write(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let write: Write = serde_json::from_value(input.clone()).map_err(|_| invalid("guest file write input"))?;
    account(write.uid, write.gid)?;
    if !write.at.valid() || !absolute(&write.folder) || write.name.contains('/') || !relative(&write.name) || write.name == "." {
        return Err(invalid("guest file write input"));
    }
    let bytes = write.content.bytes(system)?;
    if bytes.len() > 64 * 1024 {
        return Err(invalid("content larger than 64 KiB"));
    }
    let path = format!("{}/{}", write.folder, write.name);
    let argv = crate::strings(&["/usr/bin/dd", &format!("of={path}"), "status=none"]);
    ran(&run(system, &write.at, write.uid, write.gid, &write.folder, &argv, Some(&bytes))?, "dd")?;
    Ok(json!({"path": path, "bytes": bytes.len()}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    at: At,
    uid: u32,
    gid: u32,
    /// The copy's work tree: the source of the dependencies and the overlay.
    root: String,
    /// The exported start tree.
    base: String,
    /// The new folder: a copy of `base` with the copy's installed dependencies and the overlay.
    target: String,
    /// The deliverable's folder, relative to the work tree.
    directory: String,
    /// The deliverable's `paths`, relative to the work tree, copied over the base.
    #[serde(default)]
    paths: Vec<String>,
}

/// `guest.dir.stage`: `target` becomes a reflink copy of `base`, with the copy's installed dependency closure (`vendor`,
/// `node_modules`, ignored install roots and the checkout-local folders they link to) and the deliverable's `paths`. Links
/// with an absolute target are rewritten to point inside `target`; relative ones survive the copy. Answers whether the overlay
/// and the deliverable's folder are there.
///
/// # Errors
///
/// The input or the guest is not what the order names, a dependency resolves outside the work tree
/// A dependency that resolves outside the work tree, or a closure of more than 10,000 links, answers
/// `{"refused": "guest.stage_outside" | "guest.stage_links"}`.
pub fn guest_dir_stage(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let stage: Stage = serde_json::from_value(input.clone()).map_err(|_| invalid("guest stage input"))?;
    account(stage.uid, stage.gid)?;
    if !stage.at.valid() || ![&stage.root, &stage.base, &stage.target].iter().all(|path| absolute(path))
        || !relative(&stage.directory) || !stage.paths.iter().all(|path| relative(path) && path != ".")
        || stage.target.starts_with(&format!("{}/", stage.root)) || stage.base.starts_with(&format!("{}/", stage.root))
    {
        return Err(invalid("guest stage input"));
    }
    let guest = stage.at.guest(system).map_err(failed)?;
    let exec = |cwd: &str, argv: &[String], stdin: Option<&[u8]>| run(system, &stage.at, stage.uid, stage.gid, cwd, argv, stdin);
    let copy = exec("/", &crate::strings(&["/usr/bin/cp", "-a", "--reflink=auto", "--", &stage.base, &stage.target]), None)?;
    ran(&copy, "cp base")?;
    let closure = match closure(&guest, &stage, &exec) {
        Ok(closure) => closure,
        // A dependency outside the work tree, or too many links, is the check's answer, not a failed step.
        Err(refusal) if matches!(refusal.code, "guest.stage_outside" | "guest.stage_links") => {
            return Ok(json!({"refused": refusal.code, "detail": refusal.detail}));
        }
        Err(failure) => return Err(failure),
    };
    for batch in closure.copied.chunks(BATCH) {
        let mut argv = crate::strings(&["/usr/bin/cp", "-a", "--reflink=auto", "--parents", "-t", &stage.target, "--"]);
        argv.extend(batch.iter().cloned());
        ran(&exec(&stage.root, &argv, None)?, "cp dependencies")?;
    }
    if !closure.rewrites.is_empty() {
        let mut pairs = Vec::new();
        for (link, target) in &closure.rewrites {
            pairs.extend_from_slice(target.as_bytes());
            pairs.push(0);
            pairs.extend_from_slice(format!("{}/{link}", stage.target).as_bytes());
            pairs.push(0);
        }
        let argv = crate::strings(&["/usr/bin/xargs", "-0", "-n", "2", "--", "/usr/bin/ln", "-sfn", "--"]);
        ran(&exec("/", &argv, Some(&pairs))?, "ln")?;
    }
    let overlay = if stage.paths.is_empty() {
        true
    } else {
        let mut argv = crate::strings(&["/usr/bin/cp", "-p", "--parents", "-t", &stage.target, "--"]);
        argv.extend(stage.paths.iter().cloned());
        exec(&stage.root, &argv, None)?.code == Some(0)
    };
    let folder = if stage.directory == "." { stage.target.clone() } else { format!("{}/{}", stage.target, stage.directory) };
    let directory = kind(guest.root(), &folder) == Some(FileType::Directory);
    stage.at.still(system, &guest).map_err(failed)?;
    Ok(json!({"overlay": if overlay { "ok" } else { "failed" }, "directory": directory, "links": closure.rewrites.len()}))
}

struct Closure {
    /// The dependency folders to copy, relative to the work tree, none inside another.
    copied: Vec<String>,
    /// Each link to rewrite, relative to the work tree, and its new relative target.
    rewrites: BTreeMap<String, String>,
}

/// The installed dependency closure of the deliverable's folder, round by round: each round asks one `git check-ignore` which
/// projects are themselves ignored install roots, finds their `vendor` and `node_modules` up to the work tree, resolves them
/// and every link inside them with one `realpath` as the account, and follows each link target as the next round's project.
fn closure(
    guest: &crate::guest::Guest,
    stage: &Stage,
    exec: &Exec<'_>,
) -> Result<Closure, Failure> {
    let root = stage.root.as_str();
    let inside = |path: &str| path == root || path.starts_with(&format!("{root}/"));
    let mut pending = vec![if stage.directory == "." { root.to_owned() } else { format!("{root}/{}", stage.directory) }];
    let (mut visited, mut copied) = (BTreeSet::new(), BTreeSet::<String>::new());
    let mut links: BTreeMap<String, String> = BTreeMap::new();
    let covered = |copied: &BTreeSet<String>, path: &str| copied.iter().any(|done| path == done || path.starts_with(&format!("{done}/")));
    while !pending.is_empty() {
        let projects: Vec<String> = pending.drain(..).filter(|project| visited.insert(project.clone()) && !covered(&copied, project)).collect();
        if projects.is_empty() {
            break;
        }
        // One check-ignore for the whole round: an ignored project is an installation itself.
        let mut stdin = Vec::new();
        for project in &projects {
            stdin.extend_from_slice(project.strip_prefix(&format!("{root}/")).unwrap_or(".").as_bytes());
            stdin.push(0);
        }
        let ignore = exec(root, &check_ignore(root), Some(&stdin))?;
        if !matches!(ignore.code, Some(0 | 1)) {
            return Err(failed(format!("check-ignore: exit {:?}", ignore.code)));
        }
        let ignored: BTreeSet<String> = ignore.stdout.split(|byte| *byte == 0).filter(|name| !name.is_empty())
            .map(|name| format!("{root}/{}", String::from_utf8_lossy(name))).collect();
        let mut installations = Vec::new();
        for project in &projects {
            if ignored.contains(project) {
                installations.push(project.clone());
            }
            let mut parent = Some(project.as_str());
            while let Some(folder) = parent.filter(|folder| inside(folder)) {
                for name in ["vendor", "node_modules"] {
                    let dependency = format!("{folder}/{name}");
                    if kind_following(guest.root(), &dependency) == Some(FileType::Directory) {
                        installations.push(dependency);
                    }
                }
                parent = folder.rsplit_once('/').map(|(up, _)| up).filter(|up| !up.is_empty());
            }
        }
        installations.retain(|installation| !covered(&copied, installation));
        installations.sort();
        installations.dedup();
        let resolved = realpath(exec, &installations)?;
        let mut found = Vec::new();
        for (installation, real) in installations.iter().zip(&resolved) {
            if !inside(real) {
                return Err(Failure::new("guest.stage_outside", format!("{installation} resolves outside the work tree")));
            }
            copied.insert(installation.clone());
            if real != installation {
                copied.insert(real.clone());
                links.insert(installation.clone(), real.clone());
            }
            walk(guest.root(), real, &mut found, LINKS + 1)?;
        }
        if found.len() + links.len() > LINKS {
            return Err(Failure::new("guest.stage_links", "the dependency closure holds more than 10000 links"));
        }
        for (link, target) in found.iter().zip(realpath(exec, &found)?) {
            if !inside(&target) {
                return Err(Failure::new("guest.stage_outside", format!("{link} resolves outside the work tree")));
            }
            links.insert(link.clone(), target.clone());
            pending.push(target);
        }
    }
    let tops: Vec<String> = copied.iter().filter(|path| !copied.iter().any(|other| other != *path && path.starts_with(&format!("{other}/"))))
        .filter_map(|path| path.strip_prefix(&format!("{root}/")).map(str::to_owned)).collect();
    // Only a link with an absolute target needs a new one: a relative link keeps pointing inside the staged tree.
    let mut rewrites = BTreeMap::new();
    for (link, target) in links {
        let Some(relative_link) = link.strip_prefix(&format!("{root}/")) else { continue };
        let Some(raw) = read_link(guest.root(), &link) else { continue };
        if !raw.starts_with('/') {
            continue;
        }
        let Some(relative_target) = target.strip_prefix(&format!("{root}/")).or((target == root).then_some("")) else { continue };
        rewrites.insert(relative_link.to_owned(), relative_from(relative_link, relative_target));
    }
    Ok(Closure { copied: tops, rewrites })
}

/// Git as the account, with the fixed settings: no hook, no filesystem monitor, no configured program, and only this work tree
/// trusted.
/// One `git check-ignore` of NUL-separated paths on stdin. `--no-literal-pathspecs` is a global option, so it comes before the
/// subcommand: after it, Git refuses the call (exit 129).
fn check_ignore(root: &str) -> Vec<String> {
    git(root, &["--no-literal-pathspecs", "check-ignore", "--stdin", "-z"])
}

fn git(root: &str, subcommand: &[&str]) -> Vec<String> {
    let mut argv = crate::strings(&[
        "/usr/bin/git", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false",
        "-c", "core.pager=cat", "-c", "core.sshCommand=/bin/false", "-c", "core.askPass=/bin/false", "-c", "diff.external=",
        "-c", "credential.helper=", "-c", "protocol.allow=never", "-c", &format!("safe.directory={root}"), "-C", root,
    ]);
    argv.extend(subcommand.iter().map(|arg| (*arg).to_owned()));
    argv
}

/// Each path's canonical form in the guest, one `realpath` as the account per batch: the whole link chain resolved, as the
/// guest itself resolves it.
fn realpath(exec: &Exec<'_>, paths: &[String]) -> Result<Vec<String>, Failure> {
    let mut resolved = Vec::with_capacity(paths.len());
    for batch in paths.chunks(BATCH) {
        let mut argv = crate::strings(&["/usr/bin/realpath", "-z", "-m", "--"]);
        argv.extend(batch.iter().cloned());
        let answer = exec("/", &argv, None)?;
        ran(&answer, "realpath")?;
        let names: Vec<String> = answer.stdout.split(|byte| *byte == 0).filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned()).collect();
        if names.len() != batch.len() {
            return Err(failed("realpath answered another count"));
        }
        resolved.extend(names);
    }
    Ok(resolved)
}

fn relative_path(path: &str) -> &str {
    path.trim_start_matches('/')
}

/// The folder that holds `path` and the final name, the folder resolved inside the guest's root (`RESOLVE_IN_ROOT`): every
/// link on the way resolves as the guest resolves it, never against the executor's own root.
fn parent(root: &OwnedFd, path: &str) -> Option<(OwnedFd, String)> {
    let (folder, leaf) = relative_path(path).rsplit_once('/').unwrap_or(("", relative_path(path)));
    let folder = if folder.is_empty() { "." } else { folder };
    let opened = rustix::fs::openat2(root, folder, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty(), rustix::fs::ResolveFlags::IN_ROOT).ok()?;
    Some((opened, leaf.to_owned()))
}

/// The type of the entry at `path` in the guest, not following a final link; `None` when it is missing or unreachable.
fn kind(root: &OwnedFd, path: &str) -> Option<FileType> {
    let (folder, leaf) = parent(root, path)?;
    rustix::fs::statat(&folder, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW).ok().map(|stat| FileType::from_raw_mode(stat.st_mode))
}

/// The type of what `path` names in the guest, following links inside the guest's root.
fn kind_following(root: &OwnedFd, path: &str) -> Option<FileType> {
    let entry = rustix::fs::openat2(root, relative_path(path), OFlags::PATH | OFlags::CLOEXEC, Mode::empty(), rustix::fs::ResolveFlags::IN_ROOT).ok()?;
    rustix::fs::fstat(&entry).ok().map(|stat| FileType::from_raw_mode(stat.st_mode))
}

fn read_link(root: &OwnedFd, path: &str) -> Option<String> {
    let (folder, leaf) = parent(root, path)?;
    rustix::fs::readlinkat(&folder, leaf.as_str(), Vec::new()).ok().map(|target| target.to_string_lossy().into_owned())
}

/// Every link under `folder`, never descending through a link, at most `limit`.
fn walk(root: &OwnedFd, folder: &str, found: &mut Vec<String>, limit: usize) -> Result<(), Failure> {
    let mut pending = vec![folder.to_owned()];
    while let Some(current) = pending.pop() {
        let opened = parent(root, &current).map(|(folder, leaf)| {
            rustix::fs::openat(&folder, leaf.as_str(), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
        });
        let directory = match opened.unwrap_or(Err(Errno::NOENT)) {
            Ok(directory) => directory,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
            Err(error) => return Err(failed(format!("{current}: {error}"))),
        };
        let entries = rustix::fs::Dir::read_from(&directory).map_err(|error| failed(format!("{current}: {error}")))?;
        for entry in entries {
            let entry = entry.map_err(|error| failed(format!("{current}: {error}")))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "." || name == ".." {
                continue;
            }
            let path = format!("{current}/{name}");
            match entry.file_type() {
                FileType::Symlink => {
                    found.push(path);
                    if found.len() >= limit {
                        return Ok(());
                    }
                }
                FileType::Directory => pending.push(path),
                FileType::Unknown => match kind(root, &path) {
                    Some(FileType::Symlink) => found.push(path),
                    Some(FileType::Directory) => pending.push(path),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}

/// The relative target from the folder of `link` to `target`, both relative to the same root.
fn relative_from(link: &str, target: &str) -> String {
    let from: Vec<&str> = link.split('/').collect();
    let from = &from[..from.len().saturating_sub(1)];
    let to: Vec<&str> = target.split('/').filter(|part| !part.is_empty()).collect();
    let common = from.iter().zip(&to).take_while(|(left, right)| left == right).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_validated_before_any_program_runs() {
        assert!(absolute("/tmp/orbit-task-check-a/base-0"));
        for bad in ["tmp/x", "/tmp/../etc", "/tmp/./x", "/", "/tmp/x/", "/tmp/\nx"] {
            assert!(!absolute(bad), "{bad}");
        }
        assert!(relative(".") && relative("app/Models") && !relative("../x") && !relative("/x") && !relative("a/../b"));
        assert!(account(0, 1000).is_err() && account(65534, 1000).is_err() && account(1000, 1000).is_ok());
    }

    #[test]
    fn the_check_ignore_call_is_one_git_accepts() {
        let repo = tempfile::tempdir().expect("repo");
        let root = repo.path().to_str().expect("utf-8").to_owned();
        assert!(std::process::Command::new("git").args(["init", "-q", &root]).status().expect("git init").success());
        std::fs::write(repo.path().join(".gitignore"), "vendor/\n").expect("gitignore");
        std::fs::create_dir_all(repo.path().join("vendor")).expect("vendor");
        std::fs::create_dir_all(repo.path().join("web")).expect("web");
        let argv = check_ignore(&root);
        let mut child = std::process::Command::new("git").args(&argv[1..]).stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped()).spawn().expect("git check-ignore");
        std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), b"vendor\0.\0web\0").expect("stdin");
        let done = child.wait_with_output().expect("output");
        assert_eq!((done.status.code(), done.stdout), (Some(0), b"vendor\0".to_vec()));
    }

    #[test]
    fn rewritten_links_point_inside_the_staged_tree() {
        assert_eq!(relative_from("node_modules/pkg", "packages/pkg"), "../packages/pkg");
        assert_eq!(relative_from("vendor/orbit/lib", "lib"), "../../lib");
        assert_eq!(relative_from("vendor", "cache/vendor"), "cache/vendor");
    }
}
