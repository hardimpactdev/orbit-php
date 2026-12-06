//! `git.merge` and `git.commit`: the two writes of a handoff check in one guest work tree, as its non-root user, with the
//! crate's fixed settings. The merge brings a fetched default head into the work tree only when Git merges it cleanly, through
//! a private index, so a conflict or a refusal leaves the work tree, the index and the branch exactly as they were. The commit
//! records the checked tree as one commit, with the identity and message the order names, and answers the facts that carry an
//! approval to it.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{commit, full_ref, invalid, parse, path, Entry, Failure, Kind, NodeSystem, Ran};

const CODE: &str = "git.write_failed";
/// The longest one merge or tree update may take.
const MERGE_SECONDS: u32 = 600;
/// A conflict names at most this many paths, whose quoted list fits [`CONFLICT_BYTES`], as a conflict at publish does.
const CONFLICT_PATHS: usize = 100;
const CONFLICT_BYTES: usize = 3000;

/// The author and committer of every commit the action writes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    name: String,
    email: String,
}

impl Identity {
    fn settings(&self) -> Result<Vec<String>, Failure> {
        let line = |value: &str| !value.is_empty() && value.len() <= 200 && !value.chars().any(char::is_control);
        if !line(&self.name) || !line(&self.email) || !self.email.contains('@') {
            return Err(invalid("identity"));
        }
        Ok(vec![
            format!("user.name={}", self.name),
            format!("user.email={}", self.email),
            "user.useConfigOnly=true".to_owned(),
            "commit.gpgSign=false".to_owned(),
        ])
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeInput {
    worktree: String,
    at: crate::At,
    /// The full ref of the fetched default head, such as `refs/remotes/origin/main`.
    default_ref: String,
    identity: Identity,
    /// The message of the commit that records uncommitted work before the merge.
    message: String,
    /// The message of the merge commit; `%(default_commit)` in it becomes the default head's commit.
    merge_message: String,
    /// The subtask's start commit: the answer then names the start with the default head merged in (`start_tree`), the base the
    /// default branch's own changes never count against.
    #[serde(default)]
    start: Option<String>,
}

/// What `git.merge` answers. Each answer names `HEAD` and the tree of the work as it was handed off, before the merge, and the
/// default head's commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Merged {
    /// The work already holds the default head: nothing changed.
    Held {
        /// `HEAD` as handed off.
        handed_head: String,
        /// The work tree as handed off, uncommitted work included.
        handed_tree: String,
        /// The default head's commit.
        default_commit: String,
        /// The start with the default head merged in, when the order named a start.
        start_tree: Option<String>,
    },
    /// Git cannot merge the two cleanly: nothing changed.
    Conflict {
        /// `HEAD` as handed off.
        handed_head: String,
        /// The work tree as handed off, uncommitted work included.
        handed_tree: String,
        /// The default head's commit.
        default_commit: String,
        /// The conflicting paths, within the publish bounds.
        conflicting_paths: Vec<String>,
        /// How many more conflicting paths there are.
        conflicting_more: usize,
    },
    /// The work tree, the index and the branch now hold the merge commit.
    Merged {
        /// `HEAD` as handed off.
        handed_head: String,
        /// The work tree as handed off, uncommitted work included.
        handed_tree: String,
        /// The default head's commit.
        default_commit: String,
        /// The merge commit.
        commit: String,
        /// The start with the default head merged in, when the order named a start.
        start_tree: Option<String>,
    },
}

/// Merges the default head into the work tree when clean.
///
/// # Errors
///
/// The input, instance, user or repository is not what the order names; an added path would land on an untracked or ignored
/// file (`git.merge_refused`); or a Git call failed.
pub fn worktree_merge(system: &NodeSystem, input: &Value) -> Result<Merged, Failure> {
    let input: MergeInput = parse(input)?;
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(Some(&input.at), &tree)?;
    let reference = full_ref(&input.default_ref)?.to_owned();
    let start = input.start.as_deref().filter(|start| !start.is_empty()).map(commit).transpose()?.map(str::to_owned);
    let identity = input.identity.settings()?;
    for message in [&input.message, &input.merge_message] {
        if message.len() > 64 * 1024 || message.contains('\0') {
            return Err(invalid("message"));
        }
    }
    let system = &guest(system, &input.at, &tree)?;
    let git_dir = crate::identified(system, CODE, &tree, Kind::WorkTree)?
        .git_dir
        .ok_or_else(|| Failure::new(CODE, "the Git folder is unknown"))?;
    let head = oid(system, &tree, "HEAD^{commit}")?;
    let target = oid(system, &tree, &format!("{reference}^{{commit}}"))?;
    let index = private_index(system, &tree, &git_dir)?;
    let result = merge(system, &tree, &git_dir, &index, &identity, &input, &head, &target);
    remove(system, &tree, &index);
    let start_tree = match (&result, &start) {
        (Ok(Merged::Held { .. } | Merged::Merged { .. }), Some(start)) => Some(start_tree(system, &tree, start, &target)?),
        _ => None,
    };
    result.map(|merged| match merged {
        Merged::Held { handed_head, handed_tree, default_commit, .. } => Merged::Held { handed_head, handed_tree, default_commit, start_tree },
        Merged::Merged { handed_head, handed_tree, default_commit, commit, .. } => {
            Merged::Merged { handed_head, handed_tree, default_commit, commit, start_tree }
        }
        conflict @ Merged::Conflict { .. } => conflict,
    })
}

/// The start with the default head merged in; a conflict keeps Git's tree, with its markers.
fn start_tree(system: &NodeSystem, tree: &Path, start: &str, target: &str) -> Result<String, Failure> {
    let merged = system.run(MERGE_SECONDS, tree, &[], &[], &["merge-tree", "--write-tree", "--no-messages", start, target])?;
    if !matches!(merged.code, Some(0 | 1)) {
        return Err(failed("merge-tree", &merged));
    }
    Ok(commit(String::from_utf8_lossy(&merged.stdout).lines().next().unwrap_or_default().trim())?.to_owned())
}

#[expect(clippy::too_many_arguments, reason = "Keep the merge's admitted inputs explicit")]
fn merge(
    system: &NodeSystem,
    tree: &Path,
    git_dir: &Path,
    index: &str,
    identity: &[String],
    input: &MergeInput,
    head: &str,
    target: &str,
) -> Result<Merged, Failure> {
    let private = system.with_index(index);
    private.bytes(CODE, tree, &["add", "--all"])?;
    let handed_tree = written(&private, tree)?;
    let ancestor = system.git(MERGE_SECONDS, tree, &["merge-base", "--is-ancestor", target, head])?;
    match ancestor.code {
        Some(0) => {
            return Ok(Merged::Held { handed_head: head.to_owned(), handed_tree, default_commit: target.to_owned(), start_tree: None });
        }
        Some(1) => {}
        _ => return Err(failed("merge-base", &ancestor)),
    }
    // The work as it stands, uncommitted files too, as a commit object no ref names yet.
    let mut work = head.to_owned();
    if handed_tree != oid(system, tree, "HEAD^{tree}")? {
        work = commit_tree(system, tree, identity, &input.message, &handed_tree, &[head])?;
    }
    let merged = system.run(MERGE_SECONDS, tree, &[], &[], &["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", &work, target])?;
    let output = String::from_utf8_lossy(&merged.stdout).into_owned();
    match merged.code {
        Some(1) => {
            let (conflicting_paths, conflicting_more) = conflicts(&output);
            return Ok(Merged::Conflict {
                handed_head: head.to_owned(), handed_tree, default_commit: target.to_owned(), conflicting_paths, conflicting_more,
            });
        }
        Some(0) => {}
        _ => return Err(failed("merge-tree", &merged)),
    }
    let merged_tree = commit(output.split('\0').next().unwrap_or_default().trim())?.to_owned();
    let message = input.merge_message.replace("%(default_commit)", target);
    let created = commit_tree(system, tree, identity, &message, &merged_tree, &[&work, target])?;
    refuse_overwrites(system, tree, &work, &created)?;
    // One update of the working tree on the private index, which checks every path before it writes one; then the real index,
    // which already matches the merge, and last the branch.
    let updated = private.run(MERGE_SECONDS, tree, &[], &[], &["read-tree", "-m", "-u", &work, &created])?;
    if updated.code != Some(0) {
        return Err(Failure::new("git.merge_refused", format!("read-tree: {}", updated.stderr.trim())));
    }
    let real = git_dir.join("index").display().to_string();
    let staged = format!("{index}.staged");
    program(system, tree, &["/usr/bin/cp", "--no-dereference", "--", index, &staged])?;
    program(system, tree, &["/usr/bin/mv", "--no-copy", "-T", "--", &staged, &real])?;
    system.bytes(CODE, tree, &["update-ref", "HEAD", &created, head])?;
    Ok(Merged::Merged { handed_head: head.to_owned(), handed_tree, default_commit: target.to_owned(), commit: created, start_tree: None })
}

/// The conflicting paths `merge-tree --name-only -z` names after its tree, each once, within the publish bounds, and how many
/// more there are.
fn conflicts(output: &str) -> (Vec<String>, usize) {
    let mut names: Vec<&str> = Vec::new();
    for name in output.split('\0').skip(1).filter(|name| !name.is_empty()) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut shown = Vec::new();
    let mut used = 2;
    for name in &names {
        let size = serde_json::to_string(name).map_or(usize::MAX, |quoted| quoted.len()) + if shown.is_empty() { 0 } else { 2 };
        if shown.len() == CONFLICT_PATHS || used + size > CONFLICT_BYTES {
            break;
        }
        used += size;
        shown.push((*name).to_owned());
    }
    let more = names.len() - shown.len();
    (shown, more)
}

/// A path the merge adds where an untracked or ignored entry lies refuses: the tree update would replace it.
fn refuse_overwrites(system: &NodeSystem, tree: &Path, work: &str, created: &str) -> Result<(), Failure> {
    let added = system.bytes(CODE, tree, &["diff-tree", "-r", "--no-renames", "--name-only", "-z", "--diff-filter=A", work, created])?;
    let names: Vec<String> = added.split(|byte| *byte == 0).filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned()).collect();
    // `find` with `-maxdepth 0` names each argument that exists, a link included, and never follows one; `./` keeps a name
    // from reading as an option. A missing path makes it exit 1.
    for batch in names.chunks(200) {
        let relative: Vec<String> = batch.iter().map(|name| format!("./{name}")).collect();
        let mut argv = vec!["/usr/bin/find"];
        argv.extend(relative.iter().map(String::as_str));
        argv.extend(["-maxdepth", "0", "-print0"]);
        let ran = system.guest_program(tree, &argv)?;
        if !matches!(ran.code, Some(0 | 1)) && ran.stdout.is_empty() {
            return Err(failed("the path check", &ran));
        }
        if !ran.stdout.is_empty() {
            return Err(Failure::new("git.merge_refused", "an added path lands on an untracked or ignored entry"));
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitInput {
    worktree: String,
    at: crate::At,
    identity: Identity,
    message: String,
    /// Refs whose names start with this prefix record an earlier check's candidate: a clean tree whose HEAD one of them names
    /// makes no commit.
    recorded_prefix: String,
    /// The fetched default head the facts compare with; no facts without it.
    #[serde(default)]
    default_commit: Option<String>,
}

/// What `git.commit` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Committed {
    /// Whether the action made a commit.
    pub committed: bool,
    /// `HEAD` after the action.
    pub commit: String,
    /// Its tree.
    pub tree: String,
    /// With a commit, its parent.
    pub parent: Option<String>,
    /// What carries an approval to the candidate (docs/reference/tasks.md#a-carried-approval); null without a default head, or
    /// in a repository whose history a graft or a shallow boundary rewrites.
    pub merge_facts: Option<MergeFacts>,
}

/// The facts of one candidate against the default head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeFacts {
    /// The commit the candidate wraps: `HEAD` before the action.
    pub wrapped: String,
    /// Its parents.
    pub parents: Vec<String>,
    /// The default head the facts compare with.
    pub default_commit: String,
    /// The parents that the default head holds.
    pub default_parents: Vec<String>,
    /// Whether the wrapped tree is Git's own clean merge of its two parents.
    pub git_merge: bool,
    /// Whether the candidate changes the wrapped tree.
    pub tree_changed: bool,
    /// The merge base of the default head and the candidate.
    pub merge_base: String,
    /// The `git patch-id --stable` of the candidate's diff from that base.
    pub patch_id: Option<String>,
}

/// Records the work tree as the candidate commit.
///
/// # Errors
///
/// The input, instance, user or repository is not what the order names, or a Git call failed.
pub fn worktree_commit(system: &NodeSystem, input: &Value) -> Result<Committed, Failure> {
    let input: CommitInput = parse(input)?;
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(Some(&input.at), &tree)?;
    let identity = input.identity.settings()?;
    let prefix = format!("{}/", full_ref(input.recorded_prefix.trim_end_matches('/'))?);
    let default = input.default_commit.as_deref().map(commit).transpose()?.map(str::to_owned);
    if input.message.len() > 64 * 1024 || input.message.contains('\0') {
        return Err(invalid("message"));
    }
    let system = &guest(system, &input.at, &tree)?;
    let git_dir = crate::identified(system, CODE, &tree, Kind::WorkTree)?
        .git_dir
        .ok_or_else(|| Failure::new(CODE, "the Git folder is unknown"))?;
    system.bytes(CODE, &tree, &["add", "--all"])?;
    let wrapped = oid(system, &tree, "HEAD^{commit}")?;
    let clean = system.git(MERGE_SECONDS, &tree, &["diff", "--cached", "--quiet", "HEAD"])?;
    let recorded = system.bytes(CODE, &tree, &["for-each-ref", "--points-at", "HEAD", "--format=%(refname)", &prefix])?;
    // A clean tree whose HEAD an earlier check recorded makes no commit: its candidate is that HEAD.
    let committed = clean.code != Some(0) || recorded.is_empty();
    if committed {
        let mut settings = identity;
        settings.push("commit.cleanup=verbatim".to_owned());
        let made = system.run(MERGE_SECONDS, &tree, &settings, &[], &[
            "commit", "--allow-empty", "--allow-empty-message", "--cleanup=verbatim", "--quiet", "--no-verify", "-m", &input.message,
        ])?;
        if made.code != Some(0) {
            return Err(failed("commit", &made));
        }
    }
    let candidate = oid(system, &tree, "HEAD^{commit}")?;
    let candidate_tree = oid(system, &tree, "HEAD^{tree}")?;
    let parent = if committed { Some(oid(system, &tree, "HEAD^")?) } else { None };
    let merge_facts = match default {
        Some(default) => facts(system, &tree, &git_dir, &wrapped, &candidate, &default)?,
        None => None,
    };
    Ok(Committed { committed, commit: candidate, tree: candidate_tree, parent, merge_facts })
}

/// The merge facts, read on the canonical objects (`--no-replace-objects`).
fn facts(system: &NodeSystem, tree: &Path, git_dir: &Path, wrapped: &str, candidate: &str, default: &str) -> Result<Option<MergeFacts>, Failure> {
    let read = |args: &[&str]| -> Result<String, Failure> {
        let mut all = vec!["--no-replace-objects"];
        all.extend_from_slice(args);
        Ok(system.text(CODE, tree, &all)?.trim().to_owned())
    };
    if read(&["rev-parse", "--is-shallow-repository"])? != "false" || system.probe(CODE, &git_dir.join("info/grafts"))?.0 != Entry::Missing {
        return Ok(None);
    }
    let parents_of = |commit: &str| -> Result<Vec<String>, Failure> {
        Ok(read(&["rev-list", "--parents", "-n", "1", commit])?.split_whitespace().skip(1).map(str::to_owned).collect())
    };
    if candidate != wrapped && parents_of(candidate)? != [wrapped.to_owned()] {
        return Ok(None);
    }
    let parents = parents_of(wrapped)?;
    let mut default_parents = Vec::new();
    for parent in &parents {
        let ancestor = system.git(MERGE_SECONDS, tree, &["--no-replace-objects", "merge-base", "--is-ancestor", parent, default])?;
        if ancestor.code == Some(0) {
            default_parents.push(parent.clone());
        }
    }
    let wrapped_tree = read(&["rev-parse", &format!("{wrapped}^{{tree}}")])?;
    let git_merge = if let [first, second] = parents.as_slice() {
        let merged = system.git(MERGE_SECONDS, tree, &["--no-replace-objects", "merge-tree", "--write-tree", "--no-messages", first, second])?;
        merged.code == Some(0) && String::from_utf8_lossy(&merged.stdout).lines().next().map(str::trim) == Some(wrapped_tree.as_str())
    } else {
        false
    };
    let merge_base = read(&["merge-base", default, candidate])?;
    let tree_changed = read(&["rev-parse", &format!("{candidate}^{{tree}}")])? != wrapped_tree;
    Ok(Some(MergeFacts {
        wrapped: wrapped.to_owned(), parents, default_commit: default.to_owned(), default_parents, git_merge, tree_changed,
        patch_id: patch_id(system, tree, &merge_base, candidate)?, merge_base,
    }))
}

/// `git diff --no-renames --binary <base> <candidate> | git patch-id --stable`, inside the instance as its user, with the
/// crate's fixed settings on both calls. Only the patch-id leaves the instance.
fn patch_id(system: &NodeSystem, tree: &Path, base: &str, candidate: &str) -> Result<Option<String>, Failure> {
    let directory = tree.display().to_string();
    let mut argv: Vec<String> = vec!["/bin/sh".into(), "-c".into(), r#""$0" "$@" | "$0" patch-id --stable"#.into(), crate::GIT.into()];
    for setting in crate::FIXED.iter().map(|setting| (*setting).to_owned()).chain([format!("safe.directory={directory}")]) {
        argv.push("-c".into());
        argv.push(setting);
    }
    argv.extend(["--no-replace-objects", "-C", &directory, "diff", "--no-renames", "--binary", "--no-ext-diff", "--no-textconv", base, candidate]
        .map(str::to_owned));
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let ran = system.guest_program(tree, &argv)?;
    if ran.code != Some(0) {
        return Err(failed("patch-id", &ran));
    }
    Ok(String::from_utf8_lossy(&ran.stdout).split_whitespace().next().map(str::to_owned))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportInput {
    worktree: String,
    at: crate::At,
    /// The tree or commit to export.
    tree: String,
    /// Where `git archive` writes the tar file first.
    archive: String,
    /// The folder the tree is extracted into; it must not exist yet.
    target: String,
}

/// `git.tree.export`: one tree of a guest repository extracted into a new folder, as the instance's user:
/// `git archive --format=tar --output=<archive> <tree>`, `mkdir <target>`, `tar -x -f <archive> -C <target>`, then the
/// archive goes. Nothing streams through the executor. Paths `export-ignore` names are left out, as `git archive` does.
///
/// # Errors
///
/// The input, instance, user or repository is not what the order names, the target exists, or a call failed.
pub fn tree_export(system: &NodeSystem, input: &Value) -> Result<Value, Failure> {
    let input: ExportInput = parse(input)?;
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(Some(&input.at), &tree)?;
    let oid = commit(&input.tree)?.to_owned();
    let archive = path(&input.archive, "archive")?.display().to_string();
    let target = path(&input.target, "target")?.display().to_string();
    let system = &guest(system, &input.at, &tree)?;
    crate::identified(system, CODE, &tree, Kind::WorkTree)?;
    system.bytes(CODE, &tree, &["archive", "--format=tar", &format!("--output={archive}"), &oid])?;
    let result = (|| {
        program(system, &tree, &["/usr/bin/mkdir", "--", &target])?;
        program(system, &tree, &["/usr/bin/tar", "-x", "-f", &archive, "-C", &target])
    })();
    let _ = system.guest_program(&tree, &["/usr/bin/rm", "-f", "--", &archive]);
    result?;
    Ok(serde_json::json!({"target": target}))
}

fn guest(system: &NodeSystem, at: &crate::At, tree: &Path) -> Result<NodeSystem, Failure> {
    let system = system.targeted(Some(at), None)?;
    if !system.in_guest() {
        return Err(invalid("the action runs only inside an instance"));
    }
    if system.probe(CODE, tree)?.0 != Entry::Folder {
        return Err(Failure::new(CODE, "the work tree is not there"));
    }
    Ok(system)
}

fn oid(system: &NodeSystem, tree: &Path, revision: &str) -> Result<String, Failure> {
    let answer = system.text(CODE, tree, &["rev-parse", "--verify", "--end-of-options", revision])?;
    Ok(commit(answer.trim())?.to_owned())
}

fn written(system: &NodeSystem, tree: &Path) -> Result<String, Failure> {
    let answer = system.text(CODE, tree, &["write-tree"])?;
    Ok(commit(answer.trim())?.to_owned())
}

fn commit_tree(system: &NodeSystem, tree: &Path, identity: &[String], message: &str, of: &str, parents: &[&str]) -> Result<String, Failure> {
    let mut args = vec!["commit-tree", of];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    args.extend(["-m", message]);
    let made = system.run(MERGE_SECONDS, tree, identity, &[], &args)?;
    if made.code != Some(0) {
        return Err(failed("commit-tree", &made));
    }
    Ok(commit(String::from_utf8_lossy(&made.stdout).trim())?.to_owned())
}

/// A private copy of the repository's index beside it, or an empty one.
fn private_index(system: &NodeSystem, tree: &Path, git_dir: &Path) -> Result<String, Failure> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
    let index = git_dir.join(format!("merge-{}-{nanos}.index", std::process::id())).display().to_string();
    let real = git_dir.join("index");
    if system.probe(CODE, &real)?.0 == Entry::File {
        program(system, tree, &["/usr/bin/cp", "--no-dereference", "--", &real.display().to_string(), &index])?;
    } else {
        system.with_index(&index).bytes(CODE, tree, &["read-tree", "--empty"])?;
    }
    Ok(index)
}

fn remove(system: &NodeSystem, tree: &Path, index: &str) {
    let lock = format!("{index}.lock");
    let staged = format!("{index}.staged");
    let _ = system.guest_program(tree, &["/usr/bin/rm", "-f", "--", index, &lock, &staged]);
}

fn program(system: &NodeSystem, tree: &Path, argv: &[&str]) -> Result<(), Failure> {
    let ran = system.guest_program(tree, argv)?;
    if ran.code == Some(0) {
        Ok(())
    } else {
        Err(failed(argv[0], &ran))
    }
}

fn failed(what: &str, ran: &Ran) -> Failure {
    Failure::new(CODE, format!("{what}: exit {:?}: {}", ran.code, ran.stderr.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_conflicts_once_within_the_publish_bounds() {
        let tree = "a".repeat(40);
        let (shown, more) = conflicts(&format!("{tree}\0app/a.php\0app/a.php\0b.txt\0"));
        assert_eq!((shown, more), (vec!["app/a.php".to_owned(), "b.txt".to_owned()], 0));
        let many: String = (0..150).map(|index| format!("p{index}\0")).collect::<Vec<_>>().concat();
        let (shown, more) = conflicts(&format!("{tree}\0{many}"));
        assert_eq!((shown.len(), more), (100, 50));
        let long: String = (0..40).map(|index| format!("{}{index}\0", "x".repeat(100))).collect::<Vec<_>>().concat();
        let (shown, more) = conflicts(&format!("{tree}\0{long}"));
        assert!(shown.len() < 40 && shown.len() + more == 40);
    }

    #[test]
    fn refuses_a_bad_identity_and_runs_only_in_an_instance() {
        let bad = Identity { name: "Name\nInjected".into(), email: "a@b".into() };
        assert!(bad.settings().is_err());
        let system = NodeSystem::new("/nonexistent");
        let input = serde_json::json!({"worktree": "/srv/workspace", "at": {"instance": {"project": "p", "name": "n"}, "user": "agent"},
            "default_ref": "refs/remotes/origin/main", "identity": {"name": "N", "email": "n@example.test"}, "message": "m", "merge_message": "m"});
        assert!(worktree_merge(&system, &serde_json::json!({"worktree": "/srv/workspace"})).is_err());
        assert!(worktree_merge(&system, &input).is_err());
    }
}
