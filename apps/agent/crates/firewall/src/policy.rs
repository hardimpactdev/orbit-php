//! `firewall.policy.apply`'s input, its checks, and the one table it renders.
//!
//! The Gateway sends a Node's whole policy: its table's name, its generation, its mode and its rules for the input and
//! forward hooks in their final order. The executor adds the lockout floor before the Gateway's rules and renders that
//! one `inet` table ([`render`]):
//!
//! - **Enforce:** `input` at priority `filter` (0) and `forward` at `filter - 1`, both with policy drop. Docker's iptables
//!   chains and incus run at `filter`, so a drop here is final for them and an accept only passes the packet on.
//! - **Shadow:** both chains at `filter + 5` with policy accept. Every drop, the floor's too, becomes `goto
//!   would_drop_<chain>`: a counter, a record of `iifname . saddr . l4proto . dport` in a dynamic set, and a rate-limited
//!   log line. Shadow never drops a packet.
//!
//! The floor ([`floor`]) is the lockout guard and nothing more: loopback, established and related, invalid dropped, the
//! ICMP and `ICMPv6` control messages a host needs, the DHCP and `DHCPv6` clients, SSH on the `WireGuard` interface only, and
//! the `WireGuard` listen ports. Everything else, `WireGuard` member trust too, is the Gateway's.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::nft::{Base, Chain, CmpOp, CtKey, Expr, Hook, MetaKey, Rule as NftRule, Ruleset, Set, Verdict, REG32};

/// The most rules the Gateway may send for one hook.
pub const MAX_RULES: usize = 1024;
/// The most `WireGuard` ports a policy may name.
const MAX_PORTS: usize = 8;
/// Elements a would-drop set holds, and how long each lives.
const WOULD_DROP_SIZE: u32 = 4096;
const WOULD_DROP_TIMEOUT_MS: u64 = 24 * 3600 * 1000;
/// The log prefix of a would-drop line.
pub const WOULD_DROP_LOG: &str = "firewall would-drop: ";

/// An IP family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Family {
    /// IPv4.
    Four,
    /// IPv6.
    Six,
}

impl Family {
    const fn of(ip: IpAddr) -> Self {
        if ip.is_ipv6() {
            Self::Six
        } else {
            Self::Four
        }
    }
}

/// A rule's family on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum IpFamily {
    /// IPv4.
    #[serde(rename = "ip")]
    Ip,
    /// IPv6.
    #[serde(rename = "ip6")]
    Ip6,
}

impl IpFamily {
    const fn family(self) -> Family {
        match self {
            Self::Ip => Family::Four,
            Self::Ip6 => Family::Six,
        }
    }
}

/// Which address of a packet a match reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Source,
    Destination,
}

/// Whether an interface name may end in `*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Names {
    Exact,
    Wildcard,
}

/// A refusal's stable code.
pub type Refusal = &'static str;
const INVALID: Refusal = "firewall.input_invalid";

/// Enforce or shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Mode {
    /// The table decides: drops drop.
    Enforce,
    /// The table only records what it would drop.
    Shadow,
}

impl Mode {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Shadow => "shadow",
        }
    }
}

/// Accept or drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Action {
    /// Accept the packet in this table.
    Accept,
    /// Drop the packet (shadow: record it).
    Drop,
}

/// TCP or UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl Protocol {
    const fn number(self) -> u8 {
        match self {
            Self::Tcp => 6,
            Self::Udp => 17,
        }
    }
}

/// The original (pre-DNAT) tuple of a forwarded connection: how a rule names a container's published port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Original {
    /// The protocol the client used.
    pub protocol: Protocol,
    /// The published port or range, `n` or `first:last`.
    pub dport: String,
    /// The client's address or CIDR, for a source-scoped rule.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub saddr: Option<String>,
}

/// One Gateway rule. Every field it leaves out matches anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// The rule's identity, such as `orbit:gateway-nats` or `orbit:rule-12`; `nft list` shows it.
    pub comment: String,
    /// Accept or drop.
    pub action: Action,
    /// `ip` or `ip6`: the rule matches only that family. Addresses imply it; this names it for a rule without one.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub family: Option<IpFamily>,
    /// The input interface; a trailing `*` matches a prefix.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub iifname: Option<String>,
    /// The output interface (forward only); a trailing `*` matches a prefix.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub oifname: Option<String>,
    /// Input interfaces the rule does not match, such as Docker's bridges for hairpin traffic.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_iifname: Vec<String>,
    /// Output interfaces the rule does not match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_oifname: Vec<String>,
    /// The source address or CIDR.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub saddr: Option<String>,
    /// The destination address or CIDR.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub daddr: Option<String>,
    /// TCP or UDP; needed for ports.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub protocol: Option<Protocol>,
    /// The source port or range.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub sport: Option<String>,
    /// The destination port or range.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub dport: Option<String>,
    /// The pre-DNAT tuple (forward only): matches only connections that went through DNAT, such as a container's published port.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub original: Option<Original>,
}

/// The whole policy of one Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The `inet` table the policy owns, such as `orbit_firewall`: `[a-z][a-z0-9_]*`, at most 32 bytes.
    pub table: String,
    /// Monotonic per Node; an older generation is refused.
    pub generation: u64,
    /// Enforce or shadow.
    pub mode: Mode,
    /// With a value, the table is pending until `firewall.policy.confirm` arrives within this many seconds, else the
    /// executor restores the previous one.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "given")]
    pub confirm_seconds: Option<u32>,
    /// The `WireGuard` interface: SSH is allowed on it, and its kernel listen port is opened.
    pub wireguard_interface: String,
    /// `WireGuard` ports to open besides the interface's own, such as the hub's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wireguard_ports: Vec<u16>,
    /// The input hook's rules, in order.
    pub input: Vec<Rule>,
    /// The forward hook's rules, in order.
    pub forward: Vec<Rule>,
}

impl Policy {
    /// Parses and checks the order's input.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for anything outside the shape.
    pub fn from_input(input: &serde_json::Value) -> Result<Self, Refusal> {
        let policy: Self = serde_json::from_value(input.clone()).map_err(|_| INVALID)?;
        policy.check()?;
        Ok(policy)
    }

    /// The checks [`Policy::from_input`] runs.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid`.
    pub fn check(&self) -> Result<(), Refusal> {
        let confirm_ok = self.confirm_seconds.map_or(true, |s| (5..=900).contains(&s));
        if self.generation == 0
            || !table_name(&self.table)
            || !confirm_ok
            || !interface(&self.wireguard_interface, Names::Exact)
            || self.wireguard_ports.len() > MAX_PORTS
            || self.wireguard_ports.contains(&0)
            || self.input.len() > MAX_RULES
            || self.forward.len() > MAX_RULES
        {
            return Err(INVALID);
        }
        for rule in &self.input {
            rule.check(Hook::INPUT)?;
        }
        for rule in &self.forward {
            rule.check(Hook::FORWARD)?;
        }
        Ok(())
    }

    /// The policy's identity: SHA-256 of its canonical JSON, as hex.
    ///
    /// # Panics
    ///
    /// Never: a policy is plain data and always serialises.
    #[must_use]
    pub fn hash(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("a policy serialises");
        hex(&Sha256::digest(bytes))
    }
}

/// An optional field's value when it is given: an explicit `null` is refused, not read as left out.
fn given<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

impl Rule {
    fn check(&self, hook: Hook) -> Result<(), Refusal> {
        let forward = hook == Hook::FORWARD;
        let names = self.not_iifname.iter().chain(&self.not_oifname);
        let ports = [&self.sport, &self.dport];
        let bad = !comment(&self.comment)
            || self.iifname.as_deref().is_some_and(|n| !interface(n, Names::Wildcard))
            || self.oifname.as_deref().is_some_and(|n| !interface(n, Names::Wildcard))
            || (!forward && (self.oifname.is_some() || !self.not_oifname.is_empty() || self.original.is_some()))
            || self.not_iifname.len() + self.not_oifname.len() > 8
            || names.clone().any(|n| !interface(n, Names::Wildcard))
            || ports.iter().any(|p| p.as_deref().is_some_and(|p| port_range(p).is_none()))
            || (self.protocol.is_none() && (self.sport.is_some() || self.dport.is_some()));
        if bad {
            return Err(INVALID);
        }
        let mut family = self.family.map(IpFamily::family);
        for address in [&self.saddr, &self.daddr].into_iter().flatten() {
            let (ip, _) = cidr(address).ok_or(INVALID)?;
            if family.is_some_and(|f| f != Family::of(ip)) {
                return Err(INVALID);
            }
            family = Some(Family::of(ip));
        }
        if let Some(original) = &self.original {
            port_range(&original.dport).ok_or(INVALID)?;
            if let Some(saddr) = &original.saddr {
                let (ip, _) = cidr(saddr).ok_or(INVALID)?;
                if family.is_some_and(|f| f != Family::of(ip)) {
                    return Err(INVALID);
                }
            }
        }
        Ok(())
    }
}

/// A table name: a lower-case letter, then lower-case letters, digits and `_`, at most 32 bytes.
#[must_use]
pub fn table_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A comment: 1 to 96 printable ASCII bytes.
fn comment(text: &str) -> bool {
    (1..=96).contains(&text.len()) && text.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'"' && b != b'\\')
}

/// A `WireGuard` interface name as the policy and the boot unit take it: 1 to 15 bytes of `[A-Za-z0-9_.-]`.
#[must_use]
pub fn interface_name(name: &str) -> bool {
    interface(name, Names::Exact)
}

/// An interface name, 1 to 15 bytes of `[A-Za-z0-9_.-]`, with an optional trailing `*` when `wildcard`.
fn interface(name: &str, names: Names) -> bool {
    let stem = if names == Names::Wildcard { name.strip_suffix('*').unwrap_or(name) } else { name };
    (1..=15).contains(&stem.len()) && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// `n` or `first:last` within 1..=65535, first <= last.
#[must_use]
pub fn port_range(text: &str) -> Option<(u16, u16)> {
    let number = |s: &str| {
        (!s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0'))
            .then(|| s.parse::<u16>().ok())
            .flatten()
            .filter(|n| *n > 0)
    };
    match text.split_once(':') {
        None => number(text).map(|n| (n, n)),
        Some((a, b)) => {
            let (a, b) = (number(a)?, number(b)?);
            (a < b).then_some((a, b))
        }
    }
}

/// An address or a canonical CIDR (no host bits set), as the network and prefix length.
#[must_use]
pub fn cidr(text: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = match text.split_once('/') {
        None => (text, None),
        Some((a, p)) => (a, Some(p)),
    };
    let ip: IpAddr = address.parse().ok()?;
    let max = if ip.is_ipv6() { 128 } else { 32 };
    let bits = match prefix {
        None => max,
        Some(p) if !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()) => p.parse::<u8>().ok()?,
        Some(_) => return None,
    };
    if bits > max || bits == 0 {
        return None;
    }
    let canonical = match ip {
        IpAddr::V4(v4) => u32::from(v4) & !mask32(bits) == 0 || bits == 32,
        IpAddr::V6(v6) => u128::from(v6) & !mask128(bits) == 0 || bits == 128,
    };
    canonical.then_some((ip, bits))
}

fn mask32(bits: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0)
}

fn mask128(bits: u8) -> u128 {
    u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------------------------------
// Rendering

const R: u32 = REG32;

fn meta(key: MetaKey) -> Expr {
    Expr::Meta { key, dreg: R }
}

fn cmp(op: CmpOp, data: impl Into<Vec<u8>>) -> Expr {
    Expr::Cmp { sreg: R, op, data: data.into() }
}

fn nfproto(family: Family) -> [Expr; 2] {
    let proto = match family {
        Family::Four => crate::nft::NFPROTO_IPV4,
        Family::Six => crate::nft::NFPROTO_IPV6,
    };
    [meta(MetaKey::NFPROTO), cmp(CmpOp::EQ, [proto])]
}

fn l4(protocol: u8) -> [Expr; 2] {
    [meta(MetaKey::L4PROTO), cmp(CmpOp::EQ, [protocol])]
}

/// `iifname`/`oifname` equal to or different from a name; a trailing `*` compares only the prefix, as `nft` does.
fn ifname(key: MetaKey, name: &str, op: CmpOp) -> [Expr; 2] {
    let bytes = if let Some(prefix) = name.strip_suffix('*') {
        prefix.as_bytes().to_vec()
    } else {
        let mut v = vec![0u8; 16];
        v[..name.len()].copy_from_slice(name.as_bytes());
        v
    };
    [meta(key), cmp(op, bytes)]
}

/// A value in `[first, last]` already loaded in the register.
fn range(first: &[u8], last: &[u8]) -> Vec<Expr> {
    if first == last {
        vec![cmp(CmpOp::EQ, first)]
    } else {
        vec![cmp(CmpOp::GTE, first), cmp(CmpOp::LTE, last)]
    }
}

/// `ip saddr`/`ip6 saddr` (or daddr) within a CIDR.
fn address(text: &str, side: Side) -> Vec<Expr> {
    let source = side == Side::Source;
    let (ip, bits) = cidr(text).expect("checked");
    let (offset, len, net, mask): (u32, u32, Vec<u8>, Vec<u8>) = match ip {
        IpAddr::V4(v4) => (if source { 12 } else { 16 }, 4, v4.octets().to_vec(), mask32(bits).to_be_bytes().to_vec()),
        IpAddr::V6(v6) => (if source { 8 } else { 24 }, 16, v6.octets().to_vec(), mask128(bits).to_be_bytes().to_vec()),
    };
    let mut out = Vec::from(nfproto(Family::of(ip)));
    out.push(Expr::Payload { dreg: R, base: Base::NETWORK, offset, len });
    if mask.iter().any(|b| *b != 0xff) {
        out.push(Expr::Bitwise { reg: R, xor: vec![0; mask.len()], mask });
    }
    out.push(cmp(CmpOp::EQ, net));
    out
}

/// A transport port (offset 0 source, 2 destination) within a range.
fn port(range_text: &str, offset: u32) -> Vec<Expr> {
    let (a, b) = port_range(range_text).expect("checked");
    let mut out = vec![Expr::Payload { dreg: R, base: Base::TRANSPORT, offset, len: 2 }];
    out.extend(range(&a.to_be_bytes(), &b.to_be_bytes()));
    out
}

/// `ct state` has one of these bits.
fn ct_state(bits: u32) -> Vec<Expr> {
    vec![
        Expr::Ct { dreg: R, key: CtKey::STATE, direction: None },
        Expr::Bitwise { reg: R, mask: bits.to_ne_bytes().to_vec(), xor: vec![0; 4] },
        cmp(CmpOp::NEQ, 0u32.to_ne_bytes()),
    ]
}

/// `ct status dnat ct original protocol P ct original proto-dst D [ct original saddr S]`.
fn original(o: &Original) -> Vec<Expr> {
    const IPS_DST_NAT: u32 = 1 << 5;
    let mut out = vec![
        Expr::Ct { dreg: R, key: CtKey::STATUS, direction: None },
        Expr::Bitwise { reg: R, mask: IPS_DST_NAT.to_ne_bytes().to_vec(), xor: vec![0; 4] },
        cmp(CmpOp::NEQ, 0u32.to_ne_bytes()),
        Expr::Ct { dreg: R, key: CtKey::PROTOCOL, direction: Some(0) },
        cmp(CmpOp::EQ, [o.protocol.number()]),
        Expr::Ct { dreg: R, key: CtKey::PROTO_DST, direction: Some(0) },
    ];
    let (a, b) = port_range(&o.dport).expect("checked");
    out.extend(range(&a.to_be_bytes(), &b.to_be_bytes()));
    if let Some(saddr) = &o.saddr {
        let (ip, bits) = cidr(saddr).expect("checked");
        let (key, net, mask): (CtKey, Vec<u8>, Vec<u8>) = match ip {
            IpAddr::V4(v4) => (CtKey::SRC_IP, v4.octets().to_vec(), mask32(bits).to_be_bytes().to_vec()),
            IpAddr::V6(v6) => (CtKey::SRC_IP6, v6.octets().to_vec(), mask128(bits).to_be_bytes().to_vec()),
        };
        out.extend(nfproto(Family::of(ip)));
        out.push(Expr::Ct { dreg: R, key, direction: Some(0) });
        if mask.iter().any(|b| *b != 0xff) {
            out.push(Expr::Bitwise { reg: R, xor: vec![0; mask.len()], mask });
        }
        out.push(cmp(CmpOp::EQ, net));
    }
    out
}

/// The matches of one Gateway rule, without its counter and verdict.
fn matches(rule: &Rule) -> Vec<Expr> {
    let mut out = Vec::new();
    if let Some(name) = &rule.iifname {
        out.extend(ifname(MetaKey::IIFNAME, name, CmpOp::EQ));
    }
    for name in &rule.not_iifname {
        out.extend(ifname(MetaKey::IIFNAME, name, CmpOp::NEQ));
    }
    if let Some(name) = &rule.oifname {
        out.extend(ifname(MetaKey::OIFNAME, name, CmpOp::EQ));
    }
    for name in &rule.not_oifname {
        out.extend(ifname(MetaKey::OIFNAME, name, CmpOp::NEQ));
    }
    if let Some(original) = &rule.original {
        out.extend(self::original(original));
    }
    if let Some(family) = rule.family.filter(|_| rule.saddr.is_none() && rule.daddr.is_none()) {
        out.extend(nfproto(family.family()));
    }
    if let Some(saddr) = &rule.saddr {
        out.extend(address(saddr, Side::Source));
    }
    if let Some(daddr) = &rule.daddr {
        out.extend(address(daddr, Side::Destination));
    }
    if let Some(protocol) = rule.protocol {
        out.extend(l4(protocol.number()));
        if let Some(sport) = &rule.sport {
            out.extend(port(sport, 0));
        }
        if let Some(dport) = &rule.dport {
            out.extend(port(dport, 2));
        }
    }
    out
}

/// The hooks of the table, with their base chain names.
const CHAINS: [(&str, Hook); 2] = [("input", Hook::INPUT), ("forward", Hook::FORWARD)];

fn would_drop_chain(chain: &str) -> String {
    format!("would_drop_{chain}")
}

/// The ICMP types `[first, last]` this host accepts: unreachable (3), echo request (8), time exceeded and parameter
/// problem (11-12).
const ICMP: [(u8, u8); 3] = [(3, 3), (8, 8), (11, 12)];
/// The `ICMPv6` types: errors 1-4 (path MTU discovery needs 2), echo request (128), MLD and neighbour discovery and
/// redirect (130-137), `MLDv2` reports (143).
const ICMPV6: [(u8, u8); 4] = [(1, 4), (128, 128), (130, 137), (143, 143)];

/// The lockout floor of one chain, before the Gateway's rules. `ports` are the `WireGuard` listen ports.
#[must_use]
pub fn floor(chain: &str, wireguard_interface: &str, ports: &[u16]) -> Vec<(String, Vec<Expr>, Action)> {
    let mut out: Vec<(String, Vec<Expr>, Action)> = Vec::new();
    let accept = |comment: &str, exprs: Vec<Expr>| (format!("floor:{comment}"), exprs, Action::Accept);
    if chain == "input" {
        out.push(accept("loopback", Vec::from(ifname(MetaKey::IIFNAME, "lo", CmpOp::EQ))));
    }
    // Established and related; then invalid dropped.
    out.push(accept("established", ct_state(2 | 4)));
    out.push(("floor:invalid".to_owned(), ct_state(1), Action::Drop));
    if chain != "input" {
        return out;
    }
    for (first, last) in ICMP {
        let mut e = Vec::from(nfproto(Family::Four));
        e.extend(l4(1));
        e.push(Expr::Payload { dreg: R, base: Base::TRANSPORT, offset: 0, len: 1 });
        e.extend(range(&[first], &[last]));
        out.push(accept("icmp", e));
    }
    for (first, last) in ICMPV6 {
        let mut e = Vec::from(nfproto(Family::Six));
        e.extend(l4(58));
        e.push(Expr::Payload { dreg: R, base: Base::TRANSPORT, offset: 0, len: 1 });
        e.extend(range(&[first], &[last]));
        out.push(accept("icmpv6", e));
    }
    // DHCP client: replies from server port 67 to client port 68; DHCPv6 from link-local 547 to 546.
    let mut dhcp = Vec::from(nfproto(Family::Four));
    dhcp.extend(l4(17));
    dhcp.extend(port("67", 0));
    dhcp.extend(port("68", 2));
    out.push(accept("dhcp", dhcp));
    let mut dhcp6 = address("fe80::/10", Side::Source);
    dhcp6.extend(l4(17));
    dhcp6.extend(port("547", 0));
    dhcp6.extend(port("546", 2));
    out.push(accept("dhcpv6", dhcp6));
    let mut ssh = Vec::from(ifname(MetaKey::IIFNAME, wireguard_interface, CmpOp::EQ));
    ssh.extend(l4(6));
    ssh.extend(port("22", 2));
    out.push(accept("ssh-wireguard", ssh));
    for p in ports {
        let mut wg = Vec::from(l4(17));
        wg.extend(port(&p.to_string(), 2));
        out.push(accept("wireguard", wg));
    }
    out
}

/// The would-drop sets and recording rules of one chain (shadow only).
fn would_drop(chain: &str, first_id: u32) -> (Vec<Set>, Vec<NftRule>) {
    // nft's TYPE_IFNAME (41), TYPE_IPADDR (7) or TYPE_IP6ADDR (8), TYPE_INET_PROTOCOL (12), TYPE_INET_SERVICE (13).
    let key_type = |ip: u32| ((((0x29 << 6) | ip) << 6 | 0x0c) << 6) | 0x0d;
    let target = would_drop_chain(chain);
    let mut sets = Vec::new();
    let mut rules = vec![NftRule {
        chain: target.clone(),
        comment: WOULD_DROP_COUNTER.to_owned(),
        exprs: vec![Expr::Counter],
    }];
    for (index, family) in [Family::Four, Family::Six].into_iter().enumerate() {
        let six = family == Family::Six;
        let name = format!("would_drop{}_{chain}", if six { 6 } else { 4 });
        let id = first_id + u32::try_from(index).expect("two");
        let addr_len: u32 = if six { 16 } else { 4 };
        sets.push(Set {
            name: name.clone(),
            id,
            key_type: key_type(if six { 8 } else { 7 }),
            fields: vec![16, addr_len, 1, 2],
            size: WOULD_DROP_SIZE,
            timeout_ms: WOULD_DROP_TIMEOUT_MS,
        });
        // Registers: iifname in 4 words from REG32_00, then the address, the protocol, the port.
        let addr_reg = R + 4;
        let proto_reg = addr_reg + addr_len / 4;
        let port_reg = proto_reg + 1;
        for protocol in [Some(6u8), Some(17u8), None] {
            let mut e = Vec::from(nfproto(family));
            e.push(meta(MetaKey::L4PROTO));
            if let Some(p) = protocol {
                e.push(cmp(CmpOp::EQ, [p]));
            } else {
                e.push(cmp(CmpOp::NEQ, [6]));
                e.push(cmp(CmpOp::NEQ, [17]));
            }
            e.push(Expr::Meta { key: MetaKey::IIFNAME, dreg: R });
            e.push(Expr::Payload { dreg: addr_reg, base: Base::NETWORK, offset: if six { 8 } else { 12 }, len: addr_len });
            e.push(Expr::Meta { key: MetaKey::L4PROTO, dreg: proto_reg });
            e.push(if protocol.is_some() {
                Expr::Payload { dreg: port_reg, base: Base::TRANSPORT, offset: 2, len: 2 }
            } else {
                Expr::Immediate { dreg: port_reg, data: vec![0; 4] }
            });
            e.push(Expr::Dynset { set: name.clone(), set_id: id, sreg_key: R });
            e.push(Expr::Limit { rate: 10, unit_seconds: 60, burst: 5 });
            e.push(Expr::Log { prefix: WOULD_DROP_LOG.to_owned() });
            rules.push(NftRule { chain: target.clone(), comment: "would-drop:record".to_owned(), exprs: e });
        }
    }
    (sets, rules)
}

/// The comment of each chain's would-drop counter, which a read sums.
pub const WOULD_DROP_COUNTER: &str = "would-drop";

/// The table's comment: the policy's identity, which the executor reads back instead of decoding expressions.
#[must_use]
pub fn table_comment(generation: u64, mode: Mode, hash: &str) -> String {
    format!("generation={generation} mode={} sha256={hash}", mode.as_str())
}

/// The identity a table comment names.
#[must_use]
pub fn parse_table_comment(text: &str) -> Option<(u64, String, String)> {
    let mut parts = text.split(' ');
    let generation = parts.next()?.strip_prefix("generation=")?.parse().ok()?;
    let mode = parts.next()?.strip_prefix("mode=")?.to_owned();
    let hash = parts.next()?.strip_prefix("sha256=")?.to_owned();
    parts.next().is_none().then_some((generation, mode, hash))
}

/// Renders the policy, with these `WireGuard` listen ports, as one table.
#[must_use]
pub fn render(policy: &Policy, ports: &[u16]) -> Ruleset {
    render_rules(&policy.table, policy.generation, policy.mode, &policy.hash(), &policy.wireguard_interface, ports, [&policy.input, &policy.forward])
}

/// The fallback a boot loads when no applied policy can be read: the floor alone, enforcing, both policies drop.
#[must_use]
pub fn fallback(table: &str, wireguard_interface: &str, ports: &[u16]) -> Ruleset {
    render_rules(table, 0, Mode::Enforce, "fallback", wireguard_interface, ports, [&Vec::new(), &Vec::new()])
}

fn render_rules(table: &str, generation: u64, mode: Mode, hash: &str, interface: &str, ports: &[u16], rules: [&Vec<Rule>; 2]) -> Ruleset {
    let shadow = mode == Mode::Shadow;
    let mut out = Ruleset { table: table.to_owned(), comment: table_comment(generation, mode, hash), ..Ruleset::default() };
    let mut recording = Vec::new();
    for (index, ((chain, hook), gateway)) in CHAINS.into_iter().zip(rules).enumerate() {
        // Enforce: input at `filter`, forward at `filter - 1`, ahead of Docker's chains. Shadow: after everything.
        let priority = if shadow {
            5
        } else if hook == Hook::FORWARD {
            -1
        } else {
            0
        };
        out.chains.push(Chain { name: chain.to_owned(), base: Some((hook, priority, !shadow)) });
        let drop = || if shadow { Verdict::Goto(would_drop_chain(chain)) } else { Verdict::Drop };
        let verdict = |action| match action {
            Action::Accept => Verdict::Accept,
            Action::Drop => drop(),
        };
        let floor = floor(chain, interface, ports).into_iter();
        let gateway = gateway.iter().map(|r| (r.comment.clone(), matches(r), r.action));
        for (comment, mut exprs, action) in floor.chain(gateway) {
            exprs.push(Expr::Counter);
            exprs.push(Expr::Verdict(verdict(action)));
            out.rules.push(NftRule { chain: chain.to_owned(), comment, exprs });
        }
        if shadow {
            out.rules.push(NftRule {
                chain: chain.to_owned(),
                comment: "policy".to_owned(),
                exprs: vec![Expr::Verdict(drop())],
            });
            let (sets, rules) = would_drop(chain, 1 + 2 * u32::try_from(index).expect("two chains"));
            out.sets.extend(sets);
            out.chains.push(Chain { name: would_drop_chain(chain), base: None });
            recording.extend(rules);
        }
    }
    out.rules.extend(recording);
    out
}

/// The would-drop sets the read decodes: the set, its chain, and its family.
#[must_use]
pub fn would_drop_sets() -> Vec<(String, &'static str, Family)> {
    let mut out = Vec::new();
    for (chain, _) in CHAINS {
        for (digit, family) in [(4, Family::Four), (6, Family::Six)] {
            out.push((format!("would_drop{digit}_{chain}"), chain, family));
        }
    }
    out
}

/// One would-drop record, decoded from a set key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Flow {
    /// The hook.
    pub chain: String,
    /// The input interface.
    pub iifname: String,
    /// The source address.
    pub saddr: String,
    /// The IP protocol number.
    pub protocol: u8,
    /// The destination port; 0 for a protocol without ports.
    pub dport: u16,
}

/// Decodes a would-drop key: 16 bytes of interface name, the address (4 or 16), then the protocol and port words.
#[must_use]
pub fn flow(chain: &str, family: Family, key: &[u8]) -> Option<Flow> {
    let six = family == Family::Six;
    let addr_len = if six { 16 } else { 4 };
    if key.len() != 16 + addr_len + 8 {
        return None;
    }
    let name = &key[..16];
    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(16)];
    let addr = &key[16..16 + addr_len];
    let saddr = if six {
        IpAddr::from(<[u8; 16]>::try_from(addr).ok()?).to_string()
    } else {
        IpAddr::from(<[u8; 4]>::try_from(addr).ok()?).to_string()
    };
    let rest = &key[16 + addr_len..];
    Some(Flow {
        chain: chain.to_owned(),
        iifname: String::from_utf8_lossy(name).into_owned(),
        saddr,
        protocol: rest[0],
        dport: u16::from_be_bytes([rest[4], rest[5]]),
    })
}

/// One live rule as the Gateway's live view compares it: the shape of the agent's `ufw` fact rules
/// (docs/reference/firewall-nftables.md#the-live-view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveRule {
    /// `allow` or `deny`.
    pub action: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: String,
    /// The destination port, `first:last`, or `any`.
    pub port: String,
    /// The destination address or CIDR, or `any`.
    pub destination: String,
    /// The source port, or `any`.
    pub source_port: String,
    /// The source address or CIDR, or `any`.
    pub source: String,
    /// `in` or `fwd`.
    pub direction: String,
    /// The input interface.
    pub in_interface: Option<String>,
    /// The output interface.
    pub out_interface: Option<String>,
    /// `v4`, `v6`, or none for both.
    pub family: Option<String>,
    /// The rule's comment.
    pub comment: String,
}

/// Comments of the rules the executor adds itself, which the live view leaves out.
fn internal(comment: &str) -> bool {
    comment.starts_with("floor:") || comment.starts_with("would-drop") || comment == "policy"
}

fn interface_text(data: &[u8]) -> String {
    let end = data.iter().position(|b| *b == 0);
    let name = String::from_utf8_lossy(&data[..end.unwrap_or(data.len())]).into_owned();
    if end.is_none() && data.len() < 16 { format!("{name}*") } else { name }
}

fn address_text(network: &[u8], mask: Option<&[u8]>) -> Option<String> {
    let ip = match network.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(network).ok()?),
        16 => IpAddr::from(<[u8; 16]>::try_from(network).ok()?),
        _ => return None,
    };
    let bits: u32 = mask.map_or(u32::try_from(network.len() * 8).ok()?, |m| m.iter().map(|b| b.count_ones()).sum());
    Some(if usize::try_from(bits).ok()? == network.len() * 8 { ip.to_string() } else { format!("{ip}/{bits}") })
}

fn port_text(value: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(value.try_into().ok()?))
}

/// What [`describe`] last loaded into the register: a meta key, an address or a port (`true` for the source), or a
/// conntrack key.
enum Loaded {
    None,
    Meta(MetaKey),
    Address(bool),
    Port(bool),
    Ct,
}

/// Reads one rule back from its expressions as [`LiveRule`]: the inverse of the matches this crate writes. None for the
/// executor's own rules, a rule on another hook, the forward twin of an operator rule (its pre-DNAT tuple), and a rule
/// without an accept or drop verdict.
#[must_use]
pub fn describe(chain: &str, comment: &str, exprs: &[Expr]) -> Option<LiveRule> {
    if internal(comment) || !matches!(chain, "input" | "forward") {
        return None;
    }
    let mut rule = LiveRule {
        action: String::new(),
        protocol: "any".into(),
        port: "any".into(),
        destination: "any".into(),
        source_port: "any".into(),
        source: "any".into(),
        direction: if chain == "input" { "in".into() } else { "fwd".into() },
        in_interface: None,
        out_interface: None,
        family: None,
        comment: comment.to_owned(),
    };
    let mut loaded = Loaded::None;
    let mut mask: Option<Vec<u8>> = None;
    let mut low: Option<u16> = None;
    for expr in exprs {
        match expr {
            Expr::Meta { key, .. } => {
                loaded = Loaded::Meta(*key);
                mask = None;
            }
            Expr::Payload { base, offset, .. } if *base == Base::NETWORK => {
                loaded = Loaded::Address(matches!(offset, 12 | 8));
                mask = None;
            }
            Expr::Payload { base, offset, .. } if *base == Base::TRANSPORT => {
                loaded = Loaded::Port(*offset == 0);
                low = None;
            }
            Expr::Ct { .. } => {
                if let Expr::Ct { key, direction: Some(0), .. } = expr {
                    if *key == CtKey::PROTO_DST {
                        // A container's published port: the forward twin of an operator rule.
                        return None;
                    }
                }
                loaded = Loaded::Ct;
            }
            Expr::Bitwise { mask: m, .. } => mask = Some(m.clone()),
            Expr::Cmp { op, data, .. } => match &loaded {
                Loaded::Meta(key) if *key == MetaKey::IIFNAME && *op == CmpOp::EQ => rule.in_interface = Some(interface_text(data)),
                Loaded::Meta(key) if *key == MetaKey::OIFNAME && *op == CmpOp::EQ => rule.out_interface = Some(interface_text(data)),
                Loaded::Meta(key) if *key == MetaKey::NFPROTO => {
                    rule.family = match data.first() {
                        Some(2) => Some("v4".into()),
                        Some(10) => Some("v6".into()),
                        _ => rule.family.take(),
                    };
                }
                Loaded::Meta(key) if *key == MetaKey::L4PROTO && *op == CmpOp::EQ => {
                    rule.protocol = match data.first() {
                        Some(6) => "tcp".into(),
                        Some(17) => "udp".into(),
                        Some(other) => other.to_string(),
                        None => "any".into(),
                    };
                }
                Loaded::Address(source) => {
                    let text = address_text(data, mask.as_deref())?;
                    rule.family = Some(if data.len() == 16 { "v6".into() } else { "v4".into() });
                    if *source { rule.source = text } else { rule.destination = text }
                }
                Loaded::Port(source) => {
                    let value = port_text(data)?;
                    let text = match op {
                        o if *o == CmpOp::GTE => {
                            low = Some(value);
                            continue;
                        }
                        o if *o == CmpOp::LTE => format!("{}:{value}", low?),
                        _ => value.to_string(),
                    };
                    if *source { rule.source_port = text } else { rule.port = text }
                }
                _ => {}
            },
            Expr::Verdict(Verdict::Accept) => rule.action = "allow".into(),
            Expr::Verdict(Verdict::Drop | Verdict::Goto(_)) => rule.action = "deny".into(),
            _ => {}
        }
    }
    (!rule.action.is_empty()).then_some(rule)
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
