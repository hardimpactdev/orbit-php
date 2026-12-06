//! Real Git on throwaway repositories.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use std::os::unix::ffi::OsStrExt as _;

use super::*;

mod ext9;
mod reachable;
mod row2;

struct Scratch {
    dir: tempfile::TempDir,
    system: NodeSystem,
}

fn scratch() -> Scratch {
    let dir = tempfile::tempdir().expect("scratch");
    std::fs::create_dir(dir.path().join("blobs")).expect("blobs");
    let system = NodeSystem::new(dir.path().join("blobs"));
    Scratch { dir, system }
}

impl Scratch {
    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// Test-side Git with an identity, never the primitive's own call.
fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
            "-C",
        ])
        .arg(at)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A work tree on `main` with two commits; answers both.
fn work(s: &Scratch) -> (PathBuf, String, String) {
    let tree = s.at("work");
    std::fs::create_dir(&tree).expect("work");
    git(&tree, &["init", "--quiet"]);
    std::fs::write(tree.join("a.txt"), "one\n").expect("file");
    git(&tree, &["add", "a.txt"]);
    git(&tree, &["commit", "--quiet", "-m", "one"]);
    let first = git(&tree, &["rev-parse", "HEAD"]);
    std::fs::write(tree.join("a.txt"), "two\n").expect("file");
    git(&tree, &["commit", "--quiet", "-am", "two"]);
    (tree.clone(), first, git(&tree, &["rev-parse", "HEAD"]))
}

fn code<T: std::fmt::Debug>(result: Result<T, Failure>) -> &'static str {
    result.expect_err("refused").code
}

#[test]
fn fetch_from_a_bundle_makes_the_repository_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let bundle = s.at("main.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let repository = s.at("mirror.git");
    let input = json!({"repository": repository, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/remotes/origin/main", "create": true});

    assert_eq!(
        fetch(&s.system, &input),
        Ok(fetch::Fetched {
            commit: Some(second.clone()),
            changes: 2
        })
    );
    assert_eq!(
        git(&repository, &["rev-parse", "refs/remotes/origin/main"]),
        second
    );
    assert_eq!(
        fetch(&s.system, &input),
        Ok(fetch::Fetched {
            commit: Some(second),
            changes: 0
        }),
        "a repeat changes nothing"
    );

    let lacking = json!({"repository": repository, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/gone", "into": "refs/heads/gone"});
    assert_eq!(
        fetch(&s.system, &lacking),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        }),
        "a ref the source lacks changes nothing"
    );
}

#[test]
fn fetch_refuses_options_other_transports_and_missing_repositories() {
    let s = scratch();
    let repository = s.at("mirror.git");
    let with = |source: serde_json::Value, reference: &str, into: &str| json!({"repository": repository, "source": source, "ref": reference, "into": into, "create": true});
    for url in [
        "--upload-pack=touch /tmp/x",
        "ext::sh -c touch% /tmp/x",
        "file:///etc",
        "http://example.com/r.git",
        "https://user:pw@example.com/r.git",
        "https://example.com/r .git",
        "-https://x",
    ] {
        assert_eq!(
            code(fetch(
                &s.system,
                &with(
                    json!({"url": {"url": url}}),
                    "refs/heads/main",
                    "refs/heads/main"
                )
            )),
            "git.input_invalid",
            "{url}"
        );
    }
    for reference in [
        "--all",
        "-x",
        "main",
        "refs/heads/../x",
        "refs/heads/a b",
        "refs/heads/x.lock",
        "refs/heads/@{1}",
        "refs/.hidden/x",
    ] {
        assert_eq!(
            code(fetch(
                &s.system,
                &with(
                    json!({"bundle": {"path": "/tmp/b"}}),
                    reference,
                    "refs/heads/main"
                )
            )),
            "git.input_invalid",
            "{reference}"
        );
        assert_eq!(
            code(fetch(
                &s.system,
                &with(
                    json!({"bundle": {"path": "/tmp/b"}}),
                    "refs/heads/main",
                    reference
                )
            )),
            "git.input_invalid",
            "{reference}"
        );
    }
    for bad in ["relative", "/a/../b", "/a/./b", "/a//b", "/a/"] {
        assert_eq!(
            code(fetch(
                &s.system,
                &with(
                    json!({"bundle": {"path": bad}}),
                    "refs/heads/main",
                    "refs/heads/main"
                )
            )),
            "git.input_invalid",
            "{bad}"
        );
    }
    assert_eq!(
        code(fetch(
            &s.system,
            &json!({"repository": repository, "source": {"bundle": {"path": "/b"}}, "ref": "refs/heads/m", "into": "refs/heads/m", "argv": ["x"]})
        )),
        "git.input_invalid",
        "unknown field"
    );
    let credential = json!({"url": {"url": "https://example.com/r.git", "credential": "https://u:token@example.com"}});
    assert_eq!(
        code(fetch(
            &s.system,
            &with(credential, "refs/heads/main", "refs/heads/main")
        )),
        "git.input_invalid",
        "an inline secret refuses"
    );
    let missing = json!({"url": {"url": "https://example.com/r.git", "credential": {"blob": {"sha256": "a".repeat(64)}}}});
    assert_eq!(
        code(fetch(
            &s.system,
            &with(missing, "refs/heads/main", "refs/heads/main")
        )),
        "git.credential_missing"
    );
}

#[test]
fn fetch_refuses_a_missing_bundle_and_a_missing_repository_without_create() {
    let s = scratch();
    let repository = s.at("mirror.git");
    let no_bundle = json!({"repository": repository, "source": {"bundle": {"path": "/nonexistent.bundle"}}, "ref": "refs/heads/main", "into": "refs/heads/main", "create": true});
    assert_eq!(code(fetch(&s.system, &no_bundle)), "git.fetch_failed");
    std::fs::write(s.at("plain"), "x").expect("plain");
    let absent = json!({"repository": repository, "source": {"bundle": {"path": s.at("plain")}}, "ref": "refs/heads/main", "into": "refs/heads/main"});
    assert_eq!(code(fetch(&s.system, &absent)), "git.repository_missing");
    assert!(!repository.exists(), "nothing was made");
}

#[test]
fn fetch_refuses_a_folder_that_is_no_repository_top_a_folder_as_bundle_and_an_unreachable_remote() {
    let s = scratch();
    // A folder in a repository that is not its own top refuses: discovery never climbs to the parent repository.
    let (tree, _, _) = work(&s);
    std::fs::create_dir(tree.join("inner")).expect("inner");
    let bundle = s.at("b.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let inner = json!({"repository": tree.join("inner"), "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(code(fetch(&s.system, &inner)), "git.fetch_failed");
    // A repository folder given as the bundle is no plain file.
    let folder = json!({"repository": tree, "source": {"bundle": {"path": tree}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(code(fetch(&s.system, &folder)), "git.input_invalid");
    // An unreachable https remote fails; the credential file never stays.
    let remote = json!({"repository": tree, "source": {"url": {"url": "https://127.0.0.1:9/r.git"}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(code(fetch(&s.system, &remote)), "git.fetch_failed");
}

#[test]
fn checkout_renames_switches_creates_resets_and_cleans_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    let order = |value: serde_json::Value| checkout(&s.system, &value);

    let renamed = order(json!({"worktree": tree, "branch": "task-1", "rename_from": "main"}))
        .expect("renamed");
    assert_eq!(
        (renamed.branch.as_deref(), renamed.changes),
        (Some("task-1"), 1)
    );
    assert_eq!(git(&tree, &["branch", "--show-current"]), "task-1");
    assert_eq!(
        order(json!({"worktree": tree, "branch": "task-1", "rename_from": "main"}))
            .expect("repeat")
            .changes,
        0
    );

    let made = order(json!({"worktree": tree, "branch": "old", "start": first})).expect("made");
    assert_eq!(
        (made.head.as_deref(), made.changes),
        (Some(first.as_str()), 1)
    );
    assert_eq!(
        order(json!({"worktree": tree, "branch": "task-1"}))
            .expect("switched")
            .head
            .as_deref(),
        Some(second.as_str())
    );

    std::fs::write(tree.join("a.txt"), "local\n").expect("dirty");
    std::fs::write(tree.join("new.txt"), "untracked\n").expect("untracked");
    std::fs::create_dir(tree.join("dir"))
        .and_then(|()| std::fs::write(tree.join("dir/f"), "x"))
        .expect("untracked dir");
    let together = json!({"worktree": tree, "branch": "task-1", "reset": first, "clean": true, "destructive": true});
    assert_eq!(
        code(order(together)),
        "git.input_invalid",
        "clean is an order of its own"
    );
    let reset = json!({"worktree": tree, "branch": "task-1", "reset": first, "destructive": true});
    let clean = json!({"worktree": tree, "branch": "task-1", "clean": true, "destructive": true});
    assert_eq!(order(reset.clone()).expect("reset").changes, 1);
    let cleaned = order(clean.clone()).expect("clean");
    assert_eq!(
        (cleaned.head.as_deref(), cleaned.changes),
        (Some(first.as_str()), 1)
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).expect("a"),
        "one\n"
    );
    assert!(
        !tree.join("new.txt").exists() && !tree.join("dir").exists(),
        "clean removed untracked files"
    );
    assert_eq!(
        order(reset).expect("repeat").changes,
        0,
        "a repeat changes nothing"
    );
    assert_eq!(
        order(clean).expect("repeat").changes,
        0,
        "a repeat changes nothing"
    );
}

#[test]
fn checkout_refuses_destruction_without_its_flag_and_options_as_values() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    std::fs::write(tree.join("keep.txt"), "mine\n").expect("untracked");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clean": true})
        )),
        "git.destructive_not_allowed"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first})
        )),
        "git.destructive_not_allowed"
    );
    assert!(tree.join("keep.txt").exists(), "nothing was removed");
    for name in ["-f", "--orphan", "a..b", "HEAD@{1}", "x.lock", "a b"] {
        assert_eq!(
            code(checkout(
                &s.system,
                &json!({"worktree": tree, "branch": name})
            )),
            "git.input_invalid",
            "{name}"
        );
        assert_eq!(
            code(checkout(
                &s.system,
                &json!({"worktree": tree, "branch": "x", "rename_from": name})
            )),
            "git.input_invalid",
            "{name}"
        );
    }
    for start in ["--detach", "HEAD", "main", "abc"] {
        assert_eq!(
            code(checkout(
                &s.system,
                &json!({"worktree": tree, "branch": "x", "start": start})
            )),
            "git.input_invalid",
            "{start}"
        );
    }
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "missing"})
        )),
        "git.checkout_failed",
        "no start for a missing branch"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "x", "force": true})
        )),
        "git.input_invalid",
        "unknown field"
    );
    assert_eq!(git(&tree, &["branch", "--show-current"]), "main");
}

#[test]
fn ref_ensure_compares_and_swaps_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    let order = |value: serde_json::Value| ref_ensure(&s.system, &value);

    let made = order(json!({"repository": tree, "ref": "refs/orbit/base", "state": "present", "commit": first, "expect": null})).expect("made");
    assert_eq!(
        made,
        reference::RefEnsured {
            commit: Some(first.clone()),
            changes: 1
        }
    );
    let moved = json!({"repository": tree, "ref": "refs/orbit/base", "state": "present", "commit": second, "expect": first});
    assert_eq!(order(moved.clone()).expect("moved").changes, 1);
    assert_eq!(
        order(moved).expect("repeat").changes,
        0,
        "a repeat changes nothing"
    );
    assert_eq!(git(&tree, &["rev-parse", "refs/orbit/base"]), second);

    // The ref holds neither the desired nor the expected value: refused, unchanged.
    assert_eq!(
        code(order(
            json!({"repository": tree, "ref": "refs/orbit/base", "state": "present", "commit": first, "expect": null})
        )),
        "git.ref_conflict"
    );
    assert_eq!(
        code(order(
            json!({"repository": tree, "ref": "refs/orbit/base", "state": "absent", "expect": first})
        )),
        "git.ref_conflict"
    );
    assert_eq!(git(&tree, &["rev-parse", "refs/orbit/base"]), second);

    let gone =
        json!({"repository": tree, "ref": "refs/orbit/base", "state": "absent", "expect": second});
    assert_eq!(
        order(gone.clone()).expect("deleted"),
        reference::RefEnsured {
            commit: None,
            changes: 1
        }
    );
    assert_eq!(
        order(gone).expect("repeat"),
        reference::RefEnsured {
            commit: None,
            changes: 0
        }
    );
}

#[test]
fn ref_ensure_refuses_bad_input() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let with = |value: serde_json::Value| code(ref_ensure(&s.system, &value));
    assert_eq!(
        with(json!({"repository": tree, "ref": "refs/x", "state": "present", "commit": first})),
        "git.input_invalid",
        "expect is required"
    );
    for reference in ["--stdin", "-d", "HEAD", "refs/x/../y", "refs/x y"] {
        assert_eq!(
            with(
                json!({"repository": tree, "ref": reference, "state": "present", "commit": first, "expect": null})
            ),
            "git.input_invalid",
            "{reference}"
        );
    }
    for value in [
        "HEAD",
        "main",
        "--stdin",
        &first[..12],
        &first.to_uppercase(),
    ] {
        assert_eq!(
            with(
                json!({"repository": tree, "ref": "refs/x", "state": "present", "commit": value, "expect": null})
            ),
            "git.input_invalid",
            "{value}"
        );
    }
    assert_eq!(
        with(
            json!({"repository": tree, "ref": "refs/x", "state": "absent", "commit": first, "expect": null})
        ),
        "git.input_invalid"
    );
    assert_eq!(
        with(json!({"repository": tree, "ref": "refs/x", "state": "present", "expect": null})),
        "git.input_invalid"
    );
    // A commit the repository lacks fails Git's own check and leaves no ref.
    assert_eq!(
        with(
            json!({"repository": tree, "ref": "refs/x", "state": "present", "commit": "1".repeat(40), "expect": null})
        ),
        "git.ref_failed"
    );
    assert!(resolve(&s.system, "t", &tree, "refs/x")
        .expect("read")
        .is_none());
}

/// Every file below a folder with its modification time and length, to prove a read wrote nothing.
fn snapshot(folder: &Path) -> Vec<(PathBuf, std::time::SystemTime, u64)> {
    let mut found = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("folder").flatten() {
            let meta = entry.metadata().expect("meta");
            found.push((entry.path(), meta.modified().expect("mtime"), meta.len()));
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

#[test]
fn worktree_read_counts_changes_heads_stashes_and_ahead_behind_and_writes_nothing() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["update-ref", "refs/remotes/origin/main", &first]);
    git(&tree, &["branch", "side", &first]);
    std::fs::write(tree.join("a.txt"), "stashed\n").expect("stash");
    git(&tree, &["stash", "--quiet"]);
    std::fs::write(tree.join("a.txt"), "changed\n").expect("unstaged");
    std::fs::write(tree.join("b.txt"), "b\n").expect("staged");
    git(&tree, &["add", "b.txt"]);
    std::fs::write(tree.join("c.txt"), "c\n").expect("untracked");
    let before = snapshot(&tree.join(".git"));
    std::thread::sleep(std::time::Duration::from_millis(20));

    let read = worktree_read(
        &s.system,
        &json!({"worktree": tree, "against": "refs/remotes/origin/main"}),
    )
    .expect("read");
    let read::Worktree::Present {
        head,
        branch,
        staged,
        unstaged,
        unmerged,
        modified,
        renamed_from,
        untracked,
        stashes,
        heads,
        ahead,
        behind,
    } = read
    else {
        panic!("present")
    };
    assert_eq!(
        (head.as_deref(), branch.as_deref()),
        (Some(second.as_str()), Some("main"))
    );
    assert_eq!(
        (staged, unstaged, unmerged, modified.count, untracked.count),
        (1, 1, 0, 2, 1)
    );
    assert_eq!(
        (untracked.paths.as_slice(), untracked.truncated),
        (&["c.txt".to_owned()][..], false)
    );
    assert_eq!(
        (modified.paths.as_slice(), modified.truncated),
        (&["a.txt".to_owned(), "b.txt".to_owned()][..], false)
    );
    let stash = git(&tree, &["rev-parse", "refs/stash"]);
    let (read::Stashes::Listed(stashes), read::Heads::Mapped(heads)) = (stashes, heads) else {
        panic!("a plain read lists every stash and maps every branch")
    };
    assert_eq!(stashes.len(), 1);
    assert_eq!(stashes[0].commit, stash);
    assert!(stashes[0].label.starts_with("stash@{0}: "), "{stashes:?}");
    assert_eq!(heads.get("refs/heads/side"), Some(&first));
    assert_eq!(heads.get("refs/heads/main"), Some(&second));
    assert_eq!((ahead, behind), (Some(1), Some(0)));
    assert_eq!(
        renamed_from, None,
        "only a read with renames maps renamed paths"
    );
    assert_eq!(
        snapshot(&tree.join(".git")),
        before,
        "the read wrote nothing under .git"
    );

    let clean = worktree_read(&s.system, &json!({"worktree": s.at("none")})).expect("absent");
    assert_eq!(clean, read::Worktree::Absent);
    std::fs::create_dir(tree.join("sub")).expect("sub");
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree.join("sub")})
        )),
        "git.read_failed",
        "not the work tree's own folder"
    );
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "against": "--all"})
        )),
        "git.input_invalid"
    );
}

#[test]
fn worktree_read_refuses_a_split_index_and_symbolic_branches() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.ref_symbolic"
    );
    git(&tree, &["symbolic-ref", "--delete", "refs/heads/alias"]);
    git(&tree, &["update-index", "--split-index"]);
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.repository_refused",
        "a shared index file refuses"
    );
}

#[test]
fn repositories_whose_configuration_can_redirect_or_run_a_program_refuse() {
    for (key, value) in [
        (
            "url.https://evil.example/.insteadOf",
            "https://example.com/",
        ),
        ("protocol.ext.allow", "always"),
        ("filter.x.smudge", "touch /tmp/pwned"),
        ("core.gitProxy", "touch /tmp/pwned"),
        // Longer names under the four overridden keys stay refused: only the exact keys are let through.
        ("core.fsmonitorHookVersion", "2"),
        ("core.hooksPathBackup", "/tmp/hooks"),
        ("core.sshCommandBackup", "touch /tmp/pwned"),
        ("core.askPassBackup", "touch /tmp/pwned"),
        ("diff.external", "touch /tmp/pwned"),
        ("credential.helper", "!touch /tmp/pwned"),
        ("include.path", "/tmp/other"),
    ] {
        let s = scratch();
        let (tree, first, _) = work(&s);
        git(&tree, &["config", key, value]);
        assert_eq!(
            code(worktree_read(&s.system, &json!({"worktree": tree}))),
            "git.repository_refused",
            "{key}"
        );
        assert_eq!(
            code(checkout(
                &s.system,
                &json!({"worktree": tree, "branch": "main"})
            )),
            "git.repository_refused",
            "{key}"
        );
        assert_eq!(
            code(ref_ensure(
                &s.system,
                &json!({"repository": tree, "ref": "refs/x", "state": "present", "commit": first, "expect": null})
            )),
            "git.repository_refused",
            "{key}"
        );
    }
}

/// The keys a repository may set because a fixed setting of the same key overrides them on every call, as a repository
/// spells them.
const OVERRIDDEN_KEYS: [&str; 4] = [
    "core.hooksPath",
    "core.fsmonitor",
    "core.sshCommand",
    "core.askPass",
];

/// An executable script at `path` that writes `marker` when anything runs it.
fn marking(path: &Path, marker: &Path) {
    std::fs::write(
        path,
        format!("#!/bin/sh\necho ran >> '{}'\n", marker.display()),
    )
    .expect("script");
    std::fs::set_permissions(
        path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .expect("mode");
}

/// The four settings that override [`OVERRIDDEN`], spelled out here rather than read from [`FIXED`], so a call that lacks one
/// fails the test whatever [`FIXED`] holds.
const OVERRIDING: [&str; 4] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.sshCommand=/bin/false",
    "core.askPass=/bin/false",
];

#[test]
fn the_keys_let_through_are_exactly_the_four_a_fixed_setting_overrides() {
    for (key, setting) in OVERRIDDEN.iter().zip(OVERRIDING) {
        assert!(FIXED.contains(&setting), "{setting} is a fixed setting");
        assert!(
            setting
                .split_once('=')
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case(key)),
            "{setting} overrides {key}"
        );
    }
}

/// A system that runs every call for real: on the Node, or with `at` as a guest user who does not own the repository. Only
/// the calls `remote` names are answered from it: a URL's remote, which no test reaches.
fn real_system(place: Place, remote: &[(&str, Option<i32>, &str, &str)]) -> NodeSystem {
    let mut system = NodeSystem::new("/nonexistent");
    system.script = Some(Script {
        rules: std::iter::once(("incus query", Some(0), RUNNING, ""))
            .chain(remote.iter().copied())
            .map(|(needle, code, stdout, stderr)| {
                (needle.to_owned(), code, stdout.to_owned(), stderr.to_owned())
            })
            .collect(),
        real: Some(if place == Place::Instance {
            vec![FOREIGN.to_owned()]
        } else {
            Vec::new()
        }),
        ..Script::default()
    });
    system
}

/// Every Git invocation `system` recorded carries each of the four overriding settings, and one of them runs `verb`, the
/// action's own call.
fn assert_overriding_on_every_call(name: &str, system: &NodeSystem, verb: &[&str]) {
    let gits: Vec<Vec<String>> = calls(system)
        .into_iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits.iter().any(|argv| argv.windows(verb.len()).any(|window| window == verb)),
        "{name} ran {verb:?}: {gits:?}"
    );
    for argv in &gits {
        let settings = settings_of(argv);
        for overriding in OVERRIDING {
            assert!(
                settings.iter().any(|setting| setting == overriding),
                "{name}: a Git call without {overriding}: {argv:?}"
            );
        }
    }
}

#[test]
fn every_git_call_of_every_action_on_every_placement_carries_the_four_overriding_settings() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["branch", "other", &first]);
    git(&tree, &["update-ref", "refs/remotes/origin/main", &second]);
    // The repository sets all four keys, so a call that lacked an override would run what they name.
    let marker = s.at("marker");
    let program = s.at("program");
    marking(&program, &marker);
    let hooks = tree.join(".vite-hooks/_");
    std::fs::create_dir_all(&hooks).expect("hooks");
    std::fs::write(tree.join(".git/info/exclude"), ".vite-hooks/\n").expect("exclude");
    for hook in ["post-checkout", "reference-transaction", "post-index-change", "pre-auto-gc"] {
        marking(&hooks.join(hook), &marker);
    }
    git(&tree, &["config", "core.hooksPath", ".vite-hooks/_"]);
    for key in ["core.fsmonitor", "core.sshCommand", "core.askPass"] {
        git(&tree, &["config", key, program.to_str().expect("UTF-8 path")]);
    }
    let path = tree.to_str().expect("UTF-8 path").to_owned();
    let bundle = s.at("main.bundle");
    git(
        &tree,
        &["bundle", "create", "--quiet", bundle.to_str().expect("path"), "main"],
    );
    // The URL's remote names `main` at the commit `refs/remotes/origin/main` already holds, and its fetch succeeds.
    let listed = format!("{second}\trefs/heads/main\n");
    let remote = [
        ("ls-remote", Some(0), listed.as_str(), ""),
        ("fetch --quiet", Some(0), "", ""),
    ];
    let tree_json = |read: read::Worktree| serde_json::to_value(read).expect("json");

    for placement in [Place::Node, Place::Instance] {
        let guest = placement == Place::Instance;
        let place = if guest { "with at" } else { "on the Node" };
        let with_at = |mut input: serde_json::Value| {
            if guest {
                input["at"] = at();
            }
            input
        };
        let system = real_system(placement, &[]);
        let read = worktree_read(&system, &with_at(json!({"worktree": path, "budget_ms": 5000}))).expect("worktree.read");
        assert_eq!(tree_json(read)["state"], "present", "{place}");
        assert_overriding_on_every_call(&format!("worktree.read {place}"), &system, &["status"]);

        let system = real_system(placement, &[]);
        let history = history_read(&system, &with_at(json!({"repository": path, "budget_ms": 5000,
            "queries": [{"ref": "refs/heads/main"}, {"count": {"from": first, "to": "refs/heads/main"}}]})))
        .expect("history.read");
        assert_eq!(serde_json::to_value(history).expect("json")["answers"], json!([second, 1]), "{place}");
        assert_overriding_on_every_call(&format!("history.read {place}"), &system, &["rev-list"]);

        let system = real_system(placement, &[]);
        let branch = if guest { "main" } else { "other" };
        let switched = checkout(&system, &with_at(json!({"worktree": path, "branch": branch}))).expect("checkout");
        assert_eq!((switched.branch.as_deref(), switched.changes), (Some(branch), 1), "{place}");
        assert_overriding_on_every_call(&format!("checkout {place}"), &system, &["switch"]);

        let system = real_system(placement, &[]);
        let made = format!("refs/made-{guest}");
        let moved = ref_ensure(&system, &with_at(json!({"repository": path, "ref": made, "state": "present", "commit": first, "expect": null})))
            .expect("ref.ensure");
        assert_eq!(moved.changes, 1, "{place}");
        assert_overriding_on_every_call(&format!("ref.ensure {place}"), &system, &["update-ref"]);

        let system = real_system(placement, &[]);
        let into = format!("refs/heads/bundled-{guest}");
        let fetched = fetch(&system, &with_at(json!({"repository": path, "ref": "refs/heads/main", "into": into,
            "source": {"bundle": {"path": bundle}}})))
        .expect("bundle fetch");
        assert_eq!((fetched.commit.as_deref(), fetched.changes), (Some(second.as_str()), 1), "{place}");
        assert_overriding_on_every_call(&format!("bundle fetch {place}"), &system, &["fetch", "--quiet"]);

        let system = real_system(placement, &remote);
        let fetched = fetch(&system, &with_at(json!({"repository": path, "ref": "refs/heads/main", "into": "refs/remotes/origin/main",
            "source": {"url": {"url": "https://example.invalid/r.git"}}})))
        .expect("URL fetch");
        assert_eq!((fetched.commit.as_deref(), fetched.changes), (Some(second.as_str()), 0), "{place}");
        assert_overriding_on_every_call(&format!("URL fetch {place}"), &system, &["fetch", "--quiet"]);
        assert_overriding_on_every_call(&format!("URL fetch {place}"), &system, &["ls-remote"]);
    }
    // `git.bundle.ensure` takes no `at`: it writes a bundle on the Node only.
    let system = real_system(Place::Node, &[]);
    let written = s.at("written.bundle");
    bundle_ensure(&system, &json!({"repository": path, "ref": "refs/heads/main", "path": written, "mode": "0644"}))
        .expect("bundle.ensure");
    assert!(written.is_file());
    assert_overriding_on_every_call("bundle.ensure on the Node", &system, &["bundle", "create"]);

    assert!(!marker.exists(), "nothing the repository names ran");
}

/// Every Git call of `system` takes exactly the fixed settings, then `extra`, before its operands.
fn assert_fixed_settings(system: &NodeSystem, extra: &[&str]) {
    let expected: Vec<String> = FIXED.iter().chain(extra).map(|setting| (*setting).to_owned()).collect();
    let gits: Vec<Vec<String>> = calls(system)
        .into_iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(gits.len() > 3, "{gits:?}");
    for argv in &gits {
        assert_eq!(settings_of(argv), expected, "{argv:?}");
    }
}

#[test]
fn a_repository_that_sets_an_overridden_key_reads_and_checks_out_and_nothing_it_names_runs() {
    for key in OVERRIDDEN_KEYS {
        let s = scratch();
        let (tree, first, second) = work(&s);
        git(&tree, &["branch", "other", &first]);
        let marker = s.at("marker");
        let script = s.at("program");
        marking(&script, &marker);
        // Vite+'s hooks: a folder of the work tree named relative to it, holding every hook a read, checkout or ref move fires.
        let hooks = tree.join(".vite-hooks/_");
        std::fs::create_dir_all(&hooks).expect("hooks");
        std::fs::write(tree.join(".git/info/exclude"), ".vite-hooks/\n").expect("exclude");
        for hook in [
            "post-checkout",
            "reference-transaction",
            "post-index-change",
            "pre-auto-gc",
            "fsmonitor-watchman",
        ] {
            marking(&hooks.join(hook), &marker);
        }
        let value = if key == "core.hooksPath" {
            ".vite-hooks/_".to_owned()
        } else {
            script.display().to_string()
        };
        git(&tree, &["config", key, &value]);
        std::fs::write(tree.join("new.txt"), "new\n").expect("file");
        let path = tree.to_str().expect("UTF-8 path").to_owned();
        let bundle = s.at("main.bundle");
        git(
            &tree,
            &["bundle", "create", "--quiet", bundle.to_str().expect("path"), "main"],
        );

        // On the Node: every Git call is main's whole argv, and the reads answer.
        let mut node = NodeSystem::new("/nonexistent");
        node.script = Some(Script {
            real: Some(Vec::new()),
            ..Script::default()
        });
        let tree_input = json!({"worktree": path, "budget_ms": 5000});
        let history_input = json!({"repository": path, "budget_ms": 5000, "queries": [{"ref": "refs/heads/main"}, {"holds": [second]}]});
        let tree_node = serde_json::to_value(worktree_read(&node, &tree_input).expect("node tree"))
            .expect("json");
        assert_eq!(tree_node["untracked"]["paths"], json!(["new.txt"]), "{key}");
        let history_node =
            serde_json::to_value(history_read(&node, &history_input).expect("node history"))
                .expect("json");
        assert_eq!(history_node["answers"][0], json!(second), "{key}");
        assert!(assert_git_calls_are_mains(&node, &path, Place::Node) > 5, "{key}");
        let writer = NodeSystem {
            script: Some(Script {
                real: Some(Vec::new()),
                ..Script::default()
            }),
            ..NodeSystem::new("/nonexistent")
        };
        let switched = checkout(&writer, &json!({"worktree": path, "branch": "other"}))
            .expect("node checkout");
        assert_eq!((switched.head.as_deref(), switched.changes), (Some(first.as_str()), 1), "{key}");
        ref_ensure(&writer, &json!({"repository": path, "ref": "refs/node", "state": "present", "commit": first, "expect": null}))
            .expect("node ref");
        assert_fixed_settings(&writer, &[]);
        fetch(&s.system, &json!({"repository": path, "ref": "refs/heads/main", "into": "refs/heads/fetched-node",
            "source": {"bundle": {"path": bundle}}})).expect("node fetch");

        // Inside an instance, as a user who does not own the `.git`: the same answers, main's argv plus `safe.directory`.
        let guest = foreign_guest();
        let mut inside = tree_input.clone();
        inside["at"] = at();
        let tree_guest =
            serde_json::to_value(worktree_read(&guest, &inside).expect("guest tree")).expect("json");
        // The Node's checkout moved the work tree to `other`: compare what a read on `other` answers.
        let tree_now =
            serde_json::to_value(worktree_read(&s.system, &tree_input).expect("tree")).expect("json");
        assert_eq!(tree_guest, tree_now, "{key}");
        let mut inside = history_input;
        inside["at"] = at();
        let history_guest =
            serde_json::to_value(history_read(&guest, &inside).expect("guest history")).expect("json");
        assert_eq!(history_guest, history_node, "{key}");
        assert!(assert_git_calls_are_mains(&guest, &path, Place::Instance) > 3, "{key}");
        let guest = foreign_guest();
        let back = checkout(&guest, &json!({"worktree": path, "branch": "main", "at": at()}))
            .expect("guest checkout");
        assert_eq!((back.head.as_deref(), back.changes), (Some(second.as_str()), 1), "{key}");
        ref_ensure(&guest, &json!({"repository": path, "ref": "refs/guest", "state": "present", "commit": first, "expect": null, "at": at()}))
            .expect("guest ref");
        assert_fixed_settings(&guest, &[&format!("safe.directory={path}")]);
        let fetcher = foreign_guest();
        fetch(&fetcher, &json!({"repository": path, "ref": "refs/heads/main", "into": "refs/heads/fetched-guest",
            "source": {"bundle": {"path": bundle}}, "at": at()})).expect("guest fetch");
        assert_eq!(git(&tree, &["rev-parse", "refs/heads/fetched-guest"]), second, "{key}");

        assert!(!marker.exists(), "{key}: nothing the repository names ran");
        // The repository's own setting is live: plain Git, without the fixed settings, runs what it names.
        if key == "core.hooksPath" {
            git(&tree, &["checkout", "--quiet", "other"]);
            assert!(marker.exists(), "{key}: plain Git runs the hook");
        } else if key == "core.fsmonitor" {
            git(&tree, &["status", "--porcelain"]);
            assert!(marker.exists(), "{key}: plain Git runs the monitor");
        }
    }
}

#[test]
fn an_overridden_key_reads_on_and_a_longer_name_or_another_refused_key_still_refuses() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let path = tree.to_str().expect("UTF-8 path").to_owned();
    let history = json!({"repository": path, "budget_ms": 5000, "at": at(), "queries": [{"ref": "refs/heads/main"}]});
    git(&tree, &["config", "core.hooksPath", ".vite-hooks/_"]);
    for (key, value) in [
        ("core.gitProxy", "/tmp/pwned"),
        ("include.path", "/dev/null"),
        ("includeIf.gitdir:/.path", "/dev/null"),
        ("url.https://elsewhere/.insteadOf", "https://example.com/"),
        ("core.fsmonitorHookVersion", "2"),
        ("core.hooksPathBackup", "/tmp/hooks"),
        ("core.sshCommandBackup", "/tmp/pwned"),
        ("core.askPassBackup", "/tmp/pwned"),
    ] {
        git(&tree, &["config", key, value]);
        let mut on_node = history.clone();
        on_node.as_object_mut().expect("object").remove("at");
        for (name, refused) in [
            ("worktree.read", worktree_read(&foreign_guest(), &json!({"worktree": path, "budget_ms": 5000, "at": at()})).map(drop)),
            ("history.read", history_read(&foreign_guest(), &history).map(drop)),
            ("checkout", checkout(&foreign_guest(), &json!({"worktree": path, "branch": "main", "at": at()})).map(drop)),
            ("worktree.read on the Node", worktree_read(&s.system, &json!({"worktree": path, "budget_ms": 5000})).map(drop)),
            ("history.read on the Node", history_read(&s.system, &on_node).map(drop)),
            ("checkout on the Node", checkout(&s.system, &json!({"worktree": path, "branch": "main"})).map(drop)),
        ] {
            assert_eq!(code(refused), "git.repository_refused", "{name} with {key}");
        }
        git(&tree, &["config", "--unset-all", key]);
    }
    let read = history_read(&foreign_guest(), &history).expect("read");
    assert_eq!(serde_json::to_value(read).expect("json")["answers"], json!([second]));
}

#[test]
fn ref_ensure_refuses_the_null_id_and_symbolic_refs() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    for zero in ["0".repeat(40), "0".repeat(64)] {
        assert_eq!(
            code(ref_ensure(
                &s.system,
                &json!({"repository": tree, "ref": "refs/x", "state": "present", "commit": zero, "expect": null})
            )),
            "git.input_invalid"
        );
        assert_eq!(
            code(ref_ensure(
                &s.system,
                &json!({"repository": tree, "ref": "refs/heads/main", "state": "absent", "expect": zero})
            )),
            "git.input_invalid",
            "the null id is no expect"
        );
    }
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    let main = git(&tree, &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        code(ref_ensure(
            &s.system,
            &json!({"repository": tree, "ref": "refs/heads/alias", "state": "present", "commit": first, "expect": main})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(ref_ensure(
            &s.system,
            &json!({"repository": tree, "ref": "refs/heads/alias", "state": "absent", "expect": main})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        git(&tree, &["rev-parse", "refs/heads/main"]),
        main,
        "the referent never moved"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "alias"})
        )),
        "git.ref_symbolic"
    );
    let bundle = s.at("b.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let into = json!({"repository": tree, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/alias"});
    assert_eq!(code(fetch(&s.system, &into)), "git.ref_symbolic");
}

#[test]
fn checkout_never_overwrites_ignored_or_untracked_paths_nor_removes_a_nested_repository() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    // The other branch tracks `build.log`, which is an ignored local file on main.
    git(&tree, &["switch", "--quiet", "-c", "other"]);
    std::fs::write(tree.join("build.log"), "tracked\n").expect("tracked");
    git(&tree, &["add", "build.log"]);
    git(&tree, &["commit", "--quiet", "-m", "log"]);
    git(&tree, &["switch", "--quiet", "main"]);
    std::fs::write(tree.join(".git/info/exclude"), "build.log\n").expect("exclude");
    std::fs::write(tree.join("build.log"), "mine\n").expect("ignored");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "other"})
        )),
        "git.checkout_refused"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("build.log")).expect("kept"),
        "mine\n"
    );
    let other = git(&tree, &["rev-parse", "other"]);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": other, "destructive": true})
        )),
        "git.checkout_refused",
        "reset over an ignored file"
    );
    std::fs::remove_file(tree.join("build.log")).expect("gone");

    // A nested repository: never removed by clean, and a reset whose tree needs its place refuses.
    let nested = tree.join("vendor");
    std::fs::create_dir(&nested).expect("nested");
    git(&nested, &["init", "--quiet"]);
    std::fs::write(nested.join("keep"), "x").expect("nested file");
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true})
        )),
        "git.nested_repository",
        "a clean with another repository among the untracked paths refuses"
    );
    assert!(nested.join("keep").exists(), "the nested repository stays");
    assert_eq!(first.len(), second.len());
}

#[test]
fn checkout_reset_refuses_submodules_and_skip_worktree_and_an_unborn_branch() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(&tree, &["update-index", "--skip-worktree", "a.txt"]);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true})
        )),
        "git.checkout_refused"
    );
    git(&tree, &["update-index", "--no-skip-worktree", "a.txt"]);
    git(&tree, &["update-index", "--assume-unchanged", "a.txt"]);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true})
        )),
        "git.checkout_refused"
    );
    git(&tree, &["update-index", "--no-assume-unchanged", "a.txt"]);
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true})
        )),
        "git.checkout_refused",
        "a submodule"
    );

    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": empty, "branch": "main"})
        )),
        "git.checkout_refused",
        "HEAD names an unborn branch"
    );
}

#[test]
fn a_fetch_reads_the_source_first_and_makes_its_repository_in_the_source_format() {
    let s = scratch();
    let source = s.at("sha256");
    std::fs::create_dir(&source).expect("source");
    git(&source, &["init", "--quiet", "--object-format=sha256"]);
    git(
        &source,
        &["commit", "--quiet", "--allow-empty", "-m", "one"],
    );
    let bundle = s.at("sha256.bundle");
    git(
        &source,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    let repository = s.at("mirror.git");

    let lacking = json!({"repository": repository, "create": true, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/gone", "into": "refs/heads/gone"});
    assert_eq!(
        fetch(&s.system, &lacking),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        })
    );
    assert!(
        !repository.exists(),
        "a source without the ref leaves no repository"
    );

    let wanted = json!({"repository": repository, "create": true, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/main"});
    let fetched = fetch(&s.system, &wanted).expect("fetched");
    assert_eq!(
        (fetched.commit.as_deref().map(str::len), fetched.changes),
        (Some(64), 2)
    );
    assert_eq!(
        git(&repository, &["rev-parse", "--show-object-format"]),
        "sha256"
    );
}

#[test]
fn credentials_never_reach_a_file_an_error_or_a_url() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let line = b"https://x-access-token:hunter2secret@127.0.0.1:9\n";
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(line)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
                hex
            })
    };
    std::fs::write(s.at("blobs").join(&digest), line).expect("blob");
    let before = snapshot(&tree);
    let order = json!({"repository": tree, "source": {"url": {"url": "https://127.0.0.1:9/r.git", "credential": {"blob": {"sha256": digest}}}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    let failure = fetch(&s.system, &order).expect_err("unreachable");
    assert_eq!(failure.code, "git.fetch_failed");
    assert!(
        !failure.detail.contains("hunter2secret"),
        "{}",
        failure.detail
    );
    assert_eq!(
        snapshot(&tree),
        before,
        "no credential file in the repository"
    );

    let other = json!({"repository": tree, "source": {"url": {"url": "https://example.com/r.git", "credential": {"blob": {"sha256": digest}}}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    assert_eq!(
        code(fetch(&s.system, &other)),
        "git.input_invalid",
        "a credential for another host refuses"
    );
    for url in [
        "https://example.com/r.git?token=secret",
        "https://example.com/r.git#x",
        "https://u@example.com/r.git",
        "https://example.com/%2e%2e/r.git",
    ] {
        let order = json!({"repository": tree, "source": {"url": {"url": url}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
        let failure = fetch(&s.system, &order).expect_err("refused");
        assert_eq!(failure.code, "git.input_invalid", "{url}");
        assert!(!failure.detail.contains("secret"), "{}", failure.detail);
    }
    let inline = json!({"repository": tree, "source": {"url": {"url": "https://example.com/r.git", "credential": "https://u:inlinesecret@example.com"}}, "ref": "refs/heads/main", "into": "refs/heads/x"});
    let failure = fetch(&s.system, &inline).expect_err("refused");
    assert!(
        !failure.detail.contains("inlinesecret"),
        "serde's echo is dropped: {}",
        failure.detail
    );
    assert_eq!(
        redact("fatal: https://u:tok@host/x and tok", &["tok"]),
        "fatal: https://***@host/x and ***"
    );
}

#[test]
fn a_reset_never_removes_a_folder_or_repository_that_replaced_a_tracked_file() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    // The tracked `a.txt` is replaced on disk by a folder holding a repository with committed work.
    std::fs::remove_file(tree.join("a.txt")).expect("gone");
    let nested = tree.join("a.txt");
    std::fs::create_dir(&nested).expect("folder");
    git(&nested, &["init", "--quiet"]);
    std::fs::write(nested.join("work.txt"), "mine\n").expect("work");
    git(&nested, &["add", "work.txt"]);
    git(&nested, &["commit", "--quiet", "-m", "committed work"]);
    let order = json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true});
    assert_eq!(code(checkout(&s.system, &order)), "git.nested_repository");
    assert!(
        nested.join("work.txt").exists() && nested.join(".git").exists(),
        "the nested repository stays"
    );

    // Ordinary untracked contents in that folder refuse too.
    std::fs::remove_dir_all(&nested).expect("reset fixture");
    std::fs::create_dir(&nested).expect("folder");
    std::fs::write(nested.join("note"), "mine\n").expect("note");
    assert_eq!(code(checkout(&s.system, &order)), "git.checkout_refused");
    assert!(nested.join("note").exists());
}

#[test]
fn a_clean_refuses_a_bare_repository_or_a_deeper_nested_one_before_removing_anything() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::write(tree.join("junk.txt"), "x").expect("junk");
    let bare = tree.join("backup.git");
    git(
        &tree,
        &["init", "--quiet", "--bare", bare.to_str().expect("path")],
    );
    let order = json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true});
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.nested_repository",
        "a bare repository"
    );
    assert!(
        bare.join("HEAD").exists() && tree.join("junk.txt").exists(),
        "nothing was removed"
    );
    std::fs::remove_dir_all(&bare).expect("gone");

    let deep = tree.join("outer/inner");
    std::fs::create_dir_all(&deep).expect("deep");
    git(&deep, &["init", "--quiet"]);
    std::fs::write(tree.join("outer/file"), "x").expect("file");
    assert_eq!(
        code(checkout(&s.system, &order)),
        "git.nested_repository",
        "a deeper nested repository"
    );
    assert!(
        deep.join(".git").exists() && tree.join("junk.txt").exists(),
        "nothing was removed"
    );
    std::fs::remove_dir_all(tree.join("outer")).expect("gone");
    assert_eq!(checkout(&s.system, &order).expect("clean").changes, 1);
    assert_eq!(checkout(&s.system, &order).expect("repeat").changes, 0);
}

#[test]
fn a_switch_beside_an_untracked_sibling_in_a_shared_folder_succeeds() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(&tree, &["switch", "--quiet", "-c", "other"]);
    std::fs::create_dir(tree.join("share")).expect("share");
    std::fs::write(tree.join("share/upstream"), "u\n").expect("upstream");
    git(&tree, &["add", "share/upstream"]);
    git(&tree, &["commit", "--quiet", "-m", "upstream"]);
    git(&tree, &["switch", "--quiet", "main"]);
    std::fs::create_dir_all(tree.join("share")).expect("share");
    std::fs::write(tree.join("share/local"), "mine\n").expect("local");
    let switched =
        checkout(&s.system, &json!({"worktree": tree, "branch": "other"})).expect("switch");
    assert_eq!(switched.changes, 1);
    assert!(tree.join("share/local").exists() && tree.join("share/upstream").exists());
}

#[test]
fn checkout_validates_the_branch_head_names_itself_not_its_referent() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
    let main = git(&tree, &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main"})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "renamed", "rename_from": "main"})
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.ref_symbolic"
    );
    assert_eq!(
        git(&tree, &["rev-parse", "refs/heads/main"]),
        main,
        "the referent never moved"
    );
}

#[test]
fn a_reset_to_a_commit_with_a_submodule_refuses_before_any_change() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    git(&tree, &["commit", "--quiet", "-m", "submodule"]);
    let with = git(&tree, &["rev-parse", "HEAD"]);
    git(&tree, &["reset", "--quiet", "--hard", &second]);
    let order = json!({"worktree": tree, "branch": "main", "reset": with, "destructive": true});
    assert_eq!(code(checkout(&s.system, &order)), "git.checkout_refused");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), second, "nothing moved");
}

#[test]
fn a_fetch_that_makes_a_child_of_a_repository_never_reads_that_repository_configuration() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let bundle = s.at("b.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            bundle.to_str().expect("path"),
            "main",
        ],
    );
    // The parent's own configuration rewrites the bundle path to a source that does not exist.
    git(
        &tree,
        &[
            "config",
            "url./nonexistent.bundle.insteadOf",
            bundle.to_str().expect("path"),
        ],
    );
    let child = tree.join("mirror.git");
    let order = json!({"repository": child, "create": true, "source": {"bundle": {"path": bundle}}, "ref": "refs/heads/main", "into": "refs/heads/main"});
    assert_eq!(
        fetch(&s.system, &order),
        Ok(fetch::Fetched {
            commit: Some(second),
            changes: 2
        })
    );
}

#[test]
fn a_read_returns_every_branch_by_its_full_name_and_refuses_only_an_active_split_index() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["update-ref", "refs/heads/refs/heads/main", &first]);
    let read::Worktree::Present {
        heads: read::Heads::Mapped(heads),
        ..
    } = worktree_read(&s.system, &json!({"worktree": tree})).expect("read")
    else {
        panic!("present")
    };
    assert_eq!(heads.get("refs/heads/main"), Some(&second));
    assert_eq!(
        heads.get("refs/heads/refs/heads/main"),
        Some(&first),
        "no name collapses: {heads:?}"
    );

    git(&tree, &["update-index", "--split-index"]);
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.repository_refused"
    );
    git(&tree, &["update-index", "--no-split-index"]);
    git(&tree, &["config", "core.splitIndex", "false"]);
    assert!(
        worktree_read(&s.system, &json!({"worktree": tree})).is_ok(),
        "a leftover shared index file and splitIndex=false read"
    );

    std::fs::write(tree.join(std::ffi::OsStr::from_bytes(b"raw-\xff")), "x")
        .expect("a name that is not UTF-8");
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.read_failed",
        "a path is never changed"
    );
}

#[test]
fn a_read_returns_every_path_up_to_its_bound_and_says_when_it_truncates() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    // 400 untracked files with 200-byte names, quotes included: about 90 KiB of names, over the bound.
    for index in 0..400 {
        std::fs::write(tree.join(format!("{index:03}-{}\"q", "x".repeat(195))), "x").expect("file");
    }
    let read = worktree_read(&s.system, &json!({"worktree": tree})).expect("read");
    assert!(
        read::embedded(&read) <= read::ANSWER_BYTES,
        "the embedded answer fits: {}",
        read::embedded(&read)
    );
    let read::Worktree::Present { untracked, .. } = read else {
        panic!("present")
    };
    assert_eq!((untracked.count, untracked.truncated), (400, true));
    assert!(
        !untracked.paths.is_empty() && untracked.paths.len() < 400,
        "{}",
        untracked.paths.len()
    );
    assert!(
        untracked.paths[0].starts_with("000-"),
        "Git's order is kept"
    );
}

#[test]
fn checkout_refuses_any_repository_below_the_work_tree_before_any_change() {
    for (what, make) in [
        ("an ignored nested repository", "ignored/inner"),
        ("a deep untracked one", "a/b/c/inner"),
        ("a bare one", "bare.git"),
        ("a .git file", "linked"),
    ] {
        let s = scratch();
        let (tree, first, second) = work(&s);
        let at = tree.join(make);
        std::fs::create_dir_all(&at).expect("folder");
        match what {
            "a bare one" => {
                git(
                    &tree,
                    &["init", "--quiet", "--bare", at.to_str().expect("path")],
                );
            }
            "a .git file" => {
                std::fs::write(at.join(".git"), "gitdir: /nonexistent\n").expect("gitfile");
            }
            _ => {
                git(&at, &["init", "--quiet"]);
            }
        }
        std::fs::write(tree.join(".git/info/exclude"), "ignored/\n").expect("exclude");
        for order in [
            json!({"worktree": tree, "branch": "main", "reset": first, "destructive": true}),
            json!({"worktree": tree, "branch": "other", "start": first}),
            json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true}),
        ] {
            assert_eq!(
                code(checkout(&s.system, &order)),
                "git.nested_repository",
                "{what}: {order}"
            );
        }
        assert_eq!(
            git(&tree, &["rev-parse", "HEAD"]),
            second,
            "{what}: nothing moved"
        );
        assert!(std::fs::symlink_metadata(&at).is_ok(), "{what}: it stays");
    }
    // A link to a repository is not followed.
    let s = scratch();
    let (tree, _, _) = work(&s);
    let outside = s.at("outside");
    std::fs::create_dir(&outside).expect("outside");
    git(&outside, &["init", "--quiet"]);
    std::os::unix::fs::symlink(&outside, tree.join("link")).expect("link");
    assert_eq!(
        checkout(&s.system, &json!({"worktree": tree, "branch": "main"}))
            .expect("no walk through a link")
            .changes,
        0
    );
}

#[test]
fn clean_runs_only_as_its_own_order_on_the_current_branch() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    for order in [
        json!({"worktree": tree, "branch": "main", "clean": true, "destructive": true, "reset": first}),
        json!({"worktree": tree, "branch": "new", "clean": true, "destructive": true, "start": first}),
        json!({"worktree": tree, "branch": "new", "clean": true, "destructive": true, "rename_from": "main"}),
        json!({"worktree": tree, "branch": "other", "clean": true, "destructive": true}),
    ] {
        assert_eq!(
            code(checkout(&s.system, &order)),
            "git.input_invalid",
            "{order}"
        );
    }
}

#[test]
fn the_split_index_check_reads_the_index_header_and_writes_nothing() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let index = |tree: &Path| std::fs::read(tree.join(".git/index")).expect("index");
    assert_eq!(read::linked(&index(&tree), 20), Some(false));
    for version in ["3", "4", "2"] {
        git(&tree, &["update-index", "--index-version", version]);
        assert_eq!(
            read::linked(&index(&tree), 20),
            Some(false),
            "version {version}"
        );
    }
    git(&tree, &["update-index", "--split-index"]);
    assert_eq!(read::linked(&index(&tree), 20), Some(true));
    let before = snapshot(&tree.join(".git"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.repository_refused"
    );
    assert_eq!(
        snapshot(&tree.join(".git")),
        before,
        "the refused read wrote nothing"
    );
    git(&tree, &["update-index", "--no-split-index"]);
    let leftover = std::fs::read_dir(tree.join(".git"))
        .expect("git")
        .flatten()
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("sharedindex.")
        });
    assert!(leftover, "a leftover shared index file");
    assert_eq!(read::linked(&index(&tree), 20), Some(false));
    let before = snapshot(&tree.join(".git"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(worktree_read(&s.system, &json!({"worktree": tree})).is_ok());
    assert_eq!(
        snapshot(&tree.join(".git")),
        before,
        "the read wrote nothing"
    );
    assert_eq!(read::linked(b"not an index", 20), None);
}

/// A recording system: each call's argv is kept, and each answer comes from the first rule whose needle the joined argv
/// holds; a call no rule matches runs for real on the Node (so a guest's Git still reads a real repository in the tests).
#[derive(Debug, Clone, Default)]
pub(crate) struct Script {
    pub(crate) calls: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    pub(crate) rules: Vec<(String, Option<i32>, String, String)>,
    /// One synthetic answer per entry, applied after `skip` earlier matches of its needle run for real. Later matches
    /// fall through to `rules`.
    pub(crate) once: std::sync::Arc<std::sync::Mutex<Vec<Once>>>,
    /// When set, a call inside the instance that no rule matches runs for real on the Node: its `incus exec … runuser -u
    /// <user> --` dropped, its `env -i` and fixed environment kept, these entries added to it.
    pub(crate) real: Option<Vec<String>>,
}

/// One synthetic answer for a single match of `needle`, after `skip` earlier matches run for real.
#[derive(Debug)]
pub(crate) struct Once {
    pub(crate) needle: String,
    /// Matches to let through before this answer is used.
    pub(crate) skip: usize,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) used: bool,
}

impl Script {
    pub(crate) fn answer(&self, argv: &[String], env: &[(String, String)]) -> Result<Ran, Failure> {
        self.calls.lock().expect("calls").push(argv.to_vec());
        let joined = argv.join(" ");
        if let Some(ran) = self.scripted_once(&joined) {
            return Ok(ran);
        }
        for (needle, code, stdout, stderr) in &self.rules {
            if joined.contains(needle.as_str()) {
                return Ok(Ran {
                    code: *code,
                    stdout: stdout.clone().into_bytes(),
                    stderr: stderr.clone(),
                });
            }
        }
        // On the Node a call runs as the system runs it: its argv, in a cleared environment plus its own.
        if self.real.is_some() && argv.first().map(String::as_str) == Some("/usr/bin/timeout") {
            let ran = Command::new(&argv[0])
                .args(&argv[1..])
                .env_clear()
                .envs(
                    env.iter()
                        .map(|(key, value)| (key.as_str(), value.as_str())),
                )
                .output()
                .expect("the call runs");
            return Ok(Ran {
                code: ran.status.code(),
                stdout: ran.stdout,
                stderr: String::from_utf8_lossy(&ran.stderr).into_owned(),
            });
        }
        if let (Some(extra), Some(start)) = (
            &self.real,
            argv.iter().position(|part| part == "/usr/bin/env"),
        ) {
            let ran = Command::new(&argv[start])
                .arg("-i")
                .args(extra)
                .args(&argv[start + 2..])
                .output()
                .expect("the call runs");
            return Ok(Ran {
                code: ran.status.code(),
                stdout: ran.stdout,
                stderr: String::from_utf8_lossy(&ran.stderr).into_owned(),
            });
        }
        Err(Failure::new(
            "git.run_failed",
            format!("no rule for {joined}"),
        ))
    }

    /// The one-shot answer for `joined`, when an entry claims it. `None` lets the call fall through.
    fn scripted_once(&self, joined: &str) -> Option<Ran> {
        let mut once = self.once.lock().expect("once");
        for rule in once.iter_mut() {
            if rule.used || !joined.contains(rule.needle.as_str()) {
                continue;
            }
            if rule.skip > 0 {
                rule.skip -= 1;
                return None;
            }
            rule.used = true;
            return Some(Ran {
                code: rule.code,
                stdout: rule.stdout.clone().into_bytes(),
                stderr: rule.stderr.clone(),
            });
        }
        None
    }
}

fn recording(rules: &[(&str, Option<i32>, &str, &str)]) -> NodeSystem {
    let mut system = NodeSystem::new("/nonexistent");
    system.script = Some(Script {
        calls: std::sync::Arc::default(),
        real: None,
        rules: rules
            .iter()
            .map(|(needle, code, stdout, stderr)| {
                (
                    (*needle).to_owned(),
                    *code,
                    (*stdout).to_owned(),
                    (*stderr).to_owned(),
                )
            })
            // A guest repository whose configuration sets no refused key, unless a rule above says otherwise.
            .chain(std::iter::once((
                "config --list --null --show-scope --includes".to_owned(),
                Some(0),
                String::new(),
                String::new(),
            )))
            .collect(),
        ..Script::default()
    });
    system
}

/// Git's own switch that reads every repository as another user's, as a guest's `.git` that another account owns reads for
/// the order's user.
const FOREIGN: &str = "GIT_TEST_ASSUME_DIFFERENT_OWNER=1";

#[test]
fn with_at_a_repository_its_user_does_not_own_reads_as_on_the_node() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    std::fs::write(tree.join("a.txt"), "three\n").expect("file");
    std::fs::write(tree.join("new.txt"), "new\n").expect("file");
    let path = tree.to_str().expect("UTF-8 path").to_owned();
    // Under the switch, plain Git refuses the repository, as the guest's Git refused it before `safe.directory`.
    let refused = Command::new(GIT)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .args(["-C", &path, "rev-parse", "HEAD"])
        .output()
        .expect("git");
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("dubious ownership"),
        "{refused:?}"
    );
    let guest = foreign_guest();
    let input = json!({"worktree": path, "budget_ms": 5000});
    let node =
        serde_json::to_value(worktree_read(&s.system, &input).expect("node read")).expect("json");
    let mut inside = input;
    inside["at"] = at();
    let read =
        serde_json::to_value(worktree_read(&guest, &inside).expect("guest read")).expect("json");
    assert_eq!(read, node);
    assert_eq!(read["branch"], "main");
    assert_eq!(read["untracked"]["paths"], json!(["new.txt"]));
    assert_eq!(read["modified"]["paths"], json!(["a.txt"]));
    let history = history_read(
        &guest,
        &json!({"repository": path, "at": at(), "budget_ms": 5000,
            "queries": [{"ref": "refs/heads/main"}, {"count": {"from": second, "to": "refs/heads/main"}}]}),
    )
    .expect("history read");
    assert_eq!(
        serde_json::to_value(history).expect("json")["answers"],
        json!([second, 0])
    );
    // Every Git call trusts the order's own path, and only it.
    let gits: Vec<Vec<String>> = calls(&guest)
        .into_iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(gits.len() > 3, "{gits:?}");
    for argv in &gits {
        let trusted: Vec<String> = settings_of(argv)
            .into_iter()
            .filter(|setting| setting.starts_with("safe.directory="))
            .collect();
        assert_eq!(trusted, [format!("safe.directory={path}")], "{argv:?}");
    }
}

/// A guest whose calls run for real on the Node, as a repository another account owns reads for the order's user.
fn foreign_guest() -> NodeSystem {
    let mut guest = NodeSystem::new("/nonexistent");
    guest.script = Some(Script {
        rules: vec![(
            "incus query".to_owned(),
            Some(0),
            RUNNING.to_owned(),
            String::new(),
        )],
        real: Some(vec![FOREIGN.to_owned()]),
        ..Script::default()
    });
    guest
}

#[test]
fn with_at_one_find_and_one_rev_parse_set_a_read_up_and_answer_as_on_the_node() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let bare = s.at("bare.git");
    git(
        &s.at(""),
        &[
            "clone",
            "--quiet",
            "--bare",
            tree.to_str().expect("UTF-8"),
            bare.to_str().expect("UTF-8"),
        ],
    );
    std::fs::write(s.at("file"), "not a repository\n").expect("file");
    let queries = json!([{"ref": "refs/heads/main"}, {"count_set": {"tips": [second], "not": [], "not_remotes": false, "ignore_missing": true}}]);
    let answer = |system: &NodeSystem, repository: &Path, at: Option<serde_json::Value>| {
        let mut input = json!({"repository": repository, "budget_ms": 5000, "queries": queries});
        if let Some(at) = at {
            input["at"] = at;
        }
        history_read(system, &input)
            .map(|read| serde_json::to_value(read).expect("json"))
            .map_err(|failure| failure.code)
    };
    for repository in [tree.clone(), bare, s.at("missing"), s.at("file")] {
        let guest = foreign_guest();
        assert_eq!(
            answer(&guest, &repository, Some(at())),
            answer(&s.system, &repository, None),
            "{}",
            repository.display()
        );
    }
    // A work tree: the state query, one `find`, the configuration, one `rev-parse`, then only the queries' own calls.
    let guest = foreign_guest();
    answer(&guest, &tree, Some(at())).expect("read");
    let setup: Vec<String> = calls(&guest)
        .iter()
        .map(|argv| {
            let tool = argv
                .iter()
                .position(|part| part == "/usr/bin/git" || part == "/usr/bin/find")
                .map_or("incus query", |at| argv[at].as_str());
            let operand = argv
                .iter()
                .position(|part| part == "-C")
                .map_or("", |at| argv[at + 2].as_str());
            format!("{tool} {operand}").trim().to_owned()
        })
        .collect();
    assert_eq!(
        setup[..4],
        [
            "incus query",
            "/usr/bin/find",
            "/usr/bin/git config",
            "/usr/bin/git rev-parse"
        ],
        "{setup:?}"
    );
    assert!(
        !setup[4..]
            .iter()
            .any(|call| call.ends_with("rev-parse") || call.ends_with("find")),
        "{setup:?}"
    );
    // A work tree read: one `rev-parse` answers both the top folder and the Git folder.
    let guest = foreign_guest();
    worktree_read(
        &guest,
        &json!({"worktree": tree, "at": at(), "budget_ms": 5000}),
    )
    .expect("tree");
    let parses = calls(&guest)
        .iter()
        .filter(|argv| {
            argv.windows(2)
                .any(|pair| pair[0] == "-C" && pair[1].ends_with("work"))
                && argv.iter().any(|part| part == "rev-parse")
        })
        .count();
    assert_eq!(parses, 1);
}

/// Main's argv of one Git call (before `git.at_safe_directory`), `bound` being `timeout`'s: on the Node, or inside
/// `instance-12` as `agent`; then the one `-c safe.directory=<path>` this group adds inside an instance.
/// Where a Git call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Node,
    Instance,
}

fn mains_git_argv(path: &str, place: Place, bound: &str, operands: &[String]) -> Vec<String> {
    let mut expected: Vec<String> = Vec::new();
    if place == Place::Instance {
        expected.extend(
            [
                "/usr/bin/incus",
                "--project",
                "orbit-instances",
                "exec",
                "--disable-stdin",
                "--cwd",
                path,
                "instance-12",
                "--",
                "/usr/sbin/runuser",
                "-u",
                "agent",
                "--",
                "/usr/bin/env",
                "-i",
                "PATH=/usr/bin:/bin",
                "HOME=/nonexistent",
                "LC_ALL=C",
                "GIT_CONFIG_NOSYSTEM=1",
                "GIT_CONFIG_GLOBAL=/dev/null",
                "GIT_TERMINAL_PROMPT=0",
                "GIT_ASKPASS=/bin/false",
            ]
            .map(str::to_owned),
        );
        expected.push(format!(
            "GIT_CEILING_DIRECTORIES={}",
            Path::new(path).parent().expect("parent").display()
        ));
    }
    expected.extend(
        [
            "/usr/bin/timeout",
            "--signal=KILL",
            bound,
            "/usr/bin/git",
            "--no-optional-locks",
        ]
        .map(str::to_owned),
    );
    for setting in FIXED {
        expected.extend(["-c".to_owned(), setting.to_owned()]);
    }
    expected.extend(["-C".to_owned(), path.to_owned()]);
    expected.extend(operands.iter().cloned());
    expected
}

/// Every Git call of `system`, checked whole: main's argv, plus exactly `-c safe.directory=<path>` after the fixed settings
/// inside an instance, and nothing more on the Node.
fn assert_git_calls_are_mains(system: &NodeSystem, path: &str, place: Place) -> usize {
    let gits: Vec<Vec<String>> = calls(system)
        .into_iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    for argv in &gits {
        let git = argv
            .iter()
            .position(|part| part == "/usr/bin/git")
            .expect("git");
        let tail = argv.iter().position(|part| part == "-C").expect("-C");
        let mut expected = mains_git_argv(path, place, &argv[git - 1], &argv[tail + 2..]);
        if place == Place::Instance {
            let at = expected.iter().position(|part| part == "-C").expect("-C");
            expected.splice(at..at, ["-c".to_owned(), format!("safe.directory={path}")]);
        }
        assert_eq!(argv, &expected);
    }
    gits.len()
}

#[test]
fn without_at_every_call_and_answer_is_mains_and_with_at_only_safe_directory_is_added() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    std::fs::write(tree.join("new.txt"), "new\n").expect("file");
    let path = tree.to_str().expect("UTF-8 path").to_owned();
    let tree_input = json!({"worktree": path, "budget_ms": 5000, "lossy_names": true});
    let history_input = json!({"repository": path, "budget_ms": 5000, "queries": [{"ref": "refs/heads/main"},
        {"count_set": {"tips": [second], "not": [], "not_remotes": true, "ignore_missing": true}}, {"holds": [second]}]});
    // On the Node: the recorded calls run for real, each argv is main's, and the answer bytes are the system's own.
    let mut node = NodeSystem::new("/nonexistent");
    node.script = Some(Script {
        real: Some(Vec::new()),
        ..Script::default()
    });
    let tree_node = serde_json::to_string(&worktree_read(&node, &tree_input).expect("node tree"))
        .expect("json");
    let history_node =
        serde_json::to_string(&history_read(&node, &history_input).expect("node history"))
            .expect("json");
    assert!(assert_git_calls_are_mains(&node, &path, Place::Node) > 5);
    assert_eq!(
        tree_node,
        serde_json::to_string(&worktree_read(&s.system, &tree_input).expect("tree")).expect("json")
    );
    assert_eq!(
        history_node,
        serde_json::to_string(&history_read(&s.system, &history_input).expect("history"))
            .expect("json")
    );
    // The Node's failure codes stay: a missing path, a folder that holds no repository, a file.
    std::fs::create_dir(s.at("plain")).expect("plain");
    std::fs::write(s.at("file"), "not a repository\n").expect("file");
    for (missing, expected) in [
        (s.at("missing"), "git.repository_missing"),
        (s.at("plain"), "git.repository_missing"),
        (s.at("file"), "git.read_failed"),
    ] {
        let input = json!({"repository": missing, "budget_ms": 5000, "queries": [{"ref": "refs/heads/main"}]});
        assert_eq!(
            code(history_read(&s.system, &input)),
            expected,
            "{}",
            missing.display()
        );
    }
    // Inside an instance, as a user who does not own the `.git`: main's argv plus the one setting, the same answers.
    for (input, answer) in [(tree_input, tree_node), (history_input, history_node)] {
        let guest = foreign_guest();
        let mut inside = input.clone();
        inside["at"] = at();
        let read = if input.get("worktree").is_some() {
            serde_json::to_string(&worktree_read(&guest, &inside).expect("guest tree"))
                .expect("json")
        } else {
            serde_json::to_string(&history_read(&guest, &inside).expect("guest history"))
                .expect("json")
        };
        assert_eq!(read, answer);
        assert!(assert_git_calls_are_mains(&guest, &path, Place::Instance) > 3);
    }
}

#[test]
fn with_at_a_folder_reached_through_a_link_whose_name_holds_a_line_break_refuses() {
    let s = scratch();
    // `w` links to `w\nX`, whose top folder Git prints as `<scratch>/w`, a line break, `X`: its first line is the order's path.
    let real = s.at("w\nX");
    std::fs::create_dir(&real).expect("folder");
    git(&real, &["init", "--quiet"]);
    std::fs::write(real.join("a.txt"), "one\n").expect("file");
    git(&real, &["add", "a.txt"]);
    git(&real, &["commit", "--quiet", "-m", "one"]);
    let link = s.at("w");
    std::os::unix::fs::symlink(&real, &link).expect("link");
    let path = link.to_str().expect("UTF-8 path").to_owned();
    let tree = foreign_guest();
    assert_eq!(
        code(worktree_read(
            &tree,
            &json!({"worktree": path, "at": at(), "budget_ms": 5000})
        )),
        "git.read_failed"
    );
    let checked = foreign_guest();
    assert_eq!(
        code(checkout(
            &checked,
            &json!({"worktree": path, "branch": "main", "at": at()})
        )),
        "git.checkout_failed"
    );
    let history = foreign_guest();
    assert_eq!(
        code(history_read(
            &history,
            &json!({"repository": path, "at": at(), "budget_ms": 5000,
            "queries": [{"ref": "refs/heads/main"}]})
        )),
        "git.read_failed"
    );
    // Each refused at its identity check: no status, checkout or ref read ran.
    for system in [&tree, &checked, &history] {
        assert!(!calls(system).iter().any(|argv| argv
            .iter()
            .any(|part| matches!(part.as_str(), "status" | "checkout" | "show-ref" | "switch"))));
    }
}

#[test]
fn with_at_a_path_with_a_star_component_refuses_before_anything_runs() {
    for path in ["/srv/*", "/srv/*/workspace", "/*"] {
        let system = recording(&[]);
        let orders: [(&str, Result<(), Failure>); 5] = [
            ("worktree.read", worktree_read(&system, &json!({"worktree": path, "at": at()})).map(drop)),
            ("history.read", history_read(&system, &json!({"repository": path, "at": at(), "budget_ms": 1000, "queries": [{"ref": "refs/heads/main"}]})).map(drop)),
            ("checkout", checkout(&system, &json!({"worktree": path, "branch": "main", "at": at()})).map(drop)),
            ("ref.ensure", ref_ensure(&system, &json!({"repository": path, "ref": "refs/heads/x", "state": "absent", "expect": null, "at": at()})).map(drop)),
            ("fetch", fetch(&system, &json!({"repository": path, "ref": "refs/heads/main", "source": {"bundle": {"path": "/var/tmp/b.bundle"}}, "at": at()})).map(drop)),
        ];
        for (name, answer) in orders {
            assert_eq!(code(answer), "git.input_invalid", "{name} {path}");
        }
        assert_eq!(calls(&system), Vec::<Vec<String>>::new(), "{path}");
    }
    // A `*` inside a name is no wildcard, and on the Node nothing changes.
    let system = recording(&[]);
    assert_ne!(
        code(history_read(
            &system,
            &json!({"repository": "/srv/a*b", "at": at(), "budget_ms": 1000, "queries": [{"ref": "refs/heads/main"}]})
        )),
        "git.input_invalid"
    );
    assert_ne!(
        code(history_read(
            &NodeSystem::new("/nonexistent"),
            &json!({"repository": "/nonexistent/*", "budget_ms": 1000, "queries": [{"ref": "refs/heads/main"}]})
        )),
        "git.input_invalid"
    );
}

#[test]
fn without_at_no_call_trusts_a_directory() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let system = recording(&[]);
    let _ = history_read(
        &system,
        &json!({"repository": tree, "budget_ms": 5000, "queries": [{"ref": "refs/heads/main"}]}),
    );
    let recorded = calls(&system);
    assert_ne!(recorded, Vec::<Vec<String>>::new());
    for argv in &recorded {
        assert!(
            !argv.iter().any(|part| part.starts_with("safe.directory")),
            "{argv:?}"
        );
    }
}

fn calls(system: &NodeSystem) -> Vec<Vec<String>> {
    system
        .script
        .as_ref()
        .expect("script")
        .calls
        .lock()
        .expect("calls")
        .clone()
}

const RUNNING: &str = r#"{"status": "Running"}"#;

fn at() -> serde_json::Value {
    json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "agent"})
}

#[test]
fn global_identity_read_reports_one_key_without_exposing_its_value() {
    let order = json!({"at": at(), "key": "user.name"});
    for (status, value, present) in [(0, "One Identity\n", true), (0, " \n", false), (1, "", false)] {
        let system = recording(&[
            ("/state?project=orbit-instances", Some(0), r#"{"status":"Running"}"#, ""),
            ("getent passwd -- agent", Some(0), "agent:x:2750:2750::/home/agent:/bin/bash\n", ""),
            ("config --global --get -- user.name", Some(status), value, ""),
        ]);
        let result = crate::config::config_read(&system, &order).unwrap();
        assert_eq!(json!(result), json!({"present": present}));
    }

    let system = recording(&[]);
    let unsupported = json!({"at": at(), "key": "credential.helper"});
    assert_eq!(code(crate::config::config_read(&system, &unsupported)), "git.input_invalid");
    assert!(system.script.unwrap().calls.lock().unwrap().is_empty());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one recorded read, its every call checked"
)]
fn with_at_each_git_call_keeps_its_argv_inside_incus_exec_as_the_user() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        (
            "symbolic-ref --quiet --no-recurse HEAD",
            Some(0),
            "refs/heads/main\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/heads/main", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/main",
            Some(0),
            "1111111111111111111111111111111111111111\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(1),
            "",
            "fatal: 'refs/stash' - not a valid ref",
        ),
        (
            "status --porcelain=v2",
            Some(0),
            "# branch.oid 1111111111111111111111111111111111111111\0? new.txt\0",
            "",
        ),
        (
            "for-each-ref",
            Some(0),
            "1111111111111111111111111111111111111111 \0refs/heads/main\0",
            "",
        ),
    ]);
    let read = worktree_read(
        &system,
        &json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000}),
    )
    .expect("read");
    let read = serde_json::to_value(read).expect("json");
    assert_eq!(read["branch"], "main");
    assert_eq!(read["untracked"]["paths"], json!(["new.txt"]));
    let calls = calls(&system);
    assert_eq!(
        calls[0],
        [
            "/usr/bin/incus",
            "query",
            "/1.0/instances/instance-12/state?project=orbit-instances"
        ]
    );
    let status = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "status"))
        .expect("status");
    let git = status
        .iter()
        .position(|part| part == "/usr/bin/git")
        .expect("git");
    assert_eq!(
        status[..15],
        [
            "/usr/bin/incus",
            "--project",
            "orbit-instances",
            "exec",
            "--disable-stdin",
            "--cwd",
            "/srv/workspace",
            "instance-12",
            "--",
            "/usr/sbin/runuser",
            "-u",
            "agent",
            "--",
            "/usr/bin/env",
            "-i"
        ]
    );
    assert!(
        status[15..git - 3].iter().all(|part| part.contains('=')),
        "only the fixed environment: {status:?}"
    );
    // Under a budget the guest's `timeout` kills Git with what is left of the budget, to the millisecond.
    assert_eq!(
        status[git - 3..git - 1],
        ["/usr/bin/timeout", "--signal=KILL"]
    );
    assert!(
        status[git - 1]
            .split_once('.')
            .is_some_and(|(_, ms)| ms.len() == 3)
            && status[git - 1]
                .parse::<f64>()
                .is_ok_and(|seconds| seconds > 0.0 && seconds <= 2.0),
        "{status:?}"
    );
    assert_eq!(status[git + 1], "--no-optional-locks");
    assert!(status.ends_with(&[
        "-C".to_owned(),
        "/srv/workspace".to_owned(),
        "status".to_owned(),
        "--porcelain=v2".to_owned(),
        "--branch".to_owned(),
        "-z".to_owned(),
        "--untracked-files=all".to_owned(),
        "--no-renames".to_owned()
    ]));
    // Inside the instance the repository's configuration is read for refused keys before any other Git call.
    let first_git = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .expect("git");
    assert!(
        first_git.iter().any(|part| part == "--show-scope"),
        "{first_git:?}"
    );
}

#[test]
fn at_refuses_bad_names_and_root_before_anything_runs() {
    for bad in [
        json!({"instance": {"project": "-x", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "123"}, "user": "agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "ab-"}, "user": "agent"}),
        json!({"instance": {"project": "a_b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "ab.", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "ab-", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a".repeat(65), "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a+b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a/b", "name": "instance-12"}, "user": "agent"}),
        // Unicode white space Incus refuses, and NUL, which no argument list carries.
        json!({"instance": {"project": "a\u{a0}b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a\u{2003}b", "name": "instance-12"}, "user": "agent"}),
        json!({"instance": {"project": "a\u{0}b", "name": "instance-12"}, "user": "agent"}),
        json!(null),
        json!({"instance": {"project": "orbit-instances", "name": "a;b"}, "user": "agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "root"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "Agent"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "-u"}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "a".repeat(33)}),
        json!({"instance": {"project": "orbit-instances", "name": "instance-12"}, "user": "agent", "uid": 0}),
    ] {
        let system = recording(&[]);
        for input in [
            json!({"worktree": "/srv/workspace", "at": bad}),
            json!({"worktree": "/srv/workspace", "branch": "main", "at": bad}),
            json!({"repository": "/r", "ref": "refs/heads/x", "state": "absent", "expect": null, "at": bad}),
            json!({"repository": "/r", "ref": "refs/heads/x", "into": "refs/heads/x", "source": {"bundle": {"path": "/b"}}, "at": bad}),
            json!({"repository": "/r", "budget_ms": 100, "queries": [{"holds": []}], "at": bad}),
        ] {
            let failure = match input
                .get("queries")
                .map(|_| 0)
                .or(input.get("into").map(|_| 1))
                .or(input.get("state").map(|_| 2))
                .or(input.get("branch").map(|_| 3))
                .unwrap_or(4)
            {
                0 => history_read(&system, &input).map(|_| ()),
                1 => fetch(&system, &input).map(|_| ()),
                2 => ref_ensure(&system, &input).map(|_| ()),
                3 => checkout(&system, &input).map(|_| ()),
                _ => worktree_read(&system, &input).map(|_| ()),
            };
            assert_eq!(code(failure), "git.input_invalid", "{input}");
        }
        assert_eq!(calls(&system).len(), 0, "nothing ran for {bad}");
    }
    let system = recording(&[]);
    for budget in [json!(0), json!(10_001), json!(null)] {
        assert_eq!(
            code(worktree_read(
                &system,
                &json!({"worktree": "/srv/workspace", "budget_ms": budget})
            )),
            "git.input_invalid"
        );
    }
    assert_eq!(
        code(fetch(
            &system,
            &json!({"repository": "/r", "ref": "refs/heads/x", "into": "refs/heads/x", "create": true,
            "source": {"bundle": {"path": "/b"}}, "at": at()})
        )),
        "git.input_invalid"
    );
    assert_eq!(calls(&system).len(), 0);
}

#[test]
fn names_incus_admits_pass_and_reach_the_instance_query() {
    for (project, name, url) in [
        (
            "a".repeat(64),
            "1st",
            format!("/1.0/instances/1st/state?project={}", "a".repeat(64)),
        ),
        (
            "a.b".to_owned(),
            "A-1".to_owned().leak(),
            "/1.0/instances/A-1/state?project=a.b".to_owned(),
        ),
        (
            "a#b~c@d".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%23b~c%40d".to_owned(),
        ),
        // Incus 7.0.2 admits `:`, U+0001 and DEL in a project name.
        (
            "a:b".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%3Ab".to_owned(),
        ),
        (
            "a\u{1}b".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%01b".to_owned(),
        ),
        (
            "a\u{7f}b".to_owned(),
            "x",
            "/1.0/instances/x/state?project=a%7Fb".to_owned(),
        ),
    ] {
        let system = recording(&[("incus query", Some(0), r#"{"status": "Stopped"}"#, "")]);
        let at = json!({"instance": {"project": project, "name": name}, "user": "agent"});
        assert_eq!(
            code(worktree_read(&system, &json!({"worktree": "/w", "at": at}))),
            "git.instance_unavailable"
        );
        assert_eq!(calls(&system)[0][2], url);
    }
}

#[test]
fn a_failed_exec_stays_unreachable_through_every_path_probe() {
    let failing = || {
        recording(&[
            ("incus query", Some(0), RUNNING, ""),
            ("exec", Some(1), "", "runuser: user agent does not exist"),
        ])
    };
    assert_eq!(
        code(worktree_read(
            &failing(),
            &json!({"worktree": "/w", "at": at()})
        )),
        "git.instance_unreachable"
    );
    for source in [
        json!({"bundle": {"path": "/tmp/b.bundle"}}),
        json!({"url": {"url": "https://example.com/r.git"}}),
    ] {
        assert_eq!(
            code(fetch(
                &failing(),
                &json!({"repository": "/r", "ref": "refs/heads/x", "into": "refs/heads/x", "source": source, "at": at()})
            )),
            "git.instance_unreachable"
        );
    }
    assert_eq!(
        code(history_read(
            &failing(),
            &json!({"repository": "/r", "budget_ms": 1000, "queries": [{"holds": []}], "at": at()})
        )),
        "git.instance_unreachable"
    );
}

#[test]
fn a_stopped_instance_is_unavailable_and_an_exec_failure_is_unreachable() {
    let stopped = recording(&[("incus query", Some(0), r#"{"status": "Stopped"}"#, "")]);
    assert_eq!(
        code(worktree_read(
            &stopped,
            &json!({"worktree": "/w", "at": at()})
        )),
        "git.instance_unavailable"
    );
    assert_eq!(
        calls(&stopped).len(),
        1,
        "a stopped instance is never woken"
    );
    let missing = recording(&[("incus query", Some(1), "", "Error: Instance not found")]);
    assert_eq!(
        code(ref_ensure(
            &missing,
            &json!({"repository": "/r", "ref": "refs/heads/x", "state": "absent", "expect": null, "at": at()})
        )),
        "git.instance_unreachable"
    );
    let refused = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("exec", Some(1), "", "runuser: user agent does not exist"),
    ]);
    assert_eq!(
        code(checkout(
            &refused,
            &json!({"worktree": "/w", "branch": "main", "at": at()})
        )),
        "git.instance_unreachable"
    );
}

#[test]
fn the_budget_kills_the_process_group_at_its_deadline() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let mut system = s.system.clone();
    system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(150));
    let started = std::time::Instant::now();
    // A descendant that ignores TERM and would outlive the bound: the whole group goes at the deadline, and the process
    // itself is gone, not only the answer.
    let pid_file = s.at("descendant.pid");
    let script = format!(
        "trap '' TERM; (trap '' TERM; exec sleep 30) & echo $! > {}; wait",
        pid_file.display()
    );
    let ran = system.exec(&["/bin/sh".to_owned(), "-c".to_owned(), script], &[], &[]);
    assert_eq!(code(ran), "git.read_timeout");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let pid = std::fs::read_to_string(&pid_file)
        .expect("pid")
        .trim()
        .to_owned();
    let gone = (0..200).any(|_| {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let alive = state
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'));
        if alive {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        !alive
    });
    assert!(gone, "the descendant {pid} outlived the answer");
    // A read whose budget is spent answers the same code.
    let spent = s.system.targeted(None, Some(1)).expect("budget");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(
        code(worktree_read(
            &spent,
            &json!({"worktree": tree.display().to_string()})
        )),
        "git.read_timeout"
    );
}

fn bundle_input(repository: &Path, path: &Path, exclude: &[&str]) -> serde_json::Value {
    json!({"repository": repository.display().to_string(), "ref": "refs/heads/main", "exclude": exclude,
        "path": path.display().to_string(), "mode": "0640"})
}

#[test]
fn a_bundle_round_trips_through_fetch_and_repeats_with_no_change() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = scratch();
    let (tree, first, second) = work(&s);
    let file = s.at("main.bundle");
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let made =
        bundle_ensure(&s.system, &bundle_input(&tree, &file, &[&first, missing])).expect("bundle");
    let made = serde_json::to_value(&made).expect("json");
    assert_eq!(made["changes"], 1);
    assert_eq!(
        made["heads"],
        json!([{"ref": "refs/heads/main", "commit": second}])
    );
    assert_eq!(
        made["prerequisites"],
        json!([first]),
        "the commit the repository lacks is dropped"
    );
    assert_eq!(made["bytes"], std::fs::metadata(&file).expect("file").len());
    assert_eq!(
        std::fs::metadata(&file).expect("file").permissions().mode() & 0o777,
        0o640
    );
    let again = serde_json::to_value(
        bundle_ensure(&s.system, &bundle_input(&tree, &file, &[&first])).expect("again"),
    )
    .expect("json");
    assert_eq!(again["changes"], 0);
    assert_eq!(again["sha256"], made["sha256"]);
    assert_eq!(
        std::fs::read_dir(s.dir.path()).expect("dir").count(),
        3,
        "no temporary file is left: {:?}",
        std::fs::read_dir(s.dir.path())
            .expect("dir")
            .collect::<Vec<_>>()
    );
    // A receiver that holds the prerequisite fetches the bundle.
    let receiver = s.at("receiver.git");
    git(
        s.dir.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            receiver.to_str().expect("path"),
        ],
    );
    git(
        &receiver,
        &[
            "fetch",
            "--quiet",
            tree.to_str().expect("path"),
            &format!("{first}:refs/heads/base"),
        ],
    );
    let fetched = fetch(
        &s.system,
        &json!({"repository": receiver.display().to_string(), "ref": "refs/heads/main",
        "into": "refs/heads/main", "source": {"bundle": {"path": file.display().to_string()}}}),
    )
    .expect("fetch");
    assert_eq!(fetched.commit.as_deref(), Some(second.as_str()));
}

#[test]
fn a_bundle_refuses_bad_input_a_missing_ref_and_a_symbolic_ref() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let file = s.at("b.bundle");
    let mut input = bundle_input(&tree, &file, &[]);
    input["mode"] = json!("644");
    assert_eq!(code(bundle_ensure(&s.system, &input)), "git.input_invalid");
    let many: Vec<&str> = std::iter::repeat_n(first.as_str(), 17).collect();
    assert_eq!(
        code(bundle_ensure(&s.system, &bundle_input(&tree, &file, &many))),
        "git.input_invalid"
    );
    assert_eq!(
        code(bundle_ensure(
            &s.system,
            &bundle_input(&s.at("none"), &file, &[])
        )),
        "git.repository_missing"
    );
    let mut input = bundle_input(&tree, &file, &[]);
    input["ref"] = json!("refs/heads/gone");
    assert_eq!(code(bundle_ensure(&s.system, &input)), "git.ref_missing");
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    input["ref"] = json!("refs/heads/alias");
    assert_eq!(code(bundle_ensure(&s.system, &input)), "git.ref_symbolic");
    let head = git(&tree, &["rev-parse", "HEAD"]);
    assert_eq!(
        code(bundle_ensure(
            &s.system,
            &bundle_input(&tree, &file, &[&head])
        )),
        "git.bundle_failed",
        "an empty bundle fails"
    );
    assert!(!file.exists());
}

fn history(
    s: &Scratch,
    repository: &Path,
    queries: &serde_json::Value,
) -> Result<serde_json::Value, Failure> {
    history_read(&s.system, &json!({"repository": repository.display().to_string(), "budget_ms": 10_000, "queries": queries}))
        .map(|answer| serde_json::to_value(answer).expect("json"))
}

#[test]
fn a_history_read_answers_each_query_kind_in_order() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["switch", "--quiet", "-c", "side", &first]);
    std::fs::write(tree.join("c.txt"), "c\n").expect("file");
    git(&tree, &["add", "c.txt"]);
    git(&tree, &["commit", "--quiet", "-m", "side"]);
    let side = git(&tree, &["rev-parse", "HEAD"]);
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let answered = history(&s, &tree, &json!([
        {"holds": [second, missing, first]},
        {"count": {"from": first, "to": "refs/heads/main"}},
        {"merge_base": ["refs/heads/main", side]},
        {"is_ancestor": [first, "refs/heads/side"]},
        {"is_ancestor": ["refs/heads/side", "refs/heads/main"]},
        {"changed_paths": {"from": "refs/heads/main", "to": side}},
        {"reachable": {"tips": ["refs/heads/main", missing, "refs/heads/gone"], "not": [first]}},
    ])).expect("history");
    assert_eq!(
        answered,
        json!({"answers": [
            [second, first],
            1,
            first,
            true,
            false,
            {"count": 2, "paths": ["a.txt", "c.txt"], "truncated": false},
            {"commits": [second], "truncated": false},
        ]})
    );
}

#[test]
fn a_history_read_truncates_refuses_and_fails_as_typed() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    // Paths that pass the 48 KiB bound together.
    for index in 0..700 {
        std::fs::write(tree.join(format!("{index:04}-{}", "p".repeat(80))), "x").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    let answered = history(
        &s,
        &tree,
        &json!([{"changed_paths": {"from": second, "to": "refs/heads/main"}}]),
    )
    .expect("history");
    let list = &answered["answers"][0];
    assert_eq!(list["count"], 700);
    assert_eq!(list["truncated"], true);
    assert!(list["paths"].as_array().expect("paths").len() < 700);
    assert!(read::embedded(&answered) <= read::ANSWER_BYTES);
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    assert_eq!(
        code(history(
            &s,
            &tree,
            &json!([{"merge_base": ["refs/heads/alias", first]}])
        )),
        "git.ref_symbolic"
    );
    assert_eq!(
        code(history(
            &s,
            &tree,
            &json!([{"count": {"from": "abcdefabcdefabcdefabcdefabcdefabcdefabcd", "to": first}}])
        )),
        "git.read_failed",
        "a missing commit outside holds and reachable fails"
    );
    for bad in [
        json!([]),
        json!([{"merge_base": ["HEAD", first]}]),
        json!([{"merge_base": ["--all", first]}]),
        json!([{"holds": ["main"]}]),
        json!([{"log": {}}]),
        json!([{"reachable": {"tips": [], "not": []}}]),
    ] {
        assert_eq!(code(history(&s, &tree, &bad)), "git.input_invalid", "{bad}");
    }
    let many: Vec<serde_json::Value> = (0..65).map(|_| json!({"holds": [first]})).collect();
    assert_eq!(code(history(&s, &tree, &json!(many))), "git.input_invalid");
    let timed = s.system.targeted(None, Some(1)).expect("budget");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(
        code(history_read(
            &timed,
            &json!({"repository": tree.display().to_string(), "budget_ms": 1,
        "queries": [{"holds": [first]}]})
        )),
        "git.read_timeout"
    );
}

#[test]
fn reachable_stops_at_its_bound_and_says_so() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let mut script = String::new();
    for index in 0..5001 {
        std::fmt::Write::write_fmt(
            &mut script,
            format_args!("commit refs/heads/long\ncommitter T <t@t> {index} +0000\ndata 0\n\n"),
        )
        .expect("script");
    }
    let mut import = Command::new(GIT)
        .arg("-C")
        .arg(&tree)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("import");
    std::io::Write::write_all(import.stdin.as_mut().expect("stdin"), script.as_bytes())
        .expect("write");
    assert!(import.wait().expect("wait").success());
    let answered = history(
        &s,
        &tree,
        &json!([{"reachable": {"tips": ["refs/heads/long"], "not": []}}]),
    )
    .expect("history");
    let commits = answered["answers"][0]["commits"]
        .as_array()
        .expect("commits")
        .len();
    assert!(commits > 0 && commits < 5000, "{commits}");
    assert_eq!(answered["answers"][0]["truncated"], true);
    assert!(read::embedded(&answered) <= read::ANSWER_BYTES);
    // Under the bound, the newest commits come first and nothing is cut.
    let few = history(
        &s,
        &tree,
        &json!([{"reachable": {"tips": ["refs/heads/long"], "not": ["refs/heads/long~3"]}}]),
    );
    assert_eq!(
        code(few),
        "git.input_invalid",
        "a revision is a full object id or a full ref only"
    );
    let tip = git(&tree, &["rev-parse", "long"]);
    let base = git(&tree, &["rev-parse", "long~3"]);
    let few = history(
        &s,
        &tree,
        &json!([{"reachable": {"tips": [tip], "not": [base]}}]),
    )
    .expect("history");
    assert_eq!(
        few["answers"][0]["commits"]
            .as_array()
            .expect("commits")
            .len(),
        3
    );
    assert_eq!(few["answers"][0]["commits"][0], json!(tip));
    assert_eq!(few["answers"][0]["truncated"], false);
}

#[test]
fn with_at_a_bundle_is_read_inside_the_instance_and_checkout_walks_its_disk_there() {
    let oid = "2222222222222222222222222222222222222222";
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "ff", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("symbolic-ref --quiet -- refs/heads/sync", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/sync",
            Some(0),
            "2222222222222222222222222222222222222222\n",
            "",
        ),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/heads/main\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    let fetched = fetch(
        &system,
        &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/sync",
        "source": {"bundle": {"path": "/tmp/sync.bundle"}}, "at": at()}),
    )
    .expect("fetch");
    assert_eq!((fetched.commit.as_deref(), fetched.changes), (Some(oid), 0));
    let calls = calls(&system);
    let heads = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "list-heads"))
        .expect("list-heads");
    assert_eq!(
        heads[..8],
        [
            "/usr/bin/incus",
            "--project",
            "orbit-instances",
            "exec",
            "--disable-stdin",
            "--cwd",
            "/srv/workspace",
            "instance-12"
        ]
    );
    assert!(heads.ends_with(&[
        "bundle".to_owned(),
        "list-heads".to_owned(),
        "--".to_owned(),
        "/tmp/sync.bundle".to_owned()
    ]));
    let probe = calls
        .iter()
        .find(|argv| argv.iter().any(|part| part == "/usr/bin/find"))
        .expect("find");
    assert!(probe.ends_with(&[
        "/usr/bin/find".to_owned(),
        "/tmp/sync.bundle".to_owned(),
        "-maxdepth".to_owned(),
        "0".to_owned(),
        "-printf".to_owned(),
        "%y%Y".to_owned()
    ]));
    assert!(
        probe[..probe.len() - 10].ends_with(&["/usr/bin/env".to_owned(), "-i".to_owned()])
            && probe[probe.len() - 10..probe.len() - 7]
                == ["LC_ALL=C", "/usr/bin/timeout", "--signal=KILL"],
        "find takes no environment and runs under the bound: {probe:?}"
    );

    let nested = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        (
            "-mindepth 1",
            Some(0),
            "d src\0d src/vendor\0f src/vendor/.git\0",
            "",
        ),
    ]);
    assert_eq!(
        code(checkout(
            &nested,
            &json!({"worktree": "/srv/workspace", "branch": "main", "at": at()})
        )),
        "git.nested_repository"
    );
}

#[test]
fn a_fetch_refuses_a_linked_bundle_and_a_dangling_repository_is_missing() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let file = s.at("main.bundle");
    bundle_ensure(&s.system, &bundle_input(&tree, &file, &[])).expect("bundle");
    let link = s.at("link.bundle");
    std::os::unix::fs::symlink(&file, &link).expect("link");
    let receiver = s.at("receiver.git");
    git(
        s.dir.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            receiver.to_str().expect("path"),
        ],
    );
    let input = |repository: &Path, bundle: &Path| {
        json!({"repository": repository.display().to_string(), "ref": "refs/heads/main", "into": "refs/heads/main",
            "source": {"bundle": {"path": bundle.display().to_string()}}})
    };
    assert_eq!(
        code(fetch(&s.system, &input(&receiver, &link))),
        "git.input_invalid"
    );
    assert_eq!(git(&receiver, &["for-each-ref"]), "", "no ref moved");
    let dangling = s.at("dangling.git");
    std::os::unix::fs::symlink(s.at("nowhere"), &dangling).expect("link");
    assert_eq!(
        code(fetch(&s.system, &input(&dangling, &file))),
        "git.repository_missing"
    );
}

#[test]
fn an_equal_bundle_takes_the_exact_mode_with_no_change_and_a_new_one_never_shows_its_bytes() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = scratch();
    let (tree, _, _) = work(&s);
    let file = s.at("main.bundle");
    let mut input = bundle_input(&tree, &file, &[]);
    input["mode"] = json!("0600");
    bundle_ensure(&s.system, &input).expect("bundle");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o4644)).expect("chmod");
    let again = bundle_ensure(&s.system, &input).expect("again");
    assert_eq!(again.changes, 0, "the same bytes are no change");
    assert_eq!(
        std::fs::metadata(&file).expect("file").permissions().mode() & 0o7777,
        0o600
    );
    // Git writes the new bundle inside a private folder, which is gone afterwards.
    let left: Vec<_> = std::fs::read_dir(s.dir.path())
        .expect("dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(
        left.iter()
            .all(|name| !name.to_string_lossy().ends_with(".tmp")),
        "{left:?}"
    );
}

#[test]
fn a_bundle_whose_prerequisite_subject_is_not_utf8_is_read() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    std::fs::write(tree.join("c.txt"), "c\n").expect("file");
    git(&tree, &["add", "c.txt"]);
    let message = s.at("message");
    std::fs::write(&message, b"caf\xe9\n").expect("message");
    git(
        &tree,
        &[
            "-c",
            "i18n.commitEncoding=latin1",
            "commit",
            "--quiet",
            "-F",
            message.to_str().expect("path"),
        ],
    );
    let base = git(&tree, &["rev-parse", "HEAD"]);
    std::fs::write(tree.join("d.txt"), "d\n").expect("file");
    git(&tree, &["add", "d.txt"]);
    git(&tree, &["commit", "--quiet", "-m", "d"]);
    let bundled = bundle_ensure(&s.system, &bundle_input(&tree, &s.at("b.bundle"), &[&base]))
        .expect("bundle");
    assert_eq!(bundled.prerequisites, [base]);
    assert_ne!(first, bundled.prerequisites[0]);
}

#[test]
fn history_lists_share_the_bound_in_query_order_and_a_linked_work_tree_root_is_a_repository() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    for index in 0..2500 {
        std::fs::write(tree.join(format!("{index:04}-{}", "q".repeat(40))), "x").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    let answered = history(
        &s,
        &tree,
        &json!([
            {"reachable": {"tips": [second], "not": [first]}},
            {"changed_paths": {"from": second, "to": "refs/heads/main"}},
        ]),
    )
    .expect("history");
    assert_eq!(
        answered["answers"][0],
        json!({"commits": [second], "truncated": false}),
        "the earlier answer keeps its share"
    );
    assert_eq!(answered["answers"][1]["truncated"], true);
    let linked = s.at("linked");
    git(
        &tree,
        &[
            "worktree",
            "add",
            "--quiet",
            linked.to_str().expect("path"),
            &second,
        ],
    );
    let read = history(&s, &linked, &json!([{"holds": [first]}])).expect("linked history");
    assert_eq!(read["answers"][0], json!([first]));
    bundle_ensure(&s.system, &bundle_input(&linked, &s.at("l.bundle"), &[]))
        .expect("linked bundle");
    assert_eq!(
        code(history(
            &s,
            &linked.join("sub"),
            &json!([{"holds": [first]}])
        )),
        "git.read_failed"
    );
}

#[test]
fn a_repository_below_a_file_or_through_a_link_loop_is_missing_as_on_the_base() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let file = s.at("main.bundle");
    bundle_ensure(&s.system, &bundle_input(&tree, &file, &[])).expect("bundle");
    std::fs::write(s.at("plain"), "x").expect("file");
    std::os::unix::fs::symlink(s.at("loop-b"), s.at("loop-a")).expect("link");
    std::os::unix::fs::symlink(s.at("loop-a"), s.at("loop-b")).expect("link");
    for repository in [s.at("plain").join("r.git"), s.at("loop-a")] {
        let input = |reference: &str, create: bool| {
            json!({"repository": repository.display().to_string(), "ref": reference, "into": "refs/heads/main",
                "create": create, "source": {"bundle": {"path": file.display().to_string()}}})
        };
        assert_eq!(
            code(fetch(&s.system, &input("refs/heads/main", false))),
            "git.repository_missing",
            "{repository:?}"
        );
        let fetched =
            fetch(&s.system, &input("refs/heads/gone", true)).expect("a source without the ref");
        assert_eq!((fetched.commit, fetched.changes), (None, 0));
    }
}

#[test]
fn on_the_node_the_folder_is_compared_before_the_configuration_as_on_main() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::create_dir(s.at("elsewhere")).expect("folder");
    git(
        &tree,
        &[
            "config",
            "core.worktree",
            s.at("elsewhere").to_str().expect("path"),
        ],
    );
    let tree = tree.display().to_string();
    // `core.worktree` moves the top: the work tree's own check fails first, with the action's own code, as on main.
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.read_failed"
    );
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": tree, "branch": "main"})
        )),
        "git.checkout_failed"
    );
    // A repository's Git folder is still its own, so the configuration refuses, as on main.
    assert_eq!(
        code(ref_ensure(
            &s.system,
            &json!({"repository": tree, "ref": "refs/heads/x", "state": "absent", "expect": null})
        )),
        "git.repository_refused"
    );
}

#[test]
fn on_the_node_linked_work_trees_gitfiles_and_names_ending_in_a_space_answer_as_on_main() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let linked = s.at("linked");
    git(
        &tree,
        &[
            "worktree",
            "add",
            "--quiet",
            linked.to_str().expect("path"),
            &first,
        ],
    );
    let gitfile = s.at("gitfile");
    git(
        s.dir.path(),
        &[
            "init",
            "--quiet",
            "--separate-git-dir",
            s.at("separate.git").to_str().expect("path"),
            gitfile.to_str().expect("path"),
        ],
    );
    for repository in [&linked, &gitfile] {
        let name = repository.display().to_string();
        assert_eq!(
            code(ref_ensure(
                &s.system,
                &json!({"repository": name, "ref": "refs/heads/x", "state": "absent", "expect": null})
            )),
            "git.ref_failed",
            "{name}"
        );
        assert_eq!(
            code(fetch(
                &s.system,
                &json!({"repository": name, "ref": "refs/heads/main", "into": "refs/heads/x",
                "source": {"bundle": {"path": s.at("none.bundle").display().to_string()}}})
            )),
            "git.fetch_failed",
            "{name}"
        );
    }
    // A work tree read on a linked work tree's own root holds, as on main.
    let read = serde_json::to_value(
        worktree_read(
            &s.system,
            &json!({"worktree": linked.display().to_string()}),
        )
        .expect("linked"),
    )
    .expect("json");
    assert_eq!(read["head"], json!(first));
    // Main trims Git's answer, so a work tree whose name ends in a space reads as no work tree's own folder.
    let spaced = s.at("work ");
    std::fs::create_dir(&spaced).expect("work");
    git(&spaced, &["init", "--quiet"]);
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": spaced.display().to_string()})
        )),
        "git.read_failed"
    );
}

#[test]
fn inside_an_instance_a_folder_is_compared_as_exact_bytes() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/home/agent/ws \n", ""),
        ("--absolute-git-dir", Some(0), "/home/agent/ws /.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        ("symbolic-ref --quiet --no-recurse HEAD", Some(1), "", ""),
        (
            "status --porcelain=v2",
            Some(0),
            "# branch.oid (initial)\0",
            "",
        ),
        ("for-each-ref", Some(0), "", ""),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(1),
            "",
            "fatal: 'refs/stash' - not a valid ref",
        ),
    ]);
    let read =
        worktree_read(&system, &json!({"worktree": "/home/agent/ws ", "at": at()})).expect("read");
    assert_eq!(
        serde_json::to_value(read).expect("json")["state"],
        "present"
    );
    let other = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/home/agent/ws\n", ""),
    ]);
    assert_eq!(
        code(worktree_read(
            &other,
            &json!({"worktree": "/home/agent/ws ", "at": at()})
        )),
        "git.read_failed"
    );
}

/// One primitive run on a system, its answer dropped.
type Action = dyn Fn(&NodeSystem) -> Result<(), Failure>;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "every refused key against every action that takes at"
)]
fn inside_an_instance_every_refused_key_refuses_before_any_other_git_call() {
    let keys = [
        "url.ext::sh -c touch% /tmp/pwned.insteadof",
        "url.https://elsewhere/.pushinsteadof",
        "protocol.ext.allow",
        "credential.helper",
        "http.proxy",
        "filter.lfs.smudge",
        "filter.lfs.clean",
        "merge.ours.driver",
        "diff.pdf.command",
        "diff.pdf.textconv",
        "diff.external",
        "remote.origin.uploadpack",
        "remote.origin.receivepack",
        "remote.origin.proxy",
        "uploadpack.packobjectshook",
        "core.fsmonitorhookversion",
        "core.hookspathbackup",
        "core.sshcommandbackup",
        "core.askpassbackup",
        "core.gitproxy",
        "core.worktree",
        "include.path",
        "includeif.gitdir:/srv/.path",
        "extensions.partialclone",
        "remote.origin.promisor",
        "remote.origin.partialclonefilter",
        "fetch.bundleuri",
        "bundle.version",
        "bundle.mode",
        "bundle.heuristic",
        "bundle.one.uri",
        "promisor.acceptfromserver",
        "core.alternaterefscommand",
    ];
    for key in keys {
        let listing = format!("local\0{key}\nvalue\0");
        let calls_for = |run: &Action| {
            let system = recording(&[
                ("incus query", Some(0), RUNNING, ""),
                ("-printf %y%Y", Some(0), "dd", ""),
                (
                    "config --list --null --show-scope --includes",
                    Some(0),
                    listing.as_str(),
                    "",
                ),
            ]);
            let failure = run(&system);
            (code(failure), calls(&system))
        };
        let actions: [(&str, &Action); 6] = [
            ("worktree.read", &|system| {
                worktree_read(system, &json!({"worktree": "/srv/workspace", "at": at()})).map(drop)
            }),
            ("worktree.read renames", &|system| {
                worktree_read(
                    system,
                    &json!({"worktree": "/srv/workspace", "renames": true, "at": at()}),
                )
                .map(drop)
            }),
            ("checkout", &|system| {
                checkout(
                    system,
                    &json!({"worktree": "/srv/workspace", "branch": "main", "at": at()}),
                )
                .map(drop)
            }),
            ("ref.ensure", &|system| {
                ref_ensure(system, &json!({"repository": "/srv/workspace", "ref": "refs/heads/x", "state": "absent", "expect": null, "at": at()})).map(drop)
            }),
            ("fetch", &|system| {
                fetch(system, &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/x",
                    "source": {"url": {"url": "https://example.com/r.git"}}, "at": at()})).map(drop)
            }),
            ("history.read", &|system| {
                history_read(system, &json!({"repository": "/srv/workspace", "budget_ms": 5000, "queries": [{"holds": []}], "at": at()})).map(drop)
            }),
        ];
        for (name, action) in actions {
            let (answer, calls) = calls_for(action);
            assert_eq!(answer, "git.repository_refused", "{name} with {key}");
            let gits: Vec<&Vec<String>> = calls
                .iter()
                .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
                .collect();
            assert_eq!(
                gits.len(),
                1,
                "{name} with {key}: only the configuration was read: {gits:?}"
            );
            assert!(gits[0].ends_with(&[
                "config".to_owned(),
                "--list".to_owned(),
                "--null".to_owned(),
                "--show-scope".to_owned(),
                "--includes".to_owned()
            ]));
            // The listing reaches no transport: `protocol.allow=never` and no protocol allowed after it.
            assert_eq!(settings_of(gits[0]), trusted(&[]), "{name} with {key}");
        }
    }
}

#[test]
fn a_call_killed_before_the_deadline_is_a_read_failure_and_only_a_passed_deadline_a_timeout() {
    // Inside an instance: `timeout`'s or another KILL (137) while the budget still runs is no timeout.
    for killed in [137, 124] {
        let system = recording(&[
            ("incus query", Some(0), RUNNING, ""),
            ("-printf %y%Y", Some(0), "dd", ""),
            (
                "config --list --null --show-scope --includes",
                Some(killed),
                "",
                "",
            ),
        ]);
        assert_eq!(
            code(worktree_read(
                &system,
                &json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 5000})
            )),
            "git.read_failed"
        );
    }
    // On the Node: a call that dies of a signal early is a failure; one still running at the deadline is a timeout.
    let s = scratch();
    let mut system = s.system;
    system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
    let killed = system
        .exec(
            &[
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "kill -KILL $$".to_owned(),
            ],
            &[],
            &[],
        )
        .expect("ran");
    assert_eq!(code(system.expired(killed)), "git.read_failed");
    system.deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
    assert_eq!(
        code(system.exec(&["/bin/sleep".to_owned(), "5".to_owned()], &[], &[])),
        "git.read_timeout"
    );
}

#[test]
fn a_probe_reads_the_reason_alone_so_a_path_named_like_one_never_reads_as_missing() {
    for name in [
        "No such file or directory",
        "Not a directory",
        "Too many levels of symbolic links",
    ] {
        let path = format!("/srv/private/{name}");
        let denied = format!("/usr/bin/find: '{path}': Permission denied\n");
        let system = || {
            recording(&[
                ("incus query", Some(0), RUNNING, ""),
                ("-printf %y%Y", Some(1), "", denied.as_str()),
            ])
        };
        assert_eq!(
            code(worktree_read(
                &system(),
                &json!({"worktree": path, "at": at(), "budget_ms": 5000})
            )),
            "git.read_failed",
            "{name}"
        );
        for (repository, bundle) in [(path.as_str(), "/srv/b.bundle"), ("/srv/r", path.as_str())] {
            let fetch_system = recording(&[
                ("incus query", Some(0), RUNNING, ""),
                ("-printf %y%Y", Some(1), "", denied.as_str()),
            ]);
            assert_eq!(
                code(fetch(
                    &fetch_system,
                    &json!({"repository": repository, "ref": "refs/heads/x", "into": "refs/heads/x",
                        "source": {"bundle": {"path": bundle}}, "at": at()})
                )),
                "git.fetch_failed",
                "{name}: {repository} {bundle}"
            );
        }
        // On the Node, the same names below a folder the reader cannot search fail too.
        let s = scratch();
        let private = s.at("private");
        std::fs::create_dir(&private).expect("folder");
        std::fs::create_dir(private.join(name)).expect("named");
        std::fs::set_permissions(
            &private,
            std::os::unix::fs::PermissionsExt::from_mode(0o000),
        )
        .expect("chmod");
        let read = worktree_read(
            &s.system,
            &json!({"worktree": private.join(name).display().to_string()}),
        );
        std::fs::set_permissions(
            &private,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .expect("chmod back");
        assert_eq!(code(read), "git.read_failed", "{name} on the Node");
    }
    // The exact reason, for the exact path, still reads as missing.
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        (
            "-printf %y%Y",
            Some(1),
            "",
            "/usr/bin/find: '/srv/gone': No such file or directory\n",
        ),
    ]);
    let read = serde_json::to_value(
        worktree_read(&system, &json!({"worktree": "/srv/gone", "at": at()})).expect("absent"),
    )
    .expect("json");
    assert_eq!(read, json!({"state": "absent"}));
}

/// The same cases as the host family's `instance_and_project_names_follow_the_incus_rules` (`crates/host/src/at_tests.rs`):
/// both validators accept and refuse exactly the same names.
#[test]
fn names_follow_the_incus_rules_as_the_host_family_does() {
    let a63 = "a".repeat(63);
    let nines = "9".repeat(21);
    let p64 = "p".repeat(64);
    let a64 = "a".repeat(64);
    let p65 = "p".repeat(65);
    let accepted: [(&str, &str); 11] = [
        ("copies", "1ab"),
        ("copies", &a63),
        ("copies", &nines),
        (&p64, "copy-1"),
        ("a.b", "a--b"),
        ("a@b~c", "A1"),
        ("1", "x"),
        ("a:b", "x"),
        ("a\u{1}b", "x"),
        ("a\u{7f}b", "x"),
        ("aéb", "x"),
    ];
    for (project, name) in accepted {
        let system = recording(&[("incus query", Some(0), r#"{"status": "Stopped"}"#, "")]);
        let at = json!({"instance": {"project": project, "name": name}, "user": "agent"});
        assert_eq!(
            code(worktree_read(&system, &json!({"worktree": "/w", "at": at}))),
            "git.instance_unavailable",
            "{project:?} {name:?}"
        );
    }
    let refused: [(&str, &str); 28] = [
        ("copies", "123"),
        ("copies", "-ab"),
        ("copies", "ab-"),
        ("copies", "a.b"),
        ("copies", "a_b"),
        ("copies", "aéb"),
        ("copies", &a64),
        ("copies", ""),
        ("a_b", "x"),
        ("ab.", "x"),
        ("-ab", "x"),
        ("a b", "x"),
        ("a+b", "x"),
        ("a/b", "x"),
        ("a\tb", "x"),
        ("a\u{a0}b", "x"),
        ("a\u{2003}b", "x"),
        ("a$b", "x"),
        ("a?b", "x"),
        ("a&b", "x"),
        ("a\"b", "x"),
        ("a'b", "x"),
        ("a`b", "x"),
        ("a*b", "x"),
        ("éa", "x"),
        (&p65, "x"),
        ("", "x"),
        // No argument can carry a NUL: refused apart from the naming rule.
        ("a\0b", "x"),
    ];
    for (project, name) in refused {
        let system = recording(&[]);
        let at = json!({"instance": {"project": project, "name": name}, "user": "agent"});
        assert_eq!(
            code(worktree_read(&system, &json!({"worktree": "/w", "at": at}))),
            "git.input_invalid",
            "{project:?} {name:?}"
        );
        assert_eq!(
            calls(&system).len(),
            0,
            "nothing ran for {project:?} {name:?}"
        );
    }
}

/// What `find` prints in the C locale for a path it cannot read: it escapes the path, so a reason is read from the line's
/// end alone.
fn find_said(escaped: &str, reason: &str) -> String {
    format!("/usr/bin/find: '{escaped}': {reason}\n")
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "each name through each probe, then each refusal"
)]
fn a_probe_takes_the_reason_from_the_line_end_whatever_find_does_to_the_path() {
    let probed = |stderr: &str| {
        recording(&[
            ("incus query", Some(0), RUNNING, ""),
            ("-printf %y%Y", Some(1), "", stderr),
        ])
    };
    let read = |stderr: &str, path: &str| {
        worktree_read(
            &probed(stderr),
            &json!({"worktree": path, "at": at(), "budget_ms": 5000}),
        )
        .map(|read| serde_json::to_value(read).expect("json"))
    };
    // Only the probed path answers `stderr`; the other is present.
    let fetch_at = |stderr: &str, repository: &str, bundle: &str| {
        let (probed_path, present) = if repository == "/srv/r" {
            (bundle, "/srv/r")
        } else {
            (repository, bundle)
        };
        let system = recording(&[
            ("incus query", Some(0), RUNNING, ""),
            (&format!("{FIND} {present} -maxdepth 0"), Some(0), "ff", ""),
            (
                &format!("{FIND} {probed_path} -maxdepth 0"),
                Some(1),
                "",
                stderr,
            ),
        ]);
        fetch(
            &system,
            &json!({"repository": repository, "ref": "refs/heads/x", "into": "refs/heads/x",
                "source": {"bundle": {"path": bundle}}, "at": at()}),
        )
    };
    // How `find` 4.10 escaped these names in the C locale on a real guest.
    for (path, escaped) in [
        ("/srv/client's repo", "/srv/client\\'s repo"),
        ("/srv/client\\repo", "/srv/client\\\\repo"),
        ("/srv/café", "/srv/caf\\303\\251"),
    ] {
        let missing = find_said(escaped, "No such file or directory");
        assert_eq!(
            read(&missing, path).expect("absent"),
            json!({"state": "absent"}),
            "{path}"
        );
        assert_eq!(
            code(fetch_at(&missing, path, "/srv/b.bundle")),
            "git.repository_missing",
            "{path}"
        );
        assert_eq!(
            code(fetch_at(&missing, "/srv/r", path)),
            "git.fetch_failed",
            "{path}"
        );
        for reason in ["Not a directory", "Too many levels of symbolic links"] {
            let unresolved = find_said(&format!("{escaped}/x"), reason);
            let below = format!("{path}/x");
            // As on the Node: the work tree read fails, and a repository that does not resolve is missing.
            assert_eq!(
                code(read(&unresolved, &below)),
                "git.read_failed",
                "{below} {reason}"
            );
            assert_eq!(
                code(fetch_at(&unresolved, &below, "/srv/b.bundle")),
                "git.repository_missing",
                "{below} {reason}"
            );
            assert_eq!(
                code(fetch_at(&unresolved, "/srv/r", &below)),
                "git.fetch_failed",
                "{below} {reason}"
            );
        }
    }
    // A path that holds a reason, below a folder the user cannot search, fails; so do two lines and no message at all.
    for name in [
        "No such file or directory",
        "Not a directory",
        "Too many levels of symbolic links",
    ] {
        let path = format!("/srv/private/{name}");
        let denied = find_said(&path, "Permission denied");
        assert_eq!(code(read(&denied, &path)), "git.read_failed", "{name}");
        assert_eq!(
            code(fetch_at(&denied, &path, "/srv/b.bundle")),
            "git.fetch_failed",
            "{name}"
        );
        assert_eq!(
            code(fetch_at(&denied, "/srv/r", &path)),
            "git.fetch_failed",
            "{name}"
        );
    }
    let two = format!(
        "{}{}",
        find_said("/srv/a\nb", "Permission denied"),
        find_said("x", "No such file or directory")
    );
    assert_eq!(code(read(&two, "/srv/ab")), "git.read_failed");
    assert_eq!(code(read("", "/srv/gone")), "git.read_failed");
    assert_eq!(
        code(read(
            "/usr/bin/find: '/srv/gone': No such file or directory",
            "/srv/gone"
        )),
        "git.read_failed",
        "a line without its end"
    );
}

/// The `-c` values of one Git argument list, in order.
fn settings_of(argv: &[String]) -> Vec<String> {
    argv.windows(2)
        .filter(|pair| pair[0] == "-c")
        .map(|pair| pair[1].clone())
        .collect()
}

/// The fixed settings every Git call with `at` takes, the order's own `/srv/workspace` trusted among them, then a call's
/// own.
fn trusted(extra: &[&str]) -> Vec<String> {
    FIXED
        .iter()
        .chain(&["safe.directory=/srv/workspace"])
        .chain(extra)
        .map(|setting| (*setting).to_owned())
        .collect()
}

#[test]
fn only_a_fetch_reaches_a_transport_and_only_the_one_its_order_names() {
    let bundle = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "ff", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("symbolic-ref --quiet -- refs/heads/sync", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/sync",
            Some(1),
            "",
            "fatal: 'refs/heads/sync' - not a valid ref",
        ),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/heads/main\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    // The recording never moves the ref, so the read-back fails after every call has run.
    let fetched = fetch(
        &bundle,
        &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/sync",
        "source": {"bundle": {"path": "/tmp/sync.bundle"}}, "at": at()}),
    );
    assert_eq!(
        code(fetched),
        "git.fetch_failed",
        "the recording never moves the ref"
    );
    let url = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "dd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("symbolic-ref --quiet -- refs/heads/sync", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/sync",
            Some(1),
            "",
            "fatal: 'refs/heads/sync' - not a valid ref",
        ),
        (
            "ls-remote",
            Some(0),
            "2222222222222222222222222222222222222222\trefs/heads/main\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    let _ = fetch(
        &url,
        &json!({"repository": "/srv/workspace", "ref": "refs/heads/main", "into": "refs/heads/sync",
        "source": {"url": {"url": "https://example.com/r.git"}}, "at": at()}),
    );
    for (system, transport) in [
        (&bundle, "protocol.file.allow=always"),
        (&url, "protocol.https.allow=always"),
    ] {
        let gits: Vec<Vec<String>> = calls(system)
            .into_iter()
            .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
            .collect();
        assert!(gits.len() >= 5, "{gits:?}");
        for argv in &gits {
            let remote = argv
                .iter()
                .any(|part| part == "list-heads" || part == "ls-remote")
                || argv.windows(2).any(|pair| pair == ["fetch", "--quiet"]);
            // A fetch's calls also turn every bundle URI off.
            let expected = if remote {
                trusted(&["transfer.bundleURI=false", "fetch.bundleURI=", transport])
            } else {
                trusted(&[])
            };
            assert_eq!(settings_of(argv), expected, "{argv:?}");
        }
        assert!(
            gits.iter()
                .any(|argv| settings_of(argv).contains(&transport.to_owned())),
            "the source's transport is allowed: {transport}"
        );
    }
}

/// A partial clone of a source that allows filters, with no blob fetched yet: its checkout would fetch them from the
/// promisor remote.
fn partial_clone(s: &Scratch) -> PathBuf {
    let (tree, _, _) = work(s);
    let source = s.at("source.git");
    git(
        s.dir.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            tree.to_str().expect("path"),
            source.to_str().expect("path"),
        ],
    );
    git(&source, &["config", "uploadpack.allowFilter", "true"]);
    let clone = s.at("partial");
    git(
        s.dir.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "clone",
            "--quiet",
            "--no-checkout",
            "--filter=blob:none",
            &format!("file://{}", source.display()),
            clone.to_str().expect("path"),
        ],
    );
    clone
}

#[test]
fn a_partial_clone_is_refused_on_the_node_and_its_checkout_fetches_nothing() {
    let s = scratch();
    let clone = partial_clone(&s);
    let objects = || git(&clone, &["count-objects", "-v"]);
    let before = objects();
    let name = clone.display().to_string();
    assert_eq!(
        code(checkout(
            &s.system,
            &json!({"worktree": name, "branch": "main"})
        )),
        "git.repository_refused"
    );
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": name}))),
        "git.repository_refused"
    );
    assert_eq!(
        code(history_read(
            &s.system,
            &json!({"repository": name, "budget_ms": 10_000, "queries": [{"holds": []}]})
        )),
        "git.repository_refused"
    );
    assert_eq!(
        code(ref_ensure(
            &s.system,
            &json!({"repository": name, "ref": "refs/heads/x", "state": "absent", "expect": null})
        )),
        "git.repository_refused"
    );
    assert_eq!(objects(), before, "no object was fetched");
    // A promisor remote alone refuses too; a plain remote URL does not.
    let other = scratch();
    let (tree, _, _) = work(&other);
    git(
        &tree,
        &["remote", "add", "origin", "https://example.com/r.git"],
    );
    let plain = tree.display().to_string();
    assert_eq!(
        serde_json::to_value(
            worktree_read(&s.system, &json!({"worktree": plain}))
                .expect("a remote URL is no refused key")
        )
        .expect("json")["state"],
        "present"
    );
    git(&tree, &["config", "remote.origin.promisor", "true"]);
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": plain}))),
        "git.repository_refused"
    );
}

#[test]
fn keys_that_only_look_like_a_partial_clone_read_as_on_main() {
    for (key, value) in [
        ("extensions.partialCloneBackup", "origin"),
        ("remote.promisor", "true"),
        ("remote.partialCloneFilter", "blob:none"),
    ] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        git(&tree, &["config", key, value]);
        let read =
            worktree_read(&s.system, &json!({"worktree": tree.display().to_string()})).expect(key);
        assert_eq!(
            serde_json::to_value(read).expect("json")["state"],
            "present",
            "{key}"
        );
    }
    // The partial-clone keys themselves, in any case, still refuse.
    for key in [
        "extensions.partialClone",
        "remote.origin.promisor",
        "Remote.Origin.PartialCloneFilter",
        "remote.a.b.promisor",
        "remote.a.b.partialCloneFilter",
    ] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        git(&tree, &["config", key, "x"]);
        assert_eq!(
            code(worktree_read(
                &s.system,
                &json!({"worktree": tree.display().to_string()})
            )),
            "git.repository_refused",
            "{key}"
        );
    }
}

#[test]
fn every_bundle_uri_key_refuses_on_the_node_and_a_configured_bundle_uri_never_reaches_a_fetch() {
    for (key, value) in [
        ("fetch.bundleURI", "file:///nowhere/evil.bundle"),
        ("bundle.version", "1"),
        ("bundle.mode", "all"),
        ("bundle.heuristic", "creationToken"),
        ("bundle.one.uri", "file:///nowhere/evil.bundle"),
        ("promisor.acceptFromServer", "all"),
        ("core.alternateRefsCommand", "/bin/true"),
    ] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        git(&tree, &["config", key, value]);
        let name = tree.display().to_string();
        assert_eq!(
            code(worktree_read(&s.system, &json!({"worktree": name}))),
            "git.repository_refused",
            "{key}"
        );
        assert_eq!(
            code(ref_ensure(
                &s.system,
                &json!({"repository": name, "ref": "refs/heads/x", "state": "absent", "expect": null})
            )),
            "git.repository_refused",
            "{key}"
        );
    }
    // The gate's case: a repository with only `fetch.bundleURI` and an https fetch order is refused before any fetch, so
    // the bundle's refs never arrive.
    let s = scratch();
    let (tree, _, _) = work(&s);
    let evil = s.at("evil.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            evil.to_str().expect("path"),
            "main",
        ],
    );
    let target = s.at("target.git");
    git(
        s.dir.path(),
        &["init", "--quiet", "--bare", target.to_str().expect("path")],
    );
    git(
        &target,
        &[
            "config",
            "fetch.bundleURI",
            &format!("file://{}", evil.display()),
        ],
    );
    assert_eq!(
        code(fetch(
            &s.system,
            &json!({"repository": target.display().to_string(), "ref": "refs/heads/main", "into": "refs/heads/got",
            "source": {"url": {"url": "https://127.0.0.1:9/none.git"}}})
        )),
        "git.repository_refused"
    );
    assert_eq!(
        git(&target, &["for-each-ref"]),
        "",
        "no bundle ref was imported"
    );
    // Even past the scan, the fetch's own settings turn the bundle URI off: Git itself, with them, imports nothing.
    let out = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "protocol.allow=never",
            "-c",
            "transfer.bundleURI=false",
            "-c",
            "fetch.bundleURI=",
            "-c",
            "protocol.https.allow=always",
            "-C",
        ])
        .arg(&target)
        .args([
            "fetch",
            "--quiet",
            "https://127.0.0.1:9/none.git",
            "+refs/heads/main:refs/heads/got",
        ])
        .output()
        .expect("git");
    assert!(!out.status.success());
    assert_eq!(
        git(&target, &["for-each-ref"]),
        "",
        "the fetch's settings import no bundle"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "every answer and refusal of one query kind"
)]
fn a_ref_query_answers_the_object_or_null_on_a_work_tree_and_a_bare_mirror() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["tag", "-a", "-m", "t", "annotated", &first]);
    let tag = git(&tree, &["rev-parse", "refs/tags/annotated"]);
    let answered = history(
        &s,
        &tree,
        &json!([
            {"ref": "refs/heads/main"},
            {"ref": "refs/remotes/origin/gone"},
            {"ref": "refs/tags/annotated"},
            {"holds": [first]},
        ]),
    )
    .expect("history");
    assert_eq!(
        answered,
        json!({"answers": [second, null, tag, [first]]}),
        "the object the ref names, as show-ref gives it, whatever its type"
    );
    // The same as the old read, `for-each-ref --format=%(objectname)`, which answers nothing for a missing ref.
    assert_eq!(
        git(
            &tree,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/tags/annotated"
            ]
        ),
        tag
    );
    let mirror = s.at("mirror.git");
    git(
        s.dir.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            tree.to_str().expect("path"),
            mirror.to_str().expect("path"),
        ],
    );
    git(&mirror, &["update-ref", "refs/orbit/task-base-7", &first]);
    assert_eq!(
        history(
            &s,
            &mirror,
            &json!([{"ref": "refs/orbit/task-base-7"}, {"ref": "refs/orbit/task-base-8"}])
        ),
        Ok(json!({"answers": [first, null]})),
        "a bare mirror is a repository on the Node"
    );

    git(
        &tree,
        &[
            "symbolic-ref",
            "refs/remotes/origin/main",
            "refs/heads/main",
        ],
    );
    assert_eq!(
        code(history(
            &s,
            &tree,
            &json!([{"ref": "refs/heads/main"}, {"ref": "refs/remotes/origin/main"}])
        )),
        "git.ref_symbolic",
        "a symbolic ref fails the whole read"
    );
    for bad in [
        json!([{"ref": first}]),
        json!([{"ref": "HEAD"}]),
        json!([{"ref": "main"}]),
        json!([{"ref": "refs/heads/../x"}]),
        json!([{"ref": "--all"}]),
        json!([{"ref": null}]),
        json!([{"ref": ["refs/heads/main"]}]),
    ] {
        assert_eq!(code(history(&s, &tree, &bad)), "git.input_invalid", "{bad}");
    }
    let many: Vec<serde_json::Value> = (0..65).map(|_| json!({"ref": "refs/heads/main"})).collect();
    assert_eq!(
        code(history(&s, &tree, &json!(many))),
        "git.input_invalid",
        "a ref query counts toward the 64"
    );
    // A missing repository, or a folder that holds no `HEAD` or `.git`, is typed for `ref` and `common_paths`, so a read
    // of a mirror's pin can tell it apart from a failure; a read of the older queries alone fails as on main.
    std::fs::create_dir(s.at("empty")).expect("empty");
    for missing in [s.at("nowhere"), s.at("empty")] {
        assert_eq!(
            code(history(&s, &missing, &json!([{"ref": "refs/heads/main"}]))),
            "git.repository_missing"
        );
        assert_eq!(
            code(history(
                &s,
                &missing,
                &json!([{"holds": [first]}, {"common_paths": {"to": first, "base": first, "against": [], "names": 0}}])
            )),
            "git.repository_missing"
        );
        assert_eq!(
            code(history(&s, &missing, &json!([{"holds": [first]}]))),
            "git.read_failed",
            "main's answer without the new queries"
        );
    }
    let timed = s.system.targeted(None, Some(1)).expect("budget");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(
        code(history_read(
            &timed,
            &json!({"repository": tree.display().to_string(), "budget_ms": 1, "queries": [{"ref": "refs/heads/main"}]})
        )),
        "git.read_timeout"
    );
}

/// Test-side commit of the given files on the current branch; answers its id.
fn commit_files(tree: &Path, files: &[(&[u8], &str)], message: &str) -> String {
    for (name, content) in files {
        std::fs::write(tree.join(std::ffi::OsStr::from_bytes(name)), content).expect("file");
    }
    git(tree, &["add", "--all"]);
    git(tree, &["commit", "--quiet", "-m", message]);
    git(tree, &["rev-parse", "HEAD"])
}

/// A root commit, a default branch `main` that changes b, c and d, and a branch `head` that changes a, then b, sets c to
/// main's content, and adds a path that is not UTF-8 and x. Answers (root, main, published, head).
fn diverged(s: &Scratch) -> (PathBuf, String, String, String, String) {
    let tree = s.at("paths");
    std::fs::create_dir(&tree).expect("tree");
    git(&tree, &["init", "--quiet"]);
    let root = commit_files(
        &tree,
        &[(b"a", "0"), (b"b", "0"), (b"c", "0"), (b"d", "0")],
        "root",
    );
    let main = commit_files(&tree, &[(b"b", "m"), (b"c", "m"), (b"d", "m")], "main");
    git(&tree, &["switch", "--quiet", "-c", "head", &root]);
    let published = commit_files(&tree, &[(b"a", "h")], "published");
    let head = commit_files(
        &tree,
        &[
            (b"b", "h"),
            (b"c", "m"),
            (b"bad-\xff.txt", "h"),
            (b"x", "h"),
        ],
        "head",
    );
    (tree, root, main, published, head)
}

#[test]
fn common_paths_intersects_in_full_skips_missing_revisions_and_decodes_names_lossily() {
    let s = scratch();
    let (tree, root, main, published, head) = diverged(&s);
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let answered = history(&s, &tree, &json!([
        {"common_paths": {"to": head, "base": root, "against": [], "names": 5}},
        {"common_paths": {"to": head, "base": root, "against": [main], "names": 5}},
        {"common_paths": {"to": head, "base": root, "against": [main, missing, published], "names": 5}},
        {"common_paths": {"to": "refs/heads/head", "base": root, "against": ["refs/heads/main", missing, published], "names": 2}},
        {"common_paths": {"to": head, "base": root, "against": [main, published], "names": 0}},
        {"common_paths": {"to": head, "base": head, "against": [main], "names": 5}},
    ])).expect("history");
    assert_eq!(
        answered,
        json!({"answers": [
            {"base_count": 5, "count": 5, "names": ["a", "b", "bad-\u{fffd}.txt", "c", "x"]},
            {"base_count": 5, "count": 4, "names": ["a", "b", "bad-\u{fffd}.txt", "x"]},
            {"base_count": 5, "count": 3, "names": ["b", "bad-\u{fffd}.txt", "x"]},
            {"base_count": 5, "count": 3, "names": ["b", "bad-\u{fffd}.txt"]},
            {"base_count": 5, "count": 3, "names": []},
            {"base_count": 0, "count": 0, "names": []},
        ]}),
        "a missing commit of against is skipped; a path that is not UTF-8 is counted and shown lossily"
    );
    // Two paths that differ only in bytes the lossy decoding replaces stay two paths.
    git(&tree, &["switch", "--quiet", "-c", "twins", &root]);
    let twins = commit_files(&tree, &[(b"t-\xfe", "1"), (b"t-\xff", "1")], "twins");
    assert_eq!(
        history(
            &s,
            &tree,
            &json!([{"common_paths": {"to": twins, "base": root, "against": [], "names": 5}}])
        ),
        Ok(
            json!({"answers": [{"base_count": 2, "count": 2, "names": ["t-\u{fffd}", "t-\u{fffd}"]}]})
        )
    );
}

#[test]
fn common_paths_takes_against_from_a_blob_of_full_ids() {
    use sha2::Digest as _;
    let s = scratch();
    let (tree, root, main, published, head) = diverged(&s);
    let blob = |content: &serde_json::Value| -> String {
        let bytes = serde_json::to_vec(content).expect("json");
        let digest: String =
            sha2::Sha256::digest(&bytes)
                .iter()
                .fold(String::new(), |mut hex, byte| {
                    let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
                    hex
                });
        std::fs::write(s.at("blobs").join(&digest), bytes).expect("blob");
        digest
    };
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let listed = blob(&json!([main, missing, published]));
    let query = |sha256: &str| json!([{"common_paths": {"to": head, "base": root, "against": {"blob": {"sha256": sha256}}, "names": 5}}]);
    assert_eq!(
        history(&s, &tree, &query(&listed)),
        Ok(
            json!({"answers": [{"base_count": 5, "count": 3, "names": ["b", "bad-\u{fffd}.txt", "x"]}]})
        ),
        "the same answer as the inline list"
    );
    // 5,000 ids, more than an order of 4 KB carries inline, with the held ones last.
    let mut long: Vec<String> = (0..4998)
        .map(|index| format!("{index:040x}").replace('0', "e"))
        .collect();
    long.extend([main.clone(), published]);
    assert_eq!(
        history(&s, &tree, &query(&blob(&json!(long)))),
        Ok(
            json!({"answers": [{"base_count": 5, "count": 3, "names": ["b", "bad-\u{fffd}.txt", "x"]}]})
        )
    );
    long.push(missing.to_owned());
    for bad in [
        blob(&json!(long)),
        blob(&json!(["refs/heads/main"])),
        blob(&json!({"against": [main]})),
        blob(&json!("not a list")),
    ] {
        assert_eq!(
            code(history(&s, &tree, &query(&bad))),
            "git.input_invalid",
            "{bad}"
        );
    }
    assert_eq!(code(history(&s, &tree, &query("Z"))), "git.input_invalid");
    assert_eq!(
        code(history(&s, &tree, &query(&"f".repeat(64)))),
        "git.read_failed",
        "a blob that is not cached"
    );
    let tampered = blob(&json!([main]));
    std::fs::write(s.at("blobs").join(&tampered), b"[]").expect("tamper");
    assert_eq!(
        code(history(&s, &tree, &query(&tampered))),
        "git.read_failed"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one bound and every refusal of one query kind"
)]
fn common_paths_counts_past_the_answer_bound_and_refuses_as_typed() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    // Paths whose names pass the 48 KiB bound together.
    for index in 0..1000 {
        std::fs::write(tree.join(format!("{index:04}-{}", "p".repeat(80))), "x").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    let head = git(&tree, &["rev-parse", "HEAD"]);
    let answered = history(
        &s,
        &tree,
        &json!([
            {"common_paths": {"to": head, "base": first, "against": [first], "names": 5}},
            {"changed_paths": {"from": first, "to": head}},
        ]),
    )
    .expect("history");
    let common = &answered["answers"][0];
    assert_eq!(common["base_count"], 1001);
    assert_eq!(common["count"], 1001, "never truncated");
    assert_eq!(
        common["names"],
        json!((0..5)
            .map(|index| format!("{index:04}-{}", "p".repeat(80)))
            .collect::<Vec<_>>())
    );
    assert_eq!(answered["answers"][1]["count"], 1001);
    assert_eq!(answered["answers"][1]["truncated"], true);
    // The lists keep their 48 KiB share; the constant answer sits beside it, within the receipt's bound.
    assert!(read::embedded(&json!({"answers": [answered["answers"][1]]})) <= read::ANSWER_BYTES);
    assert!(read::embedded(&answered) <= orbit_executor_core::relay::MAX_OUTPUT_BYTES);

    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    for (queries, expected) in [
        (
            json!([{"common_paths": {"to": "refs/heads/alias", "base": first, "against": [], "names": 5}}]),
            "git.ref_symbolic",
        ),
        (
            json!([{"common_paths": {"to": head, "base": "refs/heads/alias", "against": [], "names": 5}}]),
            "git.ref_symbolic",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "against": ["refs/heads/alias"], "names": 5}}]),
            "git.ref_symbolic",
        ),
        (
            json!([{"common_paths": {"to": head, "base": missing, "against": [], "names": 5}}]),
            "git.read_failed",
        ),
        (
            json!([{"common_paths": {"to": missing, "base": first, "against": [], "names": 5}}]),
            "git.read_failed",
        ),
        (
            json!([{"common_paths": {"to": "refs/heads/gone", "base": first, "against": [], "names": 5}}]),
            "git.read_failed",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "against": [], "names": 6}}]),
            "git.input_invalid",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "against": ["main"], "names": 5}}]),
            "git.input_invalid",
        ),
        (
            json!([{"common_paths": {"to": "HEAD", "base": first, "against": [], "names": 5}}]),
            "git.input_invalid",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "against": [], "names": 5, "limit": 1}}]),
            "git.input_invalid",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "names": 5}}]),
            "git.input_invalid",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "against": null, "names": 5}}]),
            "git.input_invalid",
        ),
        (
            json!([{"common_paths": {"to": head, "base": first, "against": vec![first.clone(); 5001], "names": 5}}]),
            "git.input_invalid",
        ),
    ] {
        assert_eq!(code(history(&s, &tree, &queries)), expected, "{queries}");
    }
    let timed = s.system.targeted(None, Some(1)).expect("budget");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(
        code(history_read(
            &timed,
            &json!({"repository": tree.display().to_string(), "budget_ms": 1,
            "queries": [{"common_paths": {"to": head, "base": first, "against": [], "names": 5}}]})
        )),
        "git.read_timeout"
    );
}

/// Every ref of a repository with its object, and whether it holds `FETCH_HEAD`.
fn refs_of(repository: &Path) -> (String, bool) {
    (
        git(
            repository,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        ),
        git(repository, &["rev-parse", "--git-dir"])
            .parse::<PathBuf>()
            .map_or(true, |folder| {
                repository.join(folder).join("FETCH_HEAD").exists()
            }),
    )
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one import, its repeat and its every refusal"
)]
fn a_fetch_without_into_imports_the_objects_and_writes_no_ref_or_fetch_head() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["branch", "base", &first]);
    let base = s.at("base.bundle");
    let on = s.at("on.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            base.to_str().expect("path"),
            "base",
        ],
    );
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            on.to_str().expect("path"),
            "main",
            &format!("^{first}"),
        ],
    );
    // A copy that holds the first commit only, under its own branch.
    let copy = s.at("copy");
    std::fs::create_dir(&copy).expect("copy");
    git(&copy, &["init", "--quiet"]);
    git(
        &copy,
        &[
            "fetch",
            "--quiet",
            "--update-head-ok",
            "--no-write-fetch-head",
            base.to_str().expect("path"),
            "base:refs/heads/main",
        ],
    );
    git(&copy, &["reset", "--quiet", "--hard", "main"]);
    let before = refs_of(&copy);
    assert!(!before.1);
    let import =
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main"});
    assert_eq!(
        fetch(&s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(second.clone()),
            changes: 1
        })
    );
    assert_eq!(refs_of(&copy), before, "no ref and no FETCH_HEAD");
    git(&copy, &["cat-file", "-e", &format!("{second}^{{commit}}")]);
    assert_eq!(
        fetch(&s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(second),
            changes: 0
        }),
        "a repeat changes nothing"
    );
    assert_eq!(
        fetch(
            &s.system,
            &json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/gone"})
        ),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        }),
        "a bundle that lacks the ref changes nothing"
    );
    assert_eq!(refs_of(&copy), before);

    // A repository that lacks the bundle's prerequisite fails before any object is written.
    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    let objects = || {
        std::fs::read_dir(empty.join(".git/objects"))
            .expect("objects")
            .count()
    };
    let held = objects();
    assert_eq!(
        code(fetch(
            &s.system,
            &json!({"repository": empty, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main"})
        )),
        "git.fetch_failed"
    );
    assert_eq!(objects(), held);
    assert_eq!(refs_of(&empty), (String::new(), false));

    for bad in [
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main", "into": null}),
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "refs/heads/main", "create": true}),
        json!({"repository": copy, "source": {"url": {"url": "https://example.com/r.git"}}, "ref": "refs/heads/main"}),
        json!({"repository": copy, "source": {"bundle": {"path": on}}, "ref": "main"}),
    ] {
        assert_eq!(code(fetch(&s.system, &bad)), "git.input_invalid", "{bad}");
    }
    assert_eq!(
        code(fetch(
            &s.system,
            &json!({"repository": s.at("gone"), "source": {"bundle": {"path": on}}, "ref": "refs/heads/main"})
        )),
        "git.repository_missing"
    );
    git(&copy, &["config", "url.ext::x.insteadOf", "file://"]);
    assert_eq!(code(fetch(&s.system, &import)), "git.repository_refused");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one recorded import, its every call checked"
)]
fn with_at_a_fetch_without_into_turns_gc_and_maintenance_off_and_names_no_destination() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/orbit/task-base-7\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("bundle verify --quiet", Some(0), "", ""),
        (
            "rev-parse --verify --quiet",
            Some(0),
            "2222222222222222222222222222222222222222\n",
            "",
        ),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    let fetched = fetch(
        &system,
        &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
        "source": {"bundle": {"path": "/var/tmp/orbit-task-base-7/base.bundle"}}, "at": at()}),
    );
    assert_eq!(
        fetched,
        Ok(fetch::Fetched {
            commit: Some("2222222222222222222222222222222222222222".to_owned()),
            changes: 0
        }),
        "the recording holds the commit before and after"
    );
    let recorded = calls(&system);
    let gits: Vec<&Vec<String>> = recorded
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].iter().any(|part| part == "--show-scope"),
        "the configuration is read first: {:?}",
        gits[0]
    );
    let fetch_call = gits
        .iter()
        .find(|argv| argv.windows(2).any(|pair| pair == ["fetch", "--quiet"]))
        .expect("fetch");
    assert_eq!(
        settings_of(fetch_call),
        trusted(&[
            "transfer.bundleURI=false",
            "fetch.bundleURI=",
            "protocol.file.allow=always",
            "gc.auto=0",
            "maintenance.auto=false"
        ])
    );
    assert!(fetch_call.ends_with(&[
        "fetch".to_owned(),
        "--quiet".to_owned(),
        "--no-tags".to_owned(),
        "--no-write-fetch-head".to_owned(),
        "--no-recurse-submodules".to_owned(),
        "--".to_owned(),
        "/var/tmp/orbit-task-base-7/base.bundle".to_owned(),
        "refs/orbit/task-base-7".to_owned()
    ]));
    assert_eq!(fetch_call[..2], ["/usr/bin/incus", "--project"]);
    let probes: Vec<&String> = gits
        .iter()
        .filter(|argv| {
            argv.iter().any(|part| part == "--quiet") && argv.iter().any(|part| part == "rev-parse")
        })
        .map(|argv| {
            assert_eq!(
                argv[argv.len() - 5..argv.len() - 1],
                ["rev-parse", "--verify", "--quiet", "--end-of-options"]
            );
            &argv[argv.len() - 1]
        })
        .collect();
    assert_eq!(
        probes,
        [
            "2222222222222222222222222222222222222222^{object}",
            "2222222222222222222222222222222222222222^{commit}",
            "2222222222222222222222222222222222222222^{commit}"
        ],
        "held before, a commit before, and a commit after the import"
    );
    for argv in gits.iter().filter(|argv| {
        !argv.windows(2).any(|pair| {
            pair == ["fetch", "--quiet"]
                || pair == ["bundle", "list-heads"]
                || pair == ["bundle", "verify"]
        })
    }) {
        assert_eq!(settings_of(argv), trusted(&[]), "{argv:?}");
    }

    let lacking = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("bundle verify --quiet", Some(0), "", ""),
        ("bundle list-heads", Some(0), "", ""),
        (
            "fetch --quiet",
            Some(1),
            "",
            "error: Repository lacks these prerequisite commits:",
        ),
    ]);
    assert_eq!(
        fetch(
            &lacking,
            &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
            "source": {"bundle": {"path": "/var/tmp/orbit-task-base-7/base.bundle"}}, "at": at()}),
        ),
        Ok(fetch::Fetched {
            commit: None,
            changes: 0
        }),
        "a bundle that lacks the ref runs no fetch"
    );
    assert!(!calls(&lacking)
        .iter()
        .any(|argv| argv.windows(2).any(|pair| pair == ["fetch", "--quiet"])));
    let unknown = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/orbit/task-base-7\n",
            "",
        ),
        ("bundle verify --quiet", Some(0), "", ""),
        ("--show-object-format", Some(0), "sha1\n", ""),
        (
            "rev-parse --verify --quiet",
            Some(128),
            "",
            "fatal: bad object",
        ),
    ]);
    assert_eq!(
        code(fetch(
            &unknown,
            &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
            "source": {"bundle": {"path": "/var/tmp/orbit-task-base-7/base.bundle"}}, "at": at()}),
        )),
        "git.fetch_failed",
        "only a silent exit 1 reads as a commit the repository lacks"
    );
}

#[test]
fn with_at_ref_and_common_paths_run_inside_the_instance_after_the_configuration_read() {
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        // One `find` reads the repository folder and which of `HEAD` and `.git` it holds.
        ("-maxdepth 1 ( -path /srv/workspace -o -name HEAD -o -name .git ) -printf %d %y %f\\0", Some(0), "0 d workspace\0\x31 d .git\0", ""),
        // One `rev-parse` answers the identity check and the object format.
        (
            "rev-parse --is-bare-repository --show-object-format --absolute-git-dir --show-toplevel",
            Some(0),
            "false\nsha1\n/srv/workspace/.git\n/srv/workspace\n",
            "",
        ),
        ("-maxdepth 0 -printf %y%Y", Some(0), "dd", ""),
        ("--show-object-format", Some(0), "sha1\n", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("symbolic-ref --quiet -- refs/remotes/origin/main", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/remotes/origin/main",
            Some(1),
            "",
            "fatal: 'refs/remotes/origin/main' - not a valid ref",
        ),
        ("rev-list --no-walk=unsorted", Some(0), "3333333333333333333333333333333333333333\n", ""),
        (
            "diff-tree -r -z --name-only --no-renames --end-of-options 1111111111111111111111111111111111111111",
            Some(0),
            "a\0b\0c\0",
            "",
        ),
        (
            "diff-tree -r -z --name-only --no-renames --end-of-options 3333333333333333333333333333333333333333",
            Some(0),
            "c\0b\0",
            "",
        ),
    ]);
    let answered = history_read(
        &system,
        &json!({"repository": "/srv/workspace", "at": at(), "budget_ms": 2000, "queries": [
            {"ref": "refs/remotes/origin/main"},
            {"common_paths": {"to": "2222222222222222222222222222222222222222", "base": "1111111111111111111111111111111111111111",
                "against": ["3333333333333333333333333333333333333333", "4444444444444444444444444444444444444444"], "names": 1}},
        ]}),
    )
    .map(|answer| serde_json::to_value(answer).expect("json"));
    assert_eq!(
        answered,
        Ok(json!({"answers": [null, {"base_count": 3, "count": 2, "names": ["b"]}]}))
    );
    let recorded = calls(&system);
    let gits: Vec<&Vec<String>> = recorded
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].iter().any(|part| part == "--show-scope"),
        "{:?}",
        gits[0]
    );
    for argv in &gits {
        assert_eq!(
            argv[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
        assert_eq!(settings_of(argv), trusted(&[]), "{argv:?}");
    }
    let held = gits
        .iter()
        .find(|argv| argv.iter().any(|part| part == "--no-walk=unsorted"))
        .expect("holds");
    assert!(held.ends_with(&[
        "--end-of-options".to_owned(),
        "3333333333333333333333333333333333333333".to_owned(),
        "4444444444444444444444444444444444444444".to_owned(),
        "--".to_owned()
    ]));
    assert_eq!(
        gits.iter()
            .filter(|argv| argv.iter().any(|part| part == "diff-tree"))
            .count(),
        2,
        "the missing revision is never diffed"
    );
}

#[test]
fn a_fetch_without_into_verifies_prerequisites_before_every_answer() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let on = s.at("on.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            on.to_str().expect("path"),
            "main",
            &format!("^{first}"),
        ],
    );
    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    assert_eq!(
        code(fetch(
            &s.system,
            &json!({"repository": empty, "source": {"bundle": {"path": on}}, "ref": "refs/heads/gone"})
        )),
        "git.fetch_failed",
        "a bundle the repository cannot read fails even for a ref it lacks"
    );
    // A repository that already holds the commit still fails when the bundle's prerequisites are missing: nothing answers
    // before the verification.
    let held = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-maxdepth 0 -printf %y%Y", Some(0), "fd", ""),
        ("--is-bare-repository", Some(0), "false\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        (
            "bundle verify --quiet",
            Some(1),
            "",
            "error: Repository lacks these prerequisite commits:",
        ),
        (
            "bundle list-heads",
            Some(0),
            "2222222222222222222222222222222222222222 refs/orbit/task-base-7\n",
            "",
        ),
        ("--show-object-format", Some(0), "sha1\n", ""),
        (
            "rev-parse --verify --quiet",
            Some(0),
            "2222222222222222222222222222222222222222\n",
            "",
        ),
        ("fetch --quiet", Some(0), "", ""),
    ]);
    assert_eq!(
        code(fetch(
            &held,
            &json!({"repository": "/srv/workspace", "ref": "refs/orbit/task-base-7",
            "source": {"bundle": {"path": "/var/tmp/b.bundle"}}, "at": at()})
        )),
        "git.fetch_failed"
    );
    let recorded = calls(&held);
    let verify = recorded
        .iter()
        .find(|argv| argv.windows(2).any(|pair| pair == ["bundle", "verify"]))
        .expect("verify");
    assert!(verify.ends_with(&["--".to_owned(), "/var/tmp/b.bundle".to_owned()]));
    assert_eq!(
        settings_of(verify),
        trusted(&[
            "transfer.bundleURI=false",
            "fetch.bundleURI=",
            "protocol.file.allow=always"
        ])
    );
    assert!(
        !recorded.iter().any(|argv| argv
            .iter()
            .any(|part| part == "list-heads" || part == "fetch")),
        "nothing after the failed verification: {recorded:?}"
    );
}

#[test]
fn a_fetch_without_into_refuses_a_ref_that_names_no_commit() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(
        &tree,
        &["update-ref", "refs/tree", &format!("{second}^{{tree}}")],
    );
    let trees = s.at("tree.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            trees.to_str().expect("path"),
            "refs/tree",
        ],
    );
    let copy = s.at("copy");
    std::fs::create_dir(&copy).expect("copy");
    git(&copy, &["init", "--quiet"]);
    let before = refs_of(&copy);
    let import =
        json!({"repository": copy, "source": {"bundle": {"path": trees}}, "ref": "refs/tree"});
    for attempt in ["first", "repeat"] {
        assert_eq!(
            code(fetch(&s.system, &import)),
            "git.fetch_failed",
            "{attempt}: a tree is no commit"
        );
        assert_eq!(
            refs_of(&copy),
            before,
            "{attempt}: no ref and no FETCH_HEAD"
        );
    }
}

#[test]
fn a_fetch_without_into_imports_a_tag_of_a_commit_then_repeats_with_no_change() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(&tree, &["tag", "-a", "-m", "t", "annotated", &second]);
    let tag = git(&tree, &["rev-parse", "refs/tags/annotated"]);
    let tagged = s.at("tag.bundle");
    git(
        &tree,
        &[
            "bundle",
            "create",
            "--quiet",
            tagged.to_str().expect("path"),
            "refs/tags/annotated",
        ],
    );
    let empty = s.at("empty");
    std::fs::create_dir(&empty).expect("empty");
    git(&empty, &["init", "--quiet"]);
    let before = refs_of(&empty);
    let import = json!({"repository": empty, "source": {"bundle": {"path": tagged}}, "ref": "refs/tags/annotated"});
    assert_eq!(
        fetch(&s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(tag.clone()),
            changes: 1
        }),
        "the advertised tag, which peels to a commit"
    );
    assert_eq!(
        git(&empty, &["rev-parse", &format!("{tag}^{{commit}}")]),
        second
    );
    assert_eq!(
        fetch(&s.system, &import),
        Ok(fetch::Fetched {
            commit: Some(tag),
            changes: 0
        }),
        "a repeat changes nothing"
    );
    assert_eq!(refs_of(&empty), before, "no ref and no FETCH_HEAD");
}

#[test]
fn only_genuine_absence_is_a_missing_repository() {
    use std::os::unix::fs::PermissionsExt as _;
    let s = scratch();
    let (tree, first, _) = work(&s);
    // A mirror whose HEAD is a link to an unborn branch is a repository: its pin is listed.
    let mirror = s.at("mirror.git");
    git(
        s.dir.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            tree.to_str().expect("path"),
            mirror.to_str().expect("path"),
        ],
    );
    git(&mirror, &["update-ref", "refs/orbit/task-base-7", &first]);
    std::fs::remove_file(mirror.join("HEAD")).expect("head");
    std::os::unix::fs::symlink("refs/heads/unborn", mirror.join("HEAD")).expect("link");
    assert!(!mirror.join("HEAD").exists(), "the link dangles");
    assert_eq!(
        history(&s, &mirror, &json!([{"ref": "refs/orbit/task-base-7"}])),
        Ok(json!({"answers": [first]}))
    );
    // A mirror whose entries cannot be looked up is no missing one.
    let locked = s.at("locked.git");
    git(
        s.dir.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            tree.to_str().expect("path"),
            locked.to_str().expect("path"),
        ],
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock");
    let answered = history(&s, &locked, &json!([{"ref": "refs/orbit/task-base-7"}]));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock");
    assert_eq!(
        code(answered),
        "git.read_failed",
        "a lookup that fails is no absence"
    );
}

#[test]
fn the_in_memory_work_of_a_new_query_stops_at_the_budget() {
    let s = scratch();
    let past = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(50))
        .expect("a past instant");
    let spent = s
        .system
        .targeted_since(None, Some(10), past)
        .expect("budget");
    let mut common: std::collections::HashSet<Vec<u8>> =
        (0..10).map(|index: u8| vec![index]).collect();
    let other = common.clone();
    assert_eq!(
        code(history::narrow(&spent, &mut common, &other)),
        "git.read_timeout"
    );
    let common: std::collections::HashSet<Vec<u8>> =
        (0..10).map(|index: u8| vec![b'a' + index]).collect();
    assert_eq!(code(history::named(&spent, &common, 5)), "git.read_timeout");
    assert_eq!(
        history::named(&spent, &common, 0),
        Ok(Vec::new()),
        "no names: nothing is decoded or sorted"
    );
    let live = s.system.targeted(None, Some(10_000)).expect("budget");
    assert_eq!(
        history::named(&live, &common, 2),
        Ok(vec!["a".to_owned(), "b".to_owned()])
    );
}

#[test]
fn a_read_of_the_older_queries_alone_keeps_main_budget() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    for index in 0..1000 {
        std::fs::write(tree.join(format!("{index:04}-{}", "p".repeat(80))), "x").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    let head = git(&tree, &["rev-parse", "HEAD"]);
    let input = json!({"repository": tree.display().to_string(), "budget_ms": 10_000,
        "queries": [{"changed_paths": {"from": first, "to": head}}]});
    // A read begun long ago by the newer rules' clock still answers: only `ref` and `common_paths` count from the start.
    let long_ago = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(9_999))
        .expect("a past instant");
    let answered = history::read_since(&s.system, &input, long_ago)
        .map(|answer| serde_json::to_value(answer).expect("json"));
    assert_eq!(
        answered,
        history_read(&s.system, &input).map(|answer| serde_json::to_value(answer).expect("json"))
    );
    assert_eq!(answered.expect("read")["answers"][0]["count"], 1001);
}

#[test]
fn common_paths_fails_on_a_ref_that_names_nothing_and_peels_tags_in_against() {
    use sha2::Digest as _;
    let s = scratch();
    let (tree, root, main, published, head) = diverged(&s);
    git(&tree, &["tag", "-a", "-m", "p", "pub", &published]);
    let tag = git(&tree, &["rev-parse", "refs/tags/pub"]);
    let bytes = serde_json::to_vec(&json!([main, tag])).expect("json");
    let digest = sha2::Sha256::digest(&bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
            hex
        });
    std::fs::write(s.at("blobs").join(&digest), bytes).expect("blob");
    let expected = json!({"base_count": 5, "count": 3, "names": ["b", "bad-\u{fffd}.txt", "x"]});
    assert_eq!(
        history(&s, &tree, &json!([
            {"common_paths": {"to": head, "base": root, "against": [main, published], "names": 5}},
            {"common_paths": {"to": head, "base": root, "against": [main, "refs/tags/pub"], "names": 5}},
            {"common_paths": {"to": head, "base": root, "against": [main, tag], "names": 5}},
            {"common_paths": {"to": head, "base": root, "against": {"blob": {"sha256": digest}}, "names": 5}},
        ])),
        Ok(json!({"answers": [expected, expected, expected, expected]})),
        "a tag, as a ref, an inline id or an id in the blob, intersects against the commit it names"
    );
    assert_eq!(
        code(history(
            &s,
            &tree,
            &json!([{"common_paths": {"to": head, "base": root, "against": [main, "refs/heads/gone"], "names": 5}}])
        )),
        "git.read_failed",
        "a ref that names nothing fails as to and base do"
    );
}

#[test]
fn common_paths_takes_only_full_ids_in_the_repository_format() {
    let s = scratch();
    let tree = s.at("sha256");
    std::fs::create_dir(&tree).expect("tree");
    git(&tree, &["init", "--quiet", "--object-format=sha256"]);
    let first = commit_files(&tree, &[(b"a", "1")], "one");
    let second = commit_files(&tree, &[(b"a", "2")], "two");
    assert_eq!(first.len(), 64);
    assert_eq!(
        history(
            &s,
            &tree,
            &json!([{"common_paths": {"to": second, "base": first, "against": [first], "names": 5}}])
        ),
        Ok(json!({"answers": [{"base_count": 1, "count": 1, "names": ["a"]}]}))
    );
    let (short_first, short_second) = (&first[..40], &second[..40]);
    for queries in [
        json!([{"common_paths": {"to": second, "base": short_first, "against": [], "names": 5}}]),
        json!([{"common_paths": {"to": short_second, "base": first, "against": [], "names": 5}}]),
        json!([{"common_paths": {"to": second, "base": first, "against": [short_first], "names": 5}}]),
    ] {
        assert_eq!(
            code(history(&s, &tree, &queries)),
            "git.input_invalid",
            "{queries}"
        );
    }
    let (sha1, one, two) = work(&s);
    let long = "e".repeat(64);
    for queries in [
        json!([{"common_paths": {"to": two, "base": long, "against": [], "names": 5}}]),
        json!([{"common_paths": {"to": two, "base": one, "against": [long], "names": 5}}]),
    ] {
        assert_eq!(
            code(history(&s, &sha1, &queries)),
            "git.input_invalid",
            "{queries}"
        );
    }
}

#[test]
fn constant_answers_take_nothing_from_the_list_share_and_names_fit_the_receipt() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    for index in 0..1000 {
        std::fs::write(tree.join(format!("{index:04}-{}", "p".repeat(80))), "x").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    let head = git(&tree, &["rev-parse", "HEAD"]);
    let lists = history(
        &s,
        &tree,
        &json!([{"changed_paths": {"from": first, "to": head}}]),
    )
    .expect("history");
    let beside = history(
        &s,
        &tree,
        &json!([
            {"changed_paths": {"from": first, "to": head}},
            {"ref": "refs/heads/main"},
            {"common_paths": {"to": head, "base": first, "against": [], "names": 5}},
        ]),
    )
    .expect("history");
    assert_eq!(
        beside["answers"][0], lists["answers"][0],
        "the list keeps its whole share beside the constant answers"
    );
    // Five paths of about 2.8 KB each, on a branch of their own.
    git(&tree, &["switch", "--quiet", "-c", "deep", &first]);
    let deep: PathBuf = (0..14).map(|_| "d".repeat(200)).collect();
    std::fs::create_dir_all(tree.join(&deep)).expect("deep");
    for index in 0..5 {
        std::fs::write(tree.join(&deep).join(format!("{index}")), "y").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "deep"]);
    let deep_head = git(&tree, &["rev-parse", "HEAD"]);
    let long = history(
        &s,
        &tree,
        &json!([
            {"changed_paths": {"from": first, "to": head}},
            {"common_paths": {"to": deep_head, "base": first, "against": [], "names": 5}},
        ]),
    )
    .expect("five long names fit the receipt and never fail");
    let names = long["answers"][1]["names"].as_array().expect("names");
    assert!(
        names.len() == 5
            && names
                .iter()
                .all(|name| name.as_str().is_some_and(|name| name.len() > 2800))
    );
    assert!(read::embedded(&long) <= orbit_executor_core::relay::MAX_OUTPUT_BYTES);
    assert!(
        long["answers"][0]["paths"].as_array().map(Vec::len)
            < lists["answers"][0]["paths"].as_array().map(Vec::len),
        "only names this long make the list give way, to stay within the receipt"
    );
    let many: Vec<serde_json::Value> = (0..64)
        .map(|_| json!({"common_paths": {"to": deep_head, "base": first, "against": [], "names": 5}}))
        .collect();
    assert_eq!(
        code(history(&s, &tree, &json!(many))),
        "git.read_failed",
        "names whose own bytes pass the receipt's bound fail"
    );
}

#[test]
fn the_budget_counts_from_the_start_of_the_read_and_nothing_answers_late() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    let since = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(50))
        .expect("a past instant");
    for queries in [
        json!([{"ref": "refs/heads/main"}]),
        json!([{"common_paths": {"to": second, "base": first, "against": [], "names": 0}}]),
    ] {
        assert_eq!(
            code(history::read_since(
                &s.system,
                &json!({"repository": tree.display().to_string(), "budget_ms": 10, "queries": queries}),
                since
            )),
            "git.read_timeout",
            "{queries}"
        );
    }
    let spent = s
        .system
        .targeted_since(None, Some(10), since)
        .expect("budget");
    assert_eq!(code(spent.within_budget()), "git.read_timeout");
    assert!(s
        .system
        .targeted(None, Some(10_000))
        .expect("budget")
        .within_budget()
        .is_ok());
}

#[test]
fn a_clock_that_expires_during_receipt_sizing_gives_a_timeout() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(&tree, &["switch", "--quiet", "-c", "deep", &first]);
    let deep: PathBuf = (0..14).map(|_| "d".repeat(200)).collect();
    std::fs::create_dir_all(tree.join(&deep)).expect("deep");
    for index in 0..5 {
        std::fs::write(tree.join(&deep).join(format!("{index}")), "y").expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "deep"]);
    let head = git(&tree, &["rev-parse", "HEAD"]);
    let many: Vec<serde_json::Value> = (0..64)
        .map(|_| json!({"common_paths": {"to": head, "base": first, "against": [], "names": 5}}))
        .collect();
    let input = |queries: &serde_json::Value| json!({"repository": tree.display().to_string(), "budget_ms": 10_000, "queries": queries});
    assert_eq!(
        code(history_read(&s.system, &input(&json!(many)))),
        "git.read_failed",
        "with time left, the size failure stays"
    );
    for queries in [json!(many), json!([{"ref": "refs/heads/main"}])] {
        let mut late = s.system.clone();
        late.expire_at = Some(("sizing", std::sync::Arc::default()));
        assert_eq!(
            code(history_read(&late, &input(&queries))),
            "git.read_timeout",
            "a size failure, or a success, past the deadline"
        );
    }
}

#[test]
fn a_spent_budget_answers_a_timeout_for_a_blob_then_a_missing_mirror() {
    use sha2::Digest as _;
    let s = scratch();
    let (_, first, second) = work(&s);
    let bytes = serde_json::to_vec(&json!([first])).expect("json");
    let digest = sha2::Sha256::digest(&bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
            hex
        });
    std::fs::write(s.at("blobs").join(&digest), bytes).expect("blob");
    let input = json!({"repository": s.at("mirror.git").display().to_string(), "budget_ms": 10,
        "queries": [{"common_paths": {"to": second, "base": first, "against": {"blob": {"sha256": digest}}, "names": 5}}]});
    assert_eq!(
        code(history::read_since(
            &s.system,
            &input,
            std::time::Instant::now()
        )),
        "git.repository_missing",
        "with time left, the missing mirror stays"
    );
    let past = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(50))
        .expect("a past instant");
    assert_eq!(
        code(history::read_since(&s.system, &input, past)),
        "git.read_timeout"
    );
}

/// Main's `tasks.sync` count of a work tree: each entry of `git status --porcelain=v1 -z --untracked-files=all`, `??` as
/// untracked and any other as modified, with a rename's or a copy's source skipped.
fn v1_counts(tree: &Path) -> (u32, u32) {
    let status = git_raw(
        tree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    let (mut modified, mut untracked) = (0, 0);
    let mut entries = status.split(|byte| *byte == 0);
    while let Some(entry) = entries.next() {
        if entry.starts_with(b"??") {
            untracked += 1;
        } else if !entry.is_empty() {
            modified += 1;
            if entry.starts_with(b"R") || entry.starts_with(b"C") {
                entries.next();
            }
        }
    }
    (modified, untracked)
}

/// Test-side Git that may exit with any code, answering its standard output as bytes.
fn git_raw(at: &Path, args: &[&str]) -> Vec<u8> {
    Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
        .arg(at)
        .args(args)
        .output()
        .expect("git")
        .stdout
}

fn read_json(s: &Scratch, tree: &Path, renames: Option<bool>) -> serde_json::Value {
    let mut input = json!({"worktree": tree});
    if let Some(renames) = renames {
        input["renames"] = json!(renames);
    }
    serde_json::to_value(worktree_read(&s.system, &input).expect("read")).expect("json")
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of work tree states, each compared with porcelain v1"
)]
fn renames_counts_a_staged_rename_once_as_porcelain_v1_and_without_it_the_answer_stays() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup, serde_json::Value, serde_json::Value); 5] = [
        (
            "a staged rename",
            |tree| {
                git(tree, &["mv", "a.txt", "b.txt"]);
            },
            json!({"staged": 1, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 1, "paths": ["b.txt"], "truncated": false}, "renamed_from": {"b.txt": "a.txt"}}),
            json!({"staged": 2, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 2, "paths": ["a.txt", "b.txt"], "truncated": false}}),
        ),
        (
            "a staged rename then a change in the work tree",
            |tree| {
                git(tree, &["mv", "a.txt", "b.txt"]);
                std::fs::write(tree.join("b.txt"), "two\nthree\n").expect("change");
            },
            json!({"staged": 1, "unstaged": 1, "unmerged": 0,
                "modified": {"count": 1, "paths": ["b.txt"], "truncated": false}, "renamed_from": {"b.txt": "a.txt"}}),
            json!({"staged": 2, "unstaged": 1, "unmerged": 0,
                "modified": {"count": 2, "paths": ["a.txt", "b.txt"], "truncated": false}}),
        ),
        (
            "a staged copy, which neither form detects",
            |tree| {
                std::fs::copy(tree.join("a.txt"), tree.join("c.txt")).expect("copy");
                git(tree, &["add", "c.txt"]);
            },
            json!({"staged": 1, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 1, "paths": ["c.txt"], "truncated": false}, "renamed_from": {}}),
            json!({"staged": 1, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 1, "paths": ["c.txt"], "truncated": false}}),
        ),
        (
            "an unmerged path",
            |tree| {
                let first = git(tree, &["rev-parse", "HEAD~1"]);
                git(tree, &["checkout", "--quiet", "-b", "side", &first]);
                std::fs::write(tree.join("a.txt"), "side\n").expect("side");
                git(tree, &["commit", "--quiet", "-am", "side"]);
                git(tree, &["checkout", "--quiet", "main"]);
                git_raw(tree, &["merge", "--quiet", "side"]);
            },
            json!({"staged": 0, "unstaged": 0, "unmerged": 1,
                "modified": {"count": 1, "paths": ["a.txt"], "truncated": false}, "renamed_from": {}}),
            json!({"staged": 0, "unstaged": 0, "unmerged": 1,
                "modified": {"count": 1, "paths": ["a.txt"], "truncated": false}}),
        ),
        (
            "untracked files alone",
            |_| {},
            json!({"staged": 0, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 0, "paths": [], "truncated": false}, "renamed_from": {}}),
            json!({"staged": 0, "unstaged": 0, "unmerged": 0,
                "modified": {"count": 0, "paths": [], "truncated": false}}),
        ),
    ];
    let keys = ["staged", "unstaged", "unmerged", "modified", "renamed_from"];
    let picked = |read: &serde_json::Value| -> serde_json::Value {
        keys.iter()
            .filter_map(|key| {
                read.get(*key)
                    .map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    for (name, setup, with, without) in cases {
        let s = scratch();
        let (tree, _, _) = work(&s);
        setup(&tree);
        std::fs::write(tree.join("u.txt"), "u\n").expect("untracked");
        std::fs::create_dir(tree.join("dir")).expect("dir");
        std::fs::write(tree.join("dir/v.txt"), "v\n").expect("untracked");
        let untracked = json!({"count": 2, "paths": ["dir/v.txt", "u.txt"], "truncated": false});

        let renamed = read_json(&s, &tree, Some(true));
        assert_eq!(picked(&renamed), with, "{name} with renames");
        assert_eq!(renamed["untracked"], untracked, "{name} with renames");
        assert_eq!(
            (
                renamed["modified"]["count"].clone(),
                renamed["untracked"]["count"].clone()
            ),
            {
                let (modified, untracked) = v1_counts(&tree);
                (json!(modified), json!(untracked))
            },
            "{name}: renames counts as porcelain v1 does"
        );

        // Without the option, or with `false`, the answer is main's: no `renamed_from`, a rename as two paths.
        let plain = read_json(&s, &tree, None);
        assert_eq!(picked(&plain), without, "{name} without renames");
        assert_eq!(plain["untracked"], untracked, "{name} without renames");
        assert_eq!(
            read_json(&s, &tree, Some(false)),
            plain,
            "{name}: renames false is main's read"
        );
        let mut same = renamed;
        for key in keys {
            same.as_object_mut().expect("object").remove(key);
        }
        let mut rest = plain;
        for key in keys {
            rest.as_object_mut().expect("object").remove(key);
        }
        assert_eq!(same, rest, "{name}: renames changes nothing else");
    }

    let s = scratch();
    let (tree, _, _) = work(&s);
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "renames": null})
        )),
        "git.input_invalid"
    );
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "renames": "true"})
        )),
        "git.input_invalid"
    );
}

/// The paths porcelain v1 lists as changed and, for each rename or copy, its source.
fn v1_paths(tree: &Path) -> (Vec<String>, std::collections::BTreeMap<String, String>) {
    let status = git_raw(
        tree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    let (mut paths, mut sources) = (Vec::new(), std::collections::BTreeMap::new());
    let mut entries = status.split(|byte| *byte == 0);
    while let Some(entry) = entries.next() {
        if entry.is_empty() || entry.starts_with(b"??") {
            continue;
        }
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if entry.starts_with(b"R") || entry.starts_with(b"C") {
            let from = entries.next().expect("source");
            sources.insert(path.clone(), String::from_utf8_lossy(from).into_owned());
        }
        paths.push(path);
    }
    paths.sort();
    (paths, sources)
}

#[test]
fn renames_follows_the_repository_rename_settings_as_porcelain_v1_does() {
    // Git's own precedence: `status.renames`, then `diff.renames`, then renames without copies.
    let cases: [(&[(&str, &str)], u32); 6] = [
        (&[], 2),
        (&[("status.renames", "false")], 3),
        (&[("diff.renames", "false")], 3),
        (&[("status.renames", "copies")], 2),
        (&[("diff.renames", "copies")], 2),
        (&[("diff.renames", "false"), ("status.renames", "true")], 2),
    ];
    for (settings, expected) in cases {
        let s = scratch();
        let (tree, _, _) = work(&s);
        for (key, value) in settings {
            git(&tree, &["config", key, value]);
        }
        git(&tree, &["mv", "a.txt", "b.txt"]);
        std::fs::copy(tree.join("b.txt"), tree.join("c.txt")).expect("copy");
        git(&tree, &["add", "c.txt"]);
        let read = read_json(&s, &tree, Some(true));
        let (v1_count, _) = v1_counts(&tree);
        let (v1_listed, v1_sources) = v1_paths(&tree);
        assert_eq!(
            (read["modified"]["count"].clone(), json!(v1_count)),
            (json!(expected), json!(expected)),
            "{settings:?}: renames counts as porcelain v1 does"
        );
        let mut listed: Vec<String> =
            serde_json::from_value(read["modified"]["paths"].clone()).expect("paths");
        listed.sort();
        assert_eq!(listed, v1_listed, "{settings:?}");
        assert_eq!(read["renamed_from"], json!(v1_sources), "{settings:?}");
    }
}

#[test]
fn a_rename_only_in_the_work_tree_reads_as_one_renamed_path() {
    // `git add -N` of a moved file: porcelain v1 lists ` R b.txt\0a.txt\0`. Main's `tasks.sync` counter skips the source
    // only after a leading `R` or `C`, so it reads `a.txt` as an entry of its own; this read lists the rename once.
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::rename(tree.join("a.txt"), tree.join("b.txt")).expect("move");
    git(&tree, &["add", "-N", "b.txt"]);
    assert_eq!(
        git_raw(&tree, &["status", "--porcelain=v1", "-z"]),
        b" R b.txt\0a.txt\0"
    );
    let read = read_json(&s, &tree, Some(true));
    assert_eq!(
        (
            read["staged"].clone(),
            read["unstaged"].clone(),
            read["modified"].clone(),
            read["renamed_from"].clone()
        ),
        (
            json!(0),
            json!(1),
            json!({"count": 1, "paths": ["b.txt"], "truncated": false}),
            json!({"b.txt": "a.txt"})
        )
    );
}

#[test]
fn a_rename_is_listed_only_with_its_source_within_the_bound() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    // Each rename's two names take about 1 KiB each, so the bound holds some 24 of 40, each with its source.
    let segment = "n".repeat(240);
    let long = format!("{segment}/{segment}/{segment}/{segment}/");
    std::fs::create_dir_all(tree.join(&long)).expect("folders");
    for at in 0..40 {
        let from = format!("{long}{at:02}.from");
        std::fs::write(tree.join(&from), format!("content {at}\n")).expect("file");
    }
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    for at in 0..40 {
        git(
            &tree,
            &[
                "mv",
                &format!("{long}{at:02}.from"),
                &format!("{long}{at:02}.to"),
            ],
        );
    }
    let read = read_json(&s, &tree, Some(true));
    let paths = read["modified"]["paths"].as_array().expect("paths");
    let renamed = read["renamed_from"].as_object().expect("map");
    assert_eq!(read["modified"]["count"], 40);
    assert_eq!(read["modified"]["truncated"], true);
    assert!(!paths.is_empty() && paths.len() < 40, "{}", paths.len());
    assert_eq!(
        renamed.len(),
        paths.len(),
        "every listed rename names its source"
    );
    for path in paths {
        let path = path.as_str().expect("path");
        assert_eq!(
            renamed.get(path).and_then(serde_json::Value::as_str),
            Some(path.replace(".to", ".from").as_str())
        );
    }
    let answer = serde_json::to_string(&read).expect("json");
    assert!(
        serde_json::to_string(&answer).expect("embedded").len() <= read::ANSWER_BYTES,
        "the answer, as the receipt embeds it, fits its bound"
    );
}

#[test]
fn a_copy_only_in_the_work_tree_reads_as_one_copied_path() {
    // With copies detection on, `git add -N` of a copy: porcelain v1 lists ` C c.txt\0a.txt\0`, which main's `tasks.sync`
    // counter misparses as the ` R` case above; this read lists the copy once, with its source.
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(&tree, &["config", "status.renames", "copies"]);
    std::fs::copy(tree.join("a.txt"), tree.join("c.txt")).expect("copy");
    std::fs::write(tree.join("a.txt"), "two\nmore\n").expect("change");
    git(&tree, &["add", "-N", "c.txt"]);
    assert_eq!(
        git_raw(&tree, &["status", "--porcelain=v1", "-z"]),
        b" M a.txt\0 C c.txt\0a.txt\0"
    );
    let read = read_json(&s, &tree, Some(true));
    assert_eq!(
        (
            read["staged"].clone(),
            read["unstaged"].clone(),
            read["modified"].clone(),
            read["renamed_from"].clone()
        ),
        (
            json!(0),
            json!(2),
            json!({"count": 2, "paths": ["a.txt", "c.txt"], "truncated": false}),
            json!({"c.txt": "a.txt"})
        )
    );
}

/// A guest read of a recorded work tree: a staged rename changed again in the work tree, an added and an unmerged path,
/// and an untracked file, as `status` lists them with and without rename detection.
fn guest_rename(renames: Option<bool>) -> (serde_json::Value, Vec<Vec<String>>) {
    let oid = "1111111111111111111111111111111111111111";
    let zero = "0000000000000000000000000000000000000000";
    let tail = format!(
        "1 A. N... 000000 100644 100644 {zero} {oid} c.txt\0\
         u UU N... 100644 100644 100644 100644 {oid} {oid} {oid} d.txt\0\
         ? u.txt\0"
    );
    let detected = format!(
        "# branch.oid {oid}\0# branch.head main\0\
         2 RM N... 100644 100644 100644 {oid} {oid} R100 b.txt\0a.txt\0{tail}"
    );
    let apart = format!(
        "# branch.oid {oid}\0# branch.head main\0\
         1 D. N... 100644 000000 000000 {oid} {zero} a.txt\0\
         1 AM N... 000000 100644 100644 {zero} {oid} b.txt\0{tail}"
    );
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        ("symbolic-ref --quiet --no-recurse HEAD", Some(1), "", ""),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(1),
            "",
            "fatal: 'refs/stash' - not a valid ref",
        ),
        (
            "--untracked-files=all --no-renames",
            Some(0),
            apart.as_str(),
            "",
        ),
        ("status --porcelain=v2", Some(0), detected.as_str(), ""),
        ("for-each-ref", Some(0), "", ""),
    ]);
    let mut input = json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000});
    if let Some(renames) = renames {
        input["renames"] = json!(renames);
    }
    let read = serde_json::to_value(worktree_read(&system, &input).expect("read")).expect("json");
    (read, calls(&system))
}

#[test]
fn with_at_renames_runs_after_the_configuration_read_with_only_the_fixed_settings() {
    let (read, calls) = guest_rename(Some(true));
    let (plain, plain_calls) = guest_rename(None);
    let counts = |read: &serde_json::Value| {
        (
            read["staged"].clone(),
            read["unstaged"].clone(),
            read["unmerged"].clone(),
            read["modified"].clone(),
            read.get("renamed_from").cloned(),
        )
    };
    assert_eq!(
        counts(&read),
        (
            json!(2),
            json!(1),
            json!(1),
            json!({"count": 3, "paths": ["b.txt", "c.txt", "d.txt"], "truncated": false}),
            Some(json!({"b.txt": "a.txt"})),
        )
    );
    // Without the option the same staged rename is two paths, as on main, and untracked reads the same.
    assert_eq!(
        counts(&plain),
        (
            json!(3),
            json!(1),
            json!(1),
            json!({"count": 4, "paths": ["a.txt", "b.txt", "c.txt", "d.txt"], "truncated": false}),
            None,
        )
    );
    assert_eq!(
        read["untracked"],
        json!({"count": 1, "paths": ["u.txt"], "truncated": false})
    );
    assert_eq!(plain["untracked"], read["untracked"]);
    let status_of = |calls: &[Vec<String>]| -> Vec<String> {
        let gits: Vec<&Vec<String>> = calls
            .iter()
            .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
            .collect();
        assert!(
            gits[0].ends_with(&["--show-scope".to_owned(), "--includes".to_owned()]),
            "the configuration is read first: {gits:?}"
        );
        let status = gits
            .iter()
            .find(|argv| argv.iter().any(|part| part == "status"))
            .expect("status");
        assert_eq!(
            status[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
        assert_eq!(settings_of(status), trusted(&[]), "only the fixed settings");
        assert!(
            !calls
                .iter()
                .flatten()
                .any(|part| part.contains("protocol") && part != "protocol.allow=never"),
            "no transport: {calls:?}"
        );
        let at = status
            .iter()
            .position(|part| part == "status")
            .expect("status");
        status[at..].to_vec()
    };
    // With `renames` no rename flag is passed, so the repository's own settings apply as in porcelain v1.
    assert_eq!(
        status_of(&calls),
        [
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all"
        ]
    );
    assert_eq!(
        status_of(&plain_calls),
        [
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--no-renames"
        ]
    );
}

fn counted_json(s: &Scratch, tree: &Path, renames: Option<bool>) -> serde_json::Value {
    let mut input = json!({"worktree": tree, "counts_only": true});
    if let Some(renames) = renames {
        input["renames"] = json!(renames);
    }
    serde_json::to_value(worktree_read(&s.system, &input).expect("read")).expect("json")
}

#[test]
fn source_identity_matches_origin_without_disclosing_it_and_counts_gitlinks() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let read = || {
        let input = json!({
            "worktree": tree,
            "counts_only": true,
            "source_identity": "github.com/Example/Repo",
        });
        serde_json::to_value(worktree_read(&s.system, &input).expect("read")).expect("json")
    };

    assert_eq!(read()["origin_matches"], false);
    git(
        &tree,
        &["remote", "add", "origin", "git@GitHub.com:Example/Repo.git"],
    );
    let observed = read();
    assert_eq!(observed["origin_matches"], true);
    assert_eq!(observed["has_gitlinks"], false);

    git(
        &tree,
        &[
            "remote",
            "set-url",
            "origin",
            "https://git:fixture-private@github.com/Example/Repo.git",
        ],
    );
    git(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    let observed = read();
    assert_eq!(observed["origin_matches"], false);
    assert_eq!(observed["has_gitlinks"], true);
    assert!(!observed.to_string().contains("fixture-private"));
    assert!(!observed.to_string().contains("github.com"));
    assert!(!counted_json(&s, &tree, None)
        .as_object()
        .unwrap()
        .contains_key("origin_matches"));
}

#[test]
fn file_origin_initializes_as_the_owner_and_refuses_a_different_origin() {
    use std::os::unix::fs::MetadataExt as _;

    let s = scratch();
    let (tree, _, _) = work(&s);
    let config = tree.join(".git/config");
    let metadata = std::fs::metadata(&config).expect("config metadata");
    if metadata.uid() == 0 || metadata.gid() == 0 {
        return;
    }
    let url = "https://example.test/repo.git";
    let mut input = json!({
        "scope": "file",
        "file": config,
        "key": "remote.origin.url",
        "state": "present",
        "keep_existing": true,
        "values": [url],
        "user": {"uid": metadata.uid(), "gid": metadata.gid()},
    });
    let changes = |input| config_ensure(&s.system, input).expect("origin").changes;
    assert_eq!(changes(&input), 1);
    assert_eq!(changes(&input), 0);
    assert_eq!(git(&tree, &["config", "--get", "remote.origin.url"]), url);
    input["values"][0] = json!("https://example.test/different.git");
    assert_eq!(code(config_ensure(&s.system, &input)), "git.config_failed");
    assert_eq!(git(&tree, &["config", "--get", "remote.origin.url"]), url);
}

/// What main's `tasks.sync` reads of a copy (`kept` and `work` in `instance/src/sync.rs`), with its own Git commands: the
/// top folder, the short branch name, `HEAD`, the porcelain v1 counts and the stash reflog's length.
fn main_sync(tree: &Path) -> serde_json::Value {
    let (modified, untracked) = v1_counts(tree);
    let stashes = if git(tree, &["for-each-ref", "--format=%(refname)", "refs/stash"]).is_empty() {
        0
    } else {
        git(tree, &["reflog", "show", "--format=%H", "refs/stash"])
            .split_whitespace()
            .count()
    };
    let short = git_raw(tree, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    json!({
        "toplevel": git(tree, &["rev-parse", "--show-toplevel"]),
        "branch": String::from_utf8(short).expect("utf-8").trim(),
        "head": git(tree, &["rev-parse", "HEAD"]),
        "modified": modified, "untracked": untracked, "stashes": stashes,
    })
}

/// The facts main's `tasks.sync` reads, picked from a `counts_only` answer.
fn sync_facts(read: &serde_json::Value) -> serde_json::Value {
    json!({
        "toplevel": read["toplevel"], "branch": read["branch"], "head": read["head"],
        "modified": read["modified"], "untracked": read["untracked"], "stashes": read["stashes"],
    })
}

#[test]
fn counts_only_reads_what_the_listing_refuses_as_main_sync_counts_it() {
    type Setup = fn(&Path, &str);
    let cases: [(&str, Setup); 5] = [
        ("a non-UTF-8 untracked name", |tree, _| {
            std::fs::write(tree.join(std::ffi::OsStr::from_bytes(b"raw-\xff")), "x").expect("name");
        }),
        ("a non-UTF-8 modified name", |tree, _| {
            let name = std::ffi::OsStr::from_bytes(b"mod-\xfe");
            std::fs::write(tree.join(name), "x").expect("name");
            let out = Command::new(GIT)
                .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
                .arg(tree)
                .args(["add", "--"])
                .arg(name)
                .output()
                .expect("add");
            assert!(out.status.success(), "add a name that is not UTF-8");
        }),
        ("a non-UTF-8 branch name", |tree, first| {
            let out = Command::new(GIT)
                .arg("-C")
                .arg(tree)
                .arg("update-ref")
                .arg(std::ffi::OsStr::from_bytes(b"refs/heads/raw-\xff"))
                .arg(first)
                .output()
                .expect("update-ref");
            assert!(out.status.success(), "a branch name that is not UTF-8");
        }),
        ("an unrelated symbolic branch", |tree, _| {
            git(
                tree,
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            );
        }),
        ("700 local branches", |tree, first| {
            use std::fmt::Write as _;
            let refs = (0..700).fold(String::new(), |mut refs, index| {
                let name = format!("branch-{index:04}-{}", "b".repeat(40));
                let _ = writeln!(refs, "create refs/heads/{name} {first}");
                refs
            });
            let mut child = Command::new(GIT)
                .arg("-C")
                .arg(tree)
                .args(["update-ref", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("update-ref");
            std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), refs.as_bytes())
                .expect("refs");
            assert!(child.wait().expect("wait").success(), "700 branches");
        }),
    ];
    for (case, setup) in cases {
        let s = scratch();
        let (tree, first, second) = work(&s);
        // One untracked file, one staged change and one stash entry beside each case.
        std::fs::write(tree.join("a.txt"), "stashed\n").expect("change");
        git(&tree, &["stash", "--quiet"]);
        std::fs::write(tree.join("new.txt"), "x").expect("untracked");
        std::fs::write(tree.join("a.txt"), "three\n").expect("change");
        git(&tree, &["add", "a.txt"]);
        setup(&tree, &first);
        assert!(
            worktree_read(&s.system, &json!({"worktree": tree})).is_err(),
            "{case}: the full read refuses"
        );
        let read = counted_json(&s, &tree, Some(true));
        assert_eq!(read["state"], "present", "{case}");
        assert_eq!(read["head"], json!(second), "{case}");
        assert_eq!(read["branch_exists"], json!(true), "{case}");
        assert_eq!(
            sync_facts(&read),
            main_sync(&tree),
            "{case}: as main's tasks.sync reads it"
        );
        assert!(
            read::embedded(&read) < 1024,
            "{case}: bounded, nothing listed: {read}"
        );
        // Sorted, so the check holds with and without serde_json's `preserve_order`.
        let mut keys: Vec<&String> = read.as_object().expect("object").keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "branch",
                "branch_exists",
                "head",
                "modified",
                "stashes",
                "state",
                "toplevel",
                "untracked"
            ],
            "{case}"
        );
    }
}

#[test]
fn counts_only_gives_the_branch_as_main_abbreviates_it_beside_a_tag_of_its_name() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    git(&tree, &["checkout", "--quiet", "-b", "task-6485"]);
    assert_eq!(counted_json(&s, &tree, Some(true))["branch"], "task-6485");
    git(&tree, &["tag", "task-6485"]);
    let read = counted_json(&s, &tree, Some(true));
    // Main compares `symbolic-ref --short HEAD` with the task branch, which a tag of its name makes `heads/task-6485`.
    assert_eq!(read["branch"], "heads/task-6485");
    assert_eq!(read["branch_exists"], json!(true));
    assert_eq!(read["head"], json!(second));
    assert_eq!(sync_facts(&read), main_sync(&tree));
}

#[test]
fn head_tree_with_counts_binds_the_tree_to_the_observed_head_without_writing_the_index() {
    let s = scratch();
    let (tree, _, head) = work(&s);
    let index = tree.join(".git/index");
    let before = std::fs::read(&index).expect("index");
    let answer = serde_json::to_value(worktree_read(
        &s.system,
        &json!({"worktree": tree, "counts_only": true, "head_tree": true}),
    ).expect("read")).expect("serialize");
    assert_eq!(answer["head"], head);
    assert_eq!(answer["head_tree"], git(&tree, &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(std::fs::read(&index).expect("index"), before);
    assert!(!counted_json(&s, &tree, Some(true)).as_object().unwrap().contains_key("head_tree"));
    assert!(worktree_read(&s.system, &json!({"worktree": tree, "head_tree": true})).is_err());
}

#[test]
fn counts_only_counts_renames_as_the_renames_option_does_and_main_sync_counts_them() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    git(&tree, &["mv", "a.txt", "b.txt"]);
    std::fs::write(tree.join("u.txt"), "x").expect("untracked");
    let with = counted_json(&s, &tree, Some(true));
    let full = read_json(&s, &tree, Some(true));
    assert_eq!(
        (with["modified"].clone(), with["untracked"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(
        with["modified"], full["modified"]["count"],
        "the count the renames option gives"
    );
    assert_eq!(sync_facts(&with), main_sync(&tree));
    let without = counted_json(&s, &tree, Some(false));
    assert_eq!(without["modified"], json!(2), "a deleted and an added path");
    assert_eq!(
        without["modified"],
        read_json(&s, &tree, None)["modified"]["count"]
    );
}

#[test]
fn counts_only_reads_detached_unborn_and_symbolic_heads_and_refuses_against() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    git(&tree, &["checkout", "--quiet", "--detach", &first]);
    let detached = counted_json(&s, &tree, Some(false));
    assert_eq!(
        (
            detached["branch"].clone(),
            detached["branch_exists"].clone(),
            detached["head"].clone(),
            detached["stashes"].clone()
        ),
        (json!(null), json!(false), json!(first), json!(0))
    );
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    let unborn = counted_json(&s, &tree, Some(false));
    assert_eq!(
        (
            unborn["branch"].clone(),
            unborn["branch_exists"].clone(),
            unborn["head"].clone()
        ),
        (json!("unborn"), json!(false), json!(null))
    );
    // `HEAD` on a symbolic branch still refuses, as in the full read: no primitive acts through one.
    git(
        &tree,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "counts_only": true})
        )),
        "git.ref_symbolic"
    );
    for input in [
        json!({"worktree": tree, "counts_only": true, "against": "refs/heads/main"}),
        json!({"worktree": tree, "counts_only": null}),
    ] {
        assert_eq!(
            code(worktree_read(&s.system, &input)),
            "git.input_invalid",
            "{input}"
        );
    }
}

#[test]
fn without_counts_only_the_answer_is_unchanged() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::write(tree.join("a.txt"), "three\n").expect("change");
    std::fs::write(tree.join("u.txt"), "x").expect("untracked");
    let plain =
        serde_json::to_string(&worktree_read(&s.system, &json!({"worktree": tree})).expect("read"))
            .expect("json");
    let off =
        worktree_read(&s.system, &json!({"worktree": tree, "counts_only": false})).expect("read");
    assert_eq!(serde_json::to_string(&off).expect("json"), plain);
    // Both texts come from the same struct serialization, whose field order serde_json's `preserve_order` does not change; the
    // listing is checked as a value.
    let value: serde_json::Value = serde_json::from_str(&plain).expect("json");
    assert!(value["heads"]["refs/heads/main"].is_string(), "{plain}");
}

#[test]
fn with_at_counts_only_reads_the_configuration_first_and_lists_no_branch() {
    let oid = "1111111111111111111111111111111111111111";
    let status = format!(
        "# branch.oid {oid}\0# branch.head task-6485\0\
         1 .M N... 100644 100644 100644 {oid} {oid} raw\0? new\0"
    );
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        (
            "symbolic-ref --quiet --no-recurse HEAD",
            Some(0),
            "refs/heads/task-6485\n",
            "",
        ),
        (
            "symbolic-ref --quiet -- refs/heads/task-6485",
            Some(1),
            "",
            "",
        ),
        (
            "show-ref --verify --hash -- refs/heads/task-6485",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        (
            "symbolic-ref --quiet --short HEAD",
            Some(0),
            "heads/task-6485\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        ("--walk-reflogs", Some(0), &format!("{oid}\0{oid}\0"), ""),
        ("status --porcelain=v2", Some(0), status.as_str(), ""),
    ]);
    let input = json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000, "counts_only": true, "renames": true});
    let read = serde_json::to_value(worktree_read(&system, &input).expect("read")).expect("json");
    assert_eq!(
        read,
        json!({"state": "present", "head": oid, "branch": "heads/task-6485", "branch_exists": true,
            "toplevel": "/srv/workspace", "modified": 1, "untracked": 1, "stashes": 2})
    );
    let calls = calls(&system);
    let gits: Vec<&Vec<String>> = calls
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].ends_with(&["--show-scope".to_owned(), "--includes".to_owned()]),
        "the configuration is read first: {gits:?}"
    );
    for argv in &gits {
        assert_eq!(
            argv[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
        assert!(
            !argv.iter().any(|part| part == "for-each-ref"),
            "no branch is listed: {argv:?}"
        );
    }
    let status = gits
        .iter()
        .find(|argv| argv.iter().any(|part| part == "status"))
        .expect("status");
    assert_eq!(settings_of(status), trusted(&[]), "only the fixed settings");
    assert!(
        !status.iter().any(|part| part == "--no-renames"),
        "renames is honoured"
    );
}

#[test]
fn counts_only_counts_a_work_tree_only_rename_and_copy_as_the_renames_option_does_not_as_main_sync()
{
    type Setup = fn(&Path);
    // Each case with `renames` on and off: the count of `counts_only`, which is the full read's, then main's tasks.sync count.
    // Main's counter skips a source only after a leading `R` or `C`, so it counts the source of ` R` and ` C` as an entry: the
    // known difference of #4312 (ORB-6470), which this read does not copy.
    /// `counts_only` with `renames`, without it, and main's count.
    type Counts = (u32, u32, u32);
    let cases: [(&str, Setup, &[u8], Counts); 2] = [
        (
            "a rename only in the work tree",
            |tree| {
                std::fs::rename(tree.join("a.txt"), tree.join("b.txt")).expect("move");
                git(tree, &["add", "-N", "b.txt"]);
            },
            b" R b.txt\0a.txt\0",
            (1, 2, 2),
        ),
        (
            "a copy only in the work tree",
            |tree| {
                git(tree, &["config", "status.renames", "copies"]);
                std::fs::copy(tree.join("a.txt"), tree.join("c.txt")).expect("copy");
                std::fs::write(tree.join("a.txt"), "two\nmore\n").expect("change");
                git(tree, &["add", "-N", "c.txt"]);
            },
            b" M a.txt\0 C c.txt\0a.txt\0",
            (2, 2, 3),
        ),
    ];
    for (case, setup, porcelain, (with, without, main)) in cases {
        let s = scratch();
        let (tree, _, _) = work(&s);
        setup(&tree);
        assert_eq!(
            git_raw(&tree, &["status", "--porcelain=v1", "-z"]),
            porcelain,
            "{case}"
        );
        for (renames, expected) in [(true, with), (false, without)] {
            let read = counted_json(&s, &tree, Some(renames));
            assert_eq!(
                read["modified"],
                json!(expected),
                "{case}, renames {renames}"
            );
            assert_eq!(
                read["modified"],
                read_json(&s, &tree, Some(renames))["modified"]["count"],
                "{case}, renames {renames}: the full read's count"
            );
            assert_eq!(read["untracked"], json!(0), "{case}, renames {renames}");
        }
        assert_eq!(v1_counts(&tree).0, main, "{case}: main's tasks.sync count");
    }
}

#[test]
fn counts_only_gives_the_branch_raw_where_main_trims_unicode_white_space() {
    let s = scratch();
    let (tree, _, second) = work(&s);
    let raw = "\u{2003}task-6485\u{a0}";
    git(&tree, &["checkout", "--quiet", "-b", raw]);
    let read = counted_json(&s, &tree, Some(true));
    // Only Git's line terminator is dropped, and the exact, untrimmed ref is the one that exists.
    assert_eq!(read["branch"], json!(raw));
    assert_eq!(read["branch_exists"], json!(true));
    assert_eq!(read["head"], json!(second));
    assert_eq!(
        git_raw(
            &tree,
            &["show-ref", "--verify", "--hash", "refs/heads/task-6485"]
        ),
        b"",
        "no trimmed branch exists"
    );
    // Main's `Copy::text` trims Unicode white space, so its comparison sees the task branch itself.
    assert_eq!(main_sync(&tree)["branch"], json!("task-6485"));
    assert_eq!(read["branch"].as_str().map(str::trim), Some("task-6485"));
}

/// Main's `instance.work_read` (`instance/src/work.rs`) run on a scratch work tree: its own Git calls, with the container's
/// `incus exec … runuser … env -i` prefix dropped and `/srv/workspace` naming the tree, its output decoded as the Node
/// decodes it, and its state blob given.
struct MainCopy {
    tree: PathBuf,
    state: Vec<u8>,
}

impl orbit_executor_instance::System for MainCopy {
    fn run(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<String, String> {
        if argv.get(1).map(String::as_str) == Some("query") {
            return Ok(r#"{"status":"Running"}"#.to_owned());
        }
        let start = argv
            .iter()
            .position(|part| part == "/usr/bin/git")
            .expect("a Git call");
        let tree = self.tree.to_str().expect("UTF-8 path");
        let output = Command::new(GIT)
            .args(
                argv[start + 1..]
                    .iter()
                    .map(|part| part.replace("/srv/workspace", tree)),
            )
            .env("HOME", &self.tree)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Ok(self.state.clone())
    }

    fn read(&self, _path: &str) -> Result<Vec<u8>, String> {
        Err("the read reads no file".to_owned())
    }

    fn path(&self, value: &str) -> std::path::PathBuf {
        self.tree
            .join(".markers")
            .join(value.trim_start_matches('/'))
    }
}

/// Main's work read of `tree` beside the recorded `baseline`, as the Gateway sends it.
fn main_work(tree: &Path, baseline: &serde_json::Value) -> serde_json::Value {
    let copy = MainCopy {
        tree: tree.to_owned(),
        state: serde_json::to_vec(&json!({"baseline": baseline, "published": []})).expect("state"),
    };
    let input = json!({"project": "orbit-instances", "name": "instance-12", "budget_ms": 10_000,
        "state": {"blob": {"sha256": "0".repeat(64)}}});
    let answer =
        orbit_executor_instance::work_read(&copy, "12", &input, u64::MAX).expect("main reads");
    serde_json::from_str(&answer).expect("main's JSON")
}

/// The lists of main's work read that a `git.worktree.read` answer gives, picked from main's answer. `HEAD`'s branch and
/// commit are the primitive's own facts, which each test asserts beside these.
fn main_facts(main: &serde_json::Value) -> serde_json::Value {
    json!({"modified": main["modified"], "untracked": main["untracked"], "stashes": main["stashes"]})
}

/// The same lists from a `git.worktree.read` answer: each count and its first five names, from a plain or a bounded
/// `stashes` that `stashes_except` already subtracted.
fn read_facts(read: &serde_json::Value) -> serde_json::Value {
    let five = |list: &serde_json::Value| json!({"count": list["count"], "names": list["paths"].as_array().expect("paths").iter().take(5).collect::<Vec<_>>()});
    let (count, entries) = match &read["stashes"] {
        serde_json::Value::Array(entries) => (json!(entries.len()), entries.clone()),
        bounded => (
            bounded["count"].clone(),
            bounded["first"].as_array().expect("first").clone(),
        ),
    };
    json!({
        "modified": five(&read["modified"]),
        "untracked": five(&read["untracked"]),
        "stashes": {"count": count, "names": entries.iter().take(5).map(|entry| entry["label"].clone()).collect::<Vec<_>>()},
    })
}

/// Main's list of local branches, (name, commit) in Git's order, from its own `for-each-ref` call and its own decoding.
fn main_heads(tree: &Path) -> Vec<(String, String)> {
    let listed = git_raw(
        tree,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/stash",
        ],
    );
    String::from_utf8_lossy(&listed)
        .split('\n')
        .filter_map(|line| {
            let (object, reference) = line.split_once(' ')?;
            Some((
                reference.strip_prefix("refs/heads/")?.to_owned(),
                object.to_owned(),
            ))
        })
        .collect()
}

/// The pairs of a `heads` list, by short name, as main lists them.
fn short_heads(heads: &serde_json::Value) -> Vec<(String, String)> {
    heads
        .as_array()
        .expect("a list of pairs")
        .iter()
        .map(|head| {
            (
                head["ref"]
                    .as_str()
                    .expect("ref")
                    .strip_prefix("refs/heads/")
                    .expect("a branch")
                    .to_owned(),
                head["commit"].as_str().expect("commit").to_owned(),
            )
        })
        .collect()
}

/// A name from raw bytes, which need not be UTF-8.
fn os(bytes: &[u8]) -> &std::ffi::OsStr {
    std::ffi::OsStr::from_bytes(bytes)
}

fn raw_git(tree: &Path, args: &[&std::ffi::OsStr]) {
    let out = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
        .arg(tree)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn worktree_json(s: &Scratch, input: &serde_json::Value) -> serde_json::Value {
    serde_json::to_value(worktree_read(&s.system, input).expect("read")).expect("json")
}

#[test]
fn lossy_names_reads_non_utf8_paths_and_branches_as_main_work_read() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    // A modified name, an untracked one and the checked-out branch, none of them UTF-8, and a stash entry.
    std::fs::write(tree.join(os(b"mod-\xfe")), "x").expect("name");
    raw_git(&tree, &[os(b"add"), os(b"--"), os(b"mod-\xfe")]);
    raw_git(
        &tree,
        &[os(b"commit"), os(b"--quiet"), os(b"-m"), os(b"raw")],
    );
    std::fs::write(tree.join("a.txt"), "stashed\n").expect("change");
    git(&tree, &["stash", "--quiet"]);
    std::fs::write(tree.join(os(b"mod-\xfe")), "changed").expect("change");
    std::fs::write(tree.join(os(b"raw-\xff\xc3")), "x").expect("name");
    std::fs::write(tree.join("plain.txt"), "x").expect("name");
    raw_git(
        &tree,
        &[os(b"checkout"), os(b"--quiet"), os(b"-b"), os(b"task-\xff")],
    );
    raw_git(
        &tree,
        &[os(b"branch"), os(b"side-\xe2\x82"), os(first.as_bytes())],
    );
    for input in [
        json!({"worktree": tree}),
        json!({"worktree": tree, "lossy_names": false}),
    ] {
        assert_eq!(
            code(worktree_read(&s.system, &input)),
            "git.read_failed",
            "{input}"
        );
    }
    let read = worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}));
    assert_eq!(read["branch"], "task-\u{fffd}", "{read}");
    assert_eq!(
        read["untracked"]["paths"],
        json!(["plain.txt", "raw-\u{fffd}\u{fffd}"])
    );
    assert_eq!(read["modified"]["paths"], json!(["mod-\u{fffd}"]));
    assert_eq!(read["head"], git(&tree, &["rev-parse", "HEAD"]));
    assert_eq!(read_facts(&read), main_facts(&main_work(&tree, &json!({}))));
    assert_eq!(short_heads(&read["heads"]), main_heads(&tree));
    // The same with `renames`, which decodes a rename's source as its path.
    raw_git(&tree, &[os(b"mv"), os(b"mod-\xfe"), os(b"moved-\xfd")]);
    let renamed = worktree_json(
        &s,
        &json!({"worktree": tree, "lossy_names": true, "renames": true}),
    );
    assert_eq!(
        renamed["renamed_from"],
        json!({"moved-\u{fffd}": "mod-\u{fffd}"}),
        "{renamed}"
    );
}

#[test]
fn lossy_names_keeps_two_branches_that_decode_alike_as_two_pairs_as_main_does() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    raw_git(
        &tree,
        &[
            os(b"update-ref"),
            os(b"refs/heads/x-\xff"),
            os(first.as_bytes()),
        ],
    );
    raw_git(
        &tree,
        &[
            os(b"update-ref"),
            os(b"refs/heads/x-\xfe"),
            os(second.as_bytes()),
        ],
    );
    let read = worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}));
    // Both raw names read as `x-` U+FFFD, and both stay, each with its own commit, in Git's order of the raw names.
    assert_eq!(
        read["heads"],
        json!([
            {"ref": "refs/heads/main", "commit": second},
            {"ref": "refs/heads/x-\u{fffd}", "commit": second},
            {"ref": "refs/heads/x-\u{fffd}", "commit": first},
        ])
    );
    assert_eq!(short_heads(&read["heads"]), main_heads(&tree));
    // Main counts both as branches with lost commits and names each, as the pairs let a caller do.
    let main = main_work(&tree, &json!({}));
    assert_eq!(main["commits"]["branch_count"], 3, "{main}");
    let mut names: Vec<String> = short_heads(&read["heads"])
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    names.sort();
    assert_eq!(
        main["commits"]["branches"]
            .as_array()
            .expect("branches")
            .iter()
            .map(|branch| branch["name"].clone())
            .collect::<Vec<_>>(),
        names
    );
    assert_eq!(read_facts(&read), main_facts(&main));
    // Without the option the two names would collapse, so the read refuses instead.
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.read_failed"
    );
}

fn blob_of(s: &Scratch, value: &serde_json::Value) -> serde_json::Value {
    use sha2::Digest as _;
    let bytes = serde_json::to_vec(value).expect("blob");
    let sha256 = sha2::Sha256::digest(&bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
            hex
        });
    std::fs::write(s.at("blobs").join(&sha256), bytes).expect("blob");
    json!({"blob": {"sha256": sha256}})
}

#[test]
fn guarded_push_refuses_a_non_fast_forward_before_transport() {
    use sha2::Digest as _;

    let s = scratch();
    let (tree, first, second) = work(&s);
    let credential = b"https://fixture:synthetic@push.example.invalid\n";
    let sha256 = format!("{:x}", sha2::Sha256::digest(credential));
    std::fs::write(s.at("blobs").join(&sha256), credential).expect("fixture credential");
    let mut input = json!({
        "repository":tree, "url":"https://push.example.invalid/fixture.git", "ref":"refs/heads/task-1",
        "head":first, "expected_remote":second, "credential":{"blob":{"sha256":sha256}}, "budget_ms":2000,
        "start":first, "objects_sha256":"0".repeat(64),
    });
    assert_eq!(
        code(crate::ref_push(&s.system, &input)),
        "git.push_not_fast_forward"
    );
    input["head"] = json!(second);
    input["expected_remote"] = json!(first);
    assert_eq!(
        code(crate::ref_push(&s.system, &input)),
        "git.push_object_set_mismatch"
    );
    input["ref"] = json!("refs/tags/task-1");
    assert_eq!(code(crate::ref_push(&s.system, &input)), "git.input_invalid");
}

#[test]
fn guarded_push_does_not_send_when_the_remote_base_changed() {
    use sha2::Digest as _;

    let mut s = scratch();
    let (tree, first, second) = work(&s);
    let credential = b"https://fixture:synthetic@push.example.invalid\n";
    let sha256 = format!("{:x}", sha2::Sha256::digest(credential));
    std::fs::write(s.at("blobs").join(&sha256), credential).expect("fixture credential");
    let range = format!("{first}..{second}");
    let objects = git(&tree, &["rev-list", "--objects", "--no-object-names", &range]);
    let ids = objects.lines().collect::<std::collections::BTreeSet<_>>();
    let mut digest = sha2::Sha256::new();
    for id in ids {
        digest.update(id);
        digest.update(b"\n");
    }
    s.system.script = Some(Script {
        rules: vec![("ls-remote --refs -- https://push.example.invalid/fixture.git refs/heads/main".into(),
            Some(0), format!("{second}\trefs/heads/main\n"), String::new())],
        real: Some(vec![]),
        ..Script::default()
    });
    let input = json!({
        "repository":tree, "url":"https://push.example.invalid/fixture.git", "ref":"refs/heads/task-1",
        "head":second, "expected_remote":first, "credential":{"blob":{"sha256":sha256}}, "budget_ms":2000,
        "start":first, "objects_sha256":format!("{:x}", digest.finalize()),
        "stable_base":{"ref":"refs/heads/main","commit":first},
    });
    assert_eq!(code(crate::ref_push(&s.system, &input)), "git.push_base_changed");
    assert!(calls(&s.system).iter().all(|argv| !argv.iter().any(|arg| arg == "push")));
}

#[test]
fn untracked_except_counts_three_thousand_untracked_minus_the_baseline_as_main_work_read() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::create_dir(tree.join("many")).expect("folder");
    let names: Vec<String> = (0..3000)
        .map(|index| format!("many/file-{index:04}-{}.txt", "u".repeat(20)))
        .collect();
    for name in &names {
        std::fs::write(tree.join(name), "x").expect("untracked");
    }
    // Orbit's own files at the root, which main leaves out by name and the caller adds to the set.
    std::fs::write(tree.join(".env"), "x").expect("env");
    std::fs::write(tree.join(".env.testing"), "x").expect("env");
    std::fs::write(tree.join(os(b"raw-\xff")), "x").expect("name");
    let left = [names[17].clone(), names[2400].clone()];
    let baseline: Vec<String> = names
        .iter()
        .filter(|name| !left.contains(name))
        .cloned()
        .collect();
    let plain = worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}));
    assert_eq!(plain["untracked"]["count"], 3003);
    assert_eq!(
        plain["untracked"]["truncated"], true,
        "48 KiB holds no 3,000 names"
    );
    let mut except = baseline.clone();
    except.extend([".env".to_owned(), ".env.testing".to_owned()]);
    // A baseline name decoded as main decodes it, so the raw name's U+FFFD form leaves it out too.
    except.push("raw-\u{fffd}".to_owned());
    let read = worktree_json(
        &s,
        &json!({"worktree": tree, "lossy_names": true, "untracked_except": blob_of(&s, &json!(except))}),
    );
    assert_eq!(
        read["untracked"],
        json!({"count": 2, "paths": left, "truncated": false})
    );
    let mut main_baseline = baseline;
    main_baseline.push("raw-\u{fffd}".to_owned());
    let main = main_work(&tree, &json!({"untracked": main_baseline}));
    assert_eq!(
        main["untracked"],
        json!({"count": 2, "names": left}),
        "{main}"
    );
    assert_eq!(read_facts(&read), main_facts(&main));
    // An inline set works the same, and one too large refuses.
    let inline = worktree_json(
        &s,
        &json!({"worktree": tree, "lossy_names": true,
        "untracked_except": [".env", ".env.testing", "raw-\u{fffd}"]}),
    );
    assert_eq!(inline["untracked"]["count"], 3000);
    let too_many: Vec<String> = (0..10_001).map(|index| index.to_string()).collect();
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "untracked_except": too_many})
        )),
        "git.input_invalid"
    );
}

#[test]
fn heads_bound_answers_seven_hundred_branches_and_many_stashes_as_main_work_read() {
    use std::fmt::Write as _;
    let s = scratch();
    let (tree, first, second) = work(&s);
    let refs = (0..700).fold(String::new(), |mut refs, index| {
        let _ = writeln!(
            refs,
            "create refs/heads/branch-{index:04}-{} {first}",
            "b".repeat(40)
        );
        refs
    });
    let mut child = Command::new(GIT)
        .arg("-C")
        .arg(&tree)
        .args(["update-ref", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("update-ref");
    std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), refs.as_bytes()).expect("refs");
    assert!(child.wait().expect("wait").success(), "700 branches");
    for index in 0..40 {
        std::fs::write(tree.join("a.txt"), format!("stash {index}\n")).expect("change");
        git(&tree, &["stash", "--quiet"]);
    }
    let stash_commits: Vec<String> = git(
        &tree,
        &["log", "--walk-reflogs", "--format=%H", "refs/stash"],
    )
    .lines()
    .map(str::to_owned)
    .collect();
    assert_eq!(stash_commits.len(), 40);
    assert_eq!(
        code(worktree_read(&s.system, &json!({"worktree": tree}))),
        "git.read_failed",
        "the plain read passes its bound"
    );
    // The baseline holds the three newest stash entries and ten older ones, which `stashes_except` subtracts before the
    // bound; one stash left is named.
    let baseline: Vec<String> = stash_commits
        .iter()
        .take(3)
        .chain(stash_commits.iter().skip(20).take(10))
        .cloned()
        .collect();
    let read = worktree_json(
        &s,
        &json!({"worktree": tree, "stashes_except": baseline,
            "heads_bound": {"first": 8, "heads": ["refs/heads/main", "refs/heads/absent"], "stashes": [stash_commits[5]]}}),
    );
    assert!(read::embedded(&read) < read::ANSWER_BYTES, "bounded");
    assert_eq!(read["heads"]["count"], 701);
    assert_eq!(
        read["heads"]["named"],
        json!([{"ref": "refs/heads/main", "commit": second}])
    );
    assert_eq!(read["heads"]["first"].as_array().expect("first").len(), 8);
    assert_eq!(
        read["heads"]["first"][0]["ref"],
        format!("refs/heads/branch-0000-{}", "b".repeat(40))
    );
    assert_eq!(read["head"], json!(second));
    assert_eq!(read["stashes"]["count"], 27);
    assert_eq!(
        read["stashes"]["named"][0]["commit"],
        json!(stash_commits[5])
    );
    assert_eq!(
        read["stashes"]["first"][0]["commit"],
        json!(stash_commits[3])
    );
    let main = main_work(
        &tree,
        &json!({"heads": [first, second], "stashes": baseline}),
    );
    assert_eq!(main["stashes"]["count"], 27, "{main}");
    assert_eq!(read_facts(&read), main_facts(&main));
    assert_eq!(main_heads(&tree).len(), 701);
    // Past its caps the bound refuses.
    for bound in [
        json!({"first": 101}),
        json!({"first": 1, "heads": ["refs/tags/v1"]}),
        json!({"first": 1, "heads": vec!["refs/heads/main"; 17]}),
        json!({"first": 1, "stashes": ["not-a-commit"]}),
        json!({"first": 1, "other": true}),
        json!(null),
    ] {
        assert_eq!(
            code(worktree_read(
                &s.system,
                &json!({"worktree": tree, "heads_bound": bound})
            )),
            "git.input_invalid",
            "{bound}"
        );
    }
}

#[test]
fn the_new_options_refuse_counts_only_and_null_and_change_nothing_when_off() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::write(tree.join("a.txt"), "three\n").expect("change");
    std::fs::write(tree.join("u.txt"), "x").expect("untracked");
    git(&tree, &["stash", "--quiet", "--include-untracked"]);
    std::fs::write(tree.join("v.txt"), "x").expect("untracked");
    let plain =
        serde_json::to_string(&worktree_read(&s.system, &json!({"worktree": tree})).expect("read"))
            .expect("json");
    for off in [
        json!({"worktree": tree, "lossy_names": false}),
        json!({"worktree": tree, "untracked_except": []}),
        json!({"worktree": tree, "untracked_except": ["absent.txt"]}),
    ] {
        let read = worktree_read(&s.system, &off).expect("read");
        assert_eq!(serde_json::to_string(&read).expect("json"), plain, "{off}");
    }
    // The texts come from one struct serialization, whose order `preserve_order` does not change; the shape is a value.
    let value: serde_json::Value = serde_json::from_str(&plain).expect("json");
    assert!(value["heads"]["refs/heads/main"].is_string(), "{plain}");
    assert!(value["stashes"].is_array(), "{plain}");
    for input in [
        json!({"worktree": tree, "counts_only": true, "lossy_names": true}),
        json!({"worktree": tree, "counts_only": true, "untracked_except": []}),
        json!({"worktree": tree, "counts_only": true, "heads_bound": {"first": 1}}),
        json!({"worktree": tree, "lossy_names": null}),
        json!({"worktree": tree, "untracked_except": null}),
        json!({"worktree": tree, "untracked_except": [1]}),
    ] {
        assert_eq!(
            code(worktree_read(&s.system, &input)),
            "git.input_invalid",
            "{input}"
        );
    }
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "untracked_except": {"blob": {"sha256": "a".repeat(64)}}})
        )),
        "git.read_failed",
        "a blob the executor does not hold"
    );
}

#[test]
fn with_at_the_new_options_read_the_configuration_first_and_take_only_the_fixed_settings() {
    let oid = "1111111111111111111111111111111111111111";
    let other = "2222222222222222222222222222222222222222";
    let status = format!(
        "# branch.oid {oid}\0# branch.head task-1\0\
         1 .M N... 100644 100644 100644 {oid} {oid} kept.txt\0? base.txt\0? new.txt\0"
    );
    let heads = format!("{oid} \0refs/heads/task-1\0\n{other} \0refs/heads/zz\0\n");
    let stashes =
        format!("{oid} stash@{{0}}: On task-1: one\0{other} stash@{{1}}: On task-1: two\0");
    let system = recording(&[
        ("incus query", Some(0), RUNNING, ""),
        ("-printf %y%Y", Some(0), "dd", ""),
        ("--show-toplevel", Some(0), "/srv/workspace\n", ""),
        ("--absolute-git-dir", Some(0), "/srv/workspace/.git\n", ""),
        ("-name sharedindex.*", Some(0), "", ""),
        (
            "symbolic-ref --quiet --no-recurse HEAD",
            Some(0),
            "refs/heads/task-1\n",
            "",
        ),
        ("symbolic-ref --quiet -- refs/heads/task-1", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/heads/task-1",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        ("status --porcelain=v2", Some(0), status.as_str(), ""),
        ("for-each-ref", Some(0), heads.as_str(), ""),
        ("symbolic-ref --quiet -- refs/stash", Some(1), "", ""),
        (
            "show-ref --verify --hash -- refs/stash",
            Some(0),
            &format!("{oid}\n"),
            "",
        ),
        ("--walk-reflogs", Some(0), stashes.as_str(), ""),
    ]);
    let input = json!({"worktree": "/srv/workspace", "at": at(), "budget_ms": 2000, "lossy_names": true,
        "untracked_except": ["base.txt"], "heads_bound": {"first": 1, "heads": ["refs/heads/task-1"], "stashes": [other]}});
    let read = serde_json::to_value(worktree_read(&system, &input).expect("read")).expect("json");
    assert_eq!(read["branch"], "task-1");
    assert_eq!(
        read["untracked"],
        json!({"count": 1, "paths": ["new.txt"], "truncated": false})
    );
    assert_eq!(
        read["heads"],
        json!({"count": 2, "first": [{"ref": "refs/heads/task-1", "commit": oid}],
            "named": [{"ref": "refs/heads/task-1", "commit": oid}]})
    );
    assert_eq!(read["stashes"]["count"], 2);
    assert_eq!(read["stashes"]["named"][0]["commit"], other);
    let calls = calls(&system);
    let gits: Vec<&Vec<String>> = calls
        .iter()
        .filter(|argv| argv.iter().any(|part| part == "/usr/bin/git"))
        .collect();
    assert!(
        gits[0].ends_with(&["--show-scope".to_owned(), "--includes".to_owned()]),
        "the configuration is read first: {gits:?}"
    );
    for argv in &gits {
        assert_eq!(
            argv[..4],
            ["/usr/bin/incus", "--project", "orbit-instances", "exec"]
        );
    }
    for call in ["status", "for-each-ref"] {
        let argv = gits
            .iter()
            .find(|argv| argv.iter().any(|part| part == call))
            .expect("the call ran");
        assert_eq!(
            settings_of(argv),
            trusted(&[]),
            "{call}: only the fixed settings"
        );
    }
}

/// Adds `count` stash entries, each with its own change of `a.txt`, named by `prefix`; answers the stash commits newest
/// first.
fn stash_many(tree: &Path, prefix: &str, count: usize) -> Vec<String> {
    for index in 0..count {
        std::fs::write(tree.join("a.txt"), format!("{prefix} {index}\n")).expect("change");
        git(
            tree,
            &[
                "stash",
                "push",
                "--quiet",
                "-m",
                &format!("{prefix} {index}"),
            ],
        );
    }
    git(
        tree,
        &["log", "--walk-reflogs", "--format=%H", "refs/stash"],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

#[test]
fn with_the_options_the_first_untracked_paths_keep_their_room_beside_a_thousand_modified() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let modified: Vec<String> = (0..1000)
        .map(|index| format!("tracked/file-{index:04}-{}.txt", "m".repeat(40)))
        .collect();
    std::fs::create_dir(tree.join("tracked")).expect("folder");
    for name in &modified {
        std::fs::write(tree.join(name), "one\n").expect("tracked");
    }
    git(&tree, &["add", "tracked"]);
    git(&tree, &["commit", "--quiet", "-m", "many"]);
    for name in &modified {
        std::fs::write(tree.join(name), "two\n").expect("change");
    }
    for name in ["base-1.txt", "base-2.txt", "zz-left-1.txt", "zz-left-2.txt"] {
        std::fs::write(tree.join(name), "x").expect("untracked");
    }
    let input = json!({"worktree": tree, "untracked_except": ["base-1.txt", "base-2.txt"]});
    let read = worktree_json(&s, &input);
    assert_eq!(read["modified"]["count"], 1000);
    assert_eq!(
        read["modified"]["truncated"], true,
        "1,000 names pass 48 KiB"
    );
    assert_eq!(
        read["untracked"],
        json!({"count": 2, "paths": ["zz-left-1.txt", "zz-left-2.txt"], "truncated": false})
    );
    assert!(read::embedded(&read) <= read::ANSWER_BYTES);
    let main = main_work(&tree, &json!({"untracked": ["base-1.txt", "base-2.txt"]}));
    assert_eq!(read_facts(&read), main_facts(&main));
    // Without an option the plain read is as before: modified paths take the bound first.
    let plain = worktree_json(&s, &json!({"worktree": tree}));
    assert_eq!(
        plain["untracked"]["truncated"], true,
        "{}",
        plain["untracked"]
    );
    assert!(
        !plain["untracked"]["paths"]
            .as_array()
            .expect("paths")
            .contains(&json!("zz-left-1.txt")),
        "{}",
        plain["untracked"]
    );
}

#[test]
fn stashes_except_subtracts_the_baseline_before_the_bound_as_main_work_read() {
    // 105 entries with the newest 100 in the baseline, then 250 inherited ones with 5 new on top.
    for (old, new, first) in [(5, 100, true), (250, 5, false)] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        stash_many(&tree, "older", old);
        let commits = stash_many(&tree, "newer", new);
        let baseline: Vec<String> = if first {
            commits[..100].to_vec()
        } else {
            commits[5..].to_vec()
        };
        let main = main_work(&tree, &json!({"stashes": baseline}));
        assert_eq!(main["stashes"]["count"], 5, "{main}");
        let except = blob_of(&s, &json!(baseline));
        for input in [
            json!({"worktree": tree, "stashes_except": except, "heads_bound": {"first": 5}}),
            json!({"worktree": tree, "stashes_except": except}),
        ] {
            let read = worktree_json(&s, &input);
            assert_eq!(read_facts(&read), main_facts(&main), "{input}");
            // No excluded entry, and so no excluded label, is answered.
            let text = read["stashes"].to_string();
            assert!(
                baseline
                    .iter()
                    .all(|commit| !text.contains(commit.as_str())),
                "{text}"
            );
        }
    }
    let s = scratch();
    let (tree, _, _) = work(&s);
    for except in [
        json!(["not-a-commit"]),
        json!(null),
        json!(vec!["1".repeat(40); 10_001]),
    ] {
        assert_eq!(
            code(worktree_read(
                &s.system,
                &json!({"worktree": tree, "stashes_except": except})
            )),
            "git.input_invalid"
        );
    }
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "counts_only": true, "stashes_except": []})
        )),
        "git.input_invalid"
    );
}

#[test]
fn with_the_options_modified_paths_take_main_order_with_a_non_utf8_conflict() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    for name in ["a1", "a2", "d1", "d2", "e1"] {
        std::fs::write(tree.join(name), "one\n").expect("file");
    }
    std::fs::write(tree.join(os(b"c-\xff")), "base\n").expect("file");
    raw_git(&tree, &[os(b"add"), os(b"--all")]);
    raw_git(
        &tree,
        &[os(b"commit"), os(b"--quiet"), os(b"-m"), os(b"base")],
    );
    git(&tree, &["checkout", "--quiet", "-b", "side"]);
    std::fs::write(tree.join(os(b"c-\xff")), "side\n").expect("file");
    git(&tree, &["commit", "--quiet", "-am", "side"]);
    git(&tree, &["checkout", "--quiet", "main"]);
    std::fs::write(tree.join(os(b"c-\xff")), "main\n").expect("file");
    git(&tree, &["commit", "--quiet", "-am", "main"]);
    let merged = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-C"])
        .arg(&tree)
        .args(["merge", "--quiet", "side"])
        .output()
        .expect("merge");
    assert!(!merged.status.success(), "the merge conflicts");
    for name in ["a1", "a2", "d1", "d2", "e1"] {
        std::fs::write(tree.join(name), "two\n").expect("change");
    }
    let read = worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}));
    assert_eq!(read["unmerged"], 1);
    // Porcelain v1 sorts the conflict among the other paths by its raw bytes; porcelain v2 lists it last.
    assert_eq!(
        read["modified"]["paths"],
        json!(["a1", "a2", "c-\u{fffd}", "d1", "d2", "e1"])
    );
    assert_eq!(read_facts(&read), main_facts(&main_work(&tree, &json!({}))));
}

#[test]
fn every_branch_the_read_lists_round_trips_through_the_heads_bound_selector() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    let nested = format!("{}/{}", "n".repeat(120), "m".repeat(130));
    assert_eq!(nested.len(), 251);
    for name in [
        b"refs/heads/x-\xff\xfe".to_vec(),
        format!("refs/heads/{nested}").into_bytes(),
        b"refs/heads/project.LOCK".to_vec(),
    ] {
        raw_git(&tree, &[os(b"update-ref"), os(&name), os(first.as_bytes())]);
    }
    let listed =
        worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}))["heads"].clone();
    let refs: Vec<serde_json::Value> = listed
        .as_array()
        .expect("pairs")
        .iter()
        .map(|head| head["ref"].clone())
        .collect();
    assert!(
        refs.contains(&json!("refs/heads/x-\u{fffd}\u{fffd}")),
        "{listed}"
    );
    assert!(
        refs.contains(&json!(format!("refs/heads/{nested}"))),
        "{listed}"
    );
    assert!(refs.contains(&json!("refs/heads/project.LOCK")), "{listed}");
    let read = worktree_json(
        &s,
        &json!({"worktree": tree, "lossy_names": true, "heads_bound": {"first": 0, "heads": refs}}),
    );
    assert_eq!(
        read["heads"]["named"], listed,
        "each listed name selects itself"
    );
    for heads in [
        json!(["refs/heads/"]),
        json!(["refs/tags/v1"]),
        json!(["main"]),
    ] {
        assert_eq!(
            code(worktree_read(
                &s.system,
                &json!({"worktree": tree, "heads_bound": {"first": 0, "heads": heads}})
            )),
            "git.input_invalid"
        );
    }
}

#[test]
fn lossy_names_refuses_a_non_utf8_symbolic_head_branch_existing_or_dangling() {
    for target in ["refs/heads/main", "refs/heads/missing"] {
        let s = scratch();
        let (tree, _, _) = work(&s);
        raw_git(
            &tree,
            &[
                os(b"symbolic-ref"),
                os(b"refs/heads/alias-\xff"),
                os(target.as_bytes()),
            ],
        );
        raw_git(
            &tree,
            &[
                os(b"symbolic-ref"),
                os(b"HEAD"),
                os(b"refs/heads/alias-\xff"),
            ],
        );
        assert_eq!(
            code(worktree_read(
                &s.system,
                &json!({"worktree": tree, "lossy_names": true})
            )),
            "git.ref_symbolic",
            "{target}"
        );
    }
    // An unborn branch that is not UTF-8 is no symbolic ref, and reads.
    let s = scratch();
    let (tree, _, _) = work(&s);
    raw_git(
        &tree,
        &[
            os(b"symbolic-ref"),
            os(b"HEAD"),
            os(b"refs/heads/unborn-\xff"),
        ],
    );
    let read = worktree_json(&s, &json!({"worktree": tree, "lossy_names": true}));
    assert_eq!(read["branch"], "unborn-\u{fffd}");
    assert_eq!(read["head"], json!(null));
}

#[test]
fn without_the_options_branches_are_read_before_stashes_as_before() {
    let s = scratch();
    let (tree, first, _) = work(&s);
    raw_git(
        &tree,
        &[
            os(b"update-ref"),
            os(b"refs/heads/raw-\xff"),
            os(first.as_bytes()),
        ],
    );
    raw_git(
        &tree,
        &[
            os(b"symbolic-ref"),
            os(b"refs/stash"),
            os(b"refs/heads/raw-\xff"),
        ],
    );
    // The branch name fails first, as the read without options always answered; the symbolic stash is never reached.
    let failure = worktree_read(&s.system, &json!({"worktree": tree})).expect_err("refused");
    assert_eq!(
        (failure.code, failure.detail.as_str()),
        ("git.read_failed", "a branch name is not UTF-8")
    );
    // With `lossy_names` the branch reads, and the symbolic stash refuses.
    assert_eq!(
        code(worktree_read(
            &s.system,
            &json!({"worktree": tree, "lossy_names": true})
        )),
        "git.ref_symbolic"
    );
}

/// A bare repository made by `fast-import`: a chain of `length` empty commits on `main`, and `sides` branches `side-<i>`
/// of one commit each, branched from the chain in turn. Answers the chain, oldest first, and the side commits.
fn graph(
    s: &Scratch,
    name: &str,
    length: usize,
    sides: usize,
) -> (PathBuf, Vec<String>, Vec<String>) {
    use std::fmt::Write as _;
    let repository = s.at(name);
    std::fs::create_dir(&repository).expect("repository");
    git(&repository, &["init", "--quiet", "--bare"]);
    let mut stream = String::new();
    for mark in 1..=length {
        let _ = write!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter T <t@t> {mark} +0000\ndata 0\n"
        );
        if mark > 1 {
            let _ = writeln!(stream, "from :{}", mark - 1);
        }
        stream.push('\n');
    }
    for side in 0..sides {
        let mark = length + 1 + side;
        let _ = write!(
            stream,
            "commit refs/heads/side-{side}\nmark :{mark}\ncommitter T <t@t> {mark} +0000\ndata 0\nfrom :{}\n\n",
            1 + side % length
        );
    }
    let marks = s.at(&format!("{name}.marks"));
    let mut child = Command::new(GIT)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(&repository)
        .args(["fast-import", "--quiet"])
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("fast-import");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stream.as_bytes())
        .expect("stream");
    assert!(child.wait().expect("fast-import").success());
    let mut ids = vec![String::new(); length + sides];
    for line in std::fs::read_to_string(&marks).expect("marks").lines() {
        let (mark, id) = line.split_once(' ').expect("mark");
        let mark: usize = mark.trim_start_matches(':').parse().expect("mark");
        ids[mark - 1] = id.to_owned();
    }
    let sides = ids.split_off(length);
    (repository, ids, sides)
}

/// Main's own `rev-list` call (`work.rs`, `unreachable`): `rev-list --ignore-missing <tips> --not --remotes <negatives>`.
fn main_unreachable(
    repository: &Path,
    tips: &[String],
    negatives: &[String],
) -> std::collections::BTreeSet<String> {
    let mut args = vec!["rev-list", "--ignore-missing"];
    args.extend(tips.iter().map(String::as_str));
    args.extend(["--not", "--remotes"]);
    args.extend(negatives.iter().map(String::as_str));
    git(repository, &args).lines().map(str::to_owned).collect()
}

/// Main's `held` step (`work.rs`): `rev-list --no-walk --ignore-missing <commits>`, then
/// `rev-list --ignore-missing <found> --not <heads>`, and the found commits the second call does not name.
fn main_held(
    repository: &Path,
    commits: &[String],
    heads: &[String],
) -> std::collections::BTreeSet<String> {
    let mut args = vec!["rev-list", "--no-walk", "--ignore-missing"];
    args.extend(commits.iter().map(String::as_str));
    let found: std::collections::BTreeSet<String> =
        git(repository, &args).lines().map(str::to_owned).collect();
    if found.is_empty() || heads.is_empty() {
        return std::collections::BTreeSet::new();
    }
    let mut args = vec!["rev-list", "--ignore-missing"];
    args.extend(found.iter().map(String::as_str));
    args.push("--not");
    args.extend(heads.iter().map(String::as_str));
    let beyond: std::collections::BTreeSet<String> =
        git(repository, &args).lines().map(str::to_owned).collect();
    found.difference(&beyond).cloned().collect()
}

/// The mask `reached` answers for `held` over `commits`, built bit by bit, independently of the primitive's own encoder.
fn expected_mask(
    commits: &[String],
    held: &std::collections::BTreeSet<String>,
) -> serde_json::Value {
    let bits: Vec<bool> = commits.iter().map(|commit| held.contains(commit)).collect();
    let mask: String = bits
        .chunks(4)
        .map(|group| {
            let value = group
                .iter()
                .enumerate()
                .map(|(at, bit)| if *bit { 1 << (3 - at) } else { 0 })
                .sum::<u32>();
            char::from_digit(value, 16).expect("digit")
        })
        .collect();
    json!({"count": bits.iter().filter(|bit| **bit).count(), "mask": mask})
}

#[test]
fn count_set_excludes_every_remote_tracking_ref_through_a_symbolic_origin_head_as_main_does() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "remotes", 40, 6);
    // origin/main at commit 10, origin/HEAD a symbolic ref to it, and upstream/x at side 3, which only it reaches.
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[9]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(
        &repository,
        &["update-ref", "refs/remotes/upstream/x", &sides[3]],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let tips = vec![
        chain[39].clone(),
        sides[3].clone(),
        sides[20 % 6].clone(),
        missing.clone(),
    ];
    let negatives = vec![chain[29].clone(), missing.clone()];
    let lost = main_unreachable(&repository, &tips, &negatives);
    assert_eq!(lost.len(), 10 + 1, "chain 31 to 40 and side 2");
    // The inherited set main subtracts per head, given as a blob.
    let inherited: Vec<String> = vec![chain[35].clone(), chain[36].clone(), sides[2].clone()];
    let per_head = |head: &String| {
        main_unreachable(&repository, std::slice::from_ref(head), &negatives)
            .into_iter()
            .filter(|commit| !inherited.contains(commit))
            .count()
    };
    let minus = blob_of(&s, &json!(inherited));
    let answered = history(&s, &repository, &json!([
        {"count_set": {"tips": tips, "not": negatives, "not_remotes": true, "ignore_missing": true}},
        {"count_set": {"tips": [chain[39]], "not": negatives, "not_remotes": true, "ignore_missing": true, "minus": minus}},
        {"count_set": {"tips": ["refs/heads/side-2", "refs/heads/gone"], "not": negatives, "not_remotes": true, "ignore_missing": true, "minus": minus}},
        {"count_set": {"tips": tips, "not": negatives, "not_remotes": false, "ignore_missing": true}},
        {"count_set": {"tips": [missing], "not_remotes": true, "ignore_missing": true}},
        {"count_set": {"tips": [], "not_remotes": true, "ignore_missing": true}},
    ]))
    .expect("history");
    let mut without_remotes = vec!["rev-list", "--ignore-missing", "--count"];
    without_remotes.extend(tips.iter().map(String::as_str));
    without_remotes.push("--not");
    without_remotes.extend(negatives.iter().map(String::as_str));
    let without_remotes: usize = git(&repository, &without_remotes).parse().expect("count");
    assert_eq!(
        answered,
        json!({"answers": [lost.len(), per_head(&chain[39]), per_head(&sides[2]), without_remotes, 0, 0]})
    );
    assert_eq!(
        without_remotes,
        10 + 2,
        "side 3 counts once the remotes stop excluding it"
    );
    // A missing tip without `ignore_missing` fails the read, as a missing ref does.
    for tips in [json!([missing]), json!(["refs/heads/gone"])] {
        assert_eq!(
            code(history(
                &s,
                &repository,
                &json!([
                    {"count_set": {"tips": tips, "not_remotes": true, "ignore_missing": false}},
                ])
            )),
            "git.read_failed",
            "{tips}"
        );
    }
    // A symbolic ref given as a revision still refuses: only `not_remotes` reads through one.
    assert_eq!(
        code(history(
            &s,
            &repository,
            &json!([
                {"count_set": {"tips": ["refs/remotes/origin/HEAD"], "not_remotes": false, "ignore_missing": true}},
            ])
        )),
        "git.ref_symbolic"
    );
}

#[test]
fn count_set_counts_past_5000_commits_from_over_1000_tips_given_as_blobs() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "large", 6000, 1200);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[499]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let mut tips = sides.clone();
    tips.push(chain[5999].clone());
    let negatives: Vec<String> = sides[..10].to_vec();
    let lost = main_unreachable(&repository, &tips, &negatives);
    assert!(lost.len() > 5000 + 1000, "{}", lost.len());
    let minus: Vec<String> = lost.iter().take(5000).cloned().collect();
    let answered = history(&s, &repository, &json!([
        {"count_set": {"tips": blob_of(&s, &json!(tips)), "not": blob_of(&s, &json!(negatives)), "not_remotes": true, "ignore_missing": true}},
        {"count_set": {"tips": blob_of(&s, &json!(tips)), "not": negatives, "not_remotes": true, "ignore_missing": true, "minus": blob_of(&s, &json!(minus))}},
    ]))
    .expect("history");
    assert_eq!(
        answered,
        json!({"answers": [lost.len(), lost.len() - 5000]})
    );
    // 5,001 entries in any list refuse before anything runs.
    let mut over = tips.clone();
    over.extend(chain[..5001 - tips.len()].iter().cloned());
    for query in [
        json!({"count_set": {"tips": blob_of(&s, &json!(over)), "not_remotes": true, "ignore_missing": true}}),
        json!({"count_set": {"tips": [chain[0]], "not": blob_of(&s, &json!(over)), "not_remotes": true, "ignore_missing": true}}),
        json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "minus": blob_of(&s, &json!(over))}}),
        json!({"reached": {"commits": blob_of(&s, &json!(over)), "from": [chain[0]]}}),
        json!({"reached": {"commits": [chain[0]], "from": blob_of(&s, &json!(over))}}),
        json!({"reached": {"commits": [chain[0]], "from": [chain[0]], "not": blob_of(&s, &json!(over))}}),
    ] {
        assert_eq!(
            code(history(&s, &repository, &json!([query]))),
            "git.input_invalid",
            "{query}"
        );
    }
}

#[test]
fn reached_answers_main_held_step_as_a_mask_at_1_8_4999_and_5000_commits() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "held", 5200, 40);
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    // The default's heads: chain 3000 and sides 0 to 9; `not` excludes what chain 1000 reaches.
    let heads: Vec<String> = std::iter::once(chain[2999].clone())
        .chain(sides[..10].iter().cloned())
        .collect();
    // Every list mixes held commits on both sides of the heads, side commits and a missing id.
    let pool: Vec<String> = chain
        .iter()
        .rev()
        .cloned()
        .chain(sides.iter().cloned())
        .collect();
    for size in [1_usize, 8, 4999, 5000] {
        let mut commits: Vec<String> = pool.iter().skip(100).take(size).cloned().collect();
        if size >= 8 {
            commits[1] = missing.clone();
            commits[3] = chain[4000].clone();
            commits[5] = sides[4].clone();
            commits[6] = sides[30].clone();
            commits[7] = commits[0].clone();
        }
        let held = main_held(&repository, &commits, &heads);
        // Chain 3000 down to the list's last commit, and side 4.
        assert!(size < 4999 || held.len() == size - 2099, "{}", held.len());
        let input = if size > 8 {
            blob_of(&s, &json!(commits))
        } else {
            json!(commits)
        };
        let answered = history(
            &s,
            &repository,
            &json!([
                {"reached": {"commits": input, "from": heads}},
                {"reached": {"commits": input, "from": heads, "not": [chain[999]]}},
            ]),
        )
        .expect("history");
        let below: std::collections::BTreeSet<String> =
            git(&repository, &["rev-list", &chain[999]])
                .lines()
                .map(str::to_owned)
                .collect();
        let outside: std::collections::BTreeSet<String> =
            held.difference(&below).cloned().collect();
        assert_eq!(
            answered,
            json!({"answers": [expected_mask(&commits, &held), expected_mask(&commits, &outside)]}),
            "{size}"
        );
        assert_eq!(
            answered["answers"][0]["mask"].as_str().map(str::len),
            Some(size.div_ceil(4))
        );
        if size == 8 {
            // Commits 0, 2 and 4 are chain 5100, 5098 and 5096, past every head; 1 is missing, 3 is chain 4001, also past them, 5
            // is side 4 under a head, 6 is side 30 under none, and 7 repeats 0.
            assert_eq!(answered["answers"][0], json!({"count": 1, "mask": "04"}));
        }
    }
    assert_eq!(
        history(
            &s,
            &repository,
            &json!([{"reached": {"commits": [chain[0]], "from": [chain[0]]}}])
        ),
        Ok(json!({"answers": [{"count": 1, "mask": "8"}]}))
    );
    assert_eq!(
        history(
            &s,
            &repository,
            &json!([
                {"reached": {"commits": [], "from": [chain[0]]}},
                {"reached": {"commits": [chain[0]], "from": []}},
                {"reached": {"commits": [chain[0]], "from": ["refs/heads/gone", missing]}},
            ])
        ),
        Ok(
            json!({"answers": [{"count": 0, "mask": ""}, {"count": 0, "mask": "0"}, {"count": 0, "mask": "0"}]})
        )
    );
}

#[test]
fn set_queries_refuse_short_ids_unknown_fields_and_nulls() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "refusals", 3, 0);
    let short = &chain[0][..39];
    for query in [
        json!({"count_set": {"tips": [short], "not_remotes": true, "ignore_missing": true}}),
        json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "minus": [short]}}),
        json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "minus": ["refs/heads/main"]}}),
        json!({"count_set": {"tips": [chain[0]], "not_remotes": true}}),
        json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "not": null}}),
        json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "limit": 5}}),
        json!({"reached": {"commits": ["refs/heads/main"], "from": [chain[0]]}}),
        json!({"reached": {"commits": [chain[0]], "from": [short]}}),
        json!({"reached": {"commits": [chain[0]]}}),
        json!({"reached": {"commits": blob_of(&s, &json!(["refs/heads/main"])), "from": [chain[0]]}}),
    ] {
        assert_eq!(
            code(history(&s, &repository, &json!([query]))),
            "git.input_invalid",
            "{query}"
        );
    }
    // A set query tells a missing repository apart, as `ref` does.
    assert_eq!(
        code(history(
            &s,
            &s.at("gone"),
            &json!([
                {"reached": {"commits": [chain[0]], "from": [chain[0]]}},
            ])
        )),
        "git.repository_missing"
    );
}

/// The real `at` comparison: `ORBIT_GIT_AT_PROOF=<project>/<instance>/<user>` names a running Incus instance whose user
/// has `/usr/bin/git`. The test makes a bare repository under `/tmp` there, compares `count_set` and `reached` read with
/// `at` against main's own `rev-list` calls run in the same instance, and removes the repository.
#[test]
#[ignore = "needs a running Incus instance: ORBIT_GIT_AT_PROOF=<project>/<instance>/<user>"]
#[expect(
    clippy::too_many_lines,
    reason = "one guest repository, main's calls in it, and the read with at"
)]
fn set_queries_with_at_answer_as_main_rev_list_calls_inside_an_incus_instance() {
    use std::fmt::Write as _;
    let proof = std::env::var("ORBIT_GIT_AT_PROOF").expect("ORBIT_GIT_AT_PROOF");
    let [project, name, user]: [&str; 3] = proof
        .split('/')
        .collect::<Vec<_>>()
        .try_into()
        .expect("<project>/<instance>/<user>");
    let repository = format!("/tmp/orbit-git-at-proof-{}", std::process::id());
    let guest = |args: &[&str], stdin: Option<&str>| -> String {
        let mut command = Command::new(INCUS);
        command
            .args([
                "--project",
                project,
                "exec",
                name,
                "--",
                RUNUSER,
                "-u",
                user,
                "--",
                ENV,
                "-i",
            ])
            .args(["GIT_CONFIG_GLOBAL=/dev/null", GIT, "-C", &repository])
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            });
        let mut child = command.spawn().expect("incus");
        if let Some(stdin) = stdin {
            std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stdin.as_bytes())
                .expect("stdin");
        }
        let out = child.wait_with_output().expect("incus");
        assert!(out.status.success(), "guest git {:?}", args.first());
        String::from_utf8(out.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    };
    let status = Command::new(INCUS)
        .args([
            "--project",
            project,
            "exec",
            name,
            "--",
            RUNUSER,
            "-u",
            user,
            "--",
        ])
        .args([GIT, "init", "--quiet", "--bare", &repository])
        .status()
        .expect("incus");
    assert!(status.success());
    // 6,000 commits on main and 1,200 one-commit side branches, as `graph` makes them on the Node.
    let (length, sides) = (6000, 1200);
    let mut stream = String::new();
    for mark in 1..=length {
        let _ = write!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter T <t@t> {mark} +0000\ndata 0\n"
        );
        if mark > 1 {
            let _ = writeln!(stream, "from :{}", mark - 1);
        }
        stream.push('\n');
    }
    for side in 0..sides {
        let mark = length + 1 + side;
        let _ = write!(
            stream,
            "commit refs/heads/side-{side}\nmark :{mark}\ncommitter T <t@t> {mark} +0000\ndata 0\nfrom :{}\n\n",
            1 + side % length
        );
    }
    guest(&["fast-import", "--quiet"], Some(&stream));
    let id = |revision: &str| guest(&["rev-parse", revision], None);
    let chain: Vec<String> = guest(&["rev-list", "--reverse", "refs/heads/main"], None)
        .lines()
        .map(str::to_owned)
        .collect();
    let side_ids: Vec<String> = (0..sides)
        .map(|side| id(&format!("refs/heads/side-{side}")))
        .collect();
    guest(
        &["update-ref", "refs/remotes/origin/main", &chain[499]],
        None,
    );
    guest(
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
        None,
    );
    guest(
        &["update-ref", "refs/remotes/upstream/x", &side_ids[700]],
        None,
    );
    let main_unreachable =
        |tips: &[String], negatives: &[String]| -> std::collections::BTreeSet<String> {
            let mut args = vec!["rev-list", "--ignore-missing"];
            args.extend(tips.iter().map(String::as_str));
            args.extend(["--not", "--remotes"]);
            args.extend(negatives.iter().map(String::as_str));
            guest(&args, None).lines().map(str::to_owned).collect()
        };
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
    let mut tips = side_ids.clone();
    tips.extend([chain[5999].clone(), missing.clone()]);
    let negatives: Vec<String> = side_ids[..10]
        .iter()
        .cloned()
        .chain([missing.clone()])
        .collect();
    let lost = main_unreachable(&tips, &negatives);
    assert!(lost.len() > 5000 + 1000, "{}", lost.len());
    let minus: Vec<String> = lost.iter().take(5000).cloned().collect();
    let per_head = main_unreachable(std::slice::from_ref(&chain[5999]), &negatives)
        .into_iter()
        .filter(|commit| !minus.contains(commit))
        .count();
    // Main's held step against the default's heads, chain 3000 and sides 0 to 9, over 5,000 commits.
    let heads: Vec<String> = std::iter::once(chain[2999].clone())
        .chain(side_ids[..10].iter().cloned())
        .collect();
    let mut commits: Vec<String> = chain.iter().rev().skip(100).take(4990).cloned().collect();
    commits.extend(side_ids[..9].iter().cloned());
    commits.push(missing);
    let found: std::collections::BTreeSet<String> = {
        let mut args = vec!["rev-list", "--no-walk", "--ignore-missing"];
        args.extend(commits.iter().map(String::as_str));
        guest(&args, None).lines().map(str::to_owned).collect()
    };
    let beyond: std::collections::BTreeSet<String> = {
        let mut args = vec!["rev-list", "--ignore-missing"];
        args.extend(found.iter().map(String::as_str));
        args.push("--not");
        args.extend(heads.iter().map(String::as_str));
        guest(&args, None).lines().map(str::to_owned).collect()
    };
    let held: std::collections::BTreeSet<String> = found.difference(&beyond).cloned().collect();
    // Main's tips of a work read: the object of every branch, here 1,201.
    let branch_tips: Vec<String> = guest(
        &["for-each-ref", "--format=%(objectname)", "refs/heads"],
        None,
    )
    .lines()
    .map(str::to_owned)
    .collect::<std::collections::BTreeSet<_>>()
    .into_iter()
    .collect();
    let branch_lost = main_unreachable(&branch_tips, &negatives).len();
    let s = scratch();
    let at = json!({"instance": {"project": project, "name": name}, "user": user});
    let answered = history_read(
        &s.system,
        &json!({"repository": repository, "budget_ms": 10_000, "at": at, "queries": [
            {"count_set": {"tips": blob_of(&s, &json!(tips)), "not": blob_of(&s, &json!(negatives)), "not_remotes": true, "ignore_missing": true}},
            {"count_set": {"tips": [chain[5999]], "not": blob_of(&s, &json!(negatives)), "not_remotes": true, "ignore_missing": true, "minus": blob_of(&s, &json!(minus))}},
            {"reached": {"commits": blob_of(&s, &json!(commits)), "from": heads}},
            {"count_set": {"tips": [], "tips_refs": ["heads"], "not": blob_of(&s, &json!(negatives)), "not_remotes": true, "ignore_missing": true}},
        ]}),
    )
    .map(|answer| serde_json::to_value(answer).expect("json"));
    let removed = Command::new(INCUS)
        .args([
            "--project",
            project,
            "exec",
            name,
            "--",
            "rm",
            "-rf",
            &repository,
        ])
        .status()
        .expect("incus");
    assert!(removed.success());
    println!(
        "at {project}/{name} as {user}: lost {}, per head {per_head}, held {} of {}, from {} branches {branch_lost}",
        lost.len(),
        held.len(),
        commits.len(),
        branch_tips.len()
    );
    assert_eq!(
        answered.expect("history"),
        json!({"answers": [lost.len(), per_head, expected_mask(&commits, &held), branch_lost]})
    );
    assert!(held.len() > 2000, "{}", held.len());
}

/// One empty-tree commit on `parent`, written by test-side Git; answers its id.
fn child_commit(repository: &Path, parent: &str, message: &str) -> String {
    let tree = git(repository, &["rev-parse", &format!("{parent}^{{tree}}")]);
    git(
        repository,
        &["commit-tree", &tree, "-p", parent, "-m", message],
    )
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one repository of 700 branches, read by kind and refused through each symbolic ref"
)]
fn count_set_tips_refs_reads_every_branch_and_the_stash_as_main_does_with_700_branches() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "branches", 50, 700);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[19]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    // The baseline: every branch as it was. Then only branch 700 moves on, by three commits.
    let heads = |repository: &Path| -> Vec<String> {
        git(
            repository,
            &["for-each-ref", "--format=%(objectname)", "refs/heads"],
        )
        .lines()
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
    };
    let baseline = heads(&repository);
    assert_eq!(baseline.len(), 701);
    let mut moved = sides[699].clone();
    for step in 0..3 {
        moved = child_commit(&repository, &moved, &format!("moved {step}"));
    }
    git(&repository, &["update-ref", "refs/heads/side-699", &moved]);
    let stash = child_commit(&repository, &chain[9], "stash");
    git(&repository, &["update-ref", "refs/stash", &stash]);
    // Main's tips are the objects of every branch (`for-each-ref refs/heads`), never the stash.
    let tips = heads(&repository);
    let lost = main_unreachable(&repository, &tips, &baseline);
    assert_eq!(lost.len(), 3, "only branch 700 moved");
    let with_stash: Vec<String> = tips.iter().cloned().chain([stash]).collect();
    let stashed = main_unreachable(&repository, &with_stash, &baseline);
    assert_eq!(stashed.len(), 4);
    let not = blob_of(&s, &json!(baseline));
    let answered = history(&s, &repository, &json!([
        {"count_set": {"tips": [], "tips_refs": ["heads"], "not": not, "not_remotes": true, "ignore_missing": true}},
        {"count_set": {"tips": [], "tips_refs": ["heads", "stash"], "not": not, "not_remotes": true, "ignore_missing": true}},
        {"count_set": {"tips": [], "tips_refs": ["stash"], "not": not, "not_remotes": true, "ignore_missing": false}},
        {"count_set": {"tips": [], "tips_refs": ["heads"], "not": not, "not_remotes": true, "ignore_missing": true, "minus": [moved]}},
    ]))
    .expect("history");
    assert_eq!(
        answered,
        json!({"answers": [lost.len(), stashed.len(), 1, 2]})
    );
    // Without a stash, the kind names no tip, whatever ignore_missing says.
    git(&repository, &["update-ref", "-d", "refs/stash"]);
    assert_eq!(
        history(
            &s,
            &repository,
            &json!([
                {"count_set": {"tips": [], "tips_refs": ["stash"], "not_remotes": true, "ignore_missing": false}},
            ])
        ),
        Ok(json!({"answers": [0]}))
    );
    // A symbolic branch or stash refuses, as every ref a primitive reads does; an unknown kind refuses as input.
    git(
        &repository,
        &["symbolic-ref", "refs/stash", "refs/heads/main"],
    );
    assert_eq!(
        code(history(
            &s,
            &repository,
            &json!([
                {"count_set": {"tips": [], "tips_refs": ["stash"], "not_remotes": true, "ignore_missing": true}},
            ])
        )),
        "git.ref_symbolic"
    );
    git(
        &repository,
        &["update-ref", "-d", "--no-deref", "refs/stash"],
    );
    git(
        &repository,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    assert_eq!(
        code(history(
            &s,
            &repository,
            &json!([
                {"count_set": {"tips": [], "tips_refs": ["heads"], "not_remotes": true, "ignore_missing": true}},
            ])
        )),
        "git.ref_symbolic"
    );
    for kinds in [
        json!(["tags"]),
        json!("heads"),
        json!(null),
        json!([{"heads": null}]),
        json!([{"stash": null}]),
        json!([["heads"]]),
        json!([1]),
        json!([null]),
    ] {
        assert_eq!(
            code(history(
                &s,
                &repository,
                &json!([
                    {"count_set": {"tips": [], "tips_refs": kinds, "not_remotes": true, "ignore_missing": true}},
                ])
            )),
            "git.input_invalid",
            "{kinds}"
        );
    }
}

#[test]
fn count_set_checks_every_exclusion_with_no_tip_left_to_count() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "exclusions", 5, 0);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[1]],
    );
    git(
        &repository,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let missing = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let query = |tips: serde_json::Value, not: serde_json::Value, ignore: bool| {
        history(
            &s,
            &repository,
            &json!([
                {"count_set": {"tips": tips, "not": not, "not_remotes": false, "ignore_missing": ignore}},
            ]),
        )
    };
    for tips in [json!([]), json!([missing]), json!(["refs/heads/gone"])] {
        // A symbolic exclusion named outright refuses, whether or not a tip is left; only `--remotes` reads through one.
        assert_eq!(
            code(query(
                tips.clone(),
                json!(["refs/remotes/origin/HEAD"]),
                true
            )),
            "git.ref_symbolic",
            "{tips}"
        );
        assert_eq!(
            query(tips, json!([missing, "refs/heads/gone"]), true),
            Ok(json!({"answers": [0]}))
        );
    }
    // Without ignore_missing a missing exclusion fails as Git fails it, also with no tip.
    for not in [json!([missing]), json!(["refs/heads/gone"])] {
        assert_eq!(
            code(query(json!([]), not.clone(), false)),
            "git.read_failed",
            "{not}"
        );
    }
    assert_eq!(
        code(query(json!([]), json!(["refs/remotes/origin/HEAD"]), false)),
        "git.ref_symbolic"
    );
    assert_eq!(
        query(json!([]), json!([chain[0]]), false),
        Ok(json!({"answers": [0]}))
    );
    assert_eq!(
        query(json!([]), json!([]), false),
        Ok(json!({"answers": [0]}))
    );
}

#[test]
fn set_lists_take_the_same_entries_inline_and_as_a_blob() {
    let s = scratch();
    let (repository, chain, sides) = graph(&s, "forms", 20, 4);
    git(
        &repository,
        &["update-ref", "refs/remotes/origin/main", &chain[4]],
    );
    let both = |content: serde_json::Value| [content.clone(), blob_of(&s, &content)];
    // Revision lists take refs and ids in either form.
    let tips = json!(["refs/heads/side-3", chain[19], "refs/heads/gone"]);
    let not = json!(["refs/heads/side-0", chain[9]]);
    let mut answers = Vec::new();
    for tips in both(tips) {
        for not in both(not.clone()) {
            answers.push(
                history(&s, &repository, &json!([
                    {"count_set": {"tips": tips, "not": not, "not_remotes": true, "ignore_missing": true}},
                ]))
                .expect("count_set"),
            );
        }
    }
    let expected = main_unreachable(
        &repository,
        &[sides[3].clone(), chain[19].clone()],
        &[sides[0].clone(), chain[9].clone()],
    )
    .len();
    assert!(
        answers
            .iter()
            .all(|answer| *answer == json!({"answers": [expected]})),
        "{answers:?}"
    );
    let commits: Vec<String> = chain.iter().chain(&sides).cloned().collect();
    let from = json!(["refs/heads/side-2", chain[14]]);
    let not = json!(["refs/heads/side-0", chain[3]]);
    let mut answers = Vec::new();
    for commits in both(json!(commits)) {
        for from in both(from.clone()) {
            for not in both(not.clone()) {
                answers.push(
                    history(
                        &s,
                        &repository,
                        &json!([
                            {"reached": {"commits": commits, "from": from, "not": not}},
                        ]),
                    )
                    .expect("reached"),
                );
            }
        }
    }
    let held = main_held(
        &repository,
        &commits,
        &[sides[2].clone(), chain[14].clone()],
    );
    let below: std::collections::BTreeSet<String> =
        git(&repository, &["rev-list", &sides[0], &chain[3]])
            .lines()
            .map(str::to_owned)
            .collect();
    let outside: std::collections::BTreeSet<String> = held.difference(&below).cloned().collect();
    let mask = expected_mask(&commits, &outside);
    assert!(
        answers
            .iter()
            .all(|answer| *answer == json!({"answers": [mask]})),
        "{answers:?}"
    );
    // `minus` and `commits` take full ids only, in either form.
    for refs in both(json!(["refs/heads/main"])) {
        for query in [
            json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "minus": refs}}),
            json!({"reached": {"commits": refs, "from": [chain[0]]}}),
        ] {
            assert_eq!(
                code(history(&s, &repository, &json!([query]))),
                "git.input_invalid",
                "{query}"
            );
        }
    }
}

#[test]
fn set_lists_refuse_every_other_blob_shape_whether_or_not_the_blob_is_cached() {
    let s = scratch();
    let (repository, chain, _) = graph(&s, "shapes", 3, 0);
    let content = json!([chain[0]]);
    let digest = blob_of(&s, &content)["blob"]["sha256"]
        .as_str()
        .expect("digest")
        .to_owned();
    let cold = "e".repeat(64);
    let shapes = |d: &str| {
        vec![
            json!([[d]]),
            json!([{"sha256": d}]),
            json!({"blob": [d]}),
            json!({"blob": {"sha256": d, "size": 1}}),
            json!({"blob": {"sha256": d}, "inline": []}),
            json!({"blob": d}),
            json!({"sha256": d}),
            json!({"blob": {"sha256": d.to_uppercase()}}),
            json!({"blob": {"sha256": &d[..63]}}),
            json!([1]),
            json!([chain[1], {"blob": {"sha256": d}}]),
            json!(d),
        ]
    };
    for d in [digest.as_str(), cold.as_str()] {
        for shape in shapes(d) {
            for query in [
                json!({"count_set": {"tips": shape, "not_remotes": true, "ignore_missing": true}}),
                json!({"count_set": {"tips": [chain[0]], "not": shape, "not_remotes": true, "ignore_missing": true}}),
                json!({"count_set": {"tips": [chain[0]], "not_remotes": true, "ignore_missing": true, "minus": shape}}),
                json!({"reached": {"commits": shape, "from": [chain[0]]}}),
                json!({"reached": {"commits": [chain[0]], "from": shape}}),
                json!({"reached": {"commits": [chain[0]], "from": [chain[0]], "not": shape}}),
            ] {
                assert_eq!(
                    code(history(&s, &repository, &json!([query]))),
                    "git.input_invalid",
                    "{query}"
                );
                // The executor fetches no blob for such an order, so an empty store answers the same.
                assert!(
                    history_shape_refused(&json!({"queries": [{"holds": []}, query]})),
                    "{query}"
                );
            }
        }
    }
    let valid = json!({"blob": {"sha256": digest}});
    assert!(!history_shape_refused(&json!({"queries": [
        {"count_set": {"tips": valid, "not": valid, "not_remotes": true, "ignore_missing": true, "minus": valid}},
        {"reached": {"commits": valid, "from": valid, "not": valid}},
        {"common_paths": {"to": chain[0], "base": chain[0], "against": [[digest]], "names": 0}},
    ]})));
    // The one blob shape: the cached blob answers, and an uncached one fails as a blob that is not there.
    assert_eq!(
        history(
            &s,
            &repository,
            &json!([{"reached": {"commits": {"blob": {"sha256": digest}}, "from": [chain[2]]}}])
        ),
        Ok(json!({"answers": [{"count": 1, "mask": "8"}]}))
    );
    assert_eq!(
        code(history(
            &s,
            &repository,
            &json!([{"reached": {"commits": {"blob": {"sha256": cold}}, "from": [chain[2]]}}])
        )),
        "git.read_failed"
    );
}

#[test]
fn count_set_answers_a_count_past_32_bits_in_full_and_count_stays_32_bit() {
    let past = u64::from(u32::MAX) + 1;
    assert_eq!(
        serde_json::to_value(history::Answer::Total(past)).expect("json"),
        json!(4_294_967_296_u64)
    );
    assert_eq!(
        serde_json::to_value(history::Answer::Count(u32::MAX)).expect("json"),
        json!(4_294_967_295_u32)
    );
}

#[test]
fn blob_read_ignores_replace_refs_and_reads_only_the_requested_range() {
    let s = scratch();
    let (tree, first, second) = work(&s);
    git(&tree, &["replace", &first, &second]);
    let input = |revision: &str, file: &str| json!({
        "repository": tree,
        "commit": revision,
        "path": file,
        "offset": 1,
        "max_bytes": 2,
        "budget_ms": 10_000,
    });

    let blob = blob_read(&s.system, &input(&first, "a.txt")).expect("immutable blob");
    let blob = serde_json::to_value(blob).expect("serializable evidence");
    assert_eq!(blob["text"], "ne");
    assert_eq!(blob["size"], 4);
    assert_eq!(blob["sha256"], "2c8b08da5ce60398e1f19af0e5dccc744df274b826abe585eaba68c525434806");
    assert!(blob_read(&s.system, &input("HEAD", "a.txt")).is_err());
    assert!(blob_read(&s.system, &input(&first, "../a.txt")).is_err());
    assert!(blob_read(&s.system, &input(&first, "missing")).is_err());
}

#[test]
fn commit_tree_pages_preserve_non_utf8_and_line_breaks_in_directories() {
    use std::os::unix::ffi::OsStrExt as _;
    let s = scratch();
    let (tree, _, _) = work(&s);
    for bytes in [b"new\nline".as_slice(), b"raw-\xff".as_slice()] {
        let path = tree.join(std::ffi::OsStr::from_bytes(bytes));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("tracked"), "tracked").unwrap();
    }
    git(&tree, &["add", "-A"]);
    git(&tree, &["commit", "--quiet", "-m", "paths"]);
    let head = git(&tree, &["rev-parse", "HEAD"]);
    let input = |skip| json!({"repository": tree, "commit": head, "budget_ms": 5000, "limit": 1, "skip": skip});
    let first = serde_json::to_value(tree_read(&s.system, &input(0)).unwrap()).unwrap();
    let second = serde_json::to_value(tree_read(&s.system, &input(1)).unwrap()).unwrap();
    assert_eq!(first, json!({"directories_hex": ["6e65770a6c696e65"], "next_skip": 1}));
    assert_eq!(second, json!({"directories_hex": ["7261772dff"], "next_skip": null}));
}

#[test]
fn host_checkout_pins_the_account_and_refuses_a_held_worktree_lock() {
    use std::os::fd::AsRawFd as _;

    let s = scratch();
    let (tree, first, before) = work(&s);
    // SAFETY: this reads the current effective uid without changing it.
    let uid = unsafe { libc::geteuid() };
    assert_ne!(uid, 0, "run the checkout identity tests as a non-root account");
    let passwd = Command::new(GETENT).args(["passwd", &uid.to_string()]).output().unwrap();
    assert!(passwd.status.success());
    let passwd = String::from_utf8(passwd.stdout).unwrap();
    let fields = passwd.trim_end_matches('\n').split(':').collect::<Vec<_>>();
    let mut order = json!({
        "worktree": tree, "branch": "deployment", "start": first,
        "account": {"name": fields[0], "uid": uid, "gid": fields[3].parse::<u32>().unwrap(), "home": fields[5]},
        "lock_worktree": true,
    });
    let hold = std::fs::File::open(&tree).unwrap();
    // SAFETY: the live directory descriptor belongs to this test.
    assert_eq!(unsafe { libc::flock(hold.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    assert_eq!(code(checkout(&s.system, &order)), "git.checkout_busy");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), before);
    drop(hold);

    let stored_home = order["account"]["home"].clone();
    order["account"]["home"] = json!("/does-not-match");
    assert_eq!(code(checkout(&s.system, &order)), "git.account_changed");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), before);

    order["account"]["home"] = stored_home;
    let current_branch = git(&tree, &["branch", "--show-current"]);
    order["recreate"] = json!(true);
    order["from_checkout"] = json!({"branch": current_branch, "head": first});
    assert_eq!(code(checkout(&s.system, &order)), "git.checkout_changed");
    order["from_checkout"]["head"] = json!(before);
    std::fs::write(tree.join("a.txt"), "a local change\n").unwrap();
    assert_eq!(code(checkout(&s.system, &order)), "git.checkout_changed");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), before);
    git(&tree, &["restore", "--", "a.txt"]);

    let done = checkout(&s.system, &order).unwrap();
    assert_eq!(done.head.as_deref(), Some(first.as_str()));
    assert_eq!(checkout(&s.system, &order).unwrap().changes, 0);
}

#[test]
fn untracked_directory_pages_include_ignored_entries_and_preserve_original_bytes() {
    use std::os::unix::ffi::OsStrExt as _;

    let s = scratch();
    let (tree, _, _) = work(&s);
    // SAFETY: geteuid reads the effective user ID of this test process.
    let uid = unsafe { libc::geteuid() };
    let account = Command::new(GETENT)
        .args(["passwd", &uid.to_string()])
        .output()
        .unwrap();
    assert!(account.status.success());
    let account = String::from_utf8(account.stdout).unwrap();
    let fields = account.trim_end_matches('\n').split(':').collect::<Vec<_>>();
    std::fs::write(tree.join(".git/info/exclude"), "ignored/\n").unwrap();
    std::fs::create_dir(tree.join("ignored")).unwrap();
    std::fs::write(tree.join("ignored/file"), "ignored").unwrap();
    std::fs::write(tree.join(std::ffi::OsStr::from_bytes(b"raw\n\xff")), "").unwrap();
    let order = |skip| json!({
        "worktree": tree, "budget_ms": 5000,
        "account": {"name": fields[0], "uid": fields[2].parse::<u32>().unwrap(), "gid": fields[3].parse::<u32>().unwrap(), "home": fields[5]},
        "others_page": {"skip": skip, "limit": 1}
    });
    let page = |skip| serde_json::to_value(worktree_read(&s.system, &order(skip)).unwrap()).unwrap();
    assert_eq!(page(0), json!({"state": "others", "entries_hex": ["69676e6f7265642f"], "next_skip": 1}));
    assert_eq!(page(1), json!({"state": "others", "entries_hex": ["7261770aff"], "next_skip": null}));
    assert_eq!(page(2), json!({"state": "others", "entries_hex": [], "next_skip": null}));
}

#[test]
fn guarded_cleanup_applies_only_to_the_observed_untracked_entry() {
    use std::os::{fd::AsRawFd as _, unix::{ffi::OsStrExt as _, fs::PermissionsExt as _}};

    let s = scratch();
    let (tree, _, head) = work(&s);
    // SAFETY: geteuid reads the effective user ID of this test process.
    let uid = unsafe { libc::geteuid() };
    let account = Command::new(GETENT)
        .args(["passwd", &uid.to_string()])
        .output()
        .unwrap();
    let account = String::from_utf8(account.stdout).unwrap();
    let fields = account.trim_end_matches('\n').split(':').collect::<Vec<_>>();
    let branch = git(&tree, &["branch", "--show-current"]);
    std::fs::create_dir(tree.join("nested")).unwrap();
    std::fs::write(tree.join("nested/retained"), "tracked").unwrap();
    git(&tree, &["add", "nested/retained"]);
    git(&tree, &["commit", "--quiet", "-m", "retained"]);
    let directory = tree.join("nested").join(std::ffi::OsStr::from_bytes(b"old\xff"));
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("cache"), "cache").unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    std::fs::write(tree.join("sentinel"), "unrelated").unwrap();
    let mut order = json!({
        "worktree": tree, "branch": branch, "head": head,
        "account": {"name": fields[0], "uid": fields[2].parse::<u32>().unwrap(), "gid": fields[3].parse::<u32>().unwrap(), "home": fields[5]},
        "entry_hex": "6e65737465642f6f6c64ff2f", "change": "make_writable",
    });
    let directory_lock = std::fs::File::open(&tree).unwrap();
    // SAFETY: this locks the directory opened by the test.
    assert_eq!(unsafe { libc::flock(directory_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    assert_eq!(code(cleanup_entry(&s.system, &order)), "git.checkout_busy");
    drop(directory_lock);
    assert_eq!(code(cleanup_entry(&s.system, &order)), "git.checkout_changed");
    order["head"] = json!(git(&tree, &["rev-parse", "HEAD"]));
    assert!(cleanup_entry(&s.system, &order).is_ok());
    assert_eq!(std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777, 0o700);
    order["change"] = json!("remove");
    assert!(cleanup_entry(&s.system, &order).is_ok());
    assert!(!directory.exists());
    assert_eq!(serde_json::to_value(cleanup_entry(&s.system, &order).unwrap()).unwrap(), json!({"changes": 0}));
    order["entry_hex"] = json!("6e65737465642f72657461696e6564");
    assert_eq!(code(cleanup_entry(&s.system, &order)), "git.checkout_changed");
    assert!(tree.join("nested/retained").is_file());
    assert!(tree.join("sentinel").is_file());
}

#[test]
fn counts_only_reports_hidden_index_flags_when_asked() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    let input = json!({"worktree": tree, "counts_only": true, "index_flags": true});
    let read = || serde_json::to_value(worktree_read(&s.system, &input).unwrap()).unwrap();

    assert_eq!(read()["hidden_index_flags"], false);
    for (set, clear) in [
        ("--skip-worktree", "--no-skip-worktree"),
        ("--assume-unchanged", "--no-assume-unchanged"),
    ] {
        git(&tree, &["update-index", set, "--", "a.txt"]);
        assert_eq!(read()["hidden_index_flags"], true, "{set}");
        git(&tree, &["update-index", clear, "--", "a.txt"]);
    }
    assert_eq!(read()["hidden_index_flags"], false);
    assert!(counted_json(&s, &tree, None).get("hidden_index_flags").is_none());
    assert!(worktree_read(&s.system, &json!({"worktree": tree, "index_flags": true})).is_err());
}

#[test]
fn worktree_read_tracked_answers_only_whether_the_index_holds_each_path() {
    let s = scratch();
    let (tree, _, _) = work(&s);
    std::fs::create_dir(tree.join("app")).expect("app");
    std::fs::write(tree.join("app/.env.testing"), "APP_ENV=testing\n").expect("file");
    git(&tree, &["add", "app/.env.testing"]);
    git(&tree, &["commit", "--quiet", "-m", "testing env"]);
    std::fs::write(tree.join(".env.testing"), "UNTRACKED=1\n").expect("file");
    let read = worktree_read(&s.system, &json!({"worktree": tree, "tracked": [".env.testing", "app/.env.testing", "a*"]})).expect("read");
    assert_eq!(serde_json::to_value(read).expect("json"),
        json!({"state": "present", "tracked": {".env.testing": false, "a*": false, "app/.env.testing": true}}),
        "a name is a literal path, never a pattern");
    for bad in [json!([]), json!(["/abs"]), json!(["../up"]), json!(["a/./b"])] {
        assert_eq!(code(worktree_read(&s.system, &json!({"worktree": tree, "tracked": bad}))), "git.input_invalid");
    }
    assert_eq!(code(worktree_read(&s.system, &json!({"worktree": tree, "tracked": ["a.txt"], "counts_only": true}))), "git.input_invalid");
    assert_eq!(worktree_read(&s.system, &json!({"worktree": s.at("none"), "tracked": ["a.txt"]})).expect("absent"), read::Worktree::Absent);
}
