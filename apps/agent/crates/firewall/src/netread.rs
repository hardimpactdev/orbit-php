//! Read-only kernel network state over netlink, for the base inventory's router profile (docs/reference/executor.md):
//! `nft.ruleset.read` digests the whole `nf_tables` ruleset, `network.link.read` answers one link's kind, MTU, state,
//! addresses and routes, and `wireguard.device.read` answers one `WireGuard` device's public state. No command runs.
//!
//! The parsers are pure and take the kernel's message payloads; the Linux functions only send the dump requests.
//! `wireguard.device.read` never copies a private or preshared key: the kernel sends the device's private key in the same
//! answer, so the parser skips that attribute and parses each payload in place; every copy of the dump is zeroed when it
//! drops, on the error paths too.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::nl;
use crate::Failure;

/// The `nf_tables` message kinds a ruleset dump answers with (`NFT_MSG_NEW*`) and the requests (`NFT_MSG_GET*`).
const NEWTABLE: u16 = 0;
const NEWCHAIN: u16 = 3;
const NEWRULE: u16 = 6;
const NEWSET: u16 = 9;
const NEWSETELEM: u16 = 12;
const NEWOBJ: u16 = 18;
const NEWFLOWTABLE: u16 = 22;
const GETSET: u16 = 10;
const GETOBJ: u16 = 19;
const GETFLOWTABLE: u16 = 23;

/// Set flags whose elements the kernel adds and expires on its own (`NFT_SET_TIMEOUT`, `NFT_SET_EVAL`): their elements change
/// with traffic, so the digest leaves them out and keeps the set itself.
const SET_LIVE_ELEMENTS: u32 = 0x10 | 0x20;

const LIST_ELEM: u16 = 1;
const EXPR_NAME: u16 = 1;
const EXPR_DATA: u16 = 2;
const QUOTA_CONSUMED: u16 = 4;
const QUOTA_PAD: u16 = 3;

/// The most objects of one kind, and the most set elements, one digest takes: a bound, not a limit any Node reaches.
const MAX_OBJECTS: usize = 65_536;

/// What `nft.ruleset.read` answers: a SHA-256 over the canonical ruleset and the count of each kind of object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RulesetDigest {
    /// The lower-case hex SHA-256 of the canonical ruleset.
    pub sha256: String,
    /// Tables, of every family.
    pub tables: usize,
    /// Chains.
    pub chains: usize,
    /// Rules.
    pub rules: usize,
    /// Sets, named and anonymous.
    pub sets: usize,
    /// Set elements in the digest; elements of timeout and dynamic sets are left out.
    pub elements: usize,
}

/// One dumped `nf_tables` message: its `NFT_MSG_NEW*` kind, its family, and its attributes after the `nfgenmsg` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NftMessage {
    /// The message kind without the subsystem byte.
    pub kind: u16,
    /// The `nfgenmsg` family.
    pub family: u8,
    /// The attributes.
    pub attrs: Vec<u8>,
}

impl NftMessage {
    /// Splits one dump payload: `nfgenmsg` (family, version, resource id) and its attributes.
    ///
    /// # Errors
    ///
    /// A payload shorter than its header.
    pub fn parse(kind: u16, payload: &[u8]) -> Result<Self, &'static str> {
        let family = *payload.first().ok_or("short nf_tables message")?;
        let attrs = payload.get(4..).ok_or("short nf_tables message")?.to_vec();
        Ok(Self { kind: kind & 0xff, family, attrs })
    }
}

/// One attribute in canonical form: its type (flags masked) and value, length-prefixed so no two encodings collide.
fn put(out: &mut Vec<u8>, kind: u16, value: &[u8]) {
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&u64::try_from(value.len()).unwrap_or(u64::MAX).to_le_bytes());
    out.extend_from_slice(value);
}

/// The canonical form of a list of attributes: each kept attribute in order, the volatile ones left out.
fn canonical(attrs: &[u8], keep: impl Fn(u16) -> bool, rewrite: impl Fn(u16, &[u8]) -> Option<Vec<u8>>) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    for (kind, value) in nl::attrs(attrs)? {
        if !keep(kind) {
            continue;
        }
        match rewrite(kind, value) {
            Some(changed) => put(&mut out, kind, &changed),
            None => put(&mut out, kind, value),
        }
    }
    Ok(out)
}

/// One expression without its run-time state: a counter or `last` keeps only its name, a quota loses its consumed bytes.
fn expression(value: &[u8]) -> Result<Vec<u8>, &'static str> {
    let attrs = nl::attrs(value)?;
    let name = nl::find(&attrs, EXPR_NAME).and_then(nl::string).unwrap_or_default();
    let mut out = Vec::new();
    for (kind, value) in attrs {
        if kind == EXPR_DATA {
            match name.as_str() {
                "counter" | "last" => continue,
                "quota" => {
                    put(&mut out, kind, &canonical(value, |k| k != QUOTA_CONSUMED && k != QUOTA_PAD, |_, _| None)?);
                    continue;
                }
                _ => {}
            }
        }
        put(&mut out, kind, value);
    }
    Ok(out)
}

/// A list of expressions (`NFTA_LIST_ELEM` nests), each without its run-time state.
fn expressions(value: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    for (kind, element) in nl::attrs(value)? {
        if kind == LIST_ELEM {
            put(&mut out, kind, &expression(element)?);
        }
    }
    Ok(out)
}

fn be32(value: Option<&[u8]>) -> u32 {
    value.and_then(nl::be32).unwrap_or(0)
}

/// The canonical form of one object, with the key it sorts by. Handles, use counts, counters, positions, transaction ids and
/// the owner's port id are left out: they change without the ruleset changing.
fn object(message: &NftMessage) -> Result<Option<(String, Vec<u8>)>, &'static str> {
    let attrs = nl::attrs(&message.attrs)?;
    let text = |kind| nl::find(&attrs, kind).and_then(nl::string).unwrap_or_default();
    let family = message.family;
    let mut body = vec![family];
    let (key, rest) = match message.kind {
        // NFTA_TABLE_*: NAME 1, FLAGS 2, USE 3, HANDLE 4, PAD 5, USERDATA 6, OWNER 7.
        NEWTABLE => (format!("0 {family} {}", text(1)), canonical(&message.attrs, |k| !matches!(k, 3 | 4 | 5 | 7), |_, _| None)?),
        // NFTA_CHAIN_*: TABLE 1, HANDLE 2, NAME 3, HOOK 4, POLICY 5, USE 6, TYPE 7, COUNTERS 8, PAD 9, FLAGS 10, ID 11, USERDATA 12.
        NEWCHAIN => (
            format!("1 {family} {} {}", text(1), text(3)),
            canonical(&message.attrs, |k| !matches!(k, 2 | 6 | 8 | 9 | 11), |_, _| None)?,
        ),
        // NFTA_RULE_*: TABLE 1, CHAIN 2, HANDLE 3, EXPRESSIONS 4, COMPAT 5, POSITION 6, USERDATA 7, PAD 8, ID 9, POSITION_ID 10,
        // CHAIN_ID 11. Rules keep their dump order inside their chain: the sort key has no rule identity.
        NEWRULE => (
            format!("2 {family} {} {}", text(1), text(2)),
            canonical(&message.attrs, |k| !matches!(k, 3 | 6 | 8 | 9 | 10 | 11), |k, v| (k == 4).then(|| expressions(v)).transpose().ok().flatten())?,
        ),
        // NFTA_SET_*: TABLE 1, NAME 2, FLAGS 3, ... ID 10, PAD 14, HANDLE 16, EXPR 17, EXPRESSIONS 18.
        NEWSET => (
            format!("3 {family} {} {}", text(1), text(2)),
            canonical(&message.attrs, |k| !matches!(k, 10 | 14 | 16), |k, v| match k {
                17 => expression(v).ok(),
                18 => expressions(v).ok(),
                _ => None,
            })?,
        ),
        // NFTA_OBJ_*: TABLE 1, NAME 2, TYPE 3, DATA 4, USE 5, HANDLE 6, PAD 7, USERDATA 8. A counter's data is its run-time
        // state (type 1); a quota (type 2) loses its consumed bytes.
        NEWOBJ => {
            let kind = be32(nl::find(&attrs, 3));
            (
                format!("4 {family} {} {}", text(1), text(2)),
                canonical(&message.attrs, |k| !(matches!(k, 5..=7) || (k == 4 && kind == 1)), |k, v| {
                    (k == 4 && kind == 2).then(|| canonical(v, |q| q != QUOTA_CONSUMED && q != QUOTA_PAD, |_, _| None).ok()).flatten()
                })?,
            )
        }
        // NFTA_FLOWTABLE_*: TABLE 1, NAME 2, HOOK 3, USE 4, HANDLE 5, PAD 6, FLAGS 7.
        NEWFLOWTABLE => (
            format!("5 {family} {} {}", text(1), text(2)),
            canonical(&message.attrs, |k| !matches!(k, 4..=6), |_, _| None)?,
        ),
        _ => return Ok(None),
    };
    body.extend_from_slice(&rest);
    Ok(Some((key, body)))
}

/// The elements of one `NFT_MSG_NEWSETELEM` message, each in canonical form: without its expiration, and its expressions
/// without their run-time state. `NFTA_SET_ELEM_*`: `KEY` 1, `DATA` 2, `FLAGS` 3, `TIMEOUT` 4, `EXPIRATION` 5, `USERDATA` 6, `EXPR` 7,
/// `OBJREF` 8, `KEY_END` 9, `EXPRESSIONS` 10.
fn elements(message: &NftMessage) -> Result<Vec<(String, Vec<u8>)>, &'static str> {
    let attrs = nl::attrs(&message.attrs)?;
    let text = |kind| nl::find(&attrs, kind).and_then(nl::string).unwrap_or_default();
    // NFTA_SET_ELEM_LIST_*: TABLE 1, SET 2, ELEMENTS 3.
    let prefix = format!("6 {} {} {}", message.family, text(1), text(2));
    let mut out = Vec::new();
    for (kind, element) in nl::attrs(nl::find(&attrs, 3).unwrap_or_default())? {
        if kind != LIST_ELEM {
            continue;
        }
        let body = canonical(element, |k| k != 5, |k, v| match k {
            7 => expression(v).ok(),
            10 => expressions(v).ok(),
            _ => None,
        })?;
        out.push((prefix.clone(), body));
    }
    Ok(out)
}

/// The digest of a whole dump: every object sorted by kind, family, table and name, rules in their chain's order, and set
/// elements sorted. The sets whose elements were dumped are named by `sets_with_elements`.
///
/// # Errors
///
/// A malformed attribute list, or more objects than the bound.
pub fn ruleset_digest(messages: &[NftMessage]) -> Result<RulesetDigest, &'static str> {
    let mut objects: Vec<(String, Vec<u8>)> = Vec::new();
    let mut members: Vec<(String, Vec<u8>)> = Vec::new();
    let mut counts = [0usize; 6];
    for message in messages {
        if message.kind == NEWSETELEM {
            members.extend(elements(message)?);
        } else if let Some(entry) = object(message)? {
            if let Some(count) = counts.get_mut(usize::from(entry.0.as_bytes()[0] - b'0')) {
                *count += 1;
            }
            objects.push(entry);
        }
        if objects.len() > MAX_OBJECTS || members.len() > MAX_OBJECTS {
            return Err("nf_tables ruleset too large");
        }
    }
    // A stable sort keeps each chain's rules in their dump order.
    objects.sort_by(|a, b| a.0.cmp(&b.0));
    members.sort();
    let mut hash = Sha256::new();
    for (key, body) in objects.iter().chain(members.iter()) {
        put_hash(&mut hash, key.as_bytes());
        put_hash(&mut hash, body);
    }
    Ok(RulesetDigest {
        sha256: hex(&hash.finalize()),
        tables: counts[0],
        chains: counts[1],
        rules: counts[2],
        sets: counts[3],
        elements: members.len(),
    })
}

fn put_hash(hash: &mut Sha256, bytes: &[u8]) {
    hash.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    hash.update(bytes);
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The sets of a dump whose elements belong in the digest: (family, table, name) of each set that is not a timeout or
/// dynamic set.
///
/// # Errors
///
/// A malformed attribute list.
pub fn static_sets(messages: &[NftMessage]) -> Result<Vec<(u8, String, String)>, &'static str> {
    let mut out = Vec::new();
    for message in messages.iter().filter(|m| m.kind == NEWSET) {
        let attrs = nl::attrs(&message.attrs)?;
        let text = |kind| nl::find(&attrs, kind).and_then(nl::string).unwrap_or_default();
        if be32(nl::find(&attrs, 3)) & SET_LIVE_ELEMENTS == 0 {
            out.push((message.family, text(1), text(2)));
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------------------------------------------------------
// network.link.read

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InterfaceInput {
    interface: String,
}

/// An interface name as the kernel takes it: 1 to 15 bytes of letters, digits, `_`, `.` and `-`.
fn interface_name(name: &str) -> bool {
    (1..=15).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn input(raw: &serde_json::Value) -> Result<String, Failure> {
    let parsed: InterfaceInput = serde_json::from_value(raw.clone()).map_err(|e| invalid(e.to_string()))?;
    if interface_name(&parsed.interface) {
        Ok(parsed.interface)
    } else {
        Err(invalid("interface: 1 to 15 of [A-Za-z0-9_.-]"))
    }
}

fn invalid(detail: impl Into<String>) -> Failure {
    Failure { code: "network.input_invalid", detail: detail.into() }
}

/// One address of a link.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Address {
    /// `inet` or `inet6`.
    pub family: &'static str,
    /// The local address.
    pub address: String,
    /// Its prefix length.
    pub prefix: u8,
}

/// One route whose output interface is the link, from any routing table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Route {
    /// `inet` or `inet6`.
    pub family: &'static str,
    /// The destination as `address/length`.
    pub destination: String,
    /// The gateway, when the route has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    /// The preferred source address, when the route has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_source: Option<String>,
    /// The routing table.
    pub table: u32,
    /// `rtm_scope`.
    pub scope: u8,
    /// `rtm_protocol`.
    pub protocol: u8,
    /// `rtm_type`.
    pub kind: u8,
    /// The metric (`RTA_PRIORITY`), when the route has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric: Option<u32>,
}

/// What `network.link.read` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LinkRead {
    /// No link has the name.
    Absent,
    /// The link.
    Present {
        /// `IFLA_INFO_KIND`, such as `wireguard`; absent for a link without one.
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// The MTU.
        mtu: u32,
        /// Whether the link is administratively up (`IFF_UP`).
        up: bool,
        /// Its addresses, sorted.
        addresses: Vec<Address>,
        /// The routes through it, sorted.
        routes: Vec<Route>,
    },
}

/// One link of an `RTM_GETLINK` dump: its index, name, flags, MTU and kind. `ifinfomsg`: family, pad, type (u16), index
/// (i32), flags (u32), change (u32); then `IFLA_IFNAME` 3, `IFLA_MTU` 4, `IFLA_LINKINFO` 18 holding `IFLA_INFO_KIND` 1.
fn link(payload: &[u8]) -> Result<(u32, String, u32, u32, Option<String>), &'static str> {
    let header = payload.get(..16).ok_or("short ifinfomsg")?;
    let index = u32::from_ne_bytes(header[4..8].try_into().map_err(|_| "short ifinfomsg")?);
    let flags = u32::from_ne_bytes(header[8..12].try_into().map_err(|_| "short ifinfomsg")?);
    let attrs = nl::attrs(&payload[16..])?;
    let name = nl::find(&attrs, 3).and_then(nl::string).unwrap_or_default();
    let mtu = nl::find(&attrs, 4).and_then(ne32).unwrap_or(0);
    let kind = match nl::find(&attrs, 18) {
        Some(info) => nl::find(&nl::attrs(info)?, 1).and_then(nl::string),
        None => None,
    };
    Ok((index, name, flags, mtu, kind))
}

fn ne32(value: &[u8]) -> Option<u32> {
    value.get(..4)?.try_into().ok().map(u32::from_ne_bytes)
}

fn family_name(family: u8) -> Option<&'static str> {
    match i32::from(family) {
        2 => Some("inet"),
        10 => Some("inet6"),
        _ => None,
    }
}

fn ip(family: u8, bytes: &[u8]) -> Option<String> {
    match i32::from(family) {
        2 => <[u8; 4]>::try_from(bytes).ok().map(|b| Ipv4Addr::from(b).to_string()),
        10 => <[u8; 16]>::try_from(bytes).ok().map(|b| Ipv6Addr::from(b).to_string()),
        _ => None,
    }
}

/// One address of an `RTM_GETADDR` dump, when it belongs to `index`. `ifaddrmsg`: family, prefix length, flags, scope, index
/// (u32); then `IFA_ADDRESS` 1 and `IFA_LOCAL` 2, the local address of a point-to-point link.
fn address(payload: &[u8], index: u32) -> Result<Option<Address>, &'static str> {
    let header = payload.get(..8).ok_or("short ifaddrmsg")?;
    if u32::from_ne_bytes(header[4..8].try_into().map_err(|_| "short ifaddrmsg")?) != index {
        return Ok(None);
    }
    let Some(family) = family_name(header[0]) else { return Ok(None) };
    let attrs = nl::attrs(&payload[8..])?;
    let local = nl::find(&attrs, 2).or_else(|| nl::find(&attrs, 1)).and_then(|bytes| ip(header[0], bytes));
    Ok(local.map(|address| Address { family, address, prefix: header[1] }))
}

/// One route of an `RTM_GETROUTE` dump, when its output interface is `index`. `rtmsg`: family, dst length, src length, tos,
/// table, protocol, scope, type, flags (u32); then `RTA_DST` 1, `RTA_OIF` 4, `RTA_GATEWAY` 5, `RTA_PRIORITY` 6, `RTA_PREFSRC` 7,
/// `RTA_TABLE` 15.
fn route(payload: &[u8], index: u32) -> Result<Option<Route>, &'static str> {
    let header = payload.get(..12).ok_or("short rtmsg")?;
    let attrs = nl::attrs(&payload[12..])?;
    if nl::find(&attrs, 4).and_then(ne32) != Some(index) {
        return Ok(None);
    }
    let Some(family) = family_name(header[0]) else { return Ok(None) };
    let unspecified = if family == "inet" { IpAddr::from(Ipv4Addr::UNSPECIFIED) } else { IpAddr::from(Ipv6Addr::UNSPECIFIED) };
    let destination = nl::find(&attrs, 1).and_then(|bytes| ip(header[0], bytes)).unwrap_or_else(|| unspecified.to_string());
    Ok(Some(Route {
        family,
        destination: format!("{destination}/{}", header[1]),
        gateway: nl::find(&attrs, 5).and_then(|bytes| ip(header[0], bytes)),
        preferred_source: nl::find(&attrs, 7).and_then(|bytes| ip(header[0], bytes)),
        table: nl::find(&attrs, 15).and_then(ne32).unwrap_or_else(|| u32::from(header[4])),
        scope: header[6],
        protocol: header[5],
        kind: header[7],
        metric: nl::find(&attrs, 6).and_then(ne32),
    }))
}

/// The link named `name` from three dumps' payloads (links, addresses, routes).
///
/// # Errors
///
/// A malformed message.
pub fn link_from<P: AsRef<[u8]>>(name: &str, links: &[P], addresses: &[P], routes: &[P]) -> Result<LinkRead, &'static str> {
    let mut found = None;
    for payload in links {
        let (index, link_name, flags, mtu, kind) = link(payload.as_ref())?;
        if link_name == name {
            found = Some((index, flags, mtu, kind));
        }
    }
    let Some((index, flags, mtu, kind)) = found else { return Ok(LinkRead::Absent) };
    let mut owned = Vec::new();
    for payload in addresses {
        owned.extend(address(payload.as_ref(), index)?);
    }
    let mut through = Vec::new();
    for payload in routes {
        through.extend(route(payload.as_ref(), index)?);
    }
    if owned.len() > 256 || through.len() > 4096 {
        return Err("link listing too large");
    }
    owned.sort();
    through.sort();
    Ok(LinkRead::Present { kind, mtu, up: flags & 1 == 1, addresses: owned, routes: through })
}

// ------------------------------------------------------------------------------------------------------------------------
// wireguard.device.read

/// One peer's public state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Peer {
    /// Its allowed IPs as `address/length`, sorted.
    pub allowed_ips: Vec<String>,
    /// Its persistent keepalive interval in seconds; 0 is off.
    pub keepalive: u16,
    /// Its endpoint as `address:port` (`[address]:port` for IPv6), when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

/// What `wireguard.device.read` answers: never a private or preshared key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DeviceRead {
    /// No `WireGuard` device has the name.
    Absent,
    /// The device.
    Present {
        /// Its public key, base64; absent when it has no private key.
        #[serde(skip_serializing_if = "Option::is_none")]
        public_key: Option<String>,
        /// Its listen port.
        listen_port: u16,
        /// Its firewall mark.
        fwmark: u32,
        /// Its peers by public key.
        peers: BTreeMap<String, Peer>,
    },
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding, for a 32-byte public key.
fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                let index = usize::try_from((n >> (18 - 6 * i)) & 63).unwrap_or(0);
                out.push(char::from(B64[index]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn key(value: &[u8]) -> Option<String> {
    (value.len() == 32 && value.iter().any(|&b| b != 0)).then(|| base64(value))
}

/// A `sockaddr_in` or `sockaddr_in6` endpoint: family (host order), port (network order), then the address.
fn endpoint(value: &[u8]) -> Option<String> {
    let family = u16::from_ne_bytes(value.get(..2)?.try_into().ok()?);
    let port = u16::from_be_bytes(value.get(2..4)?.try_into().ok()?);
    match i32::from(family) {
        2 => Some(format!("{}:{port}", Ipv4Addr::from(<[u8; 4]>::try_from(value.get(4..8)?).ok()?))),
        10 => Some(format!("[{}]:{port}", Ipv6Addr::from(<[u8; 16]>::try_from(value.get(8..24)?).ok()?))),
        _ => None,
    }
}

/// One allowed IP (`WGALLOWEDIP_A_*`: `FAMILY` 1, `IPADDR` 2, `CIDR_MASK` 3).
fn allowed_ip(value: &[u8]) -> Result<Option<String>, &'static str> {
    let attrs = nl::attrs(value)?;
    let family = nl::find(&attrs, 1).and_then(|v| v.get(..2)).and_then(|v| v.try_into().ok()).map(u16::from_ne_bytes);
    let mask = nl::find(&attrs, 3).and_then(|v| v.first().copied());
    let address = family.and_then(|family| u8::try_from(family).ok()).zip(nl::find(&attrs, 2)).and_then(|(family, bytes)| ip(family, bytes));
    Ok(address.zip(mask).map(|(address, mask)| format!("{address}/{mask}")))
}

/// The device from the payloads of one `WG_CMD_GET_DEVICE` dump, after their `genlmsghdr`. A large device spans several
/// messages: the device attributes repeat and a peer may continue in the next message, so peers merge by public key.
/// `WGDEVICE_A_*`: `IFINDEX` 1, `IFNAME` 2, `PRIVATE_KEY` 3 (never read), `PUBLIC_KEY` 4, `FLAGS` 5, `LISTEN_PORT` 6, `FWMARK` 7,
/// `PEERS` 8. `WGPEER_A_*`: `PUBLIC_KEY` 1, `PRESHARED_KEY` 2 (never read), `FLAGS` 3, `ENDPOINT` 4,
/// `PERSISTENT_KEEPALIVE_INTERVAL` 5, `ALLOWEDIPS` 9.
///
/// # Errors
///
/// A malformed message, a peer without a public key, or more than 4096 peers or allowed IPs.
pub fn device_from<P: AsRef<[u8]>>(payloads: &[P]) -> Result<DeviceRead, &'static str> {
    let mut public_key = None;
    let mut listen_port = 0;
    let mut fwmark = 0;
    let mut peers: BTreeMap<String, Peer> = BTreeMap::new();
    let mut allowed = 0usize;
    for payload in payloads {
        let attrs = nl::attrs(payload.as_ref())?;
        if let Some(value) = nl::find(&attrs, 4) {
            public_key = key(value);
        }
        if let Some(value) = nl::find(&attrs, 6) {
            listen_port = value.get(..2).and_then(|v| v.try_into().ok()).map_or(0, u16::from_ne_bytes);
        }
        if let Some(value) = nl::find(&attrs, 7) {
            fwmark = ne32(value).unwrap_or(0);
        }
        let Some(list) = nl::find(&attrs, 8) else { continue };
        for (_, peer) in nl::attrs(list)? {
            let peer = nl::attrs(peer)?;
            let id = nl::find(&peer, 1).and_then(key).ok_or("WireGuard peer without a public key")?;
            let entry = peers.entry(id).or_default();
            if let Some(value) = nl::find(&peer, 4) {
                entry.endpoint = endpoint(value);
            }
            if let Some(value) = nl::find(&peer, 5) {
                entry.keepalive = value.get(..2).and_then(|v| v.try_into().ok()).map_or(0, u16::from_ne_bytes);
            }
            if let Some(ips) = nl::find(&peer, 9) {
                for (_, ip) in nl::attrs(ips)? {
                    entry.allowed_ips.extend(allowed_ip(ip)?);
                    allowed += 1;
                }
            }
            if peers.len() > 4096 || allowed > 4096 {
                return Err("WireGuard device too large");
            }
        }
    }
    for peer in peers.values_mut() {
        peer.allowed_ips.sort();
    }
    Ok(DeviceRead::Present { public_key, listen_port, fwmark, peers })
}

// ------------------------------------------------------------------------------------------------------------------------
// The kernel side.

#[cfg(target_os = "linux")]
mod kernel {
    use std::sync::atomic::{AtomicU32, Ordering};

    use zeroize::Zeroizing;

    use super::{device_from, input, link_from, ruleset_digest, static_sets, DeviceRead, LinkRead, NftMessage, RulesetDigest, GETFLOWTABLE, GETOBJ, GETSET};
    use crate::nft;
    use crate::nl::{self, Socket, Writer};
    use crate::Failure;

    const NETLINK_ROUTE: i32 = 0;
    const NETLINK_NETFILTER: i32 = 12;
    const NETLINK_GENERIC: i32 = 16;
    const RTM_GETLINK: u16 = 18;
    const RTM_GETADDR: u16 = 22;
    const RTM_GETROUTE: u16 = 26;

    static SEQ: AtomicU32 = AtomicU32::new(0x4e52_0000);

    fn seq() -> u32 {
        SEQ.fetch_add(1, Ordering::Relaxed)
    }

    /// One answer's payload, zeroed when it is dropped: a `WireGuard` dump carries the device's private key and each peer's
    /// preshared key.
    type Payload = Zeroizing<Vec<u8>>;

    /// Each answer's message kind and payload; None for a missing object.
    type Answers = Option<Vec<(u16, Payload)>>;

    /// The answers of one dump request: each message's kind and payload. A missing object (`ENOENT`, `ENODEV`) is an empty
    /// answer. The receive buffer and every payload copy are zeroed when they drop, on the error paths too.
    fn dump(protocol: i32, request: &[u8]) -> std::io::Result<Answers> {
        let socket = Socket::open(protocol)?;
        socket.send(request)?;
        let mut out: Vec<(u16, Payload)> = Vec::new();
        let mut recv: Payload = Zeroizing::new(vec![0u8; 1 << 17]);
        let result = loop {
            let n = match socket.recv(&mut recv) {
                Ok(n) => n,
                Err(error) => break Err(error),
            };
            let messages = match nl::messages(&recv[..n]) {
                Ok(messages) => messages,
                Err(error) => break Err(std::io::Error::other(error)),
            };
            let mut done = None;
            for message in messages {
                match message.kind {
                    nl::NLMSG_DONE => done = Some(Ok(Some(()))),
                    nl::NLMSG_ERROR => {
                        let (code, _) = nl::error(message.payload).unwrap_or((-libc::EIO, 0));
                        done = Some(match -code {
                            0 => Ok(Some(())),
                            libc::ENOENT | libc::ENODEV => Ok(None),
                            errno => Err(std::io::Error::from_raw_os_error(errno)),
                        });
                    }
                    kind => out.push((kind, Zeroizing::new(message.payload.to_vec()))),
                }
                if done.is_some() {
                    break;
                }
            }
            if let Some(done) = done {
                break done;
            }
        };
        result.map(|found| found.map(|()| out))
    }

    fn failed(code: &'static str, detail: impl std::fmt::Display) -> Failure {
        Failure { code, detail: detail.to_string() }
    }

    /// `nft.ruleset.read`: the digest of every table, chain, rule, set, object and flowtable of every family, and the
    /// elements of each static set.
    ///
    /// # Errors
    ///
    /// `nft.read_failed` for a failed or malformed dump, `network.input_invalid` for any input.
    pub fn ruleset_read(raw: &serde_json::Value) -> Result<RulesetDigest, Failure> {
        if raw.as_object().is_some_and(|fields| !fields.is_empty()) {
            return Err(failed("network.input_invalid", "nft.ruleset.read takes no input"));
        }
        let read = |e: &dyn std::fmt::Display| failed("nft.read_failed", e);
        let mut messages = Vec::new();
        for kind in [nft::MSG_GETTABLE, nft::MSG_GETCHAIN, nft::MSG_GETRULE, GETSET, GETOBJ, GETFLOWTABLE] {
            let request = nft::dump_request(kind, 0, seq(), None, None);
            for (kind, payload) in dump(NETLINK_NETFILTER, &request).map_err(|e| read(&e))?.unwrap_or_default() {
                messages.push(NftMessage::parse(kind, &payload).map_err(|e| read(&e))?);
            }
        }
        for (family, table, set) in static_sets(&messages).map_err(|e| read(&e))? {
            let request = nft::dump_request(nft::MSG_GETSETELEM, family, seq(), Some(&table), Some(&set));
            for (kind, payload) in dump(NETLINK_NETFILTER, &request).map_err(|e| read(&e))?.unwrap_or_default() {
                messages.push(NftMessage::parse(kind, &payload).map_err(|e| read(&e))?);
            }
        }
        ruleset_digest(&messages).map_err(|e| read(&e))
    }

    /// Read one exact IPv4 TCP DNAT in Docker's iptables-nft chain. Missing or multiple matches
    /// return no translation.
    ///
    /// # Errors
    ///
    /// A failed kernel rule dump.
    pub fn docker_dnat(
        host: std::net::Ipv4Addr,
        port: u16,
        interface: Option<&str>,
    ) -> Result<Option<(std::net::Ipv4Addr, u16)>, Failure> {
        let request = nft::dump_request(nft::MSG_GETRULE, 2, seq(), Some("nat"), None);
        let answers = dump(NETLINK_NETFILTER, &request)
            .map_err(|error| failed("nft.read_failed", error))?
            .unwrap_or_default();
        let mut matches = answers.iter().filter_map(|(kind, bytes)| {
            if kind & 0xff != nft::MSG_NEWRULE || bytes.first() != Some(&2) {
                return None;
            }
            crate::dnat::published_rule(bytes.get(4..)?, (host, port), interface)
        });
        let result = matches.next();
        Ok(if matches.next().is_some() {
            None
        } else {
            result
        })
    }

    fn route_dump(kind: u16, header: &[u8]) -> Result<Vec<Payload>, Failure> {
        let mut w = Writer::new();
        w.begin(kind, nl::F_REQUEST | nl::F_DUMP, seq(), header);
        w.end();
        Ok(dump(NETLINK_ROUTE, &w.finish())
            .map_err(|e| failed("network.read_failed", e))?
            .unwrap_or_default()
            .into_iter()
            .map(|(_, payload)| payload)
            .collect())
    }

    /// `network.link.read`: one link's kind, MTU, state, addresses and routes.
    ///
    /// # Errors
    ///
    /// `network.input_invalid` for a bad interface name, `network.read_failed` for a failed or malformed dump.
    pub fn link_read(raw: &serde_json::Value) -> Result<LinkRead, Failure> {
        let name = input(raw)?;
        let links = route_dump(RTM_GETLINK, &[0u8; 16])?;
        let addresses = route_dump(RTM_GETADDR, &[0u8; 8])?;
        let routes = route_dump(RTM_GETROUTE, &[0u8; 12])?;
        link_from(&name, &links, &addresses, &routes).map_err(|e| failed("network.read_failed", e))
    }

    /// The generic netlink family id of `name`, or None when the kernel has no such family.
    fn family(name: &str) -> Result<Option<u16>, Failure> {
        const GENL_ID_CTRL: u16 = 0x10;
        let mut w = Writer::new();
        // CTRL_CMD_GETFAMILY (3), version 1, by CTRL_ATTR_FAMILY_NAME (2); the answer's CTRL_ATTR_FAMILY_ID (1) is a host-order u16.
        w.begin(GENL_ID_CTRL, nl::F_REQUEST | nl::F_ACK, seq(), &[3, 1, 0, 0]);
        w.string(2, name);
        w.end();
        let answers = dump(NETLINK_GENERIC, &w.finish()).map_err(|e| failed("wireguard.read_failed", e))?;
        Ok(answers.unwrap_or_default().iter().find_map(|(_, payload)| {
            let attrs = nl::attrs(payload.get(4..)?).ok()?;
            Some(u16::from_ne_bytes(nl::find(&attrs, 1)?.get(..2)?.try_into().ok()?))
        }))
    }

    /// `wireguard.device.read`: one device's public key, listen port, firewall mark and peers. No private or preshared key
    /// leaves the parser.
    ///
    /// # Errors
    ///
    /// `network.input_invalid` for a bad interface name, `wireguard.read_failed` for a failed or malformed dump.
    pub fn device_read(raw: &serde_json::Value) -> Result<DeviceRead, Failure> {
        let name = input(raw)?;
        let Some(id) = family("wireguard")? else { return Ok(DeviceRead::Absent) };
        let mut w = Writer::new();
        // WG_CMD_GET_DEVICE (0), version 1, a dump by WGDEVICE_A_IFNAME (2).
        w.begin(id, nl::F_REQUEST | nl::F_DUMP, seq(), &[0, 1, 0, 0]);
        w.string(2, &name);
        w.end();
        let Some(answers) = dump(NETLINK_GENERIC, &w.finish()).map_err(|e| failed("wireguard.read_failed", e))? else {
            return Ok(DeviceRead::Absent);
        };
        // Parsed in place after each `genlmsghdr`: no further copy of a key exists, and `answers` zeroes its payloads on drop.
        let payloads: Vec<&[u8]> = answers.iter().filter_map(|(_, payload)| payload.get(4..)).collect();
        device_from(&payloads).map_err(|e| failed("wireguard.read_failed", e))
    }
}

#[cfg(target_os = "linux")]
pub use kernel::{device_read, docker_dnat, link_read, ruleset_read};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nl::Writer;

    fn attrs(build: impl FnOnce(&mut Writer)) -> Vec<u8> {
        // A message whose payload is the attributes alone: begin with no extra header, then strip the 16-byte header.
        let mut w = Writer::new();
        w.begin(0, 0, 0, &[]);
        build(&mut w);
        w.end();
        w.finish()[16..].to_vec()
    }

    fn table(name: &str, handle: u64, use_count: u32) -> NftMessage {
        NftMessage {
            kind: NEWTABLE,
            family: 1,
            attrs: attrs(|w| {
                w.string(1, name);
                w.be32(3, use_count);
                w.be64(4, handle);
            }),
        }
    }

    fn rule(chain: &str, handle: u64, packets: u64, verdict: &str) -> NftMessage {
        NftMessage {
            kind: NEWRULE,
            family: 1,
            attrs: attrs(|w| {
                w.string(1, "orbit");
                w.string(2, chain);
                w.be64(3, handle);
                w.open(4);
                w.open(LIST_ELEM);
                w.string(EXPR_NAME, "counter");
                w.open(EXPR_DATA);
                w.be64(1, packets * 60);
                w.be64(2, packets);
                w.close();
                w.close();
                w.open(LIST_ELEM);
                w.string(EXPR_NAME, "immediate");
                w.open(EXPR_DATA);
                w.string(9, verdict);
                w.close();
                w.close();
                w.close();
            }),
        }
    }

    #[test]
    fn a_ruleset_digest_ignores_handles_use_counts_and_counters() {
        let first = ruleset_digest(&[table("orbit", 7, 2), rule("input", 11, 5, "accept"), rule("input", 12, 0, "drop")]).unwrap();
        let again = ruleset_digest(&[rule("input", 41, 900, "accept"), table("orbit", 40, 9), rule("input", 42, 3, "drop")]).unwrap();
        assert_eq!(first, again);
        assert_eq!((first.tables, first.rules), (1, 2));
        let reordered = ruleset_digest(&[table("orbit", 7, 2), rule("input", 12, 0, "drop"), rule("input", 11, 5, "accept")]).unwrap();
        assert_ne!(first.sha256, reordered.sha256, "rule order inside a chain is part of the ruleset");
        let changed = ruleset_digest(&[table("orbit", 7, 2), rule("input", 11, 5, "accept"), rule("input", 12, 0, "accept")]).unwrap();
        assert_ne!(first.sha256, changed.sha256);
    }

    #[test]
    fn a_dynamic_set_keeps_its_elements_out() {
        let set = |name: &str, flags: u32| NftMessage {
            kind: NEWSET,
            family: 1,
            attrs: attrs(|w| {
                w.string(1, "orbit");
                w.string(2, name);
                w.be32(3, flags);
            }),
        };
        let sets = static_sets(&[set("ports", 0x4), set("flows", 0x10 | 0x20)]).unwrap();
        assert_eq!(sets, vec![(1, "orbit".to_owned(), "ports".to_owned())]);
    }

    #[test]
    fn set_elements_sort_and_lose_their_expiration() {
        let elements = |keys: &[(u8, u64)]| NftMessage {
            kind: NEWSETELEM,
            family: 1,
            attrs: attrs(|w| {
                w.string(1, "orbit");
                w.string(2, "ports");
                w.open(3);
                for (key, expires) in keys {
                    w.open(LIST_ELEM);
                    w.bytes(1, &[*key]);
                    w.be64(5, *expires);
                    w.close();
                }
                w.close();
            }),
        };
        let a = ruleset_digest(&[elements(&[(1, 10), (2, 20)])]).unwrap();
        let b = ruleset_digest(&[elements(&[(2, 99), (1, 3)])]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.elements, 2);
    }

    fn ifinfo(index: u32, flags: u32, name: &str, mtu: u32, kind: &str) -> Vec<u8> {
        let mut header = vec![0u8; 16];
        header[4..8].copy_from_slice(&index.to_ne_bytes());
        header[8..12].copy_from_slice(&flags.to_ne_bytes());
        let mut out = header;
        out.extend(attrs(|w| {
            w.string(3, name);
            w.bytes(4, &mtu.to_ne_bytes());
            w.open(18);
            w.string(1, kind);
            w.close();
        }));
        out
    }

    #[test]
    fn a_link_answers_its_own_addresses_and_routes_only() {
        let links = vec![ifinfo(1, 0x1, "lo", 65_536, "loopback"), ifinfo(5, 0x1 | 0x40, "orbit", 1420, "wireguard")];
        let mut address = vec![2u8, 24, 0, 0];
        address.extend_from_slice(&5u32.to_ne_bytes());
        address.extend(attrs(|w| w.bytes(2, &[10, 44, 0, 4])));
        let mut other = vec![2u8, 8, 0, 0];
        other.extend_from_slice(&1u32.to_ne_bytes());
        other.extend(attrs(|w| w.bytes(2, &[127, 0, 0, 1])));
        let mut via = vec![2u8, 16, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0];
        via.extend(attrs(|w| {
            w.bytes(1, &[10, 44, 0, 0]);
            w.bytes(4, &5u32.to_ne_bytes());
            w.bytes(15, &254u32.to_ne_bytes());
        }));
        let read = link_from("orbit", &links, &[address, other], &[via]).unwrap();
        let LinkRead::Present { kind, mtu, up, addresses, routes } = read else { panic!("orbit is present") };
        assert_eq!((kind.as_deref(), mtu, up), (Some("wireguard"), 1420, true));
        assert_eq!(addresses, vec![Address { family: "inet", address: "10.44.0.4".to_owned(), prefix: 24 }]);
        assert_eq!(routes.len(), 1);
        assert_eq!((routes[0].destination.as_str(), routes[0].table), ("10.44.0.0/16", 254));
        assert_eq!(link_from("wg9", &links, &[], &[]).unwrap(), LinkRead::Absent);
    }

    #[test]
    fn a_device_never_answers_a_private_or_preshared_key_and_merges_split_peers() {
        let public = [7u8; 32];
        let peer = [9u8; 32];
        let mut sockaddr = vec![0u8; 16];
        sockaddr[..2].copy_from_slice(&2u16.to_ne_bytes());
        sockaddr[2..4].copy_from_slice(&51_820u16.to_be_bytes());
        sockaddr[4..8].copy_from_slice(&[192, 0, 2, 9]);
        let first = attrs(|w| {
            w.bytes(3, &[1u8; 32]);
            w.bytes(4, &public);
            w.bytes(6, &51_820u16.to_ne_bytes());
            w.open(8);
            w.open(0);
            w.bytes(1, &peer);
            w.bytes(2, &[2u8; 32]);
            w.bytes(4, &sockaddr);
            w.bytes(5, &25u16.to_ne_bytes());
            w.open(9);
            w.open(0);
            w.bytes(1, &2u16.to_ne_bytes());
            w.bytes(2, &[10, 44, 0, 9]);
            w.bytes(3, &[32]);
            w.close();
            w.close();
            w.close();
            w.close();
        });
        let second = attrs(|w| {
            w.open(8);
            w.open(0);
            w.bytes(1, &peer);
            w.open(9);
            w.open(0);
            w.bytes(1, &2u16.to_ne_bytes());
            w.bytes(2, &[10, 45, 0, 0]);
            w.bytes(3, &[16]);
            w.close();
            w.close();
            w.close();
            w.close();
        });
        let read = device_from(&[first, second]).unwrap();
        let text = serde_json::to_string(&read).unwrap();
        assert!(!text.contains(&base64(&[1u8; 32])) && !text.contains(&base64(&[2u8; 32])), "no private or preshared key: {text}");
        let DeviceRead::Present { public_key, listen_port, peers, .. } = read else { panic!("present") };
        assert_eq!((public_key, listen_port), (Some(base64(&public)), 51_820));
        let entry = &peers[&base64(&peer)];
        assert_eq!(entry.allowed_ips, vec!["10.44.0.9/32".to_owned(), "10.45.0.0/16".to_owned()]);
        assert_eq!((entry.keepalive, entry.endpoint.as_deref()), (25, Some("192.0.2.9:51820")));
    }

    #[test]
    fn base64_matches_wireguard_keys() {
        assert_eq!(base64(&[0u8; 32]), "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        assert_eq!(base64(b"any carnal pleas"), "YW55IGNhcm5hbCBwbGVhcw==");
    }

    #[test]
    fn interface_names_are_kernel_names() {
        assert!(interface_name("orbit") && interface_name("wg-quick.0"));
        assert!(!interface_name("") && !interface_name("sixteen-bytes-xx") && !interface_name("a b"));
    }
}
