use serde_json::json;

use super::*;

fn existing(
    id: i64,
    action: &str,
    port: &str,
    protocol: &str,
    source: &str,
    status: &str,
) -> ExistingRow {
    ExistingRow {
        id,
        action: action.into(),
        port: port.into(),
        protocol: protocol.into(),
        source: Some(source.into()),
        status: status.into(),
    }
}

fn desired(
    comment: &str,
    direction: &str,
    source: &str,
    destination: &str,
    port: &str,
    protocol: &str,
    interface: Option<&str>,
) -> DesiredRule {
    DesiredRule {
        name: comment.into(),
        role: None,
        comment: comment.into(),
        action: "allow".into(),
        direction: direction.into(),
        source: source.into(),
        source_port: "any".into(),
        destination: destination.into(),
        port: port.into(),
        protocol: protocol.into(),
        interface: interface.map(str::to_owned),
        out_interface: None,
        family: Some("v4".into()),
    }
}

/// One rule as the agent's `ufw` fact reports it.
#[expect(
    clippy::too_many_arguments,
    reason = "the fact's own fields, spelled out per rule"
)]
fn live(
    action: &str,
    port: &str,
    protocol: &str,
    source: &str,
    destination: &str,
    interface: Option<&str>,
    comment: &str,
    family: &str,
) -> Value {
    json!({"action": action, "protocol": protocol, "port": port, "destination": destination, "source_port": "any", "source": source,
        "direction": "in", "in_interface": interface, "out_interface": null, "family": family, "comment": comment, "app": false})
}

fn classes(sorted: &[Sorted]) -> Vec<(&str, &str)> {
    sorted
        .iter()
        .map(|s| (s.rule["comment"].as_str().unwrap_or(""), s.class.name()))
        .collect()
}

#[test]
fn the_nested_fleets_rules_all_sort() {
    let catalog = [
        desired(
            "orbit:wireguard-members",
            "in",
            "any",
            "10.45.0.2",
            "any",
            "any",
            Some("orbit"),
        ),
        desired(
            "orbit:instances-dhcp",
            "in",
            "any",
            "any",
            "67",
            "udp",
            Some("orbitinst0"),
        ),
        desired(
            "orbit:gateway-https",
            "in",
            "any",
            "any",
            "443",
            "tcp",
            Some("orbit"),
        ),
    ];
    let fact = json!({"installed": true, "enabled": true, "rules": [
        live("allow", "any", "any", "0.0.0.0/0", "10.45.0.2", Some("orbit"), "orbit:wireguard-members", "v4"),
        live("allow", "any", "any", "10.232.2.0/24", "0.0.0.0/0", None, "proof-network", "v4"),
        live("allow", "67", "udp", "0.0.0.0/0", "0.0.0.0/0", Some("orbitinst0"), "orbit:production-dhcp", "v4"),
        live("allow", "51820", "udp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit-hub-endpoint", "v4"),
        live("allow", "51820", "udp", "::/0", "::/0", None, "orbit-hub-endpoint", "v6"),
        live("allow", "443", "tcp", "0.0.0.0/0", "0.0.0.0/0", Some("orbit"), "orbit:gateway-https", "v4"),
    ]});
    let sorted = sort(&fact, &catalog, &[], &[51820]);
    assert_eq!(
        classes(&sorted),
        [
            ("orbit:wireguard-members", "catalog"),
            ("proof-network", "adopt"),
            ("orbit:production-dhcp", "retire"),
            ("orbit-hub-endpoint", "floor"),
            ("orbit:gateway-https", "catalog"),
        ],
        "both families of the hub endpoint are one rule"
    );
    assert_eq!(
        sorted[1].row,
        Some(Adopted {
            action: "allow".into(),
            port: "1:65535".into(),
            protocol: "any".into(),
            source: "10.232.2.0/24".into(),
            label: Some("proof-network".into()),
        })
    );
    assert_eq!(sorted[2].note, "covered by orbit:instances-dhcp");
}

#[test]
fn a_recorded_rule_is_a_row_and_an_unknown_orbit_rule_odd_shape_or_interface_deny_refuses() {
    let rows = [existing(4, "deny", "9000", "tcp", "any", "active")];
    let route = json!({"action": "allow", "protocol": "tcp", "port": "3773", "destination": "10.0.0.5", "source_port": "any", "source": "0.0.0.0/0",
        "direction": "fwd", "in_interface": "orbit", "out_interface": "spiket3br0", "family": "v4", "comment": "spike-t3 T3 from WireGuard", "app": false});
    let fact = json!({"rules": [
        live("deny", "9000", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit", "v4"),
        live("allow", "8080", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit:gone", "v4"),
        route,
        live("deny", "25", "tcp", "0.0.0.0/0", "0.0.0.0/0", Some("eth0"), "no mail on eth0", "v4"),
        {"unreadable": true},
    ]});
    let sorted = sort(&fact, &[], &rows, &[51820]);
    assert_eq!(
        classes(&sorted),
        [
            ("orbit", "row"),
            ("orbit:gone", "unsupported"),
            ("spike-t3 T3 from WireGuard", "unsupported"),
            ("no mail on eth0", "unsupported"),
            ("", "unsupported"),
        ]
    );
}

#[test]
fn ssh_over_wireguard_is_the_floors() {
    let fact = json!({"rules": [live("allow", "22", "tcp", "0.0.0.0/0", "0.0.0.0/0", Some("orbit"), "vpn ssh", "v4")]});
    assert_eq!(
        classes(&sort(&fact, &[], &[], &[51820])),
        [("vpn ssh", "floor")]
    );
}

#[test]
fn the_plan_turns_ufw_off_before_the_flag_and_confirms_after_the_ssh_check() {
    let shadow = json!({"generation": 3});
    let enforce = json!({"generation": 4, "confirm_seconds": 60});
    let (steps, inputs) = plan(true, &shadow, &enforce, Some("10.45.0.2"));
    let names: Vec<&str> = steps.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names,
        [
            "docker-forward",
            "boot-unit",
            "boot-enable",
            "shadow",
            "soak",
            "enforce",
            "confirm",
            "ufw-off",
            "flag"
        ]
    );
    assert_eq!(
        inputs["confirm"],
        json!({"generation": 4, "_ssh": "10.45.0.2"})
    );
    assert_eq!(inputs["ufw-off"]["enabled"], false);
    assert_eq!(inputs["flag"]["content"]["blob"]["content"], "nft\n");
    assert!(
        inputs["boot-unit"]["content"]["blob"]["content"]
            .as_str()
            .unwrap()
            .contains("After=nftables.service")
    );
    let (steps, _) = plan(false, &shadow, &enforce, None);
    assert_eq!(steps[0].0, "boot-unit", "no Docker, no daemon.json");
}

#[test]
fn the_body_takes_only_soak_seconds() {
    assert_eq!(validated(&json!({})), Ok(SOAK_DEFAULT));
    assert_eq!(validated(&json!({"soak_seconds": 5})), Ok(5));
    for bad in [
        json!({"soak_seconds": 0}),
        json!({"soak_seconds": 86_401}),
        json!({"soak_seconds": "5"}),
        json!({"other": 1}),
        json!([]),
    ] {
        assert!(validated(&bad).is_err(), "{bad}");
    }
}

#[test]
fn a_deny_on_an_interface_is_never_retired_beside_an_allow_of_the_same_port() {
    // Retiring the deny would leave `allow 5432/tcp` admitting Postgres from the internet on eth0.
    let fact = json!({"rules": [
        live("deny", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", Some("eth0"), "no postgres on eth0", "v4"),
        live("allow", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "postgres", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &[], &[], &[51820])),
        [
            ("no postgres on eth0", "unsupported"),
            ("postgres", "adopt")
        ]
    );
}

#[test]
fn only_nested_fleet_nodes_are_on_the_migration_list() {
    assert!(on_migration_list(Some("10.45.0.1")));
    assert!(on_migration_list(Some("10.45.0.254")));
    for real in [
        Some("10.44.0.7"),
        Some("10.45.1.2"),
        Some("10.4.0.1"),
        Some("fd00::1"),
        Some(""),
        None,
    ] {
        assert!(!on_migration_list(real), "{real:?} must be refused");
    }
}

#[test]
fn overlapping_plain_rules_in_firewall_rule_order_are_adopted() {
    // Narrowest allow -> medium deny -> broadest allow matches FirewallRuleOrder exactly.
    let fact = json!({"rules": [
        live("allow", "5432", "tcp", "10.0.0.1", "0.0.0.0/0", None, "allow-host", "v4"),
        live("deny", "5432", "tcp", "10.0.0.0/24", "0.0.0.0/0", None, "deny-subnet", "v4"),
        live("allow", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "allow-all", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &[], &[], &[51820])),
        [
            ("allow-host", "adopt"),
            ("deny-subnet", "adopt"),
            ("allow-all", "adopt"),
        ]
    );
}

#[test]
fn a_broader_deny_before_a_narrower_allow_is_refused() {
    // In ufw 10.0.0.1 is denied; FirewallRuleOrder would place 10.0.0.1 above any and admit it.
    let fact = json!({"rules": [
        live("deny", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "deny-all", "v4"),
        live("allow", "5432", "tcp", "10.0.0.1", "0.0.0.0/0", None, "allow-host", "v4"),
    ]});
    let sorted = sort(&fact, &[], &[], &[51820]);
    assert_eq!(
        classes(&sorted),
        [("deny-all", "unsupported"), ("allow-host", "adopt")]
    );
    assert!(sorted[0].row.is_none());
}

#[test]
fn a_broader_allow_before_a_narrower_deny_is_refused() {
    // In ufw 10.0.0.1 is admitted; FirewallRuleOrder would place 10.0.0.1 above any and drop it.
    let fact = json!({"rules": [
        live("allow", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "allow-all", "v4"),
        live("deny", "5432", "tcp", "10.0.0.1", "0.0.0.0/0", None, "deny-host", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &[], &[], &[51820])),
        [("allow-all", "unsupported"), ("deny-host", "adopt")]
    );
}

#[test]
fn an_adopted_deny_before_an_existing_recorded_wider_allow_is_refused() {
    // Existing row id=1 (`allow 5430:5440/tcp from any`) would be placed ahead of adopted id=2 (`deny 5432/tcp from any`).
    let rows = [existing(1, "allow", "5430:5440", "tcp", "any", "active")];
    let fact = json!({"rules": [
        live("deny", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "deny-pg", "v4"),
        live("allow", "5430:5440", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &[], &rows, &[51820])),
        [("deny-pg", "unsupported"), ("orbit", "row")]
    );
}

#[test]
fn a_catalog_allow_before_an_overlapping_operator_deny_is_refused() {
    // Operator rules sit above catalog rules in nftables, so moving `deny 5432` above `orbit:wireguard-members` would drop WireGuard Postgres.
    let catalog = [desired(
        "orbit:wireguard-members",
        "in",
        "any",
        "10.45.0.2",
        "any",
        "any",
        Some("orbit"),
    )];
    let fact = json!({"rules": [
        live("allow", "any", "any", "0.0.0.0/0", "10.45.0.2", Some("orbit"), "orbit:wireguard-members", "v4"),
        live("deny", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "deny-pg", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &catalog, &[], &[51820])),
        [
            ("orbit:wireguard-members", "unsupported"),
            ("deny-pg", "adopt"),
        ]
    );
}

#[test]
fn a_catalog_deny_before_an_overlapping_operator_allow_is_refused() {
    let mut seed_deny = desired(
        "orbit:proof-seed-deny",
        "in",
        "any",
        "10.45.0.2",
        "8444",
        "tcp",
        Some("orbit"),
    );
    seed_deny.action = "deny".into();
    let fact = json!({"rules": [
        live("deny", "8444", "tcp", "0.0.0.0/0", "10.45.0.2", Some("orbit"), "orbit:proof-seed-deny", "v4"),
        live("allow", "8444", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "open-8444", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &[seed_deny], &[], &[51820])),
        [
            ("orbit:proof-seed-deny", "unsupported"),
            ("open-8444", "adopt"),
        ]
    );
}

#[test]
fn an_operator_deny_before_a_floor_rule_is_refused() {
    // The executor floor runs ahead of operator rules, so denying a WireGuard peer before the floor allow would be bypassed.
    let fact = json!({"rules": [
        live("deny", "51820", "udp", "198.51.100.1", "0.0.0.0/0", None, "block-peer", "v4"),
        live("allow", "51820", "udp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit-hub-endpoint", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &[], &[], &[51820])),
        [
            ("block-peer", "unsupported"),
            ("orbit-hub-endpoint", "floor"),
        ]
    );
}

#[test]
fn a_retired_allow_before_an_overlapping_deny_is_refused() {
    let catalog = [desired(
        "orbit:instances-dhcp",
        "in",
        "any",
        "any",
        "67",
        "udp",
        Some("orbitinst0"),
    )];
    let fact = json!({"rules": [
        live("allow", "67", "udp", "0.0.0.0/0", "0.0.0.0/0", Some("orbitinst0"), "orbit:production-dhcp", "v4"),
        live("deny", "67", "udp", "10.0.0.5", "0.0.0.0/0", None, "block-dhcp", "v4"),
        live("allow", "67", "udp", "0.0.0.0/0", "0.0.0.0/0", Some("orbitinst0"), "orbit:instances-dhcp", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&fact, &catalog, &[], &[51820])),
        [
            ("orbit:production-dhcp", "unsupported"),
            ("block-dhcp", "adopt"),
            ("orbit:instances-dhcp", "catalog"),
        ]
    );
}

#[test]
fn duplicate_tuple_and_single_family_any_on_dual_stack_are_refused() {
    // Opposite actions on the same tuple would collide on firewall_rules's unique index.
    let dup = json!({"rules": [
        live("deny", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "first", "v4"),
        live("allow", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "second", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&dup, &[], &[], &[51820])),
        [("first", "adopt"), ("second", "unsupported")]
    );

    // Dual-stack host (v6 rules present): adopting a v4-only `0.0.0.0/0` allow as `any` would silently open IPv6.
    let single_family = json!({"rules": [
        live("allow", "51820", "udp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit-hub-endpoint", "v4"),
        live("allow", "51820", "udp", "::/0", "::/0", None, "orbit-hub-endpoint", "v6"),
        live("allow", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "v4-only-pg", "v4"),
    ]});
    assert_eq!(
        classes(&sort(&single_family, &[], &[], &[51820])),
        [
            ("orbit-hub-endpoint", "floor"),
            ("v4-only-pg", "unsupported"),
        ]
    );
}

#[test]
fn a_live_rule_matching_a_failed_or_removing_record_is_refused_and_never_modelled() {
    // Row 1 `allow 5432/tcp` is active; row 2 `deny 5432/tcp from 203.0.113.0/24` ended `failed` after ufw applied it.
    // `firewall_policy::compute` renders only `provisioning` and `active`, so classifying the live deny as `row` would
    // drop it from the nftables table and open 5432 to 203.0.113.0/24. Both `failed` and `removing` records must refuse.
    for status in ["failed", "removing"] {
        let rows = [
            existing(1, "allow", "5432", "tcp", "any", "active"),
            existing(2, "deny", "5432", "tcp", "203.0.113.0/24", status),
        ];
        let fact = json!({"rules": [
            live("deny", "5432", "tcp", "203.0.113.0/24", "0.0.0.0/0", None, "orbit block", "v4"),
            live("allow", "5432", "tcp", "0.0.0.0/0", "0.0.0.0/0", None, "orbit pg", "v4"),
        ]});
        let sorted = sort(&fact, &[], &rows, &[51820]);
        assert_eq!(
            classes(&sorted),
            [("orbit block", "unsupported"), ("orbit pg", "row")],
            "{status}"
        );
        assert_eq!(
            sorted[0].note, "its record's last change failed",
            "{status}"
        );
        assert!(sorted[0].row.is_none(), "{status}");
    }
}

#[test]
fn source_of_strips_host_prefix_only_for_its_own_family() {
    assert_eq!(source_of("2001:db8::/32"), "2001:db8::/32");
    assert_eq!(source_of("2001:db8::1/128"), "2001:db8::1");
    assert_eq!(source_of("10.0.0.1/32"), "10.0.0.1");
    assert_eq!(source_of("10.0.0.0/24"), "10.0.0.0/24");
    assert_eq!(source_of("0.0.0.0/0"), "any");
    assert_eq!(source_of("::/0"), "any");
}
