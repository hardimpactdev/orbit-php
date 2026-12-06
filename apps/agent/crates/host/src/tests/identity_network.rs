use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use crypto_box::{aead::OsRng, SecretKey};
use std::os::unix::fs::symlink;

#[test]
fn netns_ensure_recovers_an_owned_slot_after_a_failed_mount() {
    let system = Fake::new();
    fs::create_dir(system.path("/leases")).expect("protected parent");
    fs::set_permissions(system.path("/leases"), fs::Permissions::from_mode(0o700)).expect("root-only parent");
    let owner = "a".repeat(64);
    let mut order = json!({"path":"/leases/probe/pin","owner":owner,"state":"present"});
    let command = [
        "/usr/bin/unshare".to_owned(),
        format!("--net={}", system.path("/leases/probe/pin").display()),
        "/usr/bin/true".to_owned(),
    ];

    for _ in 0..2 {
        assert_eq!(netns_ensure(&system, &order).expect_err("no mount performed").code, "netns.ensure_failed");
        assert!(system.path("/leases/probe/pin").is_file());
    }
    assert_eq!(system.ran.borrow().as_slice(), &[command.clone(), command]);
    order["state"] = json!("absent");
    order["from"] = json!({"device":1,"inode":2});
    for _ in 0..2 {
        assert!(matches!(netns_ensure(&system, &order).expect("cleanup"), Namespace::Absent));
    }
    assert_eq!(fs::read_dir(system.path("/leases")).expect("parent").count(), 0);
    assert_eq!(system.ran.borrow().len(), 2);
}

#[test]
fn netns_ensure_refuses_foreign_paths_owners_and_extra_entries() {
    let system = Fake::new();
    fs::create_dir_all(system.path("/leases/foreign")).expect("foreign directory");
    fs::set_permissions(system.path("/leases"), fs::Permissions::from_mode(0o700)).expect("root-only parent");
    let owner = "a".repeat(64);
    let foreign = json!({"path":"/leases/foreign/pin","owner":owner,"state":"absent"});
    assert_eq!(netns_ensure(&system, &foreign).expect_err("foreign slot").code, "netns.conflict");
    assert!(system.path("/leases/foreign").exists());
    assert!(system.ran.borrow().is_empty());

    let mut order = json!({"path":"/leases/probe/pin","owner":owner,"state":"present"});
    let _ = netns_ensure(&system, &order).expect_err("failed mount");
    order["state"] = json!("absent");
    order["owner"] = json!("b".repeat(64));
    assert_eq!(netns_ensure(&system, &order).expect_err("different owner").code, "netns.conflict");

    order["owner"] = json!(owner);
    system.write("/leases/probe/foreign", b"unrelated");
    assert_eq!(netns_ensure(&system, &order).expect_err("unknown entry").code, "netns.conflict");
    assert_eq!(system.read("/leases/probe/foreign"), b"unrelated");
    assert_eq!(system.ran.borrow().len(), 1);
}

#[test]
fn netns_ensure_refuses_path_traversal_and_untrusted_parents_before_effects() {
    let system = Fake::new();
    fs::create_dir(system.path("/leases")).expect("protected parent");
    fs::set_permissions(system.path("/leases"), fs::Permissions::from_mode(0o700)).expect("root-only parent");
    symlink(system.path("/leases"), system.path("/link")).expect("linked parent");
    let owner = "a".repeat(64);
    for path in ["/leases/../probe/pin", "/link/probe/pin", "/leases/pin"] {
        let input = json!({"path":path,"owner":owner,"state":"present"});
        assert!(netns_ensure(&system, &input).is_err());
    }
    fs::set_permissions(system.path("/leases"), fs::Permissions::from_mode(0o777)).expect("unprotected parent");
    let input = json!({"path":"/leases/probe/pin","owner":owner,"state":"present"});
    assert_eq!(netns_ensure(&system, &input).expect_err("unprotected").code, "netns.conflict");
    assert!(system.ran.borrow().is_empty());
}

#[test]
fn bridge_link_read_qualifies_the_exact_local_identity() {
    let system = Fake::new();
    system.answers.replace(vec![("/usr/sbin/ip", r#"[{
        "ifname":"br0","ifindex":42,"linkinfo":{"info_kind":"bridge"},
        "addr_info":[{"family":"inet","local":"10.0.0.2"},{"family":"inet","local":"10.0.0.3"}]
    }]"#.to_owned())]);
    let input = json!({"interface":"br0","address":"10.0.0.3","ifindex":42});
    let result = bridge_link_read(&system, &input).expect("matching bridge");
    assert_eq!(serde_json::to_value(result).expect("answer"), input);
    assert_eq!(system.ran.borrow().as_slice(), &[
        ["/usr/sbin/ip", "-json", "-details", "-4", "address", "show", "dev", "br0"].map(str::to_owned)
    ]);

    for different in [
        json!({"interface":"br0","address":"10.0.0.4"}),
        json!({"interface":"br0","address":"10.0.0.3","ifindex":41}),
        json!({"interface":"br1","address":"10.0.0.3"}),
    ] {
        assert_eq!(bridge_link_read(&system, &different).expect_err("identity mismatch").code, "bridge.link_mismatch");
    }

    system.answers.replace(vec![("/usr/sbin/ip", r#"[{
        "ifname":"br0","ifindex":42,"linkinfo":{"info_kind":"veth"},
        "addr_info":[{"family":"inet","local":"10.0.0.3"}]
    }]"#.to_owned())]);
    assert_eq!(bridge_link_read(&system, &input).expect_err("wrong link kind").code, "bridge.link_mismatch");

    system.answers.replace(vec![("/usr/sbin/ip", "[]".to_owned())]);
    assert_eq!(bridge_link_read(&system, &input).expect_err("missing link").code, "bridge.link_read_failed");
}

#[test]
fn bridge_link_read_refuses_invalid_orders_before_ip() {
    let system = Fake::new();
    for invalid in [
        json!({"interface":"--help","address":"10.0.0.3"}),
        json!({"interface":"br0","address":"0.0.0.0"}),
        json!({"interface":"br0","address":"10.0.0.3","ifindex":0}),
        json!({"interface":"br0","address":"10.0.0.3","extra":true}),
    ] {
        assert!(bridge_link_read(&system, &invalid).is_err());
    }
    assert!(system.ran.borrow().is_empty());
}

#[test]
fn authorized_key_preserves_options_comments_unmanaged_bytes_and_mode() {
    let system = Fake::new();
    let mut blob = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
    blob.extend([1; 32]);
    let key = format!("ssh-ed25519 {}", STANDARD.encode(&blob));
    let before = format!("# local entry\ncommand=\"echo hello\",restrict {key} existing comment\n# no trailing newline");
    system.write("/authorized_keys", before.as_bytes());
    let acl = [
        (1, NONE, 6),
        (2, WEB, 4),
        (4, NONE, 4),
        (0x10, NONE, 4),
        (0x20, NONE, 0),
    ];
    put(&system, "/authorized_keys", crate::acl::ACCESS, &acl);
    let mut input = json!({
        "path": "/authorized_keys", "key": format!("{key} managed comment"),
        "owner": {"user": "self", "group": "self", "mode": "0600"},
    });
    assert_eq!(authorized_key_ensure(&system, &input).expect("existing"), 0);
    assert_eq!(system.read("/authorized_keys"), before.as_bytes());

    *blob.last_mut().expect("public key byte") = 2;
    let new = format!("ssh-ed25519 {} new key", STANDARD.encode(blob));
    input["key"] = json!(new);
    assert_eq!(authorized_key_ensure(&system, &input).expect("append"), 1);
    assert_eq!(authorized_key_ensure(&system, &input).expect("repeat"), 0);
    assert_eq!(
        system.read("/authorized_keys"),
        format!("{before}\n{new}\n").as_bytes()
    );
    assert_eq!(
        fs::metadata(system.path("/authorized_keys"))
            .expect("file")
            .mode()
            & 0o777,
        0o640
    );
    assert_eq!(
        listed(&system, "/authorized_keys", crate::acl::ACCESS).as_deref(),
        Some(acl.as_slice())
    );
    input["key"] = json!(format!("{new}\n{key}"));
    assert!(authorized_key_ensure(&system, &input).is_err());
    fs::hard_link(system.path("/authorized_keys"), system.path("/alias")).expect("hard link");
    input["key"] = json!(new);
    assert!(authorized_key_ensure(&system, &input).is_err());
}

#[test]
fn authorized_key_absent_removes_every_copy_and_keeps_other_bytes() {
    let system = Fake::new();
    let mut blob = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
    blob.extend([1; 32]);
    let key = format!("ssh-ed25519 {}", STANDARD.encode(&blob));
    *blob.last_mut().expect("public key byte") = 2;
    let other = format!("ssh-ed25519 {} someone else", STANDARD.encode(&blob));
    let before = format!(
        "# local entry\n{key} orbit gateway\nfrom=\"10.0.0.1\",no-pty {key} orbit copy\n{other}\n# no trailing newline"
    );
    system.write("/authorized_keys", before.as_bytes());
    let input = json!({
        "path": "/authorized_keys", "key": format!("{key} any comment"), "state": "absent",
        "owner": {"user": "self", "group": "self", "mode": "0600"},
    });
    assert_eq!(authorized_key_ensure(&system, &input).expect("remove"), 2);
    assert_eq!(
        system.read("/authorized_keys"),
        format!("# local entry\n{other}\n# no trailing newline").as_bytes(),
        "every other byte stays"
    );
    assert_eq!(authorized_key_ensure(&system, &input).expect("repeat"), 0);
    let missing = json!({
        "path": "/missing_keys", "key": key, "state": "absent",
        "owner": {"user": "self", "group": "self", "mode": "0600"},
    });
    assert_eq!(authorized_key_ensure(&system, &missing).expect("no file holds no key"), 0);
    let mut wrong = input;
    wrong["state"] = json!("removed");
    assert!(authorized_key_ensure(&system, &wrong).is_err());
}

#[test]
fn sealed_file_checks_recipient_expected_revision_and_match_only_output() {
    let system = Fake::new();
    fs::set_permissions(system.root(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let key = [7; 32];
    let secret = SecretKey::from(key);
    let bytes = b"fixture-private-value";
    let digest = sha256(bytes);
    system.write("/recipient", &key);
    fs::set_permissions(system.path("/recipient"), fs::Permissions::from_mode(0o600))
        .expect("mode");
    let sealed = secret.public_key().seal(&mut OsRng, bytes).expect("seal");
    let mut input = json!({
        "path": "/private", "recipient_path": "/recipient",
        "owner": {"user": "self", "group": "self", "mode": "0600"},
        "sealed": STANDARD.encode(&sealed), "sha256": digest,
    });
    let matching = json!({"path": "/private", "sha256": digest});
    let matches = |input| {
        serde_json::to_value(private_file_match(&system, input).expect("match")).expect("answer")
    };
    assert_eq!(matches(&matching), json!({"matches": false}));
    assert_eq!(sealed_file_ensure(&system, &input).expect("publish"), 1);
    assert_eq!(matches(&matching), json!({"matches": true}));
    assert_eq!(sealed_file_ensure(&system, &input).expect("repeat"), 0);
    assert_eq!(
        fs::metadata(system.path("/private"))
            .expect("metadata")
            .mode()
            & 0o777,
        0o600
    );

    fs::write(system.path("/private"), b"new revision").expect("independent writer");
    assert_eq!(matches(&matching), json!({"matches": false}));
    assert_eq!(
        sealed_file_ensure(&system, &input)
            .expect_err("unguarded")
            .code,
        "owned_revision_conflict"
    );
    input["from_sha256"] = json!(sha256(b"new revision"));
    let mut damaged = sealed;
    damaged[49] ^= 1;
    let mut invalid = input.clone();
    invalid["sealed"] = json!(STANDARD.encode(damaged));
    let failed = sealed_file_ensure(&system, &invalid).expect_err("damaged box");
    assert_eq!(failed.code, "file.sealed_failed");
    assert_eq!(system.read("/private"), b"new revision");
    let observer = fs::File::open(system.root()).expect("observer directory");
    observer.try_lock().expect("observer singleton");
    assert_eq!(sealed_file_ensure(&system, &input).expect("guarded"), 1);
    drop(observer);

    std::os::unix::fs::symlink("private", system.path("/link")).expect("link");
    assert!(private_file_match(&system, &json!({"path": "/link", "sha256": digest})).is_err());
}

#[test]
fn sealed_file_releases_its_locks_while_other_threads_fork() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let system = Fake::new();
    fs::set_permissions(system.root(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let secret = SecretKey::generate(&mut OsRng);
    system.write("/recipient", &secret.to_bytes());
    fs::set_permissions(system.path("/recipient"), fs::Permissions::from_mode(0o600))
        .expect("recipient mode");
    let bytes = b"fixture-fork-value";
    let sealed = secret.public_key().seal(&mut OsRng, bytes).expect("seal");
    let input = json!({
        "path": "/private", "recipient_path": "/recipient",
        "owner": {"user": "self", "group": "self", "mode": "0600"},
        "sealed": STANDARD.encode(&sealed), "sha256": sha256(bytes),
    });
    assert_eq!(sealed_file_ensure(&system, &input), Ok(1));
    // A child forked by another thread shares each open descriptor until it execs.
    // Only an explicit unlock frees the lock for the next order while that child lives.
    let guarded = {
        let mut guarded = input.clone();
        guarded["from_sha256"] = json!(sha256(bytes));
        guarded
    };
    let stop = AtomicBool::new(false);
    let outcomes = std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::process::Command::new("/bin/true").status();
                }
            });
        }
        let outcomes: Vec<_> = [&input, &guarded]
            .iter()
            .flat_map(|order| (0..300).map(|_| sealed_file_ensure(&system, order)))
            .collect();
        stop.store(true, Ordering::Relaxed);
        outcomes
    });
    let failed: Vec<_> = outcomes.iter().filter(|outcome| **outcome != Ok(0)).collect();
    assert!(failed.is_empty(), "{} of 600 repeats failed: {:?}", failed.len(), failed.first());
}

#[test]
fn sealed_file_delivers_for_one_numeric_reader_at_mode_0400() {
    let system = Fake::new();
    fs::set_permissions(system.root(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let secret = SecretKey::generate(&mut OsRng);
    system.write("/recipient", &secret.to_bytes());
    fs::set_permissions(system.path("/recipient"), fs::Permissions::from_mode(0o600))
        .expect("recipient mode");
    let bytes = b"fixture-reader-value";
    let digest = sha256(bytes);
    let sealed = secret.public_key().seal(&mut OsRng, bytes).expect("seal");
    let (uid, gid) = me();
    let reader = json!({"uid": uid, "gid": gid, "mode": "0400"});
    let mut input = json!({
        "path": "/private", "recipient_path": "/recipient",
        "owner": reader, "sealed": STANDARD.encode(&sealed), "sha256": digest
    });
    assert_eq!(sealed_file_ensure(&system, &input).expect("publish"), 1);
    assert_eq!(sealed_file_ensure(&system, &input).expect("repeat"), 0);
    assert_eq!(attributes_of(&system, "/private"), (uid, gid, 0o400));
    let check = |input: &serde_json::Value| {
        serde_json::to_value(private_file_match(&system, input).expect("match")).expect("answer")
    };
    let mut matching = json!({"path": "/private", "sha256": digest, "owner": reader});
    assert_eq!(check(&matching), json!({"matches": true}));
    matching["owner"]["uid"] = json!(uid + 1);
    assert_eq!(check(&matching), json!({"matches": false}));
    assert_eq!(
        check(&json!({"path": "/private", "sha256": digest})),
        json!({"matches": false})
    );
    input["owner"]["mode"] = json!("0440");
    assert!(sealed_file_ensure(&system, &input).is_err());
    input["owner"]["mode"] = json!("0400");
    input["owner"]["uid"] = json!(0);
    assert!(sealed_file_ensure(&system, &input).is_err());
    assert_eq!(attributes_of(&system, "/private"), (uid, gid, 0o400));
    assert_eq!(system.read("/private"), bytes);
}

/// The recipient file holds raw 32 bytes, or the 32 bytes in standard base64 as converge writes it
/// (`swamp/ansible/tasks/node-executor.yml`), with at most one trailing newline. Anything else is refused.
#[test]
fn sealed_file_accepts_a_raw_or_base64_recipient_and_refuses_other_formats() {
    let secret = SecretKey::generate(&mut OsRng);
    let raw = secret.to_bytes();
    let encoded = STANDARD.encode(raw);
    let with = |suffix: &str| [encoded.as_bytes(), suffix.as_bytes()].concat();
    let cases: Vec<(&str, Vec<u8>, bool)> = vec![
        ("raw 32 bytes", raw.to_vec(), true),
        ("converge base64", encoded.clone().into_bytes(), true),
        ("base64 and a newline", with("\n"), true),
        ("base64 and two newlines", with("\n\n"), false),
        ("base64 and a carriage return", with("\r\n"), false),
        ("base64 and a space", with(" "), false),
        ("raw 31 bytes", raw[..31].to_vec(), false),
        ("raw 33 bytes", [raw.as_slice(), &[0]].concat(), false),
        ("base64 of 31 bytes", STANDARD.encode(&raw[..31]).into_bytes(), false),
        ("base64 of 33 bytes", STANDARD.encode([raw.as_slice(), &[0]].concat()).into_bytes(), false),
        ("bad base64", [b"!".as_slice(), &encoded.as_bytes()[1..]].concat(), false),
        ("unpadded base64", encoded.trim_end_matches('=').as_bytes().to_vec(), false),
        ("empty", Vec::new(), false),
    ];
    let bytes = b"fixture-recipient-format";
    let digest = sha256(bytes);
    let sealed = STANDARD.encode(secret.public_key().seal(&mut OsRng, bytes).expect("seal"));
    for (name, recipient, accepted) in cases {
        let system = Fake::new();
        fs::set_permissions(system.root(), fs::Permissions::from_mode(0o700))
            .expect("private directory");
        system.write("/recipient", &recipient);
        fs::set_permissions(system.path("/recipient"), fs::Permissions::from_mode(0o600))
            .expect("recipient mode");
        let input = json!({
            "path": "/private", "recipient_path": "/recipient",
            "owner": {"user": "self", "group": "self", "mode": "0600"},
            "sealed": sealed, "sha256": digest,
        });
        match sealed_file_ensure(&system, &input) {
            Ok(changes) => {
                assert!(accepted, "{name}: accepted");
                assert_eq!(changes, 1, "{name}");
                assert_eq!(system.read("/private"), bytes, "{name}");
            }
            Err(failure) => {
                assert!(!accepted, "{name}: refused with {}", failure.code);
                assert_eq!(failure.code, "file.sealed_failed", "{name}");
                assert_eq!(failure.detail, "sealed file update failed", "{name}");
                assert!(!system.path("/private").exists(), "{name}: nothing published");
            }
        }
    }
}

fn attributes_of(system: &Fake, path: &str) -> (u32, u32, u32) {
    let metadata = fs::metadata(system.path(path)).expect("file attributes");
    (metadata.uid(), metadata.gid(), metadata.mode() & 0o777)
}

#[test]
fn platform_and_symlink_evidence_match_only_the_admitted_resource() {
    let system = Fake::new();
    system.write(
        "/os-release",
        b"ID=ubuntu\nVERSION_ID=\"24.04\"\nOTHER=$(untrusted)\n",
    );
    let platform = platform_read(&system, &json!({"os_release": "/os-release"})).expect("platform");
    let platform = serde_json::to_value(platform).expect("answer");
    assert_eq!(platform["id"], "ubuntu");
    assert_eq!(platform["version_id"], "24.04");
    assert_eq!(platform["architecture"], std::env::consts::ARCH);
    system.write("/bin/release", b"binary");
    system.write("/bin/other", b"binary");
    std::os::unix::fs::symlink("/bin/release", system.path("/bin/current")).expect("link");
    let digest = sha256(b"binary");
    let input =
        |target_path| json!({"path": "/bin/current", "target_path": target_path, "sha256": digest});
    let evidence = symlink_digest_read(&system, &input("/bin/release")).expect("valid");
    assert_eq!(
        serde_json::to_value(evidence).expect("answer"),
        json!({"target": "/bin/release", "sha256": digest})
    );
    assert!(symlink_digest_read(&system, &input("/bin/other")).is_err());
    system.write("/bin/release", b"changed");
    assert!(symlink_digest_read(&system, &input("/bin/release")).is_err());
}

#[test]
fn private_dns_requires_exact_owner_type_and_answer_and_rejects_public_servers() {
    let system = Fake::new();
    let mut query = json!({"server": "100.64.0.2", "name": "site.example", "address": "10.0.0.8"});
    let answers = |status: &str, flags: &str, records: &str| {
        system.answers.replace(vec![(
            "/usr/bin/dig",
            format!(";; ->>HEADER<<- opcode: QUERY, status: {status}, id: 1\n;; flags: {flags}; QUERY: 1\n{records}"),
        )]);
    };
    let result = |input| {
        serde_json::to_value(private_dns_query(&system, input).expect("query")).expect("answer")
    };
    answers("NOERROR", "qr aa", "SITE.example. IN A 10.0.0.8\n");
    assert_eq!(
        result(&query),
        json!({"matches": true, "rcode": "NOERROR", "authoritative": true})
    );
    for records in [
        "site.example. IN A 10.0.0.8\nsite.example. IN A 10.0.0.9\n",
        "other.example. IN A 10.0.0.8\n",
        "site.example. IN A 10.0.0.9\n",
        "",
    ] {
        answers("NOERROR", "qr aa", records);
        assert_eq!(
            result(&query),
            json!({"matches": false, "rcode": "NOERROR", "authoritative": true})
        );
    }
    for flags in ["qr aa", "qr rd ra"] {
        answers("NXDOMAIN", flags, "");
        assert_eq!(
            result(&query),
            json!({"matches": false, "rcode": "NXDOMAIN", "authoritative": flags == "qr aa"})
        );
    }
    for (status, flags, records) in [
        (
            "NXDOMAIN",
            "qr aa",
            "site.example. IN CNAME other.example.\n",
        ),
        ("NXDOMAIN", "qr aa tc", ""),
        ("SERVFAIL", "qr", ""),
        ("REFUSED", "qr", ""),
    ] {
        answers(status, flags, records);
        assert_eq!(
            private_dns_query(&system, &query).unwrap_err().code,
            "dns.query_failed"
        );
    }
    let count = system.ran("/usr/bin/dig");
    query["server"] = json!("8.8.8.8");
    assert!(private_dns_query(&system, &query).is_err());
    assert_eq!(system.ran("/usr/bin/dig"), count);
}

#[test]
fn wireguard_reconciles_public_peers_and_refuses_a_mismatched_interface_key() {
    let system = std::rc::Rc::new(Fake::new());
    let hub = STANDARD.encode([1; 32]);
    let departed = STANDARD.encode([2; 32]);
    let neighbor = STANDARD.encode([3; 32]);
    let set = format!("{departed}\t10.0.0.2/32\n{neighbor}\t10.0.0.3/32\n");
    let after = format!("{neighbor}\t10.0.0.3/32\n");
    let observed = std::rc::Rc::downgrade(&system);
    let key = hub.clone();
    let remove = departed.clone();
    let live = RefCell::new(set);
    system.on_run.replace(Some(Box::new(move |argv| {
        let reply = match &argv[1..] {
            [show, name, field] if show == "show" && name == "wg0" && field == "public-key" => {
                key.clone()
            }
            [show, name, field] if show == "show" && name == "wg0" && field == "allowed-ips" => {
                live.borrow().clone()
            }
            [set, name, peer, public, action]
                if set == "set"
                    && name == "wg0"
                    && peer == "peer"
                    && public == &remove
                    && action == "remove" =>
            {
                live.replace(after.clone());
                String::new()
            }
            _ => panic!("unexpected command: {argv:?}"),
        };
        observed
            .upgrade()
            .expect("fixture")
            .answers
            .replace(vec![("/usr/bin/wg", reply)]);
    })));
    let read = json!({"interface": "wg0"});
    let mut input = json!({"interface": "wg0", "public_key": departed, "peers": [
        {"public_key": neighbor, "allowed_ips": ["10.0.0.3/32"]},
    ]});
    assert_eq!(
        wireguard_peers_ensure(&*system, &input)
            .expect_err("wrong key")
            .code,
        "owned_revision_conflict"
    );
    input["public_key"] = json!(hub);
    let persisted = [5; 32];
    system.write(
        "/key",
        format!("{}\n", STANDARD.encode(persisted)).as_bytes(),
    );
    fs::set_permissions(system.path("/key"), fs::Permissions::from_mode(0o600)).expect("mode");
    let ready =
        wireguard_key_read(&*system, &json!({"path": "/key"})).expect("persisted public key");
    assert_eq!(
        serde_json::to_value(ready).expect("answer"),
        json!({
            "public_key": "UKYUCbHd0DJemxa3AOcZ6XcsBwALG9d4bpB8ZT0gSV0=",
        })
    );
    assert_eq!(
        wireguard_peers_ensure(&*system, &input).expect("remove peer"),
        1
    );
    assert_eq!(wireguard_peers_ensure(&*system, &input).expect("repeat"), 0);
    let peers = wireguard_peers_read(&*system, &read).expect("independent public read");
    assert_eq!(
        serde_json::to_value(peers).expect("answer"),
        json!({"peers": {(neighbor): ["10.0.0.3/32"]}})
    );
}

#[test]
fn guarded_wireguard_reconciliation_repairs_settings_and_refuses_peer_drift() {
    let system = std::rc::Rc::new(Fake::new());
    let observed = std::rc::Rc::downgrade(&system);
    let hub = STANDARD.encode([1; 32]);
    let neighbor = STANDARD.encode([2; 32]);
    let departed = STANDARD.encode([3; 32]);
    let revision = format!("{neighbor}\t10.0.0.2/32\n{departed}\t10.0.0.3/32\n");
    let expected_key = hub.clone();
    let expected_departure = departed.clone();
    let repaired = std::cell::Cell::new(false);
    system.on_run.replace(Some(Box::new(move |argv| {
        let reply = match &argv[1..] {
            [show, name, field] if show == "show" && name == "wg0" => match field.as_str() {
                "public-key" => expected_key.clone(),
                "allowed-ips" if repaired.get() => format!("{neighbor}\t10.0.0.2/32\n"),
                "allowed-ips" => revision.clone(),
                "listen-port" if repaired.get() => "51820".into(),
                "listen-port" => "51999".into(),
                "fwmark" if repaired.get() => "0xca6c".into(),
                "fwmark" => "off".into(),
                _ => panic!("unexpected field: {field}"),
            },
            _ => {
                assert_eq!(
                    &argv[1..],
                    [
                        "set",
                        "wg0",
                        "listen-port",
                        "51820",
                        "fwmark",
                        "51820",
                        "peer",
                        &expected_departure,
                        "remove"
                    ],
                );
                assert!(!repaired.replace(true));
                String::new()
            }
        };
        observed
            .upgrade()
            .expect("fixture")
            .answers
            .replace(vec![("/usr/bin/wg", reply)]);
    })));
    let neighbor = STANDARD.encode([2; 32]);
    let mut input = json!({
        "interface": "wg0",
        "public_key": hub,
        "peers": [{"public_key": neighbor, "allowed_ips": ["10.0.0.2/32"]}],
        "settings": {"listen_port": 51820, "fwmark": 51820},
        "from_peers": {(neighbor): ["10.0.0.2/32"]},
    });
    assert_eq!(
        wireguard_peers_ensure(&*system, &input).unwrap_err().code,
        "owned_revision_conflict"
    );
    input["from_peers"][departed] = json!(["10.0.0.3/32"]);
    assert_eq!(
        wireguard_peers_ensure(&*system, &input).expect("repair and verify"),
        3
    );
    assert_eq!(wireguard_peers_ensure(&*system, &input).expect("repeat"), 0);
}

#[test]
fn wireguard_link_read_observes_administrative_state_and_public_settings() {
    let system = Fake::new();
    let key = STANDARD.encode([1; 32]);
    let input = json!({"interface": "wg0"});
    system.answers.replace(vec![
        (
            "/usr/sbin/ip",
            r#"[{"ifname":"wg0","flags":["UP","NOARP"],"operstate":"UNKNOWN"}]"#.to_owned(),
        ),
        ("public-key", format!("{key}\n")),
        ("listen-port", "51820\n".to_owned()),
        ("fwmark", "0xca6c\n".to_owned()),
    ]);
    let state = wireguard_link_read(&system, &input).expect("live link");
    assert_eq!(
        serde_json::to_value(state).expect("answer"),
        json!({"up": true, "public_key": key, "listen_port": 51820, "fwmark": 51820})
    );

    system.answers.replace(vec![
        (
            "/usr/sbin/ip",
            r#"[{"ifname":"wg0","flags":["NOARP"]}]"#.to_owned(),
        ),
        ("public-key", "(none)\n".to_owned()),
        ("listen-port", "0\n".to_owned()),
        ("fwmark", "off\n".to_owned()),
    ]);
    let state = wireguard_link_read(&system, &input).expect("down link");
    assert_eq!(
        serde_json::to_value(state).expect("answer"),
        json!({"up": false, "public_key": null, "listen_port": 0, "fwmark": 0})
    );

    for (port, mark) in [
        ("65536", "off"),
        ("51820", "0x100000000"),
        ("51820", "unknown"),
    ] {
        system.answers.replace(vec![
            (
                "/usr/sbin/ip",
                r#"[{"ifname":"wg0","flags":["UP"]}]"#.to_owned(),
            ),
            ("listen-port", port.to_owned()),
            ("fwmark", mark.to_owned()),
        ]);
        assert_eq!(
            wireguard_link_read(&system, &input).unwrap_err().code,
            "wireguard.command_failed"
        );
    }
    let count = system.ran("/usr/bin/wg");
    system
        .answers
        .replace(vec![("/usr/sbin/ip", "[]".to_owned())]);
    assert_eq!(
        wireguard_link_read(&system, &input)
            .expect_err("missing link")
            .code,
        "wireguard.command_failed"
    );
    assert_eq!(system.ran("/usr/bin/wg"), count);
    assert_eq!(
        wireguard_link_read(&system, &json!({"interface": "all"}))
            .expect_err("reserved name")
            .code,
        "host.input_invalid"
    );
}

#[test]
fn wireguard_dns_hook_checks_the_live_key_and_pending_recovery_before_editing() {
    let system = Fake::new();
    let key = STANDARD.encode([1; 32]);
    let path = "/etc/wireguard/orbit.conf";
    let stale = b"[Interface]\nPostUp = resolvectl dns %i 10.44.0.9; resolvectl domain %i \\~obsolete.test\nPostUp = /usr/bin/true\n";
    system.write(path, stale);
    fs::create_dir_all(system.path("/run/lock")).expect("lock directory");
    let pending = "/etc/wireguard/.orbit.native-network-transaction";
    let input = json!({
        "interface": "orbit", "configuration": path, "lock": "/run/lock/orbit-wireguard-peer.lock",
        "recovery_markers": [pending], "public_key": key, "from_sha256": sha256(stale),
        "server": "10.44.0.1", "domains": ["orbit", "private.test"]
    });
    system.write(pending, b"pending");
    assert_eq!(
        wireguard_dns_hook_ensure(&system, &input).unwrap_err().code,
        "wireguard.peer_recovery_pending"
    );
    fs::remove_file(system.path(pending)).expect("clear marker");
    system.answers.replace(vec![("/usr/bin/wg", STANDARD.encode([2; 32]))]);
    assert!(wireguard_dns_hook_ensure(&system, &input).is_err());
    assert_eq!(system.read(path), stale);
    system.answers.replace(vec![("/usr/bin/wg", key)]);
    assert_eq!(wireguard_dns_hook_ensure(&system, &input).expect("edit"), 1);
    assert_eq!(system.read(path), b"[Interface]\nPostUp = resolvectl dns %i 10.44.0.1; resolvectl domain %i \\~orbit \\~private.test\nPostUp = /usr/bin/true\n");
    assert_eq!(wireguard_dns_hook_ensure(&system, &input).expect("replay"), 0);
}

#[test]
fn resolved_query_reports_the_link_on_an_uncached_lookup() {
    let system = Fake::new();
    system.answers.replace(vec![(
        "resolvectl",
        "gateway.orbit: 10.44.0.1 -- link: orbit\n\n-- Information acquired via protocol DNS\n".into(),
    )]);
    for (link, on_link) in [("orbit", true), ("uplink", false)] {
        let reply = resolved_query_read(&system, &json!({"name": "gateway.orbit", "link": link}))
            .expect("lookup");
        assert_eq!(reply, json!({"on_link": on_link}));
    }
    assert!(system.ran.borrow().iter().all(|argv| argv.iter().any(|arg| arg == "--cache=no")));
}

#[test]
fn local_bearer_refuses_readable_or_symlinked_credentials_before_connecting() {
    let system = Fake::new();
    system.write("/credential", &[b'a'; 64]);
    fs::set_permissions(system.path("/credential"), fs::Permissions::from_mode(0o644))
        .expect("public mode");
    let mut input = json!({
        "destination": "127.0.0.1:99",
        "path": "/v1/responses",
        "credential_path": "/credential",
        "budget_ms": 1000,
    });
    let refuse = |input: &serde_json::Value| {
        let error = local_bearer_read(&system, input).expect_err("unsafe credential");
        assert_eq!(error.code, "http.local_bearer.credential_unavailable");
        assert_eq!(error.detail, "local private bearer credential unavailable");
    };
    refuse(&input);

    fs::set_permissions(system.path("/credential"), fs::Permissions::from_mode(0o600))
        .expect("private mode");
    std::os::unix::fs::symlink("credential", system.path("/link")).expect("link");
    input["credential_path"] = json!("/link");
    refuse(&input);
}
