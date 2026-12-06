use std::os::unix::fs::{symlink, OpenOptionsExt as _};

use super::*;

const DIGEST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SCRATCH_NAME: &str = ".entry.partial-123-123456780000";

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn private_env(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn prune_keeps_the_requested_digest_and_destroy_removes_the_rest() {
    let fake = Fake::new();
    let folder = fake.path("/etc/orbit/processes/23");
    let sibling = fake.path("/etc/orbit/processes/24");
    private_dir(&folder);
    private_dir(&sibling);
    let kept = folder.join(format!("{DIGEST_A}.env"));
    let stale = folder.join(format!("{DIGEST_B}.env"));
    private_env(&kept, "kept");
    private_env(&stale, "# Orbit Process 23\n");

    let update = json!({"process_id": 23, "keep_digest": DIGEST_A});
    assert_eq!(
        process_environment_prune(&fake, &update).unwrap(),
        PrunedEnvironment {
            removed_files: 1,
            removed_directory: false,
        }
    );
    assert_eq!(fs::read_to_string(&kept).unwrap(), "kept");
    assert!(!stale.exists());
    assert_eq!(
        process_environment_prune(&fake, &update).unwrap(),
        PrunedEnvironment::default()
    );

    let invalid_update = json!({"process_id": 23, "keep_digest": null});
    assert_eq!(
        process_environment_prune(&fake, &invalid_update)
            .unwrap_err()
            .code,
        "host.input_invalid"
    );
    assert!(kept.exists());

    let destroy = json!({"process_id": 23});
    assert_eq!(
        process_environment_prune(&fake, &destroy).unwrap(),
        PrunedEnvironment {
            removed_files: 1,
            removed_directory: true,
        }
    );
    assert!(!folder.exists());
    assert!(sibling.is_dir());
    assert_eq!(
        process_environment_prune(&fake, &destroy).unwrap(),
        PrunedEnvironment::default()
    );
}

#[test]
fn prune_removes_abandoned_sealed_writer_files_in_both_modes() {
    let fake = Fake::new();
    let folder = fake.path("/etc/orbit/processes/23");
    private_dir(&folder);
    let kept = folder.join(format!("{DIGEST_A}.env"));
    private_env(&kept, "kept");
    let (scratch, _) = crate::fs::scratch(&folder.join("entry"), "partial", |path| {
        fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    })
    .unwrap();
    // The writer can stop after writing just part of the Process marker.
    fs::write(&scratch, "# Orbit Process ").unwrap();
    let update = json!({"process_id": 23, "keep_digest": DIGEST_A});
    let inherited_writer = {
        let mut writer = crate::conditional::Entry::at(
            fs::File::open(&folder).unwrap(),
            std::ffi::OsStr::new("entry"),
        );
        writer.lock_folder().unwrap();
        // A fork can retain the writer's open file description after the writer returns.
        let inherited = writer.folder.try_clone().unwrap();
        assert_eq!(
            process_environment_prune(&fake, &update).unwrap_err().code,
            "file.ensure_failed"
        );
        assert!(scratch.exists());
        inherited
    };

    assert_eq!(
        process_environment_prune(&fake, &update).unwrap(),
        PrunedEnvironment {
            removed_files: 1,
            removed_directory: false,
        }
    );
    drop(inherited_writer);
    assert!(kept.is_file());
    assert!(!scratch.exists());

    // The writer's counter field grows after 0xffff.
    private_env(&folder.join(".entry.partial-123-1234567810000"), "");
    assert_eq!(
        process_environment_prune(&fake, &json!({"process_id": 23})).unwrap(),
        PrunedEnvironment {
            removed_files: 2,
            removed_directory: true,
        }
    );
    assert!(!folder.exists());
}

#[test]
fn prune_refuses_unexpected_entries_before_unlinking_any_file() {
    for outside_kind in [
        "link",
        "folder",
        "filename",
        "root-link",
        "wrong-marker",
        "wrong-mode",
        "scratch-link",
        "scratch-folder",
        "scratch-lookalike",
    ] {
        let fake = Fake::new();
        let outside = fake.path("/other");
        fs::create_dir(&outside).unwrap();
        let outside_file = outside.join("outside.env");
        fs::write(&outside_file, "outside").unwrap();
        let folder = fake.path("/etc/orbit/processes/23");
        fs::create_dir_all(folder.parent().unwrap()).unwrap();
        if outside_kind == "root-link" {
            symlink(&outside, &folder).unwrap();
        } else {
            private_dir(&folder);
            private_env(&folder.join(format!("{DIGEST_A}.env")), "retained");
            let bad = folder.join(format!("{DIGEST_B}.env"));
            match outside_kind {
                "link" => symlink(&outside_file, bad).unwrap(),
                "folder" => fs::create_dir(bad).unwrap(),
                "wrong-marker" => private_env(&bad, "# Orbit Process 24\n"),
                "scratch-link" => symlink(&outside_file, folder.join(SCRATCH_NAME)).unwrap(),
                "scratch-folder" => fs::create_dir(folder.join(SCRATCH_NAME)).unwrap(),
                "scratch-lookalike" => private_env(&folder.join(format!("{SCRATCH_NAME}.tmp")), ""),
                "wrong-mode" => {
                    private_env(&bad, "outside");
                    fs::set_permissions(&bad, fs::Permissions::from_mode(0o644)).unwrap();
                }
                _ => fs::write(folder.join("outside.txt"), "outside").unwrap(),
            }
        }

        for input in [
            json!({"process_id": 23}),
            json!({"process_id": 23, "keep_digest": DIGEST_B}),
        ] {
            assert_eq!(
                process_environment_prune(&fake, &input).unwrap_err().code,
                "process.env_entry_invalid"
            );
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "outside");
            if outside_kind != "root-link" {
                assert_eq!(
                    fs::read_to_string(folder.join(format!("{DIGEST_A}.env"))).unwrap(),
                    "retained"
                );
            }
        }
    }
}

#[test]
fn guarded_file_remove_requires_the_pinned_inode_and_ownership() {
    let fake = Fake::new();
    let path = "/unit.service";
    let dest = fake.path(path);
    let read = json!({"path": path, "owned_revision": {"type": "file", "line": "X-Owner=23"}});
    fs::write(&dest, "X-Owner=42\n").unwrap();
    assert_eq!(
        file_read(&fake, &read).unwrap_err().code,
        "owned_revision_conflict"
    );

    fs::write(&dest, "X-Owner=23\n").unwrap();
    let revision =
        serde_json::to_value(file_read(&fake, &read).unwrap()).unwrap()["revision"].clone();
    let order = json!({"path": path, "state": "absent", "expected_revision": revision});
    let replacement = fake.path("/replacement");
    fs::write(&replacement, "X-Owner=23\n").unwrap();
    fs::rename(replacement, &dest).unwrap();
    assert_eq!(
        file_ensure(&fake, &order).unwrap_err().code,
        "owned_revision_conflict"
    );
    assert!(dest.exists());

    let revision =
        serde_json::to_value(file_read(&fake, &read).unwrap()).unwrap()["revision"].clone();
    let order = json!({"path": path, "state": "absent", "expected_revision": revision});
    assert_eq!(file_ensure(&fake, &order).unwrap(), 1);
    assert_eq!(file_ensure(&fake, &order).unwrap(), 0);
}
