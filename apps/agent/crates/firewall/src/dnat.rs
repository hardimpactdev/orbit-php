//! Read an exact IPv4 TCP publication from an iptables-nft Docker chain.
use std::net::Ipv4Addr;

use crate::nl;

type Attrs<'a> = [(u16, &'a [u8])];
type Endpoint = (Ipv4Addr, u16);

fn number(attrs: &Attrs<'_>, kind: u16) -> Option<u32> {
    nl::find(attrs, kind).and_then(nl::be32)
}

fn text(attrs: &Attrs<'_>, kind: u16) -> Option<String> {
    nl::find(attrs, kind).and_then(nl::string)
}

/// The xtables DNAT revision 2 payload is Linux's `nf_nat_range2`. IP and port are in network order,
/// while its flags use native order. Require one address and one explicit port.
fn target(attrs: &Attrs<'_>) -> Option<Endpoint> {
    if text(attrs, 1).as_deref()? != "DNAT" || number(attrs, 2)? != 2 {
        return None;
    }
    let data = nl::find(attrs, 3)?;
    let flags = u32::from_ne_bytes(data.get(..4)?.try_into().ok()?);
    let min: [u8; 4] = data.get(4..8)?.try_into().ok()?;
    let max = data.get(20..24)?;
    let port = data.get(36..38)?;
    if flags != 3 || min != max || port != data.get(38..40)? {
        return None;
    }
    let port = u16::from_be_bytes(port.try_into().ok()?);
    (port != 0).then_some((Ipv4Addr::from(min), port))
}

#[derive(Clone, Copy)]
enum PacketField {
    Protocol,
    Destination,
    Port,
    InputInterface,
}

fn compare(
    field: PacketField,
    op: u32,
    data: &[u8],
    endpoint: Endpoint,
    interface: Option<&str>,
) -> bool {
    match (field, op) {
        (PacketField::Protocol, 0) => data == [6],
        (PacketField::Destination, 0) => data == endpoint.0.octets(),
        (PacketField::Port, 0) => data == endpoint.1.to_be_bytes(),
        (PacketField::InputInterface, 1) => {
            data.last() == Some(&0)
                && nl::string(data).is_some_and(|excluded| {
                    interface.map_or_else(
                        || excluded == "docker0" || excluded.starts_with("br-"),
                        |interface| excluded != interface,
                    )
                })
        }
        _ => false,
    }
}

/// One `NFT_MSG_NEWRULE` from the IPv4 table. Only predicates whose meaning is known for the
/// supplied endpoint can prove a match. The protocol and exact destination port must both be explicit.
pub(crate) fn published_rule(
    attrs: &[u8],
    endpoint: Endpoint,
    interface: Option<&str>,
) -> Option<Endpoint> {
    let attrs = nl::attrs(attrs).ok()?;
    if text(&attrs, 1).as_deref()? != "nat" || text(&attrs, 2).as_deref()? != "DOCKER" {
        return None;
    }
    let expressions = nl::attrs(nl::find(&attrs, 4)?).ok()?;
    let mut field = None;
    let mut tcp = false;
    let mut port = false;
    let mut translation = None;
    for (_, expr) in expressions {
        let expr = nl::attrs(expr).ok()?;
        let data = nl::attrs(nl::find(&expr, 2)?).ok()?;
        match text(&expr, 1).as_deref()? {
            "payload" if field.is_none() => {
                let key = match (number(&data, 2)?, number(&data, 3)?, number(&data, 4)?) {
                    (1, 9, 1) => PacketField::Protocol,
                    (1, 16, 4) => PacketField::Destination,
                    (2, 2, 2) => PacketField::Port,
                    _ => return None,
                };
                field = Some((number(&data, 1)?, key));
            }
            "meta" if field.is_none() => {
                let key = match number(&data, 2)? {
                    6 => PacketField::InputInterface,
                    16 => PacketField::Protocol,
                    _ => return None,
                };
                field = Some((number(&data, 1)?, key));
            }
            "cmp" => {
                let (register, key) = field.take()?;
                let value = nl::attrs(nl::find(&data, 3)?).ok()?;
                if number(&data, 1)? != register
                    || !compare(
                        key,
                        number(&data, 2)?,
                        nl::find(&value, 1)?,
                        endpoint,
                        interface,
                    )
                {
                    return None;
                }
                tcp |= matches!(key, PacketField::Protocol);
                port |= matches!(key, PacketField::Port);
            }
            "counter" => {}
            "target" if translation.is_none() => translation = Some(target(&data)?),
            _ => return None,
        }
    }
    if tcp && port && field.is_none() {
        translation
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nl::Writer;

    fn expression(writer: &mut Writer, name: &str, data: impl FnOnce(&mut Writer)) {
        writer.open(1);
        writer.string(1, name);
        writer.open(2);
        data(writer);
        writer.close();
        writer.close();
    }

    fn eq(writer: &mut Writer, field: (u32, u32, u32), value: &[u8]) {
        expression(writer, "payload", |writer| {
            writer.be32(1, 1);
            writer.be32(2, field.0);
            writer.be32(3, field.1);
            writer.be32(4, field.2);
        });
        expression(writer, "cmp", |writer| {
            writer.be32(1, 1);
            writer.be32(2, 0);
            writer.open(3);
            writer.bytes(1, value);
            writer.close();
        });
    }

    fn rule(protocol: u8, target: Ipv4Addr, max: Ipv4Addr, ports: (u16, u16)) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.begin(0, 0, 0, &[]);
        writer.string(1, "nat");
        writer.string(2, "DOCKER");
        writer.open(4);
        eq(&mut writer, (1, 16, 4), &[10, 0, 0, 1]);
        eq(&mut writer, (1, 9, 1), &[protocol]);
        eq(&mut writer, (2, 2, 2), &1025_u16.to_be_bytes());
        expression(&mut writer, "counter", |_| {});
        expression(&mut writer, "target", |writer| {
            writer.string(1, "DNAT");
            writer.be32(2, 2);
            let mut range = [0_u8; 48];
            range[..4].copy_from_slice(&3_u32.to_ne_bytes());
            range[4..8].copy_from_slice(&target.octets());
            range[20..24].copy_from_slice(&max.octets());
            range[36..38].copy_from_slice(&ports.0.to_be_bytes());
            range[38..40].copy_from_slice(&ports.1.to_be_bytes());
            writer.bytes(3, &range);
        });
        writer.close();
        writer.end();
        writer.finish().split_off(16)
    }

    #[test]
    fn exact_tcp_publication_uses_network_order_and_refuses_a_range() {
        let host = Ipv4Addr::new(10, 0, 0, 1);
        let target = Ipv4Addr::new(172, 16, 0, 20);
        let other = Ipv4Addr::new(172, 16, 0, 21);
        let exact = rule(6, target, target, (2525, 2525));
        assert_eq!(
            published_rule(&exact, (host, 1025), Some("bridge0")),
            Some((target, 2525))
        );
        assert!(published_rule(&exact, (other, 1025), None).is_none());
        assert!(published_rule(&exact, (host, 25), None).is_none());
        for malformed in [
            rule(17, target, target, (2525, 2525)),
            rule(6, target, other, (2525, 2525)),
            rule(6, target, target, (2525, 2526)),
        ] {
            assert!(published_rule(&malformed, (host, 1025), None).is_none());
        }
    }
}
