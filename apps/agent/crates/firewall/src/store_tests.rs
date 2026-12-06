use std::cell::{Cell, RefCell};

use serde_json::json;

use super::*;
use crate::nft::Ruleset;

/// A kernel double: the loaded table, a failure to inject, and a `WireGuard` port.
#[derive(Default)]
struct Fake {
    table: RefCell<Option<Ruleset>>,
    fail: Cell<bool>,
    port: Cell<Option<u16>>,
    loads: Cell<u32>,
}

impl Netfilter for &Fake {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        if self.fail.get() {
            return Err(Failure::from("firewall.apply_failed"));
        }
        self.loads.set(self.loads.get() + 1);
        *self.table.borrow_mut() = Some(ruleset.clone());
        Ok(())
    }
    fn remove(&self, _table: &str) -> Result<(), Failure> {
        *self.table.borrow_mut() = None;
        Ok(())
    }
    fn read(&self, _table: &str, _detail: Detail) -> Result<Live, Failure> {
        Ok(self.table.borrow().as_ref().map_or_else(Live::default, |t| Live {
            present: true,
            identity: policy::parse_table_comment(&t.comment),
            rules: t.rules.iter().map(|r| (r.chain.clone(), r.comment.clone())).collect(),
            ..Live::default()
        }))
    }
    fn wireguard_port(&self, _interface: &str) -> Option<u16> {
        self.port.get()
    }
}

struct Clock(Cell<u64>);

impl super::Clock for &Clock {
    fn now(&self) -> u64 {
        self.0.get()
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    fake: Fake,
    clock: Clock,
}

impl Fixture {
    fn new() -> Self {
        let fake = Fake::default();
        fake.port.set(Some(51820));
        Self { dir: tempfile::tempdir().unwrap(), fake, clock: Clock(Cell::new(1000)) }
    }
    fn store(&self) -> Store<&Fake, &Clock> {
        Store::new(self.dir.path().join("state"), self.dir.path().join("backend"), &self.fake, &self.clock)
    }
    fn live_generation(&self) -> Option<u64> {
        self.fake.table.borrow().as_ref().and_then(|t| policy::parse_table_comment(&t.comment)).map(|(g, _, _)| g)
    }
    fn flag(&self, text: &str) {
        std::fs::write(self.dir.path().join("backend"), text).unwrap();
    }
}

fn input(generation: u64, confirm: Option<u32>) -> serde_json::Value {
    let mut v = json!({"table": "orbit_firewall", "generation": generation, "mode": "enforce", "wireguard_interface": "orbit", "input": [], "forward": []});
    if let Some(seconds) = confirm {
        v["confirm_seconds"] = json!(seconds);
    }
    v
}

fn unit() -> Floor {
    Floor { table: "orbit_firewall".into(), interface: "orbit".into(), ports: vec![51820] }
}

fn code<T: std::fmt::Debug>(result: Result<T, Failure>) -> &'static str {
    result.expect_err("an error").code
}

#[test]
fn an_apply_loads_once_and_a_repeat_changes_nothing() {
    let f = Fixture::new();
    let s = f.store();
    assert_eq!(s.apply(&input(1, None)).unwrap(), 1);
    assert_eq!(s.apply(&input(1, None)).unwrap(), 0);
    assert_eq!(f.fake.loads.get(), 1);
    assert_eq!(s.refresh().state, "applied");
}

#[test]
fn an_older_generation_or_another_policy_under_the_same_one_is_refused() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(5, None)).unwrap();
    assert_eq!(code(s.apply(&input(4, None))), "firewall.generation_stale");
    let mut other = input(5, None);
    other["mode"] = json!("shadow");
    assert_eq!(code(s.apply(&other)), "firewall.generation_conflict");
    assert_eq!(f.live_generation(), Some(5));
}

#[test]
fn a_confirmed_policy_becomes_applied() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, None)).unwrap();
    s.apply(&input(2, Some(30))).unwrap();
    assert_eq!(s.refresh().state, "pending");
    assert_eq!(s.confirm(&json!({"generation": 2})).unwrap(), 1);
    assert_eq!(s.confirm(&json!({"generation": 2})).unwrap(), 0);
    assert_eq!(s.refresh().state, "applied");
    f.clock.0.set(5000);
    assert!(!s.expire(), "nothing pending");
    assert_eq!(f.live_generation(), Some(2));
    assert_eq!(code(s.confirm(&json!({"generation": 9}))), "firewall.confirm_unknown");
    assert_eq!(code(s.confirm(&json!({"generation": 2, "x": 1}))), "firewall.input_invalid");
}

#[test]
fn an_unconfirmed_policy_rolls_back_at_its_deadline() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, None)).unwrap();
    s.apply(&input(2, Some(30))).unwrap();
    f.clock.0.set(1029);
    assert!(!s.expire(), "before the deadline");
    f.clock.0.set(1030);
    assert!(s.expire());
    assert_eq!(f.live_generation(), Some(1));
    let status = s.refresh();
    assert_eq!(status.state, "rolled_back");
    assert_eq!(status.rolled_back.as_ref().map(|r| (r.generation, r.restored, r.reason.as_str())), Some((2, 1, "confirm_expired")));
    assert_eq!(code(s.confirm(&json!({"generation": 2}))), "firewall.confirm_expired");
    // A later apply clears the rollback state.
    f.clock.0.set(1031);
    s.apply(&input(3, None)).unwrap();
    assert_eq!(s.refresh().state, "applied");
}

#[test]
fn a_first_unconfirmed_policy_rolls_back_to_no_table() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, Some(10))).unwrap();
    f.clock.0.set(2000);
    assert!(s.expire());
    assert!(f.fake.table.borrow().is_none());
}

#[test]
fn an_executor_restart_inside_the_window_restores_the_applied_policy() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, None)).unwrap();
    s.apply(&input(2, Some(300))).unwrap();
    f.store().recover().unwrap();
    assert_eq!(f.live_generation(), Some(1));
    assert_eq!(s.refresh().rolled_back.map(|r| r.reason), Some("executor_restart".to_owned()));
}

#[test]
fn an_executor_start_reloads_a_table_that_drifted() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, None)).unwrap();
    *f.fake.table.borrow_mut() = None;
    assert_eq!(s.refresh().state, "drift");
    s.recover().unwrap();
    assert_eq!(f.live_generation(), Some(1));
}

#[test]
fn a_boot_drops_the_pending_policy_and_loads_the_applied_one() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, None)).unwrap();
    s.apply(&input(2, Some(300))).unwrap();
    *f.fake.table.borrow_mut() = None;
    assert_eq!(s.boot(&unit()).unwrap(), "applied");
    assert_eq!(f.live_generation(), Some(1));
    assert_eq!(s.refresh().rolled_back.map(|r| r.reason), Some("boot".to_owned()));
}

#[test]
fn a_boot_without_an_applied_policy_loads_the_fallback_only_on_an_nft_node() {
    let f = Fixture::new();
    assert_eq!(f.store().boot(&unit()).unwrap(), "absent");
    assert!(f.fake.table.borrow().is_none(), "a ufw Node is left alone");
    f.flag("nft\n");
    f.fake.port.set(Some(51999));
    assert_eq!(f.store().boot(&unit()).unwrap(), "fallback");
    let table = f.fake.table.borrow().clone().unwrap();
    assert!(table.chains.iter().all(|c| c.base.is_some_and(|(_, _, drop)| drop)), "input and forward drop");
    let wireguard = table.rules.iter().filter(|r| r.comment == "floor:wireguard").count();
    assert_eq!(wireguard, 2, "the unit's port and the kernel's");
    assert!(table.rules.iter().any(|r| r.comment == "floor:ssh-wireguard"));
    assert_eq!(table.table, "orbit_firewall");
    assert_eq!(f.store().refresh().state, "fallback");
}

#[test]
fn a_first_unconfirmed_policy_on_an_nft_node_rolls_back_to_the_floor_not_to_nothing() {
    let f = Fixture::new();
    f.flag("nft");
    f.fake.port.set(Some(51820));
    f.store().apply(&input(1, Some(10))).unwrap();
    f.clock.0.set(2000);
    assert!(f.store().expire());
    let table = f.fake.table.borrow().clone().expect("a table stays loaded");
    assert_eq!(policy::parse_table_comment(&table.comment).map(|(g, _, h)| (g, h)), Some((0, "fallback".to_owned())));
    assert!(table.chains.iter().all(|c| c.base.is_some_and(|(_, _, drop)| drop)));
    assert_eq!(table.rules.iter().filter(|r| r.comment == "floor:wireguard").count(), 1);
}

#[test]
fn an_enforcing_policy_needs_the_kernel_wireguard_port() {
    let f = Fixture::new();
    f.fake.port.set(None);
    assert_eq!(code(f.store().apply(&input(1, None))), "firewall.wireguard_port_unknown");
    assert!(f.fake.table.borrow().is_none(), "nothing loaded");
    let mut with_ports = input(1, None);
    with_ports["wireguard_ports"] = json!([51820]);
    assert_eq!(code(f.store().apply(&with_ports)), "firewall.wireguard_port_unknown", "the interface itself must exist");
    let mut shadow = input(1, None);
    shadow["mode"] = json!("shadow");
    assert_eq!(f.store().apply(&shadow).unwrap(), 1, "shadow drops nothing, so it may load");
}

#[test]
fn an_executor_start_rerenders_when_the_kernel_port_moved() {
    let f = Fixture::new();
    f.fake.port.set(Some(51820));
    f.store().apply(&input(1, None)).unwrap();
    f.fake.port.set(Some(51999));
    let loads = f.fake.loads.get();
    f.store().recover().unwrap();
    assert_eq!(f.fake.loads.get(), loads + 1);
    let ports: Vec<String> = f.fake.table.borrow().as_ref().unwrap().rules.iter()
        .filter(|r| r.comment == "floor:wireguard").map(|r| format!("{:?}", r.exprs)).collect();
    assert_eq!(ports.len(), 2, "the saved port and the new kernel port");
    f.store().recover().unwrap();
    assert_eq!(f.fake.loads.get(), loads + 1, "a second start changes nothing");
}

#[test]
fn a_refused_load_leaves_no_pending_file() {
    let f = Fixture::new();
    let s = f.store();
    s.apply(&input(1, None)).unwrap();
    f.fake.fail.set(true);
    assert_eq!(code(s.apply(&input(2, Some(30)))), "firewall.apply_failed");
    f.fake.fail.set(false);
    assert_eq!(f.live_generation(), Some(1));
    assert_eq!(s.refresh().state, "applied");
    // The same generation can be sent again.
    assert_eq!(s.apply(&input(2, None)).unwrap(), 1);
}

#[test]
fn the_kernel_port_joins_the_policys_ports() {
    let f = Fixture::new();
    f.fake.port.set(Some(51821));
    let mut v = input(1, None);
    v["wireguard_ports"] = json!([51820, 51821]);
    f.store().apply(&v).unwrap();
    let count = f.fake.table.borrow().as_ref().unwrap().rules.iter().filter(|r| r.comment == "floor:wireguard").count();
    assert_eq!(count, 2, "deduplicated");
}

#[test]
fn the_backend_flag_reads_nft_only_when_it_says_so() {
    let f = Fixture::new();
    assert!(!f.store().backend_is_nft(), "missing");
    f.flag("ufw\n");
    assert!(!f.store().backend_is_nft());
    f.flag(" nft\n");
    assert!(f.store().backend_is_nft());
}

#[test]
fn another_table_under_a_newer_generation_is_refused() {
    let f = Fixture::new();
    f.store().apply(&input(1, None)).unwrap();
    let mut other = input(2, None);
    other["table"] = json!("other_table");
    assert_eq!(code(f.store().apply(&other)), "firewall.table_conflict");
}

#[test]
fn scoped_removal_preserves_another_owner_and_refuses_a_reused_identity() {
    let f = Fixture::new();
    let s = f.store();
    let shared = json!({"comment": "remaining", "action": "accept", "family": "ip", "protocol": "tcp", "dport": "443", "saddr": "10.0.0.8"});
    let retired = json!({"comment": "departing", "action": "accept", "family": "ip", "protocol": "tcp", "dport": "443", "saddr": "10.0.0.9"});
    let other = json!({"comment": "other", "action": "accept", "protocol": "tcp", "dport": "8080"});
    let mut original = input(5, None);
    original["input"] = json!([shared, other, retired]);
    s.apply(&original).unwrap();
    let removal = json!({"retain": [shared], "remove": [retired]});
    assert_eq!(code(s.remove_input_rules(&removal)), "firewall.policy_unavailable");
    f.flag("nft");

    let mut foreign = removal.clone();
    foreign["remove"][0]["saddr"] = json!("10.0.0.10");
    assert_eq!(code(s.remove_input_rules(&foreign)), "owned_revision_conflict");
    assert_eq!(f.live_generation(), Some(5));

    assert_eq!(s.remove_input_rules(&removal).unwrap(), 1);
    assert_eq!(s.remove_input_rules(&removal).unwrap(), 0);
    assert_eq!(f.live_generation(), Some(6));
    let live = s.read().unwrap();
    let rules = live["live"]["rules"]["input"].as_array().unwrap();
    assert!(rules.contains(&json!("remaining")));
    assert!(rules.contains(&json!("other")));
    assert!(!rules.contains(&json!("departing")));
}
