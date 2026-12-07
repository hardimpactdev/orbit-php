use serde_json::json;

use super::*;
use crate::nft::Verdict as V;

#[expect(clippy::needless_pass_by_value, reason = "the tests read better with json! literals passed in")]
fn policy(mode: &str, input: serde_json::Value, forward: serde_json::Value) -> serde_json::Value {
    json!({"table": "orbit_firewall", "generation": 3, "mode": mode, "wireguard_interface": "orbit", "wireguard_ports": [51820], "input": input, "forward": forward})
}

#[expect(clippy::needless_pass_by_value, reason = "the tests read better with json! literals passed in")]
fn rule(extra: serde_json::Value) -> serde_json::Value {
    let mut r = json!({"comment": "orbit:x", "action": "accept"});
    r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    r
}

#[test]
fn the_policy_shape_is_checked_field_by_field() {
    let ok = |input: serde_json::Value, forward: serde_json::Value| Policy::from_input(&policy("enforce", input, forward)).is_ok();
    // Accepted.
    assert!(ok(json!([]), json!([])));
    assert!(ok(json!([rule(json!({"iifname": "orbit", "saddr": "10.45.0.0/24", "protocol": "tcp", "dport": "6000:6100"}))]), json!([])));
    assert!(ok(json!([rule(json!({"saddr": "fd00::/8", "daddr": "fd00::1"}))]), json!([])));
    assert!(ok(json!([]), json!([rule(json!({"oifname": "br-*", "not_iifname": ["docker0", "br-*"]}))])));
    assert!(ok(json!([]), json!([rule(json!({"action": "drop", "original": {"protocol": "tcp", "dport": "8080", "saddr": "203.0.113.0/24"}}))])));
    // Refused.
    for bad in [
        rule(json!({"comment": ""})),
        rule(json!({"comment": "has \"quote\""})),
        rule(json!({"comment": "x".repeat(97)})),
        rule(json!({"iifname": "much-too-long-name"})),
        rule(json!({"iifname": "bad name"})),
        rule(json!({"oifname": "eth0"})),
        rule(json!({"dport": "22"})),
        rule(json!({"protocol": "tcp", "dport": "0"})),
        rule(json!({"protocol": "tcp", "dport": "022"})),
        rule(json!({"protocol": "tcp", "dport": "9:9"})),
        rule(json!({"protocol": "tcp", "dport": "70000"})),
        rule(json!({"protocol": "icmp"})),
        rule(json!({"saddr": "10.45.0.1/24"})),
        rule(json!({"saddr": "10.45.0.0/"})),
        rule(json!({"saddr": "10.45.0.0/0"})),
        rule(json!({"saddr": "10.0.0.1", "daddr": "fd00::1"})),
        rule(json!({"original": {"protocol": "tcp", "dport": "80"}})),
        rule(json!({"unknown": 1})),
        rule(json!({"saddr": null})),
        rule(json!({"family": "ip6", "saddr": "10.0.0.0/8"})),
        rule(json!({"family": "inet"})),
    ] {
        let shown = bad.to_string();
        assert!(!ok(json!([bad]), json!([])), "{shown}");
    }
    let mut zero = policy("enforce", json!([]), json!([]));
    zero["generation"] = json!(0);
    assert!(Policy::from_input(&zero).is_err());
    let mut confirm = policy("enforce", json!([]), json!([]));
    confirm["confirm_seconds"] = json!(1);
    assert!(Policy::from_input(&confirm).is_err());
    confirm["confirm_seconds"] = json!(60);
    assert!(Policy::from_input(&confirm).is_ok());
    let mut interface = policy("enforce", json!([]), json!([]));
    interface["wireguard_interface"] = json!("wg*");
    assert!(Policy::from_input(&interface).is_err(), "no wildcard for the SSH interface");
    for table in ["", "Orbit", "1table", "with-dash", &"t".repeat(33)] {
        let mut bad = policy("enforce", json!([]), json!([]));
        bad["table"] = json!(table);
        assert!(Policy::from_input(&bad).is_err(), "{table}");
    }
}

#[test]
fn ports_and_cidrs_parse_only_canonical_forms() {
    assert_eq!(port_range("22"), Some((22, 22)));
    assert_eq!(port_range("1:65535"), Some((1, 65535)));
    for bad in ["", "0", "65536", "a", "5:4", "5:5", ":5", "5:", "1:2:3", "+5"] {
        assert_eq!(port_range(bad), None, "{bad}");
    }
    assert_eq!(cidr("10.0.0.0/8").map(|(_, b)| b), Some(8));
    assert_eq!(cidr("10.0.0.7").map(|(_, b)| b), Some(32));
    assert_eq!(cidr("fe80::/10").map(|(_, b)| b), Some(10));
    for bad in ["10.0.0.1/8", "10.0.0.0/33", "10.0.0.0/0", "fe80::1/10", "x", "10.0.0.0/08x", "10.0.0.0/-1"] {
        assert_eq!(cidr(bad), None, "{bad}");
    }
}

fn comments(rs: &Ruleset, chain: &str) -> Vec<String> {
    rs.rules.iter().filter(|r| r.chain == chain).map(|r| r.comment.clone()).collect()
}

#[test]
fn enforce_puts_the_floor_first_and_drops_by_policy() {
    let p = Policy::from_input(&policy(
        "enforce",
        json!([rule(json!({"comment": "orbit:wireguard-members", "iifname": "orbit"})), rule(json!({"comment": "orbit:deny", "action": "drop", "protocol": "tcp", "dport": "9000"}))]),
        json!([rule(json!({"comment": "orbit:docker", "oifname": "docker0"}))]),
    ))
    .unwrap();
    let rs = render(&p, &[51820, 51821]);
    assert_eq!(
        rs.chains,
        vec![
            Chain { name: "input".into(), base: Some((Hook::INPUT, 0, true)) },
            Chain { name: "forward".into(), base: Some((Hook::FORWARD, -1, true)) },
        ]
    );
    assert_eq!(rs.sets, vec![]);
    assert_eq!(
        comments(&rs, "input"),
        [
            "floor:loopback", "floor:established", "floor:invalid",
            "floor:icmp", "floor:icmp", "floor:icmp",
            "floor:icmpv6", "floor:icmpv6", "floor:icmpv6", "floor:icmpv6",
            "floor:dhcp", "floor:dhcpv6", "floor:ssh-wireguard",
            "floor:wireguard", "floor:wireguard",
            "orbit:wireguard-members", "orbit:deny",
        ]
    );
    assert_eq!(comments(&rs, "forward"), ["floor:established", "floor:invalid", "orbit:docker"]);
    let deny = rs.rules.iter().find(|r| r.comment == "orbit:deny").unwrap();
    assert_eq!(deny.exprs.last(), Some(&Expr::Verdict(V::Drop)));
    // SSH is allowed on the WireGuard interface only: the rule starts with iifname == "orbit".
    let ssh = rs.rules.iter().find(|r| r.comment == "floor:ssh-wireguard").unwrap();
    let mut name = vec![0u8; 16];
    name[..5].copy_from_slice(b"orbit");
    assert_eq!(&ssh.exprs[..2], &[meta(MetaKey::IIFNAME), cmp(CmpOp::EQ, name)]);
    assert_eq!(parse_table_comment(&rs.comment), Some((3, "enforce".into(), p.hash())));
}

#[test]
fn shadow_never_drops_and_records_what_it_would_drop() {
    let p = Policy::from_input(&policy("shadow", json!([rule(json!({"comment": "orbit:deny", "action": "drop"}))]), json!([]))).unwrap();
    let rs = render(&p, &[51820]);
    for chain in &rs.chains {
        if let Some((_, priority, drop)) = chain.base {
            assert_eq!((priority, drop), (5, false), "{}", chain.name);
        }
    }
    assert!(rs.rules.iter().all(|r| !r.exprs.contains(&Expr::Verdict(V::Drop))), "no rule drops in shadow");
    let deny = rs.rules.iter().find(|r| r.comment == "orbit:deny").unwrap();
    assert_eq!(deny.exprs.last(), Some(&Expr::Verdict(V::Goto("would_drop_input".into()))));
    assert_eq!(comments(&rs, "input").last().map(String::as_str), Some("policy"));
    assert_eq!(rs.sets.iter().map(|s| (s.name.as_str(), s.key_len())).collect::<Vec<_>>(), [
        ("would_drop4_input", 28),
        ("would_drop6_input", 40),
        ("would_drop4_forward", 28),
        ("would_drop6_forward", 40),
    ]);
    // Each record rule adds to its own set under that set's id.
    for r in rs.rules.iter().filter(|r| r.comment == "would-drop:record") {
        let Some(Expr::Dynset { set, set_id, sreg_key }) = r.exprs.iter().find(|e| matches!(e, Expr::Dynset { .. })) else {
            panic!("a record rule has a dynset");
        };
        let declared = rs.sets.iter().find(|s| &s.name == set).unwrap();
        assert_eq!((declared.id, *sreg_key), (*set_id, REG32));
        assert!(set.ends_with(&r.chain["would_drop_".len()..]));
    }
}

#[test]
fn a_rule_renders_its_matches_in_a_fixed_order() {
    let r: Rule = serde_json::from_value(rule(json!({
        "action": "drop", "iifname": "eth0", "not_iifname": ["br-*"], "saddr": "203.0.113.0/24", "protocol": "udp", "sport": "53", "dport": "1000:2000",
    })))
    .unwrap();
    let mut eth0 = vec![0u8; 16];
    eth0[..4].copy_from_slice(b"eth0");
    assert_eq!(matches(&r), vec![
        meta(MetaKey::IIFNAME), cmp(CmpOp::EQ, eth0),
        meta(MetaKey::IIFNAME), cmp(CmpOp::NEQ, b"br-".to_vec()),
        meta(MetaKey::NFPROTO), cmp(CmpOp::EQ, [2]),
        Expr::Payload { dreg: R, base: Base::NETWORK, offset: 12, len: 4 },
        Expr::Bitwise { reg: R, mask: vec![255, 255, 255, 0], xor: vec![0; 4] },
        cmp(CmpOp::EQ, vec![203, 0, 113, 0]),
        meta(MetaKey::L4PROTO), cmp(CmpOp::EQ, [17]),
        Expr::Payload { dreg: R, base: Base::TRANSPORT, offset: 0, len: 2 }, cmp(CmpOp::EQ, 53u16.to_be_bytes()),
        Expr::Payload { dreg: R, base: Base::TRANSPORT, offset: 2, len: 2 },
        cmp(CmpOp::GTE, 1000u16.to_be_bytes()), cmp(CmpOp::LTE, 2000u16.to_be_bytes()),
    ]);
}

#[test]
fn a_family_without_addresses_matches_that_family_only() {
    let r: Rule = serde_json::from_value(rule(json!({"family": "ip", "iifname": "orbitinst0", "protocol": "udp", "dport": "67"}))).unwrap();
    let e = matches(&r);
    assert_eq!(&e[2..4], &[meta(MetaKey::NFPROTO), cmp(CmpOp::EQ, [2])]);
    let with_address: Rule = serde_json::from_value(rule(json!({"family": "ip", "saddr": "10.0.0.0/8"}))).unwrap();
    assert_eq!(matches(&with_address).iter().filter(|x| **x == meta(MetaKey::NFPROTO)).count(), 1, "no second family match");
}

#[test]
fn a_container_rule_matches_the_original_tuple_after_dnat() {
    let o = Original { protocol: Protocol::Tcp, dport: "8080".into(), saddr: Some("198.51.100.7".into()) };
    let e = original(&o);
    assert_eq!(e[0], Expr::Ct { dreg: R, key: CtKey::STATUS, direction: None });
    assert!(e.contains(&Expr::Ct { dreg: R, key: CtKey::PROTO_DST, direction: Some(0) }));
    assert!(e.contains(&cmp(CmpOp::EQ, 8080u16.to_be_bytes())));
    assert!(e.contains(&Expr::Ct { dreg: R, key: CtKey::SRC_IP, direction: Some(0) }));
    assert_eq!(e.last(), Some(&cmp(CmpOp::EQ, vec![198, 51, 100, 7])), "a host address needs no mask");
}

#[test]
fn the_fallback_is_the_floor_alone_with_both_policies_drop() {
    let rs = fallback("orbit_firewall", "orbit", &[51820]);
    assert_eq!(parse_table_comment(&rs.comment), Some((0, "enforce".into(), "fallback".into())));
    assert!(rs.chains.iter().all(|c| c.base.is_some_and(|(_, _, drop)| drop)));
    assert!(rs.rules.iter().all(|r| r.comment.starts_with("floor:")));
}

#[test]
fn a_would_drop_key_decodes_to_its_flow() {
    let mut key = b"eth0".to_vec();
    key.resize(16, 0);
    key.extend_from_slice(&[203, 0, 113, 9, 6, 0, 0, 0, 0x23, 0x28, 0, 0]);
    assert_eq!(
        flow("input", Family::Four, &key),
        Some(Flow { chain: "input".into(), iifname: "eth0".into(), saddr: "203.0.113.9".into(), protocol: 6, dport: 9000 })
    );
    assert_eq!(flow("input", Family::Six, &key), None, "length must fit the family");
}

#[test]
fn the_hash_is_the_policys_identity() {
    let a = Policy::from_input(&policy("enforce", json!([]), json!([]))).unwrap();
    let mut b = a.clone();
    assert_eq!(a.hash(), b.hash());
    b.mode = Mode::Shadow;
    assert_ne!(a.hash(), b.hash());
    assert_eq!(a.hash().len(), 64);
}


#[test]
fn a_rule_reads_back_as_the_live_shape_it_was_written_from() {
    let written: Rule = serde_json::from_value(rule(json!({
        "action": "drop", "iifname": "eth0", "saddr": "203.0.113.0/24", "daddr": "10.45.0.2", "protocol": "udp", "sport": "53", "dport": "1000:2000",
    })))
    .unwrap();
    let mut exprs = matches(&written);
    exprs.push(Expr::Counter);
    exprs.push(Expr::Verdict(V::Drop));
    assert_eq!(describe("input", "orbit:rule-9", &exprs), Some(LiveRule {
        action: "deny".into(), protocol: "udp".into(), port: "1000:2000".into(), destination: "10.45.0.2".into(), source_port: "53".into(),
        source: "203.0.113.0/24".into(), direction: "in".into(), in_interface: Some("eth0".into()), out_interface: None,
        family: Some("v4".into()), comment: "orbit:rule-9".into(),
    }));
    let any: Rule = serde_json::from_value(rule(json!({"oifname": "br-*"}))).unwrap();
    let mut exprs = matches(&any);
    exprs.push(Expr::Verdict(V::Accept));
    let live = describe("forward", "orbit:x", &exprs).unwrap();
    assert_eq!((live.out_interface.as_deref(), live.direction.as_str(), live.port.as_str()), (Some("br-*"), "fwd", "any"));
}

#[test]
fn the_executors_own_rules_and_container_twins_are_not_live_rules() {
    let p = Policy::from_input(&policy("enforce", json!([]), json!([rule(json!({"comment": "orbit:rule-3", "original": {"protocol": "tcp", "dport": "8080"}}))]))).unwrap();
    let rs = render(&p, &[51820]);
    let described: Vec<_> = rs.rules.iter().filter_map(|r| describe(&r.chain, &r.comment, &r.exprs)).collect();
    assert!(described.is_empty(), "{described:?}");
}
