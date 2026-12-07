use serde_json::json;

use super::*;

fn row(id: i64, action: &str, port: &str, protocol: &str, source: &str) -> OperatorRow {
    OperatorRow {
        id,
        action: action.into(),
        port: port.into(),
        protocol: protocol.into(),
        source: Some(source.into()),
    }
}

#[expect(clippy::too_many_arguments, reason = "the catalog's own shape")]
fn desired(
    comment: &str,
    action: &str,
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
        action: action.into(),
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

fn comments(rules: &[serde_json::Value]) -> Vec<&str> {
    rules
        .iter()
        .map(|r| r["comment"].as_str().unwrap_or_default())
        .collect()
}

#[test]
fn operator_rules_take_firewall_rule_orders_placement() {
    // An address sits above an earlier CIDR it overlaps, a CIDR above an earlier anywhere; a later broader rule goes last.
    let rows = [
        row(1, "deny", "8080", "tcp", "any"),
        row(2, "allow", "8080", "tcp", "10.0.0.0/8"),
        row(3, "allow", "8080", "tcp", "10.1.2.3"),
        row(4, "allow", "1:65535", "any", "10.232.2.0/24"),
        row(5, "deny", "9000", "udp", "any"),
        row(6, "allow", "22", "udp", "10.9.9.9"),
    ];
    let ids: Vec<i64> = order(&rows).iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        [3, 4, 2, 1, 5, 6],
        "10.232.2.0/24 sits inside 10.0.0.0/8, so it goes above it too"
    );
}

#[test]
fn contains_is_strict_and_family_aware() {
    assert!(contains("any", "10.0.0.0/8"));
    assert!(contains("10.0.0.0/8", "10.1.0.0/16"));
    assert!(contains("10.0.0.0/8", "10.1.2.3"));
    assert!(!contains("10.0.0.0/8", "10.0.0.0/8"), "strict");
    assert!(!contains("10.1.0.0/16", "10.0.0.0/8"));
    assert!(!contains("10.0.0.0/8", "fd00::1"));
    assert!(!contains("10.0.0.0/8", "any"));
    assert!(contains("fd00::/8", "fd12::1"));
}

#[test]
fn managed_pairs_come_before_broad_allows_and_operator_rules_before_both() {
    let catalog = [
        desired(
            "orbit:wireguard-members",
            "allow",
            "in",
            "any",
            "10.45.0.2",
            "any",
            "any",
            Some("orbit"),
        ),
        desired(
            "orbit:gateway-nats",
            "allow",
            "in",
            "any",
            "any",
            "4222",
            "tcp",
            Some("orbit"),
        ),
        desired(
            "orbit:proof-seed",
            "allow",
            "in",
            "10.45.0.1",
            "10.45.0.2",
            "8444",
            "tcp",
            Some("orbit"),
        ),
        desired(
            "orbit:proof-seed-deny",
            "deny",
            "in",
            "any",
            "10.45.0.2",
            "8444",
            "tcp",
            Some("orbit"),
        ),
    ];
    let (input, forward) = rules(
        &catalog,
        &[row(7, "allow", "6000", "tcp", "198.51.100.0/24")],
    )
    .unwrap();
    assert_eq!(
        comments(&input),
        [
            "orbit:rule-7",
            "orbit:proof-seed",
            "orbit:proof-seed-deny",
            "orbit:wireguard-members",
            "orbit:gateway-nats"
        ],
        "wireguard-members is broad: it must not guard the deny, or it would open what the deny closes"
    );
    assert_eq!(input[2]["action"], "drop");
    assert_eq!(
        input[1],
        json!({"comment": "orbit:proof-seed", "action": "accept", "iifname": "orbit", "saddr": "10.45.0.1", "daddr": "10.45.0.2", "protocol": "tcp", "dport": "8444"})
    );
    // wireguard-members: no address of its own source, a destination, every port and protocol.
    assert_eq!(
        input[3],
        json!({"comment": "orbit:wireguard-members", "action": "accept", "iifname": "orbit", "daddr": "10.45.0.2"})
    );
    assert_eq!(
        comments(&forward),
        [
            "orbit:rule-7",
            "orbit:docker-bridges",
            "orbit:docker-bridges",
            "orbit:docker-bridges",
            "orbit:docker-bridges"
        ],
        "a published port, then the hand-off to Docker's bridges"
    );
    assert_eq!(
        forward[0],
        json!({"comment": "orbit:rule-7", "action": "accept", "not_iifname": ["docker0", "br-*"],
               "original": {"protocol": "tcp", "dport": "6000", "saddr": "198.51.100.0/24"}})
    );
}

#[test]
fn any_protocol_with_a_port_renders_both_and_a_v4_rule_without_addresses_names_its_family() {
    let mut dhcp = desired(
        "orbit:instances-dhcp",
        "allow",
        "in",
        "any",
        "any",
        "67",
        "udp",
        Some("orbitinst0"),
    );
    dhcp.source_port = "68".into();
    let both = desired("orbit:x", "allow", "in", "any", "any", "53", "any", None);
    let (input, _) = rules(&[dhcp, both], &[row(2, "deny", "7000:7100", "any", "any")]).unwrap();
    assert_eq!(
        comments(&input),
        [
            "orbit:rule-2",
            "orbit:rule-2",
            "orbit:instances-dhcp",
            "orbit:x",
            "orbit:x"
        ]
    );
    assert_eq!(
        (input[0]["protocol"].as_str(), input[1]["protocol"].as_str()),
        (Some("tcp"), Some("udp"))
    );
    assert_eq!(input[0]["dport"], "7000:7100");
    assert!(input[0].get("saddr").is_none(), "any is no match");
    assert_eq!(
        input[2],
        json!({"comment": "orbit:instances-dhcp", "action": "accept", "family": "ip", "iifname": "orbitinst0", "protocol": "udp", "sport": "68", "dport": "67"})
    );
}

#[test]
fn a_forward_catalog_rule_lands_on_the_forward_hook_before_the_docker_hand_off() {
    let mut peers = desired(
        "orbit:vpn-peer-forwarding",
        "allow",
        "fwd",
        "10.44.0.0/24",
        "10.44.0.0/24",
        "any",
        "any",
        Some("orbit"),
    );
    peers.out_interface = Some("orbit".into());
    let (input, forward) = rules(&[peers], &[]).unwrap();
    assert!(input.is_empty());
    assert_eq!(
        forward[0],
        json!({"comment": "orbit:vpn-peer-forwarding", "action": "accept", "iifname": "orbit", "oifname": "orbit", "saddr": "10.44.0.0/24", "daddr": "10.44.0.0/24"})
    );
    assert_eq!(forward.len(), 5);
}

#[test]
fn a_rule_the_policy_cannot_express_is_reported() {
    let odd = desired("orbit:odd", "limit", "in", "any", "any", "22", "tcp", None);
    assert!(rules(&[odd], &[]).is_err());
    let out = desired("orbit:out", "allow", "out", "any", "any", "22", "tcp", None);
    assert!(rules(&[out], &[]).is_err());
}

#[test]
fn the_content_hash_ignores_nothing_but_the_generation() {
    let (a, hash_a) = content(Mode::Enforce, None, &[51820], vec![], vec![]);
    let (_, hash_b) = content(Mode::Shadow, None, &[51820], vec![], vec![]);
    let (_, hash_c) = content(
        Mode::Enforce,
        Some(CONFIRM_SECONDS),
        &[51820],
        vec![],
        vec![],
    );
    assert_ne!(hash_a, hash_b);
    assert_ne!(hash_a, hash_c);
    assert!(a.get("generation").is_none());
    assert_eq!(a["table"], TABLE);
}

#[test]
fn removing_an_any_protocol_operator_rule_drops_both_protocols_while_keeping_a_role_protocol() {
    // On nftables, every apply renders the full table from the role catalog plus `provisioning`/`active` operator rows
    // (a row marked `removing` is excluded). When a role owns only `443/tcp` and an `any`-protocol operator rule on `443`
    // is removed, both `orbit:rule-7` lines (`tcp` and `udp`) vanish and the role's `443/tcp` rule stays intact — so
    // `443/udp` is never left open behind the deleted record.
    let role_tcp = desired(
        "orbit:web-https",
        "allow",
        "in",
        "any",
        "any",
        "443",
        "tcp",
        None,
    );
    let operator_any = row(7, "allow", "443", "any", "any");

    let (before_in, before_fwd) = rules(std::slice::from_ref(&role_tcp), &[operator_any]).unwrap();
    assert_eq!(
        comments(&before_in),
        ["orbit:rule-7", "orbit:rule-7", "orbit:web-https"]
    );
    assert_eq!(before_in[0]["protocol"], "tcp");
    assert_eq!(before_in[1]["protocol"], "udp");
    assert_eq!(
        before_fwd
            .iter()
            .filter(|r| r["comment"] == "orbit:rule-7")
            .count(),
        2
    );

    // After marking row 7 `removing`, `operator_rows` excludes it.
    let (after_in, after_fwd) = rules(&[role_tcp], &[]).unwrap();
    assert_eq!(comments(&after_in), ["orbit:web-https"]);
    assert_eq!(after_in[0]["protocol"], "tcp");
    assert!(!after_in.iter().any(|r| r["protocol"] == "udp"));
    assert!(!after_fwd.iter().any(|r| r["comment"] == "orbit:rule-7"));
}
