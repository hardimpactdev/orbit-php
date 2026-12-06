//! An explicit private resolver read over UDP.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::conditional::object;
use crate::{invalid, Failure};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DnsInput {
    server: IpAddr,
    name: String,
    address: IpAddr,
    #[serde(default)]
    forwarded_refusal: bool,
}

#[derive(Debug, Serialize)]
pub struct DnsMatch {
    rcode: DnsRcode,
    authoritative: bool,
    matches: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    contains_address: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum DnsRcode {
    NoError,
    NxDomain,
    Refused,
}

/// Checks an exact single-address A or AAAA answer from an explicit private resolver.
///
/// # Errors
///
/// Invalid server or name, timeout, or an invalid reply.
pub fn private_dns_query(input: &serde_json::Value) -> Result<DnsMatch, Failure> {
    let request: DnsInput = object(input)?;
    let server = request.server;
    let private = match server {
        IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64
        }
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
    };
    let base = request.name.strip_suffix('.').unwrap_or(&request.name);
    if !private
        || base.len() > 253
        || !base.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(invalid("private DNS server or name"));
    }
    let mut id = [0; 2];
    let failed = || Failure::new("dns.query_failed", "private DNS query failed");
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut id)
        .map_err(|_| failed())?;
    let kind = if request.address.is_ipv4() { 1_u16 } else { 28 };
    let mut query = Vec::new();
    for label in base.split('.') {
        query.push(u8::try_from(label.len()).map_err(|_| failed())?);
        query.extend_from_slice(label.as_bytes());
    }
    query.push(0);
    query.extend_from_slice(&kind.to_be_bytes());
    query.extend_from_slice(&[0, 1]); // IN
    let mut packet = vec![id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    packet.extend_from_slice(&query);
    let bind = if server.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let socket = UdpSocket::bind((bind, 0)).map_err(|_| failed())?;
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|_| failed())?;
    socket.connect((server, 53)).map_err(|_| failed())?;
    socket.send(&packet).map_err(|_| failed())?;
    let mut response = [0_u8; 4096];
    let len = socket.recv(&mut response).map_err(|_| failed())?;
    parse(&response[..len], id, &query, base, kind, &request).ok_or_else(failed)
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn name(bytes: &[u8], position: &mut usize) -> Option<String> {
    let mut result = String::new();
    let mut at = *position;
    let mut linked = false;
    for _ in 0..127 {
        let size = usize::from(*bytes.get(at)?);
        if size == 0 {
            if !linked {
                *position = at + 1;
            }
            return Some(result);
        }
        if size >= 192 {
            let pointer = (size & 63) << 8 | usize::from(*bytes.get(at + 1)?);
            if pointer >= at {
                return None;
            }
            if !linked {
                *position = at + 2;
            }
            linked = true;
            at = pointer;
            continue;
        }
        if size > 63 || result.len() + size + 1 > 253 {
            return None;
        }
        if !result.is_empty() {
            result.push('.');
        }
        result.push_str(std::str::from_utf8(bytes.get(at + 1..at + 1 + size)?).ok()?);
        at += size + 1;
    }
    None
}

fn parse(
    bytes: &[u8],
    id: [u8; 2],
    query: &[u8],
    host: &str,
    kind: u16,
    request: &DnsInput,
) -> Option<DnsMatch> {
    let flags = word(bytes, 2)?;
    let count = word(bytes, 6)?;
    let authoritative = flags & 0x0400 != 0;
    let rcode = match flags & 15 {
        0 => DnsRcode::NoError,
        3 if count == 0 => DnsRcode::NxDomain,
        5 if count == 0 && !authoritative && request.forwarded_refusal => DnsRcode::Refused,
        _ => return None,
    };
    if bytes.get(..2)? != id
        || flags & 0xfa00 != 0x8000
        || word(bytes, 4)? != 1
        || bytes.get(12..12 + query.len())? != query
    {
        return None;
    }
    let mut at = 12 + query.len();
    let mut contains_address = false;
    for _ in 0..count {
        let owner = name(bytes, &mut at)?;
        let answer_kind = word(bytes, at)?;
        let class = word(bytes, at + 2)?;
        let length = usize::from(word(bytes, at + 8)?);
        at += 10;
        let data = bytes.get(at..at + length)?;
        at += length;
        if kind == answer_kind && class == 1 && owner.eq_ignore_ascii_case(host) {
            contains_address |= match request.address {
                IpAddr::V4(ip) => data == ip.octets(),
                IpAddr::V6(ip) => data == ip.octets(),
            };
        }
    }
    Some(DnsMatch {
        rcode,
        authoritative,
        matches: count == 1 && contains_address,
        contains_address: request.forwarded_refusal.then_some(contains_address),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_exact_answer_or_valid_absence() {
        let id = [1, 2];
        let query = b"\x04site\x07example\x00\x00\x01\x00\x01";
        let answer = |packet: &[u8], forwarded_refusal| {
            let request = DnsInput {
                server: IpAddr::V4(Ipv4Addr::LOCALHOST),
                name: "site.example".to_owned(),
                address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8)),
                forwarded_refusal,
            };
            parse(packet, id, query, &request.name, 1, &request)
        };
        let mut message = vec![1, 2, 0x85, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        message.extend_from_slice(query);
        message.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 10, 0, 0, 8]);
        assert!(answer(&message, false).unwrap().matches);
        *message.last_mut().unwrap() = 9;
        assert!(!answer(&message, false).unwrap().matches);
        assert!(answer(&message[..message.len() - 1], false).is_none());
        message[7] = 0;
        message[3] = 0x83;
        assert!(matches!(
            answer(&message, false).unwrap().rcode,
            DnsRcode::NxDomain
        ));
        message[2] = 0x81;
        message[3] = 0x85;
        assert!(answer(&message, false).is_none());
        assert!(matches!(
            answer(&message, true).unwrap().rcode,
            DnsRcode::Refused
        ));
    }
}
