//! The Node's kernel: [`crate::store::Netfilter`] over raw netlink sockets.
//!
//! `nf_tables` requests go to `NETLINK_NETFILTER` ([`crate::nft`] encodes them). The `WireGuard` listen port comes from the
//! `wireguard` generic netlink family (`linux/wireguard.h`: `WG_CMD_GET_DEVICE`, `WGDEVICE_A_IFNAME`,
//! `WGDEVICE_A_LISTEN_PORT`), resolved through `nlctrl` (`linux/genetlink.h`: `CTRL_CMD_GETFAMILY`,
//! `CTRL_ATTR_FAMILY_NAME`, `CTRL_ATTR_FAMILY_ID`).

use std::sync::atomic::{AtomicU32, Ordering};

use crate::nft::{self, Dumped, Ruleset};
use crate::nl::{self, Socket, Writer};
use crate::policy;
use crate::store::{Detail, Live, Netfilter};
use crate::Failure;

const NETLINK_NETFILTER: i32 = 12;
const NETLINK_GENERIC: i32 = 16;
const NFPROTO_IPV4: u8 = 2;

static SEQ: AtomicU32 = AtomicU32::new(1);

fn seq(count: u32) -> u32 {
    SEQ.fetch_add(count, Ordering::Relaxed)
}

fn failed(code: &'static str, detail: impl std::fmt::Display) -> Failure {
    Failure { code, detail: detail.to_string() }
}

/// The Node's netfilter.
#[derive(Debug, Default, Clone, Copy)]
pub struct NodeNetfilter;

impl NodeNetfilter {
    /// Sends one batch and waits for every acknowledgement; the first error fails it, and the kernel then applied none
    /// of it.
    fn batch(table: &str, ruleset: Option<&Ruleset>) -> Result<(), Failure> {
        let first = seq(4096);
        let (buf, last) = nft::replace_batch(table, ruleset, first);
        let socket = Socket::open(NETLINK_NETFILTER).map_err(|e| failed("firewall.apply_failed", e))?;
        socket.send(&buf).map_err(|e| failed("firewall.apply_failed", e))?;
        // Begin and end carry no ACK flag: every message between them is acknowledged.
        let mut waiting: std::collections::BTreeSet<u32> = (first + 1..last).collect();
        let mut recv = vec![0u8; 1 << 16];
        while !waiting.is_empty() {
            let n = socket.recv(&mut recv).map_err(|e| failed("firewall.apply_failed", format!("waiting for acks: {e}")))?;
            for message in nl::messages(&recv[..n]).map_err(|e| failed("firewall.apply_failed", e))? {
                if message.kind == nl::NLMSG_ERROR {
                    let (code, answered) = nl::error(message.payload).ok_or_else(|| failed("firewall.apply_failed", "short error"))?;
                    if code != 0 {
                        return Err(failed(
                            "firewall.apply_failed",
                            format!("kernel refused message {}: {}", answered - first, std::io::Error::from_raw_os_error(-code)),
                        ));
                    }
                    waiting.remove(&answered);
                }
            }
        }
        Ok(())
    }

    /// Dumps one kind of object and decodes each message.
    fn dump(kind: u16, family: u8, table: Option<&str>, set: Option<&str>) -> Result<Vec<Dumped>, Failure> {
        let read_failed = |e: &dyn std::fmt::Display| failed("firewall.read_failed", e);
        let socket = Socket::open(NETLINK_NETFILTER).map_err(|e| read_failed(&e))?;
        let s = seq(1);
        socket.send(&nft::dump_request(kind, family, s, table, set)).map_err(|e| read_failed(&e))?;
        let mut out = Vec::new();
        let mut recv = vec![0u8; 1 << 17];
        loop {
            let n = socket.recv(&mut recv).map_err(|e| read_failed(&e))?;
            for message in nl::messages(&recv[..n]).map_err(|e| read_failed(&e))? {
                match message.kind {
                    nl::NLMSG_DONE => return Ok(out),
                    nl::NLMSG_ERROR => {
                        let (code, _) = nl::error(message.payload).unwrap_or((-libc::EIO, 0));
                        if code == 0 {
                            continue;
                        }
                        // A missing table or set is an empty answer.
                        if code == -libc::ENOENT {
                            return Ok(out);
                        }
                        return Err(read_failed(&std::io::Error::from_raw_os_error(-code)));
                    }
                    kind => {
                        if let Some(dumped) = nft::parse(kind, message.payload).map_err(|e| read_failed(&e))? {
                            out.push(dumped);
                        }
                    }
                }
            }
        }
    }
}

impl Netfilter for NodeNetfilter {
    fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
        Self::batch(&ruleset.table, Some(ruleset))
    }

    fn remove(&self, table: &str) -> Result<(), Failure> {
        Self::batch(table, None)
    }

    fn read(&self, table: &str, detail: Detail) -> Result<Live, Failure> {
        let mut live = Live::default();
        for dumped in Self::dump(nft::MSG_GETTABLE, nft::FAMILY_INET, None, None)? {
            if let Dumped::Table { name, comment } = dumped {
                if name == table {
                    live.present = true;
                    live.identity = comment.as_deref().and_then(policy::parse_table_comment);
                }
            }
        }
        if live.present {
            for dumped in Self::dump(nft::MSG_GETRULE, nft::FAMILY_INET, Some(table), None)? {
                if let Dumped::Rule { chain, comment, packets, exprs, .. } = dumped {
                    let comment = comment.unwrap_or_default();
                    if chain.starts_with("would_drop_") && comment == policy::WOULD_DROP_COUNTER {
                        live.would_drop_packets += packets.unwrap_or(0);
                    } else if !chain.starts_with("would_drop_") {
                        live.described.extend(policy::describe(&chain, &comment, &exprs));
                        live.rules.push((chain, comment));
                    }
                }
            }
            if detail == Detail::Flows {
                for (set, chain, family) in policy::would_drop_sets() {
                    for dumped in Self::dump(nft::MSG_GETSETELEM, nft::FAMILY_INET, Some(table), Some(&set))? {
                        if let Dumped::Elements(keys) = dumped {
                            live.flows.extend(keys.iter().filter_map(|k| policy::flow(chain, family, k)));
                        }
                    }
                }
            }
        }
        live.ufw_loaded = Self::dump(nft::MSG_GETCHAIN, NFPROTO_IPV4, None, None)?
            .iter()
            .any(|d| matches!(d, Dumped::Chain { table, name } if table == "filter" && name == "ufw-user-input"));
        Ok(live)
    }

    fn wireguard_port(&self, interface: &str) -> Option<u16> {
        wireguard_port(interface).ok().flatten()
    }
}

/// One generic netlink request and its answers' attributes.
fn genl(socket: &Socket, family: u16, cmd: u8, flags: u16, attrs: &[(u16, &str)]) -> std::io::Result<Vec<Vec<u8>>> {
    let s = seq(1);
    let mut w = Writer::new();
    // genlmsghdr: cmd, version 1, reserved.
    w.begin(family, nl::F_REQUEST | flags, s, &[cmd, 1, 0, 0]);
    for (kind, value) in attrs {
        w.string(*kind, value);
    }
    w.end();
    socket.send(&w.finish())?;
    let mut out = Vec::new();
    let mut recv = vec![0u8; 1 << 16];
    loop {
        let n = socket.recv(&mut recv)?;
        for message in nl::messages(&recv[..n]).map_err(std::io::Error::other)? {
            match message.kind {
                nl::NLMSG_DONE => return Ok(out),
                nl::NLMSG_ERROR => {
                    let (code, _) = nl::error(message.payload).unwrap_or((-libc::EIO, 0));
                    if code != 0 {
                        return Err(std::io::Error::from_raw_os_error(-code));
                    }
                    return Ok(out);
                }
                _ => {
                    out.push(message.payload.get(4..).unwrap_or_default().to_vec());
                    if message.flags & nl::F_MULTI == 0 {
                        return Ok(out);
                    }
                }
            }
        }
    }
}

/// The listen port of a `WireGuard` interface; `None` when the family or the interface is missing.
///
/// # Errors
///
/// A socket error.
pub fn wireguard_port(interface: &str) -> std::io::Result<Option<u16>> {
    const GENL_ID_CTRL: u16 = 0x10;
    let socket = Socket::open(NETLINK_GENERIC)?;
    // CTRL_CMD_GETFAMILY (3) by CTRL_ATTR_FAMILY_NAME (2); the answer's CTRL_ATTR_FAMILY_ID (1) is a host-order u16.
    let Ok(answers) = genl(&socket, GENL_ID_CTRL, 3, 0, &[(2, "wireguard")]) else {
        return Ok(None);
    };
    let family = answers.iter().find_map(|payload| {
        let attrs = nl::attrs(payload).ok()?;
        let id = nl::find(&attrs, 1)?;
        Some(u16::from_ne_bytes(id.get(..2)?.try_into().ok()?))
    });
    let Some(family) = family else { return Ok(None) };
    // WG_CMD_GET_DEVICE (0) is a dump by WGDEVICE_A_IFNAME (2); WGDEVICE_A_LISTEN_PORT (6) is a host-order u16.
    let Ok(answers) = genl(&socket, family, 0, nl::F_DUMP, &[(2, interface)]) else {
        return Ok(None);
    };
    Ok(answers.iter().find_map(|payload| {
        let attrs = nl::attrs(payload).ok()?;
        let port = nl::find(&attrs, 6)?;
        Some(u16::from_ne_bytes(port.get(..2)?.try_into().ok()?)).filter(|p| *p != 0)
    }))
}
