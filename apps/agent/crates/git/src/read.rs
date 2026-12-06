//! `git.worktree.read`: the state of one work tree, read only.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    entries, full_ref, head_branch, head_branch_decoded, parse, path, resolve, BlobRef, Decoding,
    Failure, NodeSystem,
};

const CODE: &str = "git.read_failed";
/// How many paths `untracked_except` and how many commits `stashes_except` may name.
const EXCEPT: usize = 10_000;
/// How many untracked paths the options keep room for before modified paths take the bound: as many as main names.
const RESERVED: usize = 5;
/// How many entries `heads_bound` may ask for first, and how many branches and stash commits it may name.
const FIRST: usize = 100;
const NAMED_HEADS: usize = 16;
const NAMED_STASHES: usize = 256;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    worktree: String,
    /// A full ref to count `ahead` and `behind` against.
    #[serde(default)]
    against: Option<String>,
    /// The instance and user Git runs as, instead of the Node.
    #[serde(default, deserialize_with = "crate::given")]
    at: Option<crate::At>,
    #[serde(default, deserialize_with = "crate::given")]
    account: Option<crate::HostAccount>,
    /// The non-root account Git runs as on the Node.
    #[serde(default, deserialize_with = "crate::given")]
    user: Option<crate::HostUser>,
    /// The read's budget, 1 ms to 10 s: every call is killed at it.
    #[serde(default, deserialize_with = "crate::given")]
    budget_ms: Option<u64>,
    /// Detect renames, and copies where the repository asks, as `git status --porcelain=v1` does, so each is one path.
    #[serde(default)]
    renames: bool,
    /// Answer only `HEAD`, its branch, whether that branch exists, the top folder and the counts, naming no path or other
    /// branch.
    #[serde(default)]
    counts_only: bool,
    /// Also return the committed tree of the HEAD reported by `counts_only`.
    #[serde(default, deserialize_with = "head_tree_requested")]
    head_tree: HeadTree,
    /// Also tell whether an index entry has skip-worktree or assume-unchanged set.
    #[serde(default)]
    index_flags: bool,
    /// Compare the configured origin against this normalized host/path and check for index gitlinks.
    #[serde(default, deserialize_with = "crate::given")]
    source_identity: Option<String>,
    /// Decode paths, branch names and stash labels as UTF-8 with U+FFFD instead of failing, and answer `heads` as a list
    /// of pairs, so two names that decode alike stay two entries.
    #[serde(default, deserialize_with = "name_decoding")]
    lossy_names: Decoding,
    /// Paths that `untracked` leaves out, compared after the read's own decoding: a list, or a blob of a JSON list.
    #[serde(default, deserialize_with = "crate::given")]
    untracked_except: Option<Except>,
    /// Answer `heads` and `stashes` as counts with their first entries and the entries named here.
    #[serde(default, deserialize_with = "crate::given")]
    heads_bound: Option<HeadsBound>,
    /// Stash commits whose entries `stashes` leaves out, before any bound: a list, or a blob of a JSON list.
    #[serde(default, deserialize_with = "crate::given")]
    stashes_except: Option<Except>,
    /// A page of all untracked paths, including ignored entries, with directory markers and original bytes.
    #[serde(default, deserialize_with = "crate::given")]
    others_page: Option<OthersPage>,
    /// Paths relative to the work tree whose index entry the read answers, 1 to 16 (feature `git.worktree.tracked`): only
    /// whether Git tracks each, with no other read.
    #[serde(default, deserialize_with = "crate::given")]
    tracked: Option<Vec<String>>,
    /// The file of ignore patterns every call reads as `core.excludesFile`, an absolute path (feature
    /// `git.worktree.excludes_file`).
    #[serde(default, deserialize_with = "crate::given")]
    excludes_file: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum HeadTree {
    #[default]
    Omit,
    Include,
}

fn head_tree_requested<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HeadTree, D::Error> {
    Ok(if bool::deserialize(deserializer)? {
        HeadTree::Include
    } else {
        HeadTree::Omit
    })
}

fn name_decoding<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Decoding, D::Error> {
    Ok(if bool::deserialize(deserializer)? {
        Decoding::Lossy
    } else {
        Decoding::Exact
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OthersPage {
    #[serde(default)]
    skip: usize,
    limit: usize,
}

/// The paths of `untracked_except`, or the commits of `stashes_except`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Except {
    Listed(Vec<String>),
    Blob(BlobRef),
}

/// What `heads_bound` answers besides the counts.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeadsBound {
    /// How many branches and stash entries to list first, each in Git's order.
    first: usize,
    /// Full refs under `refs/heads/` whose entries are answered wherever they are.
    #[serde(default)]
    heads: Vec<String>,
    /// Stash commits whose entries are answered wherever they are.
    #[serde(default)]
    stashes: Vec<String>,
}

/// The paths of one list, in Git's order, each exactly as Git names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// How many paths the work tree has in this list.
    pub count: u32,
    /// Those that fit the answer's byte bound, in Git's order.
    pub paths: Vec<String>,
    /// Whether `paths` holds fewer than `count`.
    pub truncated: bool,
}

/// One stash entry: its commit and its reflog label, such as `stash@{0}: WIP on main: …`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stash {
    /// The stash commit.
    pub commit: String,
    /// The reflog selector and subject; a byte that is not UTF-8 reads as U+FFFD, as it is only shown.
    pub label: String,
}

/// One ref under `refs/heads/` and the commit it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Head {
    /// The full name.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The commit.
    pub commit: String,
}

/// The branches of a full read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Heads {
    /// Every branch by its full name exactly as Git holds it.
    Mapped(BTreeMap<String, String>),
    /// With `lossy_names`: every branch in Git's order, by its decoded name.
    Listed(Vec<Head>),
    /// With `heads_bound`.
    Bounded(Bounded<Head>),
}

/// The stash entries of a full read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Stashes {
    /// Every entry, newest first.
    Listed(Vec<Stash>),
    /// With `heads_bound`.
    Bounded(Bounded<Stash>),
}

/// A bounded list: how many entries there are, the first ones and the ones the order names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bounded<T> {
    /// How many entries the work tree holds.
    pub count: u32,
    /// The first `first` of them, in Git's order.
    pub first: Vec<T>,
    /// Every entry the order names, in Git's order, wherever it stands.
    pub named: Vec<T>,
}

/// What one work tree holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Worktree {
    /// Nothing is at the path.
    Absent,
    /// With `tracked`: whether the index holds each named path.
    #[serde(rename = "present")]
    Tracked { tracked: BTreeMap<String, bool> },
    /// One page of the untracked entries as named by Git.
    Others {
        entries_hex: Vec<String>,
        next_skip: Option<usize>,
    },
    /// A work tree is there.
    Present {
        /// The commit `HEAD` names, `None` before the first commit.
        head: Option<String>,
        /// The branch `HEAD` names itself, `None` when `HEAD` is detached.
        branch: Option<String>,
        /// Tracked paths with a staged change.
        staged: u32,
        /// Tracked paths with an unstaged change.
        unstaged: u32,
        /// Listed with a merge conflict.
        unmerged: u32,
        /// Tracked paths that differ from `HEAD`, in the index or the work tree.
        modified: Listed,
        /// Only with `renames`: each path of `modified` that Git found renamed or copied, and the path it came from.
        #[serde(skip_serializing_if = "Option::is_none")]
        renamed_from: Option<BTreeMap<String, String>>,
        /// Untracked files that are not ignored.
        untracked: Listed,
        /// The stash's reflog, newest first.
        stashes: Stashes,
        /// Every ref under `refs/heads/`, by its full name exactly as Git holds it, and the commit it names.
        heads: Heads,
        /// Commits on `HEAD` that `against` lacks, only when asked.
        #[serde(skip_serializing_if = "Option::is_none")]
        ahead: Option<u32>,
        /// Commits on `against` that `HEAD` lacks, only when asked.
        #[serde(skip_serializing_if = "Option::is_none")]
        behind: Option<u32>,
    },
    /// A work tree is there, read with `counts_only`: no path, stash label or other branch is named.
    #[serde(rename = "present")]
    Counted {
        /// The commit `HEAD` names, `None` before the first commit.
        head: Option<String>,
        /// The committed tree of the observed head, when requested and present.
        #[serde(skip_serializing_if = "Option::is_none")]
        head_tree: Option<String>,
        /// The branch `HEAD` names, as `symbolic-ref --short` abbreviates it: `heads/<name>` where another ref, such as a
        /// tag, holds the short name. Only Git's line terminator is dropped, so white space in the name stays. `None` when
        /// `HEAD` is detached.
        branch: Option<String>,
        /// Whether the exact, untrimmed ref `HEAD` names exists under `refs/heads/`; `false` when `HEAD` is detached or unborn.
        branch_exists: bool,
        /// The work tree's top folder as `rev-parse --show-toplevel` prints it.
        toplevel: String,
        /// How many tracked paths differ from `HEAD`, in the index or the work tree, counted as `modified.count` is.
        modified: u32,
        /// How many untracked files are not ignored.
        untracked: u32,
        /// How many entries the stash's reflog holds.
        stashes: u32,
        /// Whether skip-worktree or assume-unchanged can hide a tracked change, when asked.
        #[serde(skip_serializing_if = "Option::is_none")]
        hidden_index_flags: Option<bool>,
        /// Match to the supplied repository identity. The configured URL is never returned.
        #[serde(skip_serializing_if = "Option::is_none")]
        origin_matches: Option<bool>,
        /// Whether the index has any gitlinks. Any recursive submodule has a top-level gitlink.
        #[serde(skip_serializing_if = "Option::is_none")]
        has_gitlinks: Option<bool>,
    },
}

/// Reads one work tree. Every call takes no lock (`--no-optional-locks`) and refreshes no index, and an active split index
/// refuses, so the read writes no file. A symbolic branch, `HEAD` naming one, or a symbolic `against` refuses. A path or a
/// branch name that is not UTF-8 fails the read instead of being changed, unless `lossy_names` asks for U+FFFD. With
/// `counts_only` only `HEAD`'s own branch is read and no path is decoded, so neither another branch nor a path can refuse
/// it.
///
/// # Errors
///
/// `git.input_invalid`, `git.ref_symbolic`, `git.repository_refused` or `git.read_failed`, also for a path that is there
/// but is no work tree's own folder.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn worktree_read(system: &NodeSystem, input: &Value) -> Result<Worktree, Failure> {
    let input: ReadInput = parse(input)?;
    let tree = path(&input.worktree, "worktree")?;
    crate::trustable(input.at.as_ref(), &tree)?;
    let against = input.against.as_deref().map(full_ref).transpose()?;
    if input.counts_only && against.is_some() {
        return Err(crate::invalid("against does not go with counts_only"));
    }
    if input.head_tree == HeadTree::Include && !input.counts_only {
        return Err(crate::invalid("head_tree requires counts_only"));
    }
    if input.index_flags && !input.counts_only {
        return Err(crate::invalid("index_flags requires counts_only"));
    }
    if input.source_identity.is_some() && !input.counts_only {
        return Err(crate::invalid("source_identity requires counts_only"));
    }
    let excludes_file = input
        .excludes_file
        .as_deref()
        .map(|file| crate::path(file, "excludes_file"))
        .transpose()?;
    if let Some(paths) = input.tracked.as_ref() {
        if !(1..=16).contains(&paths.len()) || !paths.iter().all(|path| relative_name(path)) || input.against.is_some()
            || input.counts_only || input.renames || input.optioned() || input.others_page.is_some() || input.excludes_file.is_some()
        {
            return Err(crate::invalid("tracked: 1 to 16 relative paths, and no other read options"));
        }
    }
    if let Some(page) = input.others_page.as_ref() {
        if !(1..=128).contains(&page.limit) || input.account.is_none() || input.budget_ms.is_none()
            || input.against.is_some() || input.counts_only || input.renames || input.optioned()
            || input.excludes_file.is_some()
        {
            return Err(crate::invalid("others_page requires a host account and budget, a limit from 1 to 128, and no other read options"));
        }
    }
    let user;
    let system = if let Some(host_user) = &input.user {
        user = host_user.apply(system, input.at.as_ref())?;
        &user
    } else {
        system
    };
    let (except, stashes_except) = options(system, &input)?;
    let system = &system
        .checkout_account(input.account.as_ref(), input.at.as_ref())?
        .targeted(input.at.as_ref(), input.budget_ms)?
        .excluding(excludes_file.as_deref());
    if system.probe(CODE, &tree)?.0 == crate::Entry::Missing {
        return Ok(Worktree::Absent);
    }
    let identity = crate::identified(system, CODE, &tree, crate::Kind::WorkTree)?;
    if split_index(system, &tree, identity.git_dir)? {
        return Err(Failure::new(
            "git.repository_refused",
            "the work tree uses a split index",
        ));
    }
    if let Some(paths) = &input.tracked {
        return tracked(system, &tree, paths);
    }
    if let Some(page) = input.others_page {
        let system = system.capped(crate::tree::MAX_CAPTURE);
        let bytes = system.bytes(CODE, &tree, &["ls-files", "-z", "--others", "--directory"])?;
        let (entries_hex, next_skip) = crate::tree::page(&system, &bytes, page.skip, page.limit, CODE)?;
        return Ok(Worktree::Others { entries_hex, next_skip });
    }
    if input.counts_only {
        return counted(system, &tree, &input);
    }
    let decoding = input.lossy_names;
    let branch = head_branch_decoded(system, CODE, &tree, decoding)?;
    // With `renames`, the status read takes no rename flag, so Git applies the repository's own `status.renames`, then
    // `diff.renames`, then its default (renames, no copies), exactly as `git status --porcelain=v1` does.
    let status = system.bytes(CODE, &tree, &status_args(&input))?;
    let Status {
        head,
        staged,
        unstaged,
        unmerged,
        mut modified,
        untracked,
    } = listed(&status)?;
    let optioned = input.optioned();
    if optioned {
        // Porcelain v1's order, which main reads: every tracked path sorted by its raw bytes, a conflict among the rest.
        modified.sort_by(|left, right| left.0.cmp(right.0));
    }
    // Branches first, then stashes, as before the options: a failure of either answers as it did.
    let heads = heads(system, &tree, decoding)?;
    let mut stashes = stashes(system, &tree)?;
    stashes.retain(|stash| !stashes_except.contains(&stash.commit));
    let (heads, stashes) = shaped(heads, stashes, &input)?;
    let (ahead, behind) = match (against, &head) {
        (Some(against), Some(_)) => counts(system, &tree, against)?,
        _ => (None, None),
    };
    let modified = modified
        .into_iter()
        .map(|(path, from)| {
            Ok((
                decoded(path, decoding)?,
                from.map(|from| decoded(from, decoding)).transpose()?,
            ))
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    let mut untracked = named(&untracked, decoding)?;
    untracked.retain(|path| !except.contains(path));
    let mut read = Worktree::Present {
        head,
        branch,
        staged,
        unstaged,
        unmerged,
        modified: Listed {
            count: count(modified.len()),
            paths: Vec::new(),
            truncated: !modified.is_empty(),
        },
        renamed_from: input.renames.then(BTreeMap::new),
        untracked: Listed {
            count: count(untracked.len()),
            paths: Vec::new(),
            truncated: !untracked.is_empty(),
        },
        stashes,
        heads,
        ahead,
        behind,
    };
    let reserve = if optioned { RESERVED } else { 0 };
    fill_lists(&mut read, modified, untracked, reserve)?;
    Ok(read)
}

/// Lists `modified` and `untracked` paths in the bound the branches and stashes leave. The first `reserve` untracked paths,
/// [`RESERVED`] with the options, keep their room before modified paths take the rest.
fn fill_lists(
    read: &mut Worktree,
    modified: Vec<(String, Option<String>)>,
    untracked: Vec<String>,
    reserve: usize,
) -> Result<(), Failure> {
    let mut left = ANSWER_BYTES.checked_sub(embedded(&*read)).ok_or_else(|| {
        Failure::new(
            CODE,
            "the work tree's branches and stashes exceed the answer's bound",
        )
    })?;
    if let Worktree::Present {
        modified: held_modified,
        renamed_from,
        untracked: held_untracked,
        ..
    } = read
    {
        let reserved = untracked
            .iter()
            .take(reserve)
            .map(|path| embedded(path).saturating_sub(2) + 1)
            .sum::<usize>()
            .min(left);
        left -= reserved;
        fill_renamed(held_modified, renamed_from, modified, &mut left);
        left += reserved;
        fill(held_untracked, untracked, &mut left);
    }
    Ok(())
}

impl ReadInput {
    /// Whether the order asks for any of `lossy_names`, `untracked_except`, `heads_bound` and `stashes_except`.
    fn optioned(&self) -> bool {
        self.lossy_names == Decoding::Lossy
            || self.untracked_except.is_some()
            || self.heads_bound.is_some()
            || self.stashes_except.is_some()
    }
}

/// Checks `lossy_names`, `untracked_except`, `heads_bound` and `stashes_except` before anything runs, and answers the
/// paths `untracked_except` names and the commits `stashes_except` names.
fn options(
    system: &NodeSystem,
    input: &ReadInput,
) -> Result<(BTreeSet<String>, BTreeSet<String>), Failure> {
    if input.counts_only && input.optioned() {
        return Err(crate::invalid(
            "lossy_names, untracked_except, heads_bound and stashes_except do not go with counts_only",
        ));
    }
    if let Some(bound) = &input.heads_bound {
        if bound.first > FIRST
            || bound.heads.len() > NAMED_HEADS
            || bound.stashes.len() > NAMED_STASHES
        {
            return Err(crate::invalid(
                "heads_bound asks more than 100 first entries, 16 branches or 256 stash commits",
            ));
        }
        // A selector is only compared with the listing, never passed to Git, so it takes the listing's rule: any name
        // under `refs/heads/`, so every full name the read lists round-trips.
        if bound.heads.iter().any(|reference| {
            reference
                .strip_prefix("refs/heads/")
                .is_none_or(str::is_empty)
        }) {
            return Err(crate::invalid("heads_bound names a ref outside refs/heads"));
        }
        for commit in &bound.stashes {
            crate::commit(commit)?;
        }
    }
    let except = excepted(system, input.untracked_except.as_ref(), "untracked_except")?;
    let stashes = excepted(system, input.stashes_except.as_ref(), "stashes_except")?;
    for commit in &stashes {
        crate::commit(commit)?;
    }
    Ok((except, stashes))
}

/// The names of `untracked_except` or `stashes_except`: at most 10,000, inline or from a blob of a JSON list.
fn excepted(
    system: &NodeSystem,
    except: Option<&Except>,
    field: &str,
) -> Result<BTreeSet<String>, Failure> {
    let names = match except {
        None => Vec::new(),
        Some(Except::Listed(names)) => names.clone(),
        Some(Except::Blob(blob)) => serde_json::from_slice(&blob.bytes(system, CODE)?)
            .map_err(|_| crate::invalid(format!("{field}'s blob holds no JSON list of strings")))?,
    };
    if names.len() > EXCEPT {
        return Err(crate::invalid(format!(
            "{field} names more than 10000 entries"
        )));
    }
    Ok(names.into_iter().collect())
}

/// The status call; with `renames` it takes no rename flag.
fn status_args(input: &ReadInput) -> Vec<&'static str> {
    let mut args = vec![
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=all",
    ];
    if !input.renames {
        args.push("--no-renames");
    }
    if input.index_flags {
        args.push("--ignore-submodules=none");
    }
    args
}

/// The `counts_only` read: the same status and stash reads, counted without decoding a path, and `HEAD`'s own branch
/// alone, so no other branch, symbolic or not UTF-8, and no number of branches can refuse it.
fn counted(system: &NodeSystem, tree: &Path, input: &ReadInput) -> Result<Worktree, Failure> {
    let (branch, branch_exists) = match head_branch_ref(system, tree)? {
        Some(exists) => {
            let short =
                system.bytes(CODE, tree, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
            let short = String::from_utf8(short)
                .map_err(|_| Failure::new(CODE, "HEAD names a ref that is not UTF-8"))?;
            (Some(short.trim_end_matches('\n').to_owned()), exists)
        }
        None => (None, false),
    };
    let toplevel = system.text(CODE, tree, &["rev-parse", "--show-toplevel"])?;
    let status = system.bytes(CODE, tree, &status_args(input))?;
    let listed = listed(&status)?;
    let head_tree = if input.head_tree == HeadTree::Include {
        listed
            .head
            .as_deref()
            .map(|head| -> Result<String, Failure> {
                let revision = format!("{}^{{tree}}", crate::commit(head)?);
                let oid = system.text(CODE, tree, &["rev-parse", "--verify", &revision])?;
                Ok(crate::commit(oid.trim_end_matches('\n'))?.to_owned())
            })
            .transpose()?
    } else {
        None
    };
    let stashes = if resolve(system, CODE, tree, "refs/stash")?.is_none() {
        0
    } else {
        let log = system.bytes(
            CODE,
            tree,
            &[
                "log",
                "--walk-reflogs",
                "-z",
                "--format=%H",
                "refs/stash",
                "--",
            ],
        )?;
        count(entries(&log).count())
    };
    let hidden_index_flags = if input.index_flags {
        let flags = system.bytes(CODE, tree, &["ls-files", "-v", "-z"])?;
        let hidden = entries(&flags)
            .any(|entry| entry.len() > 2 && (entry[0] == b'S' || entry[0].is_ascii_lowercase()));
        Some(hidden)
    } else {
        None
    };
    let source = input
        .source_identity
        .as_deref()
        .map(|expected| source_observation(system, tree, expected))
        .transpose()?;
    let read = Worktree::Counted {
        head: listed.head,
        head_tree,
        branch,
        branch_exists,
        toplevel: toplevel.trim_end_matches('\n').to_owned(),
        modified: count(listed.modified.len()),
        untracked: count(listed.untracked.len()),
        stashes,
        hidden_index_flags,
        origin_matches: source.map(|(origin_matches, _)| origin_matches),
        has_gitlinks: source.map(|(_, has_gitlinks)| has_gitlinks),
    };
    if embedded(&read) > ANSWER_BYTES {
        return Err(Failure::new(
            CODE,
            "the branch and top folder exceed the answer's bound",
        ));
    }
    Ok(read)
}

/// Keep the URL and Git diagnostics local, including invalid URLs that may contain credentials.
fn source_observation(
    system: &NodeSystem,
    tree: &Path,
    expected: &str,
) -> Result<(bool, bool), Failure> {
    let origin = system.git(
        crate::LOCAL_SECONDS,
        tree,
        &["config", "--get", "remote.origin.url"],
    )?;
    let matches = match origin.code {
        Some(0) => std::str::from_utf8(&origin.stdout)
            .ok()
            .and_then(|origin| repository_identity(origin.trim_end()))
            .is_some_and(|identity| identity == expected),
        Some(1) => false,
        _ => return Err(Failure::new(CODE, "could not read the configured origin")),
    };
    let index = system.bytes(CODE, tree, &["ls-files", "--stage", "-z"])?;
    let has_gitlinks = entries(&index).any(|entry| entry.starts_with(b"160000 "));
    Ok((matches, has_gitlinks))
}

fn repository_identity(origin: &str) -> Option<String> {
    let (host, path) = if let Some(scp) = origin.strip_prefix("git@") {
        let (host, path) = scp.split_once(':')?;
        if host.is_empty() || host.contains('/') || scp.contains(char::is_whitespace) {
            return None;
        }
        (host.to_ascii_lowercase(), path.to_owned())
    } else {
        let url = url::Url::parse(origin).ok()?;
        if !matches!(url.scheme(), "https" | "ssh")
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (!url.username().is_empty() && (url.scheme() != "ssh" || url.username() != "git"))
        {
            return None;
        }
        (url.host_str()?.to_ascii_lowercase(), url.path().to_owned())
    };
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    Some(format!("{host}/{path}"))
}

/// Whether the branch `HEAD` names exists, by the rules of [`head_branch`]; `None` when `HEAD` is detached.
fn head_branch_ref(system: &NodeSystem, tree: &Path) -> Result<Option<bool>, Failure> {
    let Some(branch) = head_branch(system, CODE, tree)? else {
        return Ok(None);
    };
    Ok(Some(
        resolve(system, CODE, tree, &format!("refs/heads/{branch}"))?.is_some(),
    ))
}

/// [`fill`] for `modified`: a renamed path is listed only together with its `renamed_from` entry, both within the bound.
fn fill_renamed(
    list: &mut Listed,
    renamed_from: &mut Option<BTreeMap<String, String>>,
    paths: Vec<(String, Option<String>)>,
    left: &mut usize,
) {
    let total = paths.len();
    for (path, from) in paths {
        let listed = embedded(&path).saturating_sub(2);
        // The map entry: its key, a colon, its value and a comma, each string escaped as the receipt embeds it.
        let mapped = from
            .as_ref()
            .map_or(0, |from| listed + embedded(from).saturating_sub(2) + 2);
        let cost = listed + 1 + mapped;
        if cost > *left {
            break;
        }
        *left -= cost;
        if let (Some(from), Some(map)) = (from, renamed_from.as_mut()) {
            map.insert(path.clone(), from);
        }
        list.paths.push(path);
    }
    list.truncated = list.paths.len() < total;
}

/// What one `status --porcelain=v2 --branch -z` listing holds, its paths as raw bytes.
#[derive(Default)]
struct Status<'a> {
    head: Option<String>,
    staged: u32,
    unstaged: u32,
    unmerged: u32,
    /// Each tracked path that differs, in Git's order, with the path it was renamed from.
    modified: Vec<(&'a [u8], Option<&'a [u8]>)>,
    untracked: Vec<&'a [u8]>,
}

fn listed(status: &[u8]) -> Result<Status<'_>, Failure> {
    let mut listed = Status::default();
    let mut records = entries(status);
    while let Some(record) = records.next() {
        if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
            listed.head = (oid != b"(initial)").then(|| String::from_utf8_lossy(oid).into_owned());
        } else if let Some(rest) = record.strip_prefix(b"1 ") {
            listed.count_xy(rest);
            // `1 XY sub mH mI mW hH hI path`: the path follows the eighth space.
            listed.modified.push((field(rest, 7), None));
        } else if let Some(rest) = record.strip_prefix(b"2 ") {
            listed.count_xy(rest);
            // `2 XY sub mH mI mW hH hI Xscore path`, a rename or a copy; the original path is the next field.
            let from = records
                .next()
                .ok_or_else(|| Failure::new(CODE, "status answered a rename without its source"))?;
            listed.modified.push((field(rest, 8), Some(from)));
        } else if let Some(rest) = record.strip_prefix(b"u ") {
            listed.unmerged += 1;
            listed.modified.push((field(rest, 9), None));
        } else if let Some(rest) = record.strip_prefix(b"? ") {
            listed.untracked.push(rest);
        }
    }
    Ok(listed)
}

impl Status<'_> {
    /// Counts a changed entry's `XY`: a staged change in X, an unstaged one in Y, `.` for none.
    fn count_xy(&mut self, rest: &[u8]) {
        self.staged += u32::from(rest.first().is_some_and(|byte| *byte != b'.'));
        self.unstaged += u32::from(rest.get(1).is_some_and(|byte| *byte != b'.'));
    }
}

/// The answer's bound, as the receipt embeds it: the JSON answer inside a JSON string, so every quote and backslash is
/// escaped twice. 48 KiB leaves 16 KiB of the relay's 64 KiB for the receipt's other fields.
pub(crate) const ANSWER_BYTES: usize = 48 * 1024;

/// The bytes a value takes once the receipt embeds its JSON as a string.
pub(crate) fn embedded(value: &impl Serialize) -> usize {
    serde_json::to_string(&serde_json::to_string(value).unwrap_or_default())
        .map_or(usize::MAX, |text| text.len())
}

/// Adds paths in Git's order while they fit; the first that does not fit ends the list, which stays `truncated`.
pub(crate) fn fill(list: &mut Listed, paths: Vec<String>, left: &mut usize) {
    let total = paths.len();
    for path in paths {
        // The path's own encoded bytes with the receipt's escaping, and its separator.
        let cost = embedded(&path).saturating_sub(2) + 1;
        if cost > *left {
            break;
        }
        *left -= cost;
        list.paths.push(path);
    }
    list.truncated = list.paths.len() < total;
}

fn count(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

/// The bytes after the `skip`-th space of a status record: its path.
fn field(record: &[u8], skip: usize) -> &[u8] {
    record
        .splitn(skip + 1, |byte| *byte == b' ')
        .nth(skip)
        .unwrap_or_default()
}

/// Every path as text; one that is not UTF-8 fails the read instead of being changed, unless the decoding is lossy.
fn named(paths: &[&[u8]], decoding: Decoding) -> Result<Vec<String>, Failure> {
    paths.iter().map(|path| decoded(path, decoding)).collect()
}

fn decoded(path: &[u8], decoding: Decoding) -> Result<String, Failure> {
    match decoding {
        Decoding::Lossy => Ok(String::from_utf8_lossy(path).into_owned()),
        Decoding::Exact => {
            String::from_utf8(path.to_vec()).map_err(|_| Failure::new(CODE, "a path is not UTF-8"))
        }
    }
}

/// Whether the work tree's index is split: its `link` extension names a shared index by a non-null id. It reads the index
/// file's header and extensions in Rust, so the check runs no Git command that could touch the repository. A missing index
/// is not split, and on the Node a leftover `sharedindex.*` file beside an ordinary index does not count.
fn split_index(
    system: &NodeSystem,
    tree: &Path,
    git_dir: Option<PathBuf>,
) -> Result<bool, Failure> {
    if system.in_guest() {
        // The guest's index is not on the Node's disk, and any Git command that reads a split index freshens the shared
        // one. So inside an instance a `sharedindex.*` file in the Git folder refuses, found by `find` alone. The identity
        // check already read the Git folder.
        let folder = match git_dir {
            Some(folder) => folder,
            None => {
                crate::line_path(&system.bytes(CODE, tree, &["rev-parse", "--absolute-git-dir"])?)
            }
        };
        return system.shared_index(CODE, &folder);
    }
    let folder = system.text(CODE, tree, &["rev-parse", "--absolute-git-dir"])?;
    let hash = match system
        .text(CODE, tree, &["rev-parse", "--show-object-format"])?
        .trim()
    {
        "sha256" => 32,
        _ => 20,
    };
    match std::fs::read(Path::new(folder.trim()).join("index")) {
        Ok(index) => linked(&index, hash)
            .ok_or_else(|| Failure::new(CODE, "the index file cannot be parsed")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Failure::new(CODE, error.to_string())),
    }
}

/// Parses an index file (versions 2 to 4): whether its `link` extension holds a non-null shared index id. `None` for a
/// file that is no index.
pub(crate) fn linked(index: &[u8], hash: usize) -> Option<bool> {
    let word = |at: usize| {
        index
            .get(at..at + 4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    if index.get(..4)? != b"DIRC" {
        return None;
    }
    let version = word(4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let mut at = 12;
    // ctime, mtime, dev, ino, mode, uid, gid and size, the object id, then 16 bits of flags.
    let fixed = 40 + hash + 2;
    for _ in 0..word(8)? {
        let flags = u16::from_be_bytes([*index.get(at + fixed - 2)?, *index.get(at + fixed - 1)?]);
        let head = fixed
            + if version >= 3 && flags & 0x4000 != 0 {
                2
            } else {
                0
            };
        let mut name = at + head;
        if version == 4 {
            // The length of the previous path's prefix to drop, as Git's offset varint.
            let mut byte = *index.get(name)?;
            name += 1;
            while byte & 0x80 != 0 {
                byte = *index.get(name)?;
                name += 1;
            }
        }
        let length = index.get(name..)?.iter().position(|byte| *byte == 0)?;
        // Version 4 has no padding; earlier versions pad each entry with 1 to 8 NULs to a multiple of 8.
        at = if version == 4 {
            name + length + 1
        } else {
            at + ((head + length + 8) & !7)
        };
    }
    while index.len().checked_sub(at)? > hash {
        let signature = index.get(at..at + 4)?;
        let size = usize::try_from(word(at + 4)?).ok()?;
        let data = index.get(at + 8..at.checked_add(8)?.checked_add(size)?)?;
        if signature == b"link" {
            return Some(data.get(..hash)?.iter().any(|byte| *byte != 0));
        }
        at += 8 + size;
    }
    Some(false)
}

/// The branches and stash entries as the order asks for them: a map and a list, a list of pairs with `lossy_names`, or
/// counts with their first and named entries with `heads_bound`.
fn shaped(
    heads: Vec<Head>,
    stashes: Vec<Stash>,
    input: &ReadInput,
) -> Result<(Heads, Stashes), Failure> {
    if let Some(bound) = &input.heads_bound {
        let named: BTreeSet<&str> = bound.heads.iter().map(String::as_str).collect();
        let commits: BTreeSet<&str> = bound.stashes.iter().map(String::as_str).collect();
        return Ok((
            Heads::Bounded(Bounded {
                count: count(heads.len()),
                first: heads.iter().take(bound.first).cloned().collect(),
                named: heads
                    .iter()
                    .filter(|head| named.contains(head.reference.as_str()))
                    .cloned()
                    .collect(),
            }),
            Stashes::Bounded(Bounded {
                count: count(stashes.len()),
                first: stashes.iter().take(bound.first).cloned().collect(),
                named: stashes
                    .iter()
                    .filter(|stash| commits.contains(stash.commit.as_str()))
                    .cloned()
                    .collect(),
            }),
        ));
    }
    if input.lossy_names == Decoding::Lossy {
        return Ok((Heads::Listed(heads), Stashes::Listed(stashes)));
    }
    let mut mapped = BTreeMap::new();
    for head in heads {
        if mapped.insert(head.reference, head.commit).is_some() {
            return Err(Failure::new(CODE, "two branches read as one name"));
        }
    }
    Ok((Heads::Mapped(mapped), Stashes::Listed(stashes)))
}

/// Every ref under `refs/heads/` by its full name, in Git's order; a symbolic one refuses, and a name that is not UTF-8
/// fails unless the decoding is lossy.
fn heads(system: &NodeSystem, tree: &Path, decoding: Decoding) -> Result<Vec<Head>, Failure> {
    let listed = system.bytes(
        CODE,
        tree,
        &[
            "for-each-ref",
            "--format=%(objectname) %(symref)%00%(refname)%00",
            "refs/heads/",
        ],
    )?;
    let mut heads = Vec::new();
    let mut fields = listed.split(|byte| *byte == 0);
    while let (Some(first), Some(name)) = (fields.next(), fields.next()) {
        let first = first.strip_prefix(b"\n").unwrap_or(first);
        let first = std::str::from_utf8(first)
            .map_err(|_| Failure::new(CODE, "for-each-ref answered no object"))?;
        let (object, symref) = first
            .split_once(' ')
            .ok_or_else(|| Failure::new(CODE, "for-each-ref answered no object"))?;
        let name = match decoding {
            Decoding::Lossy => String::from_utf8_lossy(name).into_owned(),
            Decoding::Exact => String::from_utf8(name.to_vec())
                .map_err(|_| Failure::new(CODE, "a branch name is not UTF-8"))?,
        };
        if !symref.is_empty() {
            return Err(Failure::new(
                "git.ref_symbolic",
                format!("{name} is a symbolic ref"),
            ));
        }
        heads.push(Head {
            reference: name,
            commit: crate::commit(object)?.to_owned(),
        });
    }
    Ok(heads)
}

/// The stash's reflog, newest first, or none without `refs/stash`.
fn stashes(system: &NodeSystem, tree: &Path) -> Result<Vec<Stash>, Failure> {
    if resolve(system, CODE, tree, "refs/stash")?.is_none() {
        return Ok(Vec::new());
    }
    let log = system.bytes(
        CODE,
        tree,
        &[
            "log",
            "--walk-reflogs",
            "-z",
            "--format=%H %gd: %gs",
            "refs/stash",
            "--",
        ],
    )?;
    entries(&log)
        .map(|entry| {
            let text = String::from_utf8_lossy(entry);
            let (commit, label) = text
                .split_once(' ')
                .ok_or_else(|| Failure::new(CODE, "the stash log answered no commit"))?;
            Ok(Stash {
                commit: crate::commit(commit)?.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect()
}

/// Commits on `HEAD` that `against` lacks, and the reverse.
fn counts(
    system: &NodeSystem,
    tree: &Path,
    against: &str,
) -> Result<(Option<u32>, Option<u32>), Failure> {
    resolve(system, CODE, tree, against)?
        .ok_or_else(|| Failure::new(CODE, "against names no ref"))?;
    let range = format!("HEAD...{against}");
    let counts = system.text(
        CODE,
        tree,
        &[
            "rev-list",
            "--left-right",
            "--count",
            "--end-of-options",
            &range,
            "--",
        ],
    )?;
    let mut parts = counts.split_whitespace().map(str::parse::<u32>);
    match (parts.next(), parts.next()) {
        (Some(Ok(ahead)), Some(Ok(behind))) => Ok((Some(ahead), Some(behind))),
        _ => Err(Failure::new(CODE, "rev-list answered no counts")),
    }
}

/// A path below the work tree: relative, no empty, `.` or `..` part, no control character, at most 4096 bytes.
fn relative_name(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('/')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Whether the index holds each path: `git ls-files -z --full-name` with the paths as literal pathspecs.
fn tracked(system: &NodeSystem, tree: &std::path::Path, paths: &[String]) -> Result<Worktree, Failure> {
    let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--full-name", "--"];
    args.extend(paths.iter().map(String::as_str));
    let listed = system.bytes(CODE, tree, &args)?;
    let held: BTreeSet<&[u8]> = listed.split(|byte| *byte == 0).filter(|name| !name.is_empty()).collect();
    Ok(Worktree::Tracked { tracked: paths.iter().map(|path| (path.clone(), held.contains(path.as_bytes()))).collect() })
}

