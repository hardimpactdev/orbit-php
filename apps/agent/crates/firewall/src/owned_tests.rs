//! Rules owned by their exact comment, and `ufw.rule.list`, against a double of ufw's record files. The real ufw runs are
//! in the pull request's proof.

use std::cell::{Cell, RefCell};
use std::net::IpAddr;

use serde_json::{json, Value};

use super::owned::{exact_comment, MAX_COMMENT_BYTES, MAX_RULES, UFW_WORDS};
use super::{ensure_rule, rule_list, Failure, IpFamily, Ufw};

/// ufw's two record files; each write switches them to the next scripted state.
struct Records {
    files: RefCell<[String; 2]>,
    next: RefCell<Vec<[String; 2]>>,
    active: Cell<bool>,
    ipv6: Cell<bool>,
    applied: RefCell<Vec<String>>,
}

impl Records {
    fn new(four: &[&str], six: &[&str]) -> Self {
        Self {
            files: RefCell::new([file(four), file(six)]),
            next: RefCell::new(Vec::new()),
            active: Cell::new(true),
            ipv6: Cell::new(true),
            applied: RefCell::new(Vec::new()),
        }
    }

    fn then(self, four: &[&str], six: &[&str]) -> Self {
        self.next.borrow_mut().push([file(four), file(six)]);
        self
    }
}

fn file(records: &[&str]) -> String {
    let body = records.iter().map(|record| format!("\n{record}\n-A ufw-user-input -j ACCEPT\n")).collect::<Vec<_>>().concat();
    format!("*filter\n### RULES ###\n{body}\n### END RULES ###\nCOMMIT\n")
}

fn hex(text: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    String::from_utf8(text.bytes().flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]]).collect()).expect("hex")
}

fn with(record: &str, comment: &str) -> String {
    format!("{record} comment={}", hex(comment))
}

impl Ufw for Records {
    fn status(&self) -> Result<String, Failure> {
        Ok(if self.active.get() { "Status: active\n" } else { "Status: inactive\n" }.to_owned())
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        Ok(self.files.borrow()[usize::from(family == IpFamily::Six)].clone())
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        Ok(self.ipv6.get())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        self.applied.borrow_mut().push(args.join(" "));
        let mut next = self.next.borrow_mut();
        if !next.is_empty() {
            *self.files.borrow_mut() = next.remove(0);
        }
        Ok(())
    }
}

const T3: &str = "### tuple ### route:allow tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_br0";
const DATABASE: &str = "### tuple ### allow tcp 5432 10.44.0.1 any 10.253.0.12 in_br0";
const SSH4: &str = "### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in_br0";
const SSH6: &str = "### tuple ### allow tcp 22 ::/0 any ::/0 in_br0";

fn t3(ensure: &str) -> Value {
    json!({"action": "allow", "route": true, "interface_in": "wg0", "interface_out": "br0", "source": "any",
        "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "acme:x-12-t3", "ensure": ensure})
}

fn ssh(ensure: &str) -> Value {
    json!({"action": "allow", "interface_in": "br0", "source": "any", "port": "22", "protocol": "tcp",
        "comment": "acme:ssh", "ensure": ensure})
}

#[test]
fn the_t3_route_rule_is_added_with_its_exact_comment_and_a_repeat_changes_nothing() {
    let owned = with(T3, "acme:x-12-t3");
    let ufw = Records::new(&[], &[]).then(&[&owned], &[]);
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        ["route allow in on wg0 out on br0 from any to 10.253.0.12 port 3773 proto tcp comment acme:x-12-t3"]
    );
    assert_eq!(ensure_rule(&ufw, &t3("present")), Ok(0));
    // A delete that leaves the record fails the read-back.
    assert_eq!(ensure_rule(&ufw, &t3("absent")), Err(Failure::from("firewall.remove_verify_failed")));
    assert_eq!(ufw.applied.borrow().last().map(String::as_str), Some("--force route delete allow in on wg0 out on br0 from any to 10.253.0.12 port 3773 proto tcp comment acme:x-12-t3"));
}

#[test]
fn a_foreign_record_with_the_same_traffic_refuses_before_any_write_whatever_its_action_log_or_comment() {
    for foreign in [
        with("### tuple ### route:deny tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_br0", "operator"),
        with("### tuple ### route:allow_log tcp 3773 10.253.0.12 any 0.0.0.0/0 in_wg0!out_br0", "acme:x-12-t3"),
        with(T3, "acme:x-12-t3\nmore"),
        with(T3, "acme:x-120-t3"),
        T3.to_owned(),
    ] {
        let ufw = Records::new(&[&foreign], &[]);
        for ensure in ["present", "absent"] {
            assert_eq!(ensure_rule(&ufw, &t3(ensure)), Err(Failure::from("firewall.rule_foreign")), "{foreign} {ensure}");
        }
        assert_eq!(*ufw.applied.borrow(), Vec::<String>::new());
    }
}

#[test]
fn an_exact_untagged_input_rule_converges_and_keeps_a_narrower_rule() {
    let rule = "### tuple ### allow tcp 3000 0.0.0.0/0 any 10.44.0.1 in";
    let narrower = with("### tuple ### allow tcp 3000 10.44.0.2 any 10.44.0.1 in_eth0", "operator");
    let ufw = Records::new(&[&narrower], &[]).then(&[&narrower, rule], &[]).then(&[&narrower], &[]);
    let mut order = json!({
        "action": "allow", "route": false, "source": "10.44.0.1", "destination": "any",
        "port": "3000", "protocol": "tcp", "comment": "", "ensure": "present"
    });
    assert_eq!(ensure_rule(&ufw, &order), Ok(1));
    assert_eq!(ensure_rule(&ufw, &order), Ok(0));
    order["ensure"] = json!("absent");
    assert_eq!(ensure_rule(&ufw, &order), Ok(1));
    assert_eq!(ensure_rule(&ufw, &order), Ok(0));
    assert_eq!(*ufw.applied.borrow(), [
        "allow from 10.44.0.1 to any port 3000 proto tcp",
        "--force delete allow from 10.44.0.1 to any port 3000 proto tcp",
    ]);
}

#[test]
fn an_untagged_input_rule_refuses_a_tagged_counterpart_and_broader_shapes() {
    let tagged = with("### tuple ### allow tcp 3000 0.0.0.0/0 any 10.44.0.1 in", "operator");
    let ufw = Records::new(&[&tagged], &[]);
    let order = json!({
        "action": "allow", "route": false, "source": "10.44.0.1", "destination": "any",
        "port": "3000", "protocol": "tcp", "comment": "", "ensure": "absent"
    });
    assert_eq!(ensure_rule(&ufw, &order), Err(Failure::from("firewall.rule_foreign")));
    for (field, value) in [
        ("source", json!("any")),
        ("source", json!("10.44.0.0/24")),
        ("destination", json!("10.44.0.2")),
        ("action", json!("deny")),
        ("route", json!(true)),
        ("interface_in", json!("eth0")),
        ("protocol", json!("udp")),
        ("position", json!(1)),
    ] {
        let mut malformed = order.clone();
        malformed[field] = value;
        assert_eq!(ensure_rule(&ufw, &malformed), Err(Failure::from("firewall.input_invalid")), "{field}");
    }
    assert!(ufw.applied.borrow().is_empty());
}

#[test]
fn a_route_rule_and_an_input_rule_are_different_traffic() {
    let route = with("### tuple ### route:allow tcp 80 10.44.0.1 any 10.253.0.12 in_br0", "acme:x-12-web");
    let input = with("### tuple ### allow tcp 80 10.44.0.1 any 10.253.0.12 in_br0", "operator");
    let ufw = Records::new(&[&route, &input], &[]).then(&[&input], &[]);
    let mut absent = json!({"action": "allow", "route": true, "interface_in": "br0", "source": "10.253.0.12",
        "destination": "10.44.0.1", "port": "80", "protocol": "tcp", "comment": "acme:x-12-web", "ensure": "absent"});
    assert_eq!(ensure_rule(&ufw, &absent), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["--force route delete allow in on br0 from 10.253.0.12 to 10.44.0.1 port 80 proto tcp comment acme:x-12-web"]);
    absent["route"] = json!(false);
    absent["comment"] = json!("acme:x-12-input");
    assert_eq!(ensure_rule(&ufw, &absent), Err(Failure::from("firewall.rule_foreign")));
}

#[test]
fn absent_deletes_its_own_record_on_an_inactive_firewall_and_present_refuses_there() {
    let owned = with(DATABASE, "acme:x-12-database");
    let ufw = Records::new(&[&owned], &[]).then(&[], &[]);
    ufw.active.set(false);
    let input = json!({"action": "allow", "interface_in": "br0", "source": "10.253.0.12", "destination": "10.44.0.1",
        "port": "5432", "protocol": "tcp", "comment": "acme:x-12-database", "ensure": "absent"});
    let mut present = input.clone();
    present["ensure"] = json!("present");
    assert_eq!(ensure_rule(&ufw, &present), Err(Failure::from("firewall.backend_inactive")));
    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["--force delete allow in on br0 from 10.253.0.12 to 10.44.0.1 port 5432 proto tcp comment acme:x-12-database"]);
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
}

#[test]
fn a_rule_from_and_to_anywhere_adds_and_deletes_each_family_on_its_own() {
    let (four, six) = (with(SSH4, "acme:ssh"), with(SSH6, "acme:ssh"));
    // A lost IPv6 half is added alone.
    let ufw = Records::new(&[&four], &[]).then(&[&four], &[&six]);
    assert_eq!(ensure_rule(&ufw, &ssh("present")), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["allow in on br0 from ::/0 to ::/0 port 22 proto tcp comment acme:ssh"]);
    assert_eq!(ensure_rule(&ufw, &ssh("present")), Ok(0));
    // A new rule adds both families, each on its own.
    let both = Records::new(&[], &[]).then(&[&four], &[]).then(&[&four], &[&six]);
    assert_eq!(ensure_rule(&both, &ssh("present")), Ok(2));
    assert_eq!(
        *both.applied.borrow(),
        [
            "allow in on br0 from 0.0.0.0/0 to 0.0.0.0/0 port 22 proto tcp comment acme:ssh",
            "allow in on br0 from ::/0 to ::/0 port 22 proto tcp comment acme:ssh"
        ]
    );
    // A half that is not added fails the read-back.
    let stuck = Records::new(&[&four], &[]).then(&[&four], &[]);
    assert_eq!(ensure_rule(&stuck, &ssh("present")), Err(Failure::from("firewall.verify_failed")));
    // Without IPv6 in ufw, the IPv4 record is the whole rule.
    let four_only = Records::new(&[&four], &[]);
    four_only.ipv6.set(false);
    assert_eq!(ensure_rule(&four_only, &ssh("present")), Ok(0));
    // Absent deletes the half that is left alone, on an inactive firewall too.
    let half = Records::new(&[], &[&six]).then(&[], &[]);
    half.active.set(false);
    assert_eq!(ensure_rule(&half, &ssh("absent")), Ok(1));
    assert_eq!(*half.applied.borrow(), ["--force delete allow in on br0 from ::/0 to ::/0 port 22 proto tcp comment acme:ssh"]);
}

#[test]
fn the_list_answers_tuples_and_marks_every_other_shape_unaddressable_without_failing() {
    let records = [
        with(T3, "acme:x-12-t3"),
        with("### tuple ### route:allow tcp 3773 10.253.0.120 any 0.0.0.0/0 in_wg0!out_br0", "acme:x-120-t3"),
        with(DATABASE, "acme:x-12-database"),
        with(SSH4, "acme:x-12-ssh"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 10.0.0.0/8 OpenSSH - in", "acme:x-12-app"),
        with("### tuple ### allow tcp 80,443 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-ports"),
        with("### tuple ### allow vrrp any 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-vrrp"),
        with("### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 in_wg+", "acme:x-12-wildcard"),
        with("### tuple ### reject tcp 25 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-reject"),
        with("### tuple ### allow_log tcp 81 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-log"),
        with("### tuple ### allow tcp 82 0.0.0.0/0 any 0.0.0.0/0 in", "acme:x-12-x\nsecond line"),
        with("### tuple ### allow tcp 22 0.0.0.0/0 any 0.0.0.0/0 in", "operator"),
    ];
    let four: Vec<&str> = records.iter().map(String::as_str).collect();
    let six = [with(SSH6, "acme:x-12-ssh"), with("### tuple ### allow tcp 8080 ::/0 any 2001:db8::/64 in", "acme:x-12-net6")];
    let six: Vec<&str> = six.iter().map(String::as_str).collect();
    let ufw = Records::new(&four, &six);
    ufw.active.set(false);
    let listed = serde_json::to_value(rule_list(&ufw, &json!({"comment_prefix": "acme:x-12-"})).expect("list")).expect("json");
    let unaddressable = |comment: &str| json!({"unaddressable": true, "comment": comment});
    assert_eq!(
        listed,
        json!({"rules": [
            {"route": true, "action": "allow", "interface_in": "wg0", "interface_out": "br0", "source": "any",
                "destination": "10.253.0.12", "port": "3773", "protocol": "tcp", "comment": "acme:x-12-t3"},
            {"route": false, "action": "allow", "interface_in": "br0", "source": "10.253.0.12", "destination": "10.44.0.1",
                "port": "5432", "protocol": "tcp", "comment": "acme:x-12-database"},
            {"route": false, "action": "allow", "interface_in": "br0", "source": "any", "destination": "any",
                "port": "22", "protocol": "tcp", "comment": "acme:x-12-ssh"},
            unaddressable("acme:x-12-app"),
            unaddressable("acme:x-12-ports"),
            unaddressable("acme:x-12-vrrp"),
            unaddressable("acme:x-12-wildcard"),
            unaddressable("acme:x-12-reject"),
            unaddressable("acme:x-12-log"),
            unaddressable("acme:x-12-x\nsecond line"),
            {"route": false, "action": "allow", "source": "2001:db8::/64", "destination": "any",
                "port": "8080", "protocol": "tcp", "comment": "acme:x-12-net6"},
        ]})
    );
    assert_eq!(*ufw.applied.borrow(), Vec::<String>::new(), "the list changes nothing");
}

#[test]
fn the_empty_prefix_only_lists_untagged_rules() {
    let owned = with("### tuple ### allow tcp 9102 0.0.0.0/0 any 10.44.0.7 in", "orbit:metrics-cadvisor");
    let records = Records::new(&["### tuple ### allow tcp 9100 0.0.0.0/0 any 10.44.0.7 in", &owned], &[]);
    let listed = serde_json::to_value(rule_list(&records, &json!({"comment_prefix": ""})).expect("list")).expect("json");
    assert_eq!(listed, json!({"rules": [{
        "route": false, "action": "allow", "source": "10.44.0.7", "destination": "any", "port": "9100", "protocol": "tcp", "comment": ""
    }]}));
}

#[test]
fn the_list_refuses_a_bad_prefix_and_too_many_rules() {
    let ufw = Records::new(&[], &[]);
    for input in [
        json!({"comment_prefix": "acme:x'"}),
        json!({"comment_prefix": "acme:x\n"}),
        json!({"comment_prefix": "acme#"}),
        json!({"comment_prefix": "a".repeat(256)}),
        json!({}),
        json!({"comment_prefix": "acme:", "x": 1}),
    ] {
        assert_eq!(rule_list(&ufw, &input).map(|listed| listed.rules), Err(Failure::from("firewall.input_invalid")), "{input}");
    }
    let many: Vec<String> =
        (1..=MAX_RULES + 1).map(|port| with(&format!("### tuple ### allow tcp {port} 0.0.0.0/0 any 0.0.0.0/0 in"), &format!("acme:many-{port}"))).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let ufw = Records::new(&refs, &[]);
    assert_eq!(rule_list(&ufw, &json!({"comment_prefix": "acme:many-"})).map(|listed| listed.rules), Err(Failure::from("firewall.output_too_large")));
    let ufw = Records::new(&refs[..MAX_RULES], &[]);
    assert_eq!(rule_list(&ufw, &json!({"comment_prefix": "acme:many-"})).map(|listed| listed.rules.len()), Ok(MAX_RULES));
}

#[test]
fn out_of_scope_and_null_inputs_refuse_before_any_read_or_write() {
    struct Untouched;
    impl Ufw for Untouched {
        fn status(&self) -> Result<String, Failure> {
            Err(Failure::from("test.read"))
        }
        fn records(&self, _: IpFamily) -> Result<String, Failure> {
            Err(Failure::from("test.read"))
        }
        fn ipv6(&self) -> Result<bool, Failure> {
            Err(Failure::from("test.read"))
        }
        fn apply(&self, _: &[String]) -> Result<(), Failure> {
            Err(Failure::from("test.write"))
        }
    }
    for change in [
        json!({"comment": ""}),
        json!({"comment": "acme:x-12-it's"}),
        json!({"comment": "acme:x-12-\"t3\""}),
        json!({"comment": "acme:x-12-#t3"}),
        json!({"comment": "acme:x-12-t3\nmore"}),
        json!({"comment": "acme:x-12-\u{e9}"}),
        json!({"comment": "a".repeat(256)}),
        json!({"comment": "log"}),
        json!({"comment": "log-all"}),
        json!({"comment": "in"}),
        json!({"comment": "OUT"}),
        json!({"comment": "delete"}),
        json!({"comment": "acme:x-12-traffic out on WAN"}),
        json!({"comment": "acme:x-12-traffic in production"}),
        json!({"comment": "acme:x-12 t3"}),
        json!({"comment": "acme:x-12-t3\t"}),
        json!({"comment": "--rootdir=/tmp"}),
        json!({"comment": "--datadir=/tmp"}),
        json!({"comment": "-x"}),
        json!({"action": "deny"}),
        json!({"action": "reject"}),
        json!({"action": "limit"}),
        json!({"log": "log"}),
        json!({"direction": "out"}),
        json!({"source_port": "1000"}),
        json!({"destination_app": "OpenSSH"}),
        json!({"port": "1000:2000"}),
        json!({"port": "80,443"}),
        json!({"port": "any"}),
        json!({"port": "03773"}),
        json!({"protocol": "any"}),
        json!({"protocol": "vrrp"}),
        json!({"interface_in": "wg+"}),
        json!({"interface_in": "-wg0"}),
        json!({"interface_in": null}),
        json!({"interface_out": null}),
        json!({"route": null}),
        json!({"route": "yes"}),
        json!({"route": false}),
        json!({"interface_in": null, "interface_out": "br0"}),
        json!({"destination": null}),
        json!({"destination": "10.253.0.1/24"}),
        json!({"destination": "10.253.0.0/33"}),
        json!({"destination": "0.0.0.0/0"}),
        json!({"destination": "10.44.0.128/025"}),
        json!({"source": "10.44.0.1/32"}),
        json!({"position": 0}),
        json!({"position": null}),
        json!({"position": 1}),
        json!({"destination": "2001:DB8::1"}),
        json!({"destination": "2001:db8::1", "source": "10.0.0.1"}),
        json!({"retain": true, "ensure": "absent"}),
        json!({"argv": ["--force"]}),
    ] {
        let mut input = t3("present");
        for (key, value) in change.as_object().expect("object") {
            input[key] = value.clone();
        }
        if change.get("interface_in").is_some_and(Value::is_null) && change.get("interface_out").is_some() {
            input.as_object_mut().expect("object").remove("interface_in");
        }
        assert_eq!(ensure_rule(&Untouched, &input), Err(Failure::from("firewall.input_invalid")), "{change}");
    }
}

#[test]
fn the_positional_legacy_forms_still_read_without_the_new_fields() {
    struct Table;
    impl Ufw for Table {
        fn status(&self) -> Result<String, Failure> {
            Ok("Status: active\n\n     To                         Action      From\n     --                         ------      ----\n".to_owned())
        }
        fn records(&self, _: IpFamily) -> Result<String, Failure> {
            Err(Failure::from("test.records_unexpected"))
        }
        fn ipv6(&self) -> Result<bool, Failure> {
            Err(Failure::from("test.records_unexpected"))
        }
        fn apply(&self, _: &[String]) -> Result<(), Failure> {
            Ok(())
        }
    }
    assert_eq!(ensure_rule(&Table, &json!(["allow", "22", "tcp", "any", "orbit", "absent"])), Ok(0));
    assert_eq!(ensure_rule(&Table, &json!(["allow", "22", "tcp", "any", "orbit", "absent", true])), Ok(0));
    assert_eq!(ensure_rule(&Table, &json!(["allow", "22", "tcp", "any", "orbit", "absent", false])), Ok(0));
    // A tuple field selects the comment-owned form, which reads ufw's records instead of its numbered table.
    assert_eq!(
        ensure_rule(&Table, &json!({"action": "allow", "port": "22", "protocol": "tcp", "source": "any", "comment": "acme:ssh",
            "ensure": "absent", "destination": "any"})),
        Err(Failure::from("test.records_unexpected"))
    );
}

#[test]
fn addresses_compare_as_parsed_values_as_ufw_rewrites_them() {
    // ufw keeps the IPv6 address `::c000:201` as `::192.0.2.1`.
    let kept = "### tuple ### allow tcp 5432 ::192.0.2.1 any ::/0 in_br0";
    let input = json!({"action": "allow", "interface_in": "br0", "source": "any", "destination": "::c000:201", "port": "5432",
        "protocol": "tcp", "comment": "acme:x-12-v6", "ensure": "present"});
    let ours = with(kept, "acme:x-12-v6");
    let ufw = Records::new(&[], &[&ours]).then(&[], &[]);
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
    let listed = serde_json::to_value(rule_list(&ufw, &json!({"comment_prefix": "acme:x-12-"})).expect("list")).expect("json");
    assert_eq!(listed["rules"][0]["destination"], json!("::c000:201"));
    let mut absent = input.clone();
    absent["ensure"] = json!("absent");
    assert_eq!(ensure_rule(&ufw, &absent), Ok(1));
    // An operator's record of the same address refuses before any write.
    let foreign = with(kept, "operator");
    let ufw = Records::new(&[], &[&foreign]);
    assert_eq!(ensure_rule(&ufw, &input), Err(Failure::from("firewall.rule_foreign")));
    assert_eq!(ensure_rule(&ufw, &absent), Err(Failure::from("firewall.rule_foreign")));
    assert_eq!(*ufw.applied.borrow(), Vec::<String>::new());
}

#[test]
fn without_usable_ipv6_ufw_manages_ipv4_alone_and_its_ipv6_records_are_not_read() {
    let (four, six) = (with(SSH4, "acme:ssh"), with(SSH6, "acme:ssh"));
    // A new rule from and to anywhere is the IPv4 record alone, and a repeat changes nothing.
    let new = Records::new(&[], &[]).then(&[&four], &[]);
    new.ipv6.set(false);
    assert_eq!(ensure_rule(&new, &ssh("present")), Ok(1));
    assert_eq!(*new.applied.borrow(), ["allow in on br0 from 0.0.0.0/0 to 0.0.0.0/0 port 22 proto tcp comment acme:ssh"]);
    assert_eq!(ensure_rule(&new, &ssh("present")), Ok(0));
    // After a dual-family add, with IPv6 no longer usable: absent deletes the IPv4 half and is done, as `ufw delete` is.
    let both = Records::new(&[&four], &[&six]).then(&[], &[&six]);
    both.ipv6.set(false);
    both.active.set(false);
    assert_eq!(ensure_rule(&both, &ssh("absent")), Ok(1));
    assert_eq!(*both.applied.borrow(), ["--force delete allow in on br0 from 0.0.0.0/0 to 0.0.0.0/0 port 22 proto tcp comment acme:ssh"]);
    assert_eq!(ensure_rule(&both, &ssh("absent")), Ok(0));
    assert_eq!(rule_list(&both, &json!({"comment_prefix": "acme:"})).map(|listed| listed.rules.len()), Ok(0));
}

#[test]
fn a_comment_or_prefix_is_one_plain_token_and_never_a_word_ufw_reads_as_syntax() {
    assert_eq!(UFW_WORDS.len(), 50);
    let ufw = Records::new(&[], &[]);
    for word in UFW_WORDS {
        for text in [(*word).to_owned(), word.to_uppercase()] {
            assert!(!exact_comment(&text), "{text}");
            let mut input = t3("present");
            input["comment"] = json!(text);
            assert_eq!(ensure_rule(&ufw, &input), Err(Failure::from("firewall.input_invalid")), "{text}");
            assert_eq!(rule_list(&ufw, &json!({"comment_prefix": text})).map(|listed| listed.rules), Err(Failure::from("firewall.input_invalid")), "{text}");
        }
    }
    assert_eq!(*ufw.applied.borrow(), Vec::<String>::new());
    // A word inside a token is plain data: ufw reads the whole argv element as the comment.
    for text in ["acme:x-12-t3", "orbit:instance-12-node-service-10.44.0.11-8094", "acme:x-12-log", "in:x", "a/b_c.d", &"a".repeat(MAX_COMMENT_BYTES)] {
        assert!(exact_comment(text), "{text}");
    }
}

/// One rule the live double keeps, in the order ufw numbers: every IPv4 rule, then every IPv6 rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Placed {
    action: String,
    protocol: String,
    port: String,
    /// `any`, one address, or one CIDR, as the order names it.
    source: String,
    destination: String,
    interface: Option<String>,
    comment: String,
    family: IpFamily,
}

impl Placed {
    fn line(&self) -> String {
        let interfaces = self.interface.as_ref().map_or_else(|| "in".to_owned(), |name| format!("in_{name}"));
        format!(
            "### tuple ### {} {} {} {} any {} {} comment={}",
            self.action,
            self.protocol,
            self.port,
            stored(&self.destination, self.family),
            stored(&self.source, self.family),
            interfaces,
            hex(&self.comment)
        )
    }
}

fn stored(side: &str, family: IpFamily) -> String {
    if side != "any" {
        return side.to_owned();
    }
    match family {
        IpFamily::Six => "::/0".to_owned(),
        IpFamily::Four => "0.0.0.0/0".to_owned(),
    }
}

/// ufw's rule list for the placed form. `apply` inserts, appends and deletes the way ufw does for one rule per tuple.
struct Live {
    v4: RefCell<Vec<Placed>>,
    v6: RefCell<Vec<Placed>>,
    active: Cell<bool>,
    ipv6: Cell<bool>,
    applied: RefCell<Vec<String>>,
    calls: Cell<usize>,
    /// Fail the nth `apply` and leave the list as it was.
    fail_at: Cell<Option<usize>>,
}

impl Live {
    fn new() -> Self {
        Self {
            v4: RefCell::new(Vec::new()),
            v6: RefCell::new(Vec::new()),
            active: Cell::new(true),
            ipv6: Cell::new(false),
            applied: RefCell::new(Vec::new()),
            calls: Cell::new(0),
            fail_at: Cell::new(None),
        }
    }

    fn rules(&self) -> Vec<Placed> {
        self.v4.borrow().iter().chain(self.v6.borrow().iter()).cloned().collect()
    }

    fn family_of(from: &str, to: &str) -> IpFamily {
        if from.contains(':') || to.contains(':') { IpFamily::Six } else { IpFamily::Four }
    }

    fn token<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
        args.iter().position(|arg| arg == key).and_then(|index| args.get(index + 1)).map(String::as_str)
    }

    fn mutate(&self, args: &[String]) -> Result<(), Failure> {
        let action = args.iter().find(|arg| *arg == "allow" || *arg == "deny").ok_or_else(|| Failure {
            code: "firewall.apply_failed",
            detail: "no action".to_owned(),
        })?;
        let from = Self::token(args, "from").unwrap_or("any");
        let to = Self::token(args, "to").unwrap_or("any");
        let family = Self::family_of(from, to);
        let rule = Placed {
            action: action.clone(),
            protocol: Self::token(args, "proto").unwrap_or("tcp").to_owned(),
            port: Self::token(args, "port").unwrap_or("0").to_owned(),
            source: from.to_owned(),
            destination: to.to_owned(),
            interface: Self::token(args, "on").map(str::to_owned),
            comment: Self::token(args, "comment").unwrap_or("").to_owned(),
            family,
        };
        let list = match family {
            IpFamily::Four => &self.v4,
            IpFamily::Six => &self.v6,
        };
        if args.iter().any(|arg| arg == "delete") {
            list.borrow_mut().retain(|old| {
                !(old.action == rule.action
                    && old.protocol == rule.protocol
                    && old.port == rule.port
                    && old.source == rule.source
                    && old.destination == rule.destination
                    && old.interface == rule.interface)
            });
            return Ok(());
        }
        if let Some(position) = Self::token(args, "insert") {
            let user_pos: usize = position.parse().map_err(|_| Failure { code: "firewall.apply_failed", detail: position.to_owned() })?;
            let v4 = self.v4.borrow().len();
            let v6 = self.v6.borrow().len();
            let index = match family {
                IpFamily::Four if (1..=v4).contains(&user_pos) => user_pos - 1,
                IpFamily::Six if user_pos > v4 && user_pos <= v4 + v6 => user_pos - v4 - 1,
                _ => return Err(Failure { code: "firewall.apply_failed", detail: format!("insert {user_pos}") }),
            };
            list.borrow_mut().insert(index, rule);
            return Ok(());
        }
        list.borrow_mut().push(rule);
        Ok(())
    }
}

fn render(rules: &[Placed]) -> String {
    let body = rules.iter().map(|rule| format!("\n{}\n-A ufw-user-input -j ACCEPT\n", rule.line())).collect::<Vec<_>>().concat();
    format!("*filter\n### RULES ###\n{body}\n### END RULES ###\nCOMMIT\n")
}

impl Ufw for Live {
    fn status(&self) -> Result<String, Failure> {
        Ok(if self.active.get() { "Status: active\n" } else { "Status: inactive\n" }.to_owned())
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        let rules = match family {
            IpFamily::Four => self.v4.borrow().clone(),
            IpFamily::Six => self.v6.borrow().clone(),
        };
        Ok(render(&rules))
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        Ok(self.ipv6.get())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        self.applied.borrow_mut().push(args.join(" "));
        let call = self.calls.get() + 1;
        self.calls.set(call);
        if self.fail_at.get() == Some(call) {
            return Err(Failure { code: "firewall.apply_failed", detail: "refused".to_owned() });
        }
        self.mutate(args)
    }
}

fn guard(action: &str, source: &str, comment: &str, position: u32, ensure: &str) -> Value {
    json!({"action": action, "interface_in": "wg0", "source": source, "destination": "10.44.0.3", "port": "8318",
        "protocol": "tcp", "comment": comment, "ensure": ensure, "position": position})
}

/// The first rule on `interface` and `port` whose source contains `source`.
fn verdict<'a>(rules: &'a [Placed], interface: &str, port: &str, source: IpAddr) -> Option<&'a str> {
    rules
        .iter()
        .find(|rule| rule.interface.as_deref() == Some(interface) && rule.port == port && covers(&rule.source, source))
        .map(|rule| rule.action.as_str())
}

fn covers(rule_source: &str, source: IpAddr) -> bool {
    if rule_source == "any" {
        return true;
    }
    if let Some((address, bits)) = rule_source.split_once('/') {
        let Ok(base) = address.parse::<IpAddr>() else { return false };
        let Ok(bits) = bits.parse::<u32>() else { return false };
        return match (base, source) {
            (IpAddr::V4(base), IpAddr::V4(source)) => {
                let host = 32 - bits;
                let mask = !((1_u32 << host) - 1);
                u32::from(base) & mask == u32::from(source) & mask
            }
            _ => false,
        };
    }
    rule_source.parse::<IpAddr>().ok() == Some(source)
}

#[test]
fn an_allow_above_its_deny_accepts_the_cidr_and_a_repeat_changes_nothing() {
    let ufw = Live::new();
    ufw.active.set(false);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Err(Failure::from("firewall.backend_inactive")));
    ufw.active.set(true);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Ok(1));
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 2, "present")), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        [
            "allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard",
            "deny in on wg0 from any to 10.44.0.3 port 8318 proto tcp comment acme:guard-deny",
        ]
    );
    let rules = ufw.rules();
    let at = |address: &str| address.parse().expect("address");
    assert_eq!(verdict(&rules, "wg0", "8318", at("10.44.0.200")), Some("allow"));
    assert_eq!(verdict(&rules, "wg0", "8318", at("10.44.0.128")), Some("allow"));
    assert_eq!(verdict(&rules, "wg0", "8318", at("10.44.0.255")), Some("allow"));
    assert_eq!(verdict(&rules, "wg0", "8318", at("10.44.0.1")), Some("deny"));
    assert_eq!(verdict(&rules, "wg0", "8318", at("10.44.0.127")), Some("deny"));
    // The deny is scoped to wg0, so the same source on another interface is not denied.
    assert_eq!(verdict(&rules, "eth0", "8318", at("10.44.0.1")), None);
    ufw.applied.borrow_mut().clear();
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Ok(0));
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 2, "present")), Ok(0));
    assert!(ufw.applied.borrow().is_empty(), "a repeat changes nothing");
}

#[test]
fn a_deny_above_the_allow_denies_the_cidr_until_the_allow_is_placed_first() {
    let ufw = Live::new();
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 1, "present")), Ok(1));
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 2, "present")), Ok(1));
    let at = |address: &str| address.parse::<IpAddr>().expect("address");
    assert_eq!(verdict(&ufw.rules(), "wg0", "8318", at("10.44.0.200")), Some("deny"));
    ufw.applied.borrow_mut().clear();
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Ok(2));
    assert_eq!(
        *ufw.applied.borrow(),
        [
            "--force delete allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard",
            "insert 1 allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard",
        ]
    );
    assert_eq!(verdict(&ufw.rules(), "wg0", "8318", at("10.44.0.200")), Some("allow"));
    assert_eq!(verdict(&ufw.rules(), "wg0", "8318", at("10.44.0.1")), Some("deny"));
    assert!(ufw.rules().iter().any(|rule| rule.comment == "acme:guard-deny"), "the deny stays");
}

#[test]
fn deleting_the_allow_removes_only_that_rule_and_a_repeat_changes_nothing() {
    let ufw = Live::new();
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Ok(1));
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 2, "present")), Ok(1));
    ufw.applied.borrow_mut().clear();
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "absent")), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["--force delete allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard"]);
    assert_eq!(ufw.rules().iter().map(|rule| rule.comment.as_str()).collect::<Vec<_>>(), ["acme:guard-deny"]);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "absent")), Ok(0));
}

#[test]
fn a_foreign_deny_refuses_before_any_write() {
    let ufw = Live::new();
    ufw.v4.borrow_mut().push(Placed {
        action: "deny".to_owned(),
        protocol: "tcp".to_owned(),
        port: "8318".to_owned(),
        source: "any".to_owned(),
        destination: "10.44.0.3".to_owned(),
        interface: Some("wg0".to_owned()),
        comment: "acme:stranger".to_owned(),
        family: IpFamily::Four,
    });
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 1, "present")), Err(Failure::from("firewall.rule_foreign")));
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 1, "absent")), Err(Failure::from("firewall.rule_foreign")));
    assert!(ufw.applied.borrow().is_empty());
    assert_eq!(ufw.rules()[0].comment, "acme:stranger");
}

#[test]
fn a_failed_change_leaves_the_other_rule_in_place() {
    let ufw = Live::new();
    ufw.v4.borrow_mut().push(Placed {
        action: "allow".to_owned(),
        protocol: "tcp".to_owned(),
        port: "22".to_owned(),
        source: "any".to_owned(),
        destination: "any".to_owned(),
        interface: Some("wg0".to_owned()),
        comment: "acme:trust".to_owned(),
        family: IpFamily::Four,
    });
    ufw.fail_at.set(Some(1));
    assert_eq!(
        ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")),
        Err(Failure { code: "firewall.apply_failed", detail: "refused".to_owned() })
    );
    assert_eq!(ufw.rules().iter().map(|rule| rule.comment.as_str()).collect::<Vec<_>>(), ["acme:trust"]);
    // A move deletes the owned rule first. The insert then fails, and the previous place is written back.
    ufw.fail_at.set(None);
    ufw.calls.set(0);
    assert_eq!(ensure_rule(&ufw, &guard("deny", "any", "acme:guard-deny", 1, "present")), Ok(1));
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 2, "present")), Ok(1));
    ufw.calls.set(0);
    ufw.fail_at.set(Some(2));
    ufw.applied.borrow_mut().clear();
    assert_eq!(
        ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")).map_err(|failure| failure.code),
        Err("firewall.apply_failed")
    );
    assert_eq!(
        *ufw.applied.borrow(),
        [
            "--force delete allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard",
            "insert 1 allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard",
            "insert 2 allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard",
        ]
    );
    assert_eq!(
        ufw.rules().iter().map(|rule| rule.comment.as_str()).collect::<Vec<_>>(),
        ["acme:guard-deny", "acme:guard", "acme:trust"]
    );
}

/// One `### tuple ###` line, split the way `set_rule` sees its application key.
struct Parts {
    action: String,
    protocol: String,
    port: String,
    destination: String,
    source: String,
    dapp: String,
    sapp: String,
    iface: String,
}

fn parts(line: &str) -> Option<Parts> {
    let body = line.strip_prefix("### tuple ### ")?;
    let body = body.split_once(" comment=").map_or(body, |(body, _)| body);
    let fields: Vec<&str> = body.split(' ').collect();
    let (dapp, sapp, iface) = match fields.len() {
        7 => ("", "", fields[6]),
        9 => (fields[6], fields[7], fields[8]),
        _ => return None,
    };
    let label = |raw: &str| if raw == "-" { String::new() } else { raw.replace("%20", " ") };
    Some(Parts {
        action: fields[0].to_owned(),
        protocol: fields[1].to_owned(),
        port: fields[2].to_owned(),
        destination: fields[3].to_owned(),
        source: fields[5].to_owned(),
        dapp: label(dapp),
        sapp: label(sapp),
        iface: iface.to_owned(),
    })
}

fn v4_line(action: &str, port: &str, source: &str, comment: &str) -> String {
    let source = if source == "any" { "0.0.0.0/0" } else { source };
    format!("### tuple ### {action} tcp {port} 10.44.0.3 any {source} in_wg0 comment={}", hex(comment))
}

/// The index `set_rule` uses for `position`. A repeated application key steps the counter on, as ufw 0.36.2 does.
fn stored_landing(lines: &[String], position: u32) -> Option<usize> {
    let len = u32::try_from(lines.len()).ok()?;
    if position == 0 || position > len {
        return None;
    }
    let mut pos = position;
    let mut last = (String::new(), String::new(), String::new(), String::new());
    for (count, (index, line)) in (1u32..).zip(lines.iter().enumerate()) {
        let part = parts(line)?;
        let current = (part.destination, part.source, part.dapp, part.sapp);
        let reached = count == pos;
        let place_here =
            (last.2.is_empty() && last.3.is_empty() && count > 1) || (current.2.is_empty() && current.3.is_empty()) || last != current;
        if reached && place_here {
            return Some(index);
        }
        if reached {
            pos += 1;
        }
        last = current;
    }
    Some(lines.len())
}

/// ufw 0.36.2's in-memory rule list. `apply` admits an insert with the frontend's logical count, then uses `set_rule`.
struct RuleTable {
    v4: RefCell<Vec<String>>,
    active: Cell<bool>,
    applied: RefCell<Vec<String>>,
    calls: Cell<usize>,
    /// Fail the nth `apply` and leave the list as it was.
    fail_at: Cell<Option<usize>>,
    /// After the nth successful `apply`, swap the first and last records.
    distort_at: Cell<Option<usize>>,
}

impl RuleTable {
    fn new(lines: &[&str]) -> Self {
        Self {
            v4: RefCell::new(lines.iter().map(|line| (*line).to_owned()).collect()),
            active: Cell::new(true),
            applied: RefCell::new(Vec::new()),
            calls: Cell::new(0),
            fail_at: Cell::new(None),
            distort_at: Cell::new(None),
        }
    }

    fn ports(&self) -> Vec<String> {
        self.v4.borrow().iter().filter_map(|line| parts(line).map(|part| part.port)).collect()
    }

    fn mutate(&self, args: &[String]) -> Result<(), Failure> {
        let action = args.iter().find(|arg| *arg == "allow" || *arg == "deny").ok_or_else(|| Failure {
            code: "firewall.apply_failed",
            detail: "no action".to_owned(),
        })?;
        let from = Live::token(args, "from").unwrap_or("any");
        let to = Live::token(args, "to").unwrap_or("any");
        if from.contains(':') || to.contains(':') {
            return Err(Failure { code: "firewall.apply_failed", detail: "v6".to_owned() });
        }
        let iface = Live::token(args, "on").map_or_else(|| "in".to_owned(), |name| format!("in_{name}"));
        let proto = Live::token(args, "proto").unwrap_or("tcp");
        let port = Live::token(args, "port").unwrap_or("0");
        let source = if from == "any" { "0.0.0.0/0" } else { from };
        let destination = if to == "any" { "0.0.0.0/0" } else { to };
        if args.iter().any(|arg| arg == "delete") {
            let mut rules = self.v4.borrow_mut();
            if let Some(index) = rules.iter().position(|line| {
                parts(line).is_some_and(|part| {
                    part.action == *action
                        && part.protocol == proto
                        && part.port == port
                        && part.source == source
                        && part.destination == destination
                        && part.iface == iface
                })
            }) {
                rules.remove(index);
            }
            return Ok(());
        }
        let comment = Live::token(args, "comment").unwrap_or("");
        let line = format!(
            "### tuple ### {action} {proto} {port} {destination} any {source} {iface} comment={}",
            hex(comment)
        );
        if let Some(position) = Live::token(args, "insert") {
            let position: u32 = position.parse().map_err(|_| Failure { code: "firewall.apply_failed", detail: position.to_owned() })?;
            let rules = self.v4.borrow();
            // ufw's frontend calls `get_rules_count` before `set_rule` and refuses a position past that logical count.
            let admitted = u32::try_from(logical_count(&rules)).is_ok_and(|count| (1..=count).contains(&position));
            let index = admitted
                .then(|| stored_landing(&rules, position))
                .flatten()
                .ok_or_else(|| Failure { code: "firewall.apply_failed", detail: format!("insert {position}") })?;
            drop(rules);
            self.v4.borrow_mut().insert(index, line);
            return Ok(());
        }
        self.v4.borrow_mut().push(line);
        Ok(())
    }
}

impl Ufw for RuleTable {
    fn status(&self) -> Result<String, Failure> {
        Ok(if self.active.get() { "Status: active\n" } else { "Status: inactive\n" }.to_owned())
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        let lines = match family {
            IpFamily::Four => self.v4.borrow().clone(),
            IpFamily::Six => Vec::new(),
        };
        Ok(file(&lines.iter().map(String::as_str).collect::<Vec<_>>()))
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        Ok(false)
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        self.applied.borrow_mut().push(args.join(" "));
        let call = self.calls.get() + 1;
        self.calls.set(call);
        if self.fail_at.get() == Some(call) {
            return Err(Failure { code: "firewall.apply_failed", detail: "refused".to_owned() });
        }
        self.mutate(args)?;
        if self.distort_at.get() == Some(call) {
            let mut rules = self.v4.borrow_mut();
            if let (Some(first), Some(last)) = (rules.first().cloned(), rules.last().cloned()) {
                let end = rules.len() - 1;
                rules[0] = last;
                rules[end] = first;
            }
        }
        Ok(())
    }
}

/// How many logical rules `get_rules_count` reports. A later tuple with a seen application key does not count.
fn logical_count(lines: &[String]) -> usize {
    let mut seen = Vec::new();
    lines.iter().filter(|line| claims_logical(line, &mut seen)).count()
}

fn claims_logical(line: &str, seen: &mut Vec<String>) -> bool {
    let Some(part) = parts(line) else {
        return false;
    };
    let Some(key) = app_key(&part) else {
        return true;
    };
    if seen.contains(&key) {
        return false;
    }
    seen.push(key);
    true
}

/// The application key `get_app_tuple` shares across one profile, or `None` for a plain rule.
fn app_key(part: &Parts) -> Option<String> {
    if part.dapp.is_empty() && part.sapp.is_empty() {
        return None;
    }
    let body = if part.dapp.is_empty() {
        format!("{} {} {} {}", part.port, part.destination, part.sapp, part.source)
    } else if part.sapp.is_empty() {
        format!("{} {} any {}", part.dapp, part.destination, part.source)
    } else {
        format!("{} {} {} {}", part.dapp, part.destination, part.sapp, part.source)
    };
    Some(format!("{body} {}", part.iface.replace('!', " ")))
}

#[test]
fn an_expanded_app_profile_ahead_of_the_owned_rule_is_one_number() {
    // `Apache Full` is two stored tuples and one logical rule, so three tuples number as two. `get_rules_count` does this.
    let web80 = "### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let web443 = "### tuple ### allow tcp 443 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let owned = with("### tuple ### allow tcp 8318 10.44.0.3 any 10.44.0.128/25 in_wg0", "acme:guard");
    let parked = Records::new(&[web80, web443, owned.as_str()], &[]);
    let at_two = guard("allow", "10.44.0.128/25", "acme:guard", 2, "present");
    assert_eq!(ensure_rule(&parked, &at_two), Ok(0));
    // Counting each stored tuple would call this place 3. That number is not the logical place, and it is past the family's span.
    assert_eq!(ensure_rule(&parked, &guard("allow", "10.44.0.128/25", "acme:guard", 3, "present")), Err(Failure::from("firewall.input_invalid")));
    assert!(parked.applied.borrow().is_empty(), "a rule already at its number is left alone");

    // The profile is one logical rule, so place 2 is `insert 2`. The lines afterwards are the backend's order.
    let later = v4_line("deny", "22", "any", "acme:later");
    let moved = RuleTable::new(&[web80, web443, later.as_str()]);
    assert_eq!(ensure_rule(&moved, &at_two), Ok(1));
    assert_eq!(
        *moved.applied.borrow(),
        ["insert 2 allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard"]
    );
    assert_eq!(moved.ports(), ["80", "443", "8318", "22"]);

    // The profile is one IPv4 number, so the first IPv6 place is 2 and that place appends.
    let net = with("### tuple ### allow tcp 8080 ::/0 any 2001:db8::/64 in_wg0", "acme:net6");
    let v6 = Records::new(&[web80, web443], &[]).then(&[web80, web443], &[net.as_str()]);
    let input = json!({"action": "allow", "interface_in": "wg0", "source": "2001:db8::/64", "destination": "any", "port": "8080",
        "protocol": "tcp", "comment": "acme:net6", "ensure": "present", "position": 2});
    assert_eq!(ensure_rule(&v6, &input), Ok(1));
    assert_eq!(*v6.applied.borrow(), ["allow in on wg0 from 2001:db8::/64 to any port 8080 proto tcp comment acme:net6"]);
}

#[test]
fn a_middle_insert_after_an_expanded_profile_uses_the_stored_position() {
    // Two stored tuples, then three ordinary rules: four logical rules. Logical place 3 is stored position 4.
    let web80 = "### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let web443 = "### tuple ### allow tcp 443 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let earlier = v4_line("allow", "22", "any", "acme:earlier");
    let middle = v4_line("deny", "25", "any", "acme:middle");
    let later = v4_line("deny", "53", "any", "acme:later");
    let ufw = RuleTable::new(&[web80, web443, earlier.as_str(), middle.as_str(), later.as_str()]);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 3, "present")), Ok(1));
    assert_eq!(
        *ufw.applied.borrow(),
        ["insert 4 allow in on wg0 from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment acme:guard"]
    );
    assert_eq!(ufw.ports(), ["80", "443", "22", "8318", "25", "53"]);
    ufw.applied.borrow_mut().clear();
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 3, "present")), Ok(0));
    assert!(ufw.applied.borrow().is_empty(), "a rule already at its number is left alone");
}

#[test]
fn a_stored_position_past_the_logical_count_refuses_before_any_write() {
    // Two stored tuples, then two ordinary rules: three logical rules and no IPv6 rules. `get_rules_count` is 3.
    // Stored position 4 would land at logical place 3, and the frontend refuses 4 before `set_rule`.
    let web80 = "### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let web443 = "### tuple ### allow tcp 443 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let earlier = v4_line("allow", "22", "any", "acme:earlier");
    let later = v4_line("deny", "25", "any", "acme:later");
    let ufw = RuleTable::new(&[web80, web443, earlier.as_str(), later.as_str()]);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 3, "present")), Err(Failure::from("firewall.input_invalid")));
    assert!(ufw.applied.borrow().is_empty());
    assert_eq!(ufw.ports(), ["80", "443", "22", "25"]);
}

#[test]
fn a_failed_move_after_an_expanded_profile_restores_the_original_order() {
    // After the delete the logical count is 4, so the restore at stored position 4 is a number the frontend admits.
    let web80 = "### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let web443 = "### tuple ### allow tcp 443 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let earlier = v4_line("allow", "22", "any", "acme:earlier");
    let owned = v4_line("allow", "8318", "10.44.0.128/25", "acme:guard");
    let later = v4_line("deny", "25", "any", "acme:later");
    let tail = v4_line("deny", "53", "any", "acme:tail");
    let ufw = RuleTable::new(&[web80, web443, earlier.as_str(), owned.as_str(), later.as_str(), tail.as_str()]);
    let original = ufw.ports();
    ufw.fail_at.set(Some(2));
    assert_eq!(
        ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")).map_err(|failure| failure.code),
        Err("firewall.apply_failed")
    );
    assert_eq!(ufw.ports(), original);
    assert_eq!(
        ufw.applied.borrow().iter().map(|line| line.split_whitespace().take(2).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>(),
        ["--force delete", "insert 1", "insert 4"]
    );
}

#[test]
fn a_move_whose_restore_the_frontend_refuses_does_not_delete() {
    // After the delete the logical count is 3, so restoring logical place 3 at stored position 4 is refused.
    let web80 = "### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let web443 = "### tuple ### allow tcp 443 0.0.0.0/0 any 0.0.0.0/0 Apache%20Full - in";
    let earlier = v4_line("allow", "22", "any", "acme:earlier");
    let owned = v4_line("allow", "8318", "10.44.0.128/25", "acme:guard");
    let later = v4_line("deny", "25", "any", "acme:later");
    let ufw = RuleTable::new(&[web80, web443, earlier.as_str(), owned.as_str(), later.as_str()]);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Err(Failure::from("firewall.input_invalid")));
    assert!(ufw.applied.borrow().is_empty());
    assert_eq!(ufw.ports(), ["80", "443", "22", "8318", "25"]);
}

#[test]
fn a_move_whose_previous_place_set_rule_cannot_reach_refuses_before_any_write() {
    // Two source-application rules share `set_rule`'s key and differ by port, so no stored position is logical place 2.
    let first = "### tuple ### allow tcp 80 10.44.0.3 any 0.0.0.0/0 - Apache%20Full in_wg0";
    let second = "### tuple ### allow tcp 443 10.44.0.3 any 0.0.0.0/0 - Apache%20Full in_wg0";
    let owned = v4_line("allow", "8318", "10.44.0.128/25", "acme:guard");
    let tail = v4_line("deny", "22", "any", "acme:later");
    let ufw = RuleTable::new(&[first, owned.as_str(), second, tail.as_str()]);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")), Err(Failure::from("firewall.input_invalid")));
    assert!(ufw.applied.borrow().is_empty());
    assert_eq!(ufw.ports(), ["80", "8318", "443", "22"]);
}

#[test]
fn a_restored_order_that_differs_fails_verification() {
    let earlier = v4_line("allow", "22", "any", "acme:earlier");
    let owned = v4_line("allow", "8318", "10.44.0.128/25", "acme:guard");
    let later = v4_line("deny", "25", "any", "acme:later");
    let ufw = RuleTable::new(&[earlier.as_str(), owned.as_str(), later.as_str()]);
    ufw.fail_at.set(Some(2));
    ufw.distort_at.set(Some(3));
    assert_eq!(
        ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 1, "present")).map_err(|failure| failure.code),
        Err("firewall.verify_failed")
    );
    assert_ne!(ufw.ports(), ["22", "8318", "25"]);
}

#[test]
fn a_logical_place_set_rule_cannot_reach_refuses_before_any_write() {
    let first = "### tuple ### allow tcp 80 10.44.0.3 any 0.0.0.0/0 - Apache%20Full in_wg0";
    let second = "### tuple ### allow tcp 443 10.44.0.3 any 0.0.0.0/0 - Apache%20Full in_wg0";
    let tail = v4_line("deny", "22", "any", "acme:later");
    let ufw = RuleTable::new(&[first, second, tail.as_str()]);
    assert_eq!(ensure_rule(&ufw, &guard("allow", "10.44.0.128/25", "acme:guard", 2, "present")), Err(Failure::from("firewall.input_invalid")));
    assert!(ufw.applied.borrow().is_empty());
    assert_eq!(ufw.ports(), ["80", "443", "22"]);
}

#[test]
fn the_list_returns_an_interface_deny_of_a_cidr_as_one_rule() {
    let line = with("### tuple ### deny tcp 8318 10.44.0.3 any 10.44.0.128/25 in_wg0", "acme:guard-deny");
    let ufw = Records::new(&[&line], &[]);
    let listed = serde_json::to_value(rule_list(&ufw, &json!({"comment_prefix": "acme:"})).expect("list")).expect("json");
    assert_eq!(
        listed,
        json!({"rules": [{"route": false, "action": "deny", "interface_in": "wg0", "source": "10.44.0.128/25",
            "destination": "10.44.0.3", "port": "8318", "protocol": "tcp", "comment": "acme:guard-deny"}]})
    );
}

#[test]
fn a_position_outside_the_familys_span_and_on_a_rule_from_anywhere_refuses_before_any_write() {
    let ufw = Records::new(&[SSH4], &[]);
    let v6 = json!({"action": "allow", "interface_in": "wg0", "source": "2001:db8::/64", "destination": "any", "port": "8080",
        "protocol": "tcp", "comment": "acme:net6", "ensure": "present", "position": 1});
    assert_eq!(ensure_rule(&ufw, &v6), Err(Failure::from("firewall.input_invalid")));
    let mut anywhere = ssh("present");
    anywhere["position"] = json!(1);
    assert_eq!(ensure_rule(&ufw, &anywhere), Err(Failure::from("firewall.input_invalid")));
    assert!(ufw.applied.borrow().is_empty());
}

#[test]
fn a_v4_rule_past_its_family_is_appended_and_a_v6_rule_appends_after_it() {
    let deny = with("### tuple ### deny tcp 8318 10.44.0.3 any 0.0.0.0/0 in_wg0", "acme:guard-deny");
    let ufw = Records::new(&[SSH4], &[SSH6]).then(&[SSH4, &deny], &[SSH6]);
    let input = json!({"action": "deny", "interface_in": "wg0", "source": "any", "destination": "10.44.0.3", "port": "8318",
        "protocol": "tcp", "comment": "acme:guard-deny", "ensure": "present", "position": 2});
    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(*ufw.applied.borrow(), ["deny in on wg0 from any to 10.44.0.3 port 8318 proto tcp comment acme:guard-deny"]);
    let net = with("### tuple ### allow tcp 8080 ::/0 any 2001:db8::/64 in_wg0", "acme:net6");
    let v6 = Records::new(&[SSH4], &[]).then(&[SSH4], &[&net]);
    let input = json!({"action": "allow", "interface_in": "wg0", "source": "2001:db8::/64", "destination": "any", "port": "8080",
        "protocol": "tcp", "comment": "acme:net6", "ensure": "present", "position": 2});
    assert_eq!(ensure_rule(&v6, &input), Ok(1));
    assert_eq!(*v6.applied.borrow(), ["allow in on wg0 from 2001:db8::/64 to any port 8080 proto tcp comment acme:net6"]);
}

#[test]
fn an_interface_ipv4_any_rule_converges_replays_and_deletes_only_its_record() {
    let line = "### tuple ### allow any any 10.253.0.12 any 0.0.0.0/0 in_wg0";
    let owned = with(line, "acme:members");
    let v6 = with("### tuple ### allow any any 2001:db8::1 any ::/0 in_wg0", "acme:members-v6");
    let ufw = Records::new(&[], &[&v6]).then(&[&owned], &[&v6]).then(&[], &[&v6]);
    let mut input = json!({
        "action": "allow", "interface_in": "wg0", "source": "any", "destination": "10.253.0.12",
        "port": "any", "protocol": "any", "comment": "acme:members", "ensure": "present"
    });

    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
    let listed = rule_list(&ufw, &json!({"comment_prefix": "acme:members"})).expect("list");
    let mut expected = input.clone();
    expected.as_object_mut().expect("tuple").remove("ensure");
    expected["route"] = json!(false);
    assert_eq!(serde_json::to_value(listed).expect("json"), json!({"rules": [
        expected, {"unaddressable": true, "comment": "acme:members-v6"}
    ]}));
    input["ensure"] = json!("absent");
    assert_eq!(ensure_rule(&ufw, &input), Ok(1));
    assert_eq!(ensure_rule(&ufw, &input), Ok(0));
    assert_eq!(*ufw.applied.borrow(), [
        "allow in on wg0 from any to 10.253.0.12 comment acme:members",
        "--force delete allow in on wg0 from any to 10.253.0.12",
    ]);
    assert_eq!(ufw.records(IpFamily::Six).expect("IPv6 unchanged"), file(&[&v6]));

    let foreign = with(line, "operator");
    let conflict = Records::new(&[&foreign], &[]);
    input["ensure"] = json!("present");
    assert!(ensure_rule(&conflict, &input).is_err());
    assert!(conflict.applied.borrow().is_empty());
    let drift = Records::new(&[], &[]).then(&[&foreign], &[]);
    assert_eq!(ensure_rule(&drift, &input), Err(Failure::from("firewall.verify_failed")));

    for (field, value) in [("destination", "any"), ("destination", "2001:db8::1"), ("protocol", "tcp"), ("port", "443")] {
        let mut bad = input.clone();
        bad[field] = json!(value);
        assert_eq!(ensure_rule(&ufw, &bad), Err(Failure::from("firewall.input_invalid")));
    }
}
