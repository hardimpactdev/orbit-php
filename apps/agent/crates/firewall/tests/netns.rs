//! The nftables primitive against a real kernel, with real packets, as root in a private network namespace.
//!
//! Run them with `scripts/netns-tests`. Each test gets private mount, network and PID namespaces, with `/run` on
//! a tmpfs for its named namespaces and state. Each test is ignored in a normal `cargo test`.
//!
//! The lab: this process is the Node. Three namespaces hang off it by veth pairs:
//! - `outside` reaches the Node on its interface `orbit` (the `WireGuard` stand-in), 10.45.0.9 to 10.45.0.2;
//! - `public` reaches it on `eth9`, 203.0.113.9 to 203.0.113.1;
//! - `ctr` is a container behind the bridge-named `br-test`, 172.30.0.2 behind 172.30.0.1, with the Node forwarding.
//!
//! The system `nft` and `ip` programs only build the lab and decode what the executor wrote; the executor never runs them.
#![cfg(target_os = "linux")]
#![expect(
    clippy::unwrap_used,
    clippy::print_stderr,
    clippy::needless_pass_by_value,
    reason = "integration tests: they unwrap, explain a skip on stderr and pass json! literals"
)]

use std::cell::Cell;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::Duration;

use orbit_executor_firewall::kernel::{self, NodeNetfilter};
use orbit_executor_firewall::nft::Ruleset;
use orbit_executor_firewall::store::{Clock, Detail, Floor, Live, Netfilter, Store};
use orbit_executor_firewall::Failure;
use serde_json::json;

fn guard() -> bool {
    let Some(parent) = std::env::var_os("ORBIT_FIREWALL_PARENT_NETNS") else {
        eprintln!("skipped: run through scripts/netns-tests");
        return false;
    };
    let own = std::fs::read_link("/proc/self/ns/net").unwrap();
    assert_ne!(own.as_os_str(), parent, "refusing to run in the launcher's network namespace");
    assert_eq!(std::process::id(), 1, "the test must be PID 1 in its private PID namespace");
    true
}

fn sh(script: &str) {
    let status = Command::new("bash").args(["-euc", script]).status().unwrap();
    assert!(status.success(), "lab command failed: {script}");
}

fn nft_list() -> String {
    let out = Command::new("nft").args(["list", "table", "inet", "orbit_firewall"]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    // Counters and set elements change with traffic; the rules do not.
    regex_lite(&text)
}

/// Replaces `packets N bytes M` with `packets 0 bytes 0`.
fn regex_lite(text: &str) -> String {
    let mut out = String::new();
    let mut words = text.split(' ').peekable();
    let mut first = true;
    while let Some(word) = words.next() {
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(word);
        if word == "packets" || word == "bytes" {
            if let Some(n) = words.peek() {
                let digits = n.trim_end_matches(|c: char| !c.is_ascii_digit());
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    let rest = &n[digits.len()..];
                    out.push_str(" 0");
                    out.push_str(rest);
                    words.next();
                    first = false;
                }
            }
        }
    }
    out
}

/// Builds the lab in the test's fresh network namespace.
fn lab() {
    sh(r"
        ip link set lo up
        sysctl -qw net.ipv4.ip_forward=1
        ip netns add outside; ip netns add public; ip netns add ctr
        ip link add orbit type veth peer name out0 netns outside
        ip link add eth9 type veth peer name pub0 netns public
        ip link add br-test type veth peer name c0 netns ctr
        ip addr add 10.45.0.2/24 dev orbit; ip link set orbit up
        ip addr add 203.0.113.1/24 dev eth9; ip link set eth9 up
        ip addr add 172.30.0.1/24 dev br-test; ip link set br-test up
        ip -n outside addr add 10.45.0.9/24 dev out0; ip -n outside link set out0 up; ip -n outside link set lo up
        ip -n public addr add 203.0.113.9/24 dev pub0; ip -n public link set pub0 up; ip -n public link set lo up
        ip -n public route add 172.30.0.0/24 via 203.0.113.1
        ip -n ctr addr add 172.30.0.2/24 dev c0; ip -n ctr link set c0 up; ip -n ctr link set lo up
        ip -n ctr route add default via 172.30.0.1
    ");
}

/// Runs `f` on a thread inside a named namespace.
fn in_ns<T: Send + 'static>(name: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let path = format!("/run/netns/{name}");
    std::thread::spawn(move || {
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: setns on this thread only, with a namespace file we opened.
        assert_eq!(unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) }, 0, "enter the namespace");
        f()
    })
    .join()
    .unwrap()
}

/// Listens on a port and holds each connection open until the test exits.
fn listen(addr: &str) {
    let listener = TcpListener::bind(addr).unwrap_or_else(|e| panic!("bind {addr}: {e}"));
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
}

/// Whether a new TCP connection from a namespace gets through.
fn connects(from: &str, to: &str) -> bool {
    let to: SocketAddr = to.parse().unwrap();
    in_ns(from, move || TcpStream::connect_timeout(&to, Duration::from_millis(700)).is_ok())
}

/// The Node's netfilter, except that the lab's `orbit` veth stands in for a `WireGuard` interface listening on 51820.
/// `the_wireguard_listen_port_comes_from_the_kernel` reads a real one.
struct LabNet;

impl Netfilter for LabNet {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        NodeNetfilter.replace(ruleset)
    }
    fn remove(&self, table: &str) -> Result<(), Failure> {
        NodeNetfilter.remove(table)
    }
    fn read(&self, table: &str, detail: Detail) -> Result<Live, Failure> {
        NodeNetfilter.read(table, detail)
    }
    fn wireguard_port(&self, interface: &str) -> Option<u16> {
        if interface == "orbit" { Some(51820) } else { NodeNetfilter.wireguard_port(interface) }
    }
}

struct Ticks(Cell<u64>);

impl Clock for &Ticks {
    fn now(&self) -> u64 {
        self.0.get()
    }
}

struct Lab {
    dir: tempfile::TempDir,
    clock: Ticks,
}

impl Lab {
    fn new() -> Self {
        lab();
        Self { dir: tempfile::tempdir().unwrap(), clock: Ticks(Cell::new(1_000)) }
    }
    fn store(&self) -> Store<LabNet, &Ticks> {
        Store::new(self.dir.path().join("state"), self.dir.path().join("backend"), LabNet, &self.clock)
    }
    fn generation(&self) -> Option<u64> {
        let status = self.store().refresh();
        status.live_generation
    }
}

fn policy(generation: u64, mode: &str, input: serde_json::Value, forward: serde_json::Value) -> serde_json::Value {
    json!({
        "table": "orbit_firewall", "generation": generation, "mode": mode, "wireguard_interface": "orbit", "wireguard_ports": [51820],
        "input": input, "forward": forward,
    })
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn nft_decodes_every_rule_as_written() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    let input = json!([
        {"comment": "orbit:wireguard-members", "action": "accept", "iifname": "orbit", "daddr": "10.45.0.2"},
        {"comment": "orbit:rule-1", "action": "accept", "saddr": "198.51.100.0/24", "protocol": "tcp", "dport": "6000:6100"},
        {"comment": "orbit:rule-2", "action": "drop", "saddr": "2001:db8::/32", "protocol": "udp", "sport": "53", "dport": "9000"},
    ]);
    let forward = json!([
        {"comment": "orbit:container-deny", "action": "drop", "not_iifname": ["br-*", "docker0"],
         "original": {"protocol": "tcp", "dport": "8080", "saddr": "203.0.113.0/24"}},
        {"comment": "orbit:docker-bridges", "action": "accept", "oifname": "br-*"},
    ]);
    lab.store().apply(&policy(1, "enforce", input.clone(), forward.clone())).unwrap();
    let text = nft_list();
    let hash = lab.store().refresh().hash.unwrap();
    let expected = format!(
        r#"table inet orbit_firewall {{
	comment "generation=1 mode=enforce sha256={hash}"
	chain input {{
		type filter hook input priority filter; policy drop;
		iifname "lo" counter packets 0 bytes 0 accept comment "floor:loopback"
		ct state established,related counter packets 0 bytes 0 accept comment "floor:established"
		ct state invalid counter packets 0 bytes 0 drop comment "floor:invalid"
		icmp type destination-unreachable counter packets 0 bytes 0 accept comment "floor:icmp"
		icmp type echo-request counter packets 0 bytes 0 accept comment "floor:icmp"
		icmp type 11-12 counter packets 0 bytes 0 accept comment "floor:icmp"
		icmpv6 type 1-4 counter packets 0 bytes 0 accept comment "floor:icmpv6"
		icmpv6 type echo-request counter packets 0 bytes 0 accept comment "floor:icmpv6"
		icmpv6 type 130-137 counter packets 0 bytes 0 accept comment "floor:icmpv6"
		icmpv6 type mld2-listener-report counter packets 0 bytes 0 accept comment "floor:icmpv6"
		meta nfproto ipv4 udp sport 67 udp dport 68 counter packets 0 bytes 0 accept comment "floor:dhcp"
		ip6 saddr fe80::/10 udp sport 547 udp dport 546 counter packets 0 bytes 0 accept comment "floor:dhcpv6"
		iifname "orbit" tcp dport 22 counter packets 0 bytes 0 accept comment "floor:ssh-wireguard"
		udp dport 51820 counter packets 0 bytes 0 accept comment "floor:wireguard"
		iifname "orbit" ip daddr 10.45.0.2 counter packets 0 bytes 0 accept comment "orbit:wireguard-members"
		ip saddr 198.51.100.0/24 tcp dport 6000-6100 counter packets 0 bytes 0 accept comment "orbit:rule-1"
		ip6 saddr 2001:db8::/32 udp sport 53 udp dport 9000 counter packets 0 bytes 0 drop comment "orbit:rule-2"
	}}

	chain forward {{
		type filter hook forward priority filter - 1; policy drop;
		ct state established,related counter packets 0 bytes 0 accept comment "floor:established"
		ct state invalid counter packets 0 bytes 0 drop comment "floor:invalid"
		iifname != "br-*" iifname != "docker0" ct status dnat ct protocol tcp ct original proto-dst 8080 meta nfproto ipv4 ct original ip saddr 203.0.113.0/24 counter packets 0 bytes 0 drop comment "orbit:container-deny"
		oifname "br-*" counter packets 0 bytes 0 accept comment "orbit:docker-bridges"
	}}
}}
"#
    );
    print_diff(&expected, &text);
    assert_eq!(text, expected);
    // The live view reads the Gateway's rules back from the kernel: the executor's own rules stay out.
    let status = lab.store().refresh();
    let live: Vec<(String, String, String, String)> = status
        .rules
        .iter()
        .map(|r| (r.comment.clone(), r.action.clone(), r.port.clone(), r.source.clone()))
        .collect();
    assert_eq!(live, vec![
        ("orbit:wireguard-members".to_owned(), "allow".to_owned(), "any".to_owned(), "any".to_owned()),
        ("orbit:rule-1".to_owned(), "allow".to_owned(), "6000:6100".to_owned(), "198.51.100.0/24".to_owned()),
        ("orbit:rule-2".to_owned(), "deny".to_owned(), "9000".to_owned(), "2001:db8::/32".to_owned()),
        ("orbit:docker-bridges".to_owned(), "allow".to_owned(), "any".to_owned(), "any".to_owned()),
    ], "the container deny's pre-DNAT twin is left out; the Gateway filters its own Docker hand-off");
    assert_eq!(status.rules[0].destination, "10.45.0.2");
    assert_eq!(status.rules[0].in_interface.as_deref(), Some("orbit"));

    // Shadow decodes too: its chains, sets and recording rules.
    lab.store().apply(&policy(2, "shadow", input, forward)).unwrap();
    let shadow = nft_list();
    for needle in [
        "type filter hook input priority filter + 5; policy accept;",
        "type filter hook forward priority filter + 5; policy accept;",
        "set would_drop4_input {",
        "type ifname . ipv4_addr . inet_proto . inet_service",
        "type ifname . ipv6_addr . inet_proto . inet_service",
        "flags dynamic,timeout",
        "ip6 saddr 2001:db8::/32 udp sport 53 udp dport 9000 counter packets 0 bytes 0 goto would_drop_input comment \"orbit:rule-2\"",
        "goto would_drop_input comment \"policy\"",
        "chain would_drop_input {",
        "add @would_drop4_input { iifname . ip saddr . meta l4proto . tcp dport }",
        "meta l4proto != tcp meta l4proto != udp add @would_drop6_input { iifname . ip6 saddr . meta l4proto . 0 }",
        "limit rate 10/minute burst 5 packets log prefix \"firewall would-drop: \" comment \"would-drop:record\"",
    ] {
        assert!(shadow.contains(needle), "missing {needle:?} in\n{shadow}");
    }
    assert!(!shadow.contains(" drop comment"), "shadow drops nothing:\n{shadow}");
}

fn print_diff(expected: &str, actual: &str) {
    for (e, a) in expected.lines().zip(actual.lines()) {
        if e != a {
            eprintln!("expected: {e}\n  actual: {a}");
        }
    }
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn an_empty_gateway_policy_keeps_ssh_over_wireguard_and_nothing_else() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    listen("0.0.0.0:22");
    listen("0.0.0.0:9000");
    assert!(connects("public", "203.0.113.1:22"), "open before the table");
    let held = in_ns("outside", || TcpStream::connect("10.45.0.2:9000").unwrap());
    lab.store().apply(&policy(1, "enforce", json!([]), json!([]))).unwrap();
    assert!(connects("outside", "10.45.0.2:22"), "a new SSH connection over WireGuard");
    assert!(!connects("public", "203.0.113.1:22"), "no public SSH");
    assert!(!connects("outside", "10.45.0.2:9000"), "nothing else over WireGuard");
    // The connection made before the table still works: established traffic passes.
    let mut held = held;
    std::io::Write::write_all(&mut held, b"still here").unwrap();
    // A replace keeps it too.
    lab.store().apply(&policy(2, "enforce", json!([]), json!([]))).unwrap();
    std::io::Write::write_all(&mut held, b"after replace").unwrap();
    assert!(connects("outside", "10.45.0.2:22"));
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn a_refused_batch_changes_nothing() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    lab.store().apply(&policy(1, "enforce", json!([]), json!([]))).unwrap();
    let before = nft_list();
    let mut broken = orbit_executor_firewall::policy::render(
        &orbit_executor_firewall::policy::Policy::from_input(&policy(2, "enforce", json!([]), json!([]))).unwrap(),
        &[51820],
    );
    broken.rules.push(orbit_executor_firewall::nft::Rule {
        chain: "missing".into(),
        comment: "x".into(),
        exprs: vec![orbit_executor_firewall::nft::Expr::Counter],
    });
    let refused = NodeNetfilter.replace(&broken).unwrap_err();
    assert!(refused.detail.contains("No such file or directory") || !refused.detail.is_empty(), "{}", refused.detail);
    assert_eq!(refused.code, "firewall.apply_failed");
    assert_eq!(nft_list(), before, "the old table is untouched");
    assert_eq!(lab.generation(), Some(1));
    // ufw's chains in `ip filter` are seen.
    assert!(!lab.store().refresh().ufw_loaded);
    sh("nft add table ip filter; nft add chain ip filter ufw-user-input");
    assert!(lab.store().refresh().ufw_loaded);
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn shadow_never_drops_and_records_what_it_would_drop() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    listen("0.0.0.0:9000");
    let deny = json!([{"comment": "orbit:deny-9000", "action": "drop", "protocol": "tcp", "dport": "9000"}]);
    lab.store().apply(&policy(1, "shadow", deny, json!([]))).unwrap();
    assert!(connects("public", "203.0.113.1:9000"), "shadow lets it through");
    let read = lab.store().read().unwrap();
    let flows = read["would_drop"]["flows"].as_array().unwrap();
    assert!(
        flows.contains(&json!({"chain": "input", "iifname": "eth9", "saddr": "203.0.113.9", "protocol": 6, "dport": 9000})),
        "{read}"
    );
    assert!(read["would_drop"]["packets"].as_u64().unwrap() > 0, "{read}");
    assert_eq!(read["live"]["mode"], "shadow");
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn confirm_expiry_restart_and_boot_restore_the_applied_policy() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    listen("0.0.0.0:22");
    lab.store().apply(&policy(1, "enforce", json!([]), json!([]))).unwrap();
    // A pending policy that would lock SSH out if the floor allowed it: it still keeps SSH over WireGuard.
    let mut pending = policy(2, "enforce", json!([{"comment": "orbit:x", "action": "drop", "protocol": "tcp", "dport": "22"}]), json!([]));
    pending["confirm_seconds"] = json!(30);
    lab.store().apply(&pending).unwrap();
    assert!(connects("outside", "10.45.0.2:22"), "the floor comes before any Gateway rule");
    lab.clock.0.set(1_031);
    assert!(lab.store().expire());
    assert_eq!(lab.generation(), Some(1));
    assert_eq!(lab.store().refresh().state, "rolled_back");

    // An executor restart inside the window.
    pending["generation"] = json!(3);
    lab.store().apply(&pending).unwrap();
    assert_eq!(lab.generation(), Some(3));
    lab.store().recover().unwrap();
    assert_eq!(lab.generation(), Some(1));

    // A reboot inside the window: the ruleset is gone, then the boot unit loads the applied one.
    pending["generation"] = json!(4);
    lab.store().apply(&pending).unwrap();
    sh("nft delete table inet orbit_firewall");
    assert_eq!(lab.store().boot(&Floor { table: "orbit_firewall".into(), interface: "orbit".into(), ports: vec![51820] }).unwrap(), "applied");
    assert_eq!(lab.generation(), Some(1));
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn a_boot_without_its_saved_policy_loads_a_floor_that_drops_forwarding() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    listen("0.0.0.0:22");
    in_ns("ctr", || listen("0.0.0.0:80"));
    assert!(connects("public", "172.30.0.2:80"), "routed before the table");
    std::fs::write(lab.dir.path().join("backend"), "nft\n").unwrap();
    assert_eq!(lab.store().boot(&Floor { table: "orbit_firewall".into(), interface: "orbit".into(), ports: vec![51820] }).unwrap(), "fallback");
    assert!(!connects("public", "172.30.0.2:80"), "forwarding drops");
    assert!(connects("outside", "10.45.0.2:22"), "SSH over WireGuard stays");
    assert!(!connects("public", "203.0.113.1:22"));
    assert_eq!(lab.store().refresh().state, "fallback");
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn a_container_port_deny_matches_the_published_port_before_dnat() {
    if !guard() {
        return;
    }
    let lab = Lab::new();
    in_ns("ctr", || listen("0.0.0.0:80"));
    sh(r"nft -f - <<'EOF'
table ip fixture_nat {
    chain pre { type nat hook prerouting priority dstnat; tcp dport 8080 dnat to 172.30.0.2:80; }
}
EOF");
    let forward = |deny_from: &str| {
        json!([
            {"comment": "orbit:container-deny", "action": "drop", "not_iifname": ["br-*"],
             "original": {"protocol": "tcp", "dport": "8080", "saddr": deny_from}},
            {"comment": "orbit:docker-bridges", "action": "accept", "oifname": "br-*"},
        ])
    };
    lab.store().apply(&policy(1, "enforce", json!([]), forward("198.51.100.0/24"))).unwrap();
    assert!(connects("public", "203.0.113.1:8080"), "another source is not denied");
    lab.store().apply(&policy(2, "enforce", json!([]), forward("203.0.113.0/24"))).unwrap();
    assert!(!connects("public", "203.0.113.1:8080"), "the published port is denied for this source");
    // The same container's port reached on its own address is not the published port: no DNAT, not denied.
    assert!(connects("public", "172.30.0.2:80"));
}

#[test]
#[ignore = "needs root in a private network namespace: scripts/netns-tests"]
fn the_wireguard_listen_port_comes_from_the_kernel() {
    if !guard() {
        return;
    }
    lab();
    assert_eq!(kernel::wireguard_port("missing0").unwrap(), None);
    sh("ip link add wgt type wireguard");
    sh("wg set wgt listen-port 51999");
    assert_eq!(kernel::wireguard_port("wgt").unwrap(), Some(51999));
}
