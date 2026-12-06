//! Guards and independent observations for the approved offline removal.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use orbit_executor_core::action::Action;
use orbit_nats::{crypto::OrderSigner, machine::OrderPayload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    engine::StepRow,
    families::{EngineHandler, receipt_plan},
};

pub(crate) const PLAN: &str = "node.remove.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == "node.remove",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

type PeerSet = BTreeMap<String, BTreeSet<String>>;

#[derive(Deserialize)]
struct HubLink {
    public_key: Option<String>,
    up: bool,
    listen_port: u16,
    fwmark: u32,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct FileRevision {
    sha256: String,
    uid: u32,
    gid: u32,
    mode: String,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum FileObservation {
    Absent,
    Present {
        #[serde(rename = "type")]
        kind: String,
        #[serde(flatten)]
        revision: FileRevision,
    },
}

#[derive(Deserialize, PartialEq, Eq)]
enum DnsStatus {
    #[serde(rename = "NOERROR")]
    Answer,
    #[serde(rename = "NXDOMAIN")]
    MissingName,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DnsObservation {
    rcode: DnsStatus,
    authoritative: bool,
    matches: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    HubNotReady,
    PeerSetChanged,
    HubConfigChanged,
    PeerFileChanged,
    DnsMismatch,
    InvalidPeer,
    InvalidOrder,
    OversizeOrder,
}

fn hub_config_update(
    admitted: &FileRevision,
    observed: &FileObservation,
    desired_sha256: &str,
) -> Result<Value, Refusal> {
    let FileObservation::Present { kind, revision } = observed else {
        return Err(Refusal::HubConfigChanged);
    };
    if kind != "file"
        || revision != admitted
        || admitted.uid != 0
        || admitted.gid != 0
        || admitted.mode != "0600"
    {
        return Err(Refusal::HubConfigChanged);
    }
    Ok(json!({
        "state": "file",
        "path": "/etc/wireguard/orbit.conf",
        "from_sha256": admitted.sha256,
        "content": {"blob": {"sha256": desired_sha256}},
        "owner": {"user": "root", "group": "root", "mode": "0600"},
    }))
}

/// Carry the admitted file identity into the delete itself. An independent
/// read must still agree with the admission snapshot before constructing it.
fn peer_file_removal(
    path: &str,
    admitted: &FileRevision,
    observed: &FileObservation,
) -> Result<Value, Refusal> {
    match observed {
        FileObservation::Present { kind, revision } if kind == "file" && revision == admitted => {
            Ok(json!({"path": path, "state": "absent", "from_revision": admitted}))
        }
        _ => Err(Refusal::PeerFileChanged),
    }
}

fn verify_hub(
    link: &HubLink,
    hub_key: &str,
    expected_port: u16,
    expected_remaining: &PeerSet,
    live: &PeerSet,
    departing_file: &FileObservation,
) -> Result<(), Refusal> {
    if !link.up
        || link.public_key.as_deref() != Some(hub_key)
        || link.listen_port != expected_port
        || link.fwmark != u32::from(expected_port)
    {
        return Err(Refusal::HubNotReady);
    }
    if live != expected_remaining {
        return Err(Refusal::PeerSetChanged);
    }
    if !matches!(departing_file, FileObservation::Absent) {
        return Err(Refusal::PeerFileChanged);
    }
    Ok(())
}

/// The neighbour must answer authoritatively. The departing name, read before the Hub cut, must answer as the admitted
/// records said (`expected`): its answer while the before records name it, NXDOMAIN when they do not. A Node without a
/// private name has no departing read (`None` for both).
fn verify_dns(
    neighbor: &DnsObservation,
    departing: Option<&DnsObservation>,
    expected: Option<&DnsObservation>,
) -> Result<(), Refusal> {
    if neighbor.authoritative
        && neighbor.rcode == DnsStatus::Answer
        && neighbor.matches
        && departing == expected
        && departing.is_none_or(|read| read.authoritative)
    {
        Ok(())
    } else {
        Err(Refusal::DnsMismatch)
    }
}

/// Qualify the exact admitted /32 peer set against independent Hub observations.
/// The returned payload retains the worker's bound addressing and nonce.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the signed peer update inputs explicit"
)]
fn peer_update(
    mut order: OrderPayload,
    hub_key: &str,
    key_file_public_key: Option<&str>,
    link: &HubLink,
    expected_port: u16,
    departing_key: &str,
    admitted: &PeerSet,
    live: &PeerSet,
) -> Result<OrderPayload, Refusal> {
    if !link.up
        || expected_port == 0
        || link.public_key.as_deref() != Some(hub_key)
        || key_file_public_key != Some(hub_key)
        || !valid_key(hub_key)
    {
        return Err(Refusal::HubNotReady);
    }
    if live != admitted || !admitted.contains_key(departing_key) {
        return Err(Refusal::PeerSetChanged);
    }
    if order.action != Action::WireguardPeersEnsure.name()
        || order.target.as_str() != order.node.as_str()
    {
        return Err(Refusal::InvalidOrder);
    }
    let mut addresses = BTreeSet::new();
    for (peer, prefixes) in admitted {
        let Some(address) = prefixes
            .first()
            .and_then(|prefix| prefix.strip_suffix("/32")?.parse::<Ipv4Addr>().ok())
        else {
            return Err(Refusal::InvalidPeer);
        };
        if peer == hub_key || !valid_key(peer) || prefixes.len() != 1 || !addresses.insert(address)
        {
            return Err(Refusal::InvalidPeer);
        }
    }

    let peers: Vec<_> = admitted
        .iter()
        .filter(|(peer, _)| peer.as_str() != departing_key)
        .map(|(key, prefixes)| json!({"public_key": key, "allowed_ips": prefixes}))
        .collect();
    if peers.len() > 128 {
        return Err(Refusal::OversizeOrder);
    }
    order.input = json!({
        "interface": "orbit",
        "public_key": hub_key,
        "peers": peers,
        "from_peers": admitted,
        "settings": {"listen_port": expected_port, "fwmark": expected_port},
    });

    // Signing here only checks the wire envelope. The bound worker signs with its
    // real key at dispatch, with the same payload format.
    OrderSigner::from_seed(&[0; 32])
        .sign(&order)
        .map_err(|error| match error {
            orbit_nats::crypto::SignError::TooLarge => Refusal::OversizeOrder,
            _ => Refusal::InvalidOrder,
        })?;
    Ok(order)
}

/// Build the three Hub writes from the admitted revisions and the observations
/// persisted before dispatch. A replay uses the same completed observations.
pub(in crate::families) fn guard_input(
    id: i64,
    step: &StepRow,
    spec: &Value,
    plan: &Value,
    steps: &[StepRow],
) -> Option<Value> {
    let output = |name| -> Option<Value> {
        let read = steps
            .iter()
            .find(|read| read.id < step.id && read.name == name && read.status == "done")?;
        serde_json::from_str(read.output.as_deref()?).ok()
    };
    let expected = |name: &str| &plan["steps"][name]["expect"];
    let revision = |value: &Value| {
        serde_json::from_value::<FileRevision>(json!({
            "sha256": value["sha256"],
            "uid": value["uid"],
            "gid": value["gid"],
            "mode": value["mode"],
        }))
        .ok()
    };
    let guarded_peers = || -> Option<Value> {
        let peer = steps.iter().find(|peer| peer.name == "apply-hub-peers")?;
        let link: HubLink = serde_json::from_value(output("read-hub-link")?).ok()?;
        let key = output("read-hub-key")?;
        let admitted = serde_json::from_value(expected("read-hub-peers")["peers"].clone()).ok()?;
        let live = serde_json::from_value(output("read-hub-peers")?["peers"].clone()).ok()?;
        let order = serde_json::from_value(json!({
            "action": peer.action,
            "node": peer.node_id.to_string(),
            "target": peer.target,
            "operation": format!("{id}:{}", peer.name),
            "nonce": "000102030405060708090a0b0c0d0e0f",
            "expires_ms": crate::engine::now_ms() + 8_000,
        }))
        .ok()?;
        Some(
            peer_update(
                order,
                expected("read-hub-key")["public_key"].as_str()?,
                key["public_key"].as_str(),
                &link,
                u16::try_from(expected("read-hub-link")["listen_port"].as_u64()?).ok()?,
                plan["steps"][&peer.name]["input"]["departing_key"].as_str()?,
                &admitted,
                &live,
            )
            .ok()?
            .input,
        )
    };
    let input = &spec["input"];
    match step.name.as_str() {
        "ensure-hub-config" => {
            // Refuse an oversized guarded peer order before changing either Hub file.
            guarded_peers()?;
            let admitted = revision(expected("read-hub-config"))?;
            let observed = serde_json::from_value(output("read-hub-config")?).ok()?;
            let mut guarded = hub_config_update(&admitted, &observed, &admitted.sha256).ok()?;
            guarded["content"] = input["content"].clone();
            Some(guarded)
        }
        "remove-peer-file" => {
            let admitted = revision(expected("read-peer-file"))?;
            let observed = serde_json::from_value(output("read-peer-file")?).ok()?;
            peer_file_removal(input["path"].as_str()?, &admitted, &observed).ok()
        }
        "apply-hub-peers" => guarded_peers(),
        "publish-dns" => {
            let link = serde_json::from_value(output("verify-hub-link")?).ok()?;
            let remaining =
                serde_json::from_value(expected("verify-hub-peers")["peers"].clone()).ok()?;
            let live = serde_json::from_value(output("verify-hub-peers")?["peers"].clone()).ok()?;
            let file = serde_json::from_value(output("verify-peer-file")?).ok()?;
            verify_hub(
                &link,
                expected("read-hub-key")["public_key"].as_str()?,
                u16::try_from(expected("read-hub-link")["listen_port"].as_u64()?).ok()?,
                &remaining,
                &live,
                &file,
            )
            .ok()?;
            let neighbor = serde_json::from_value(output("read-neighbor-dns")?).ok()?;
            let planned = !plan["steps"]["read-departing-dns"].is_null();
            let departing: Option<DnsObservation> = if planned {
                Some(serde_json::from_value(output("read-departing-dns")?).ok()?)
            } else {
                None
            };
            let admitted: Option<DnsObservation> = if planned {
                Some(serde_json::from_value(expected("read-departing-dns").clone()).ok()?)
            } else {
                None
            };
            verify_dns(&neighbor, departing.as_ref(), admitted.as_ref()).ok()?;
            Some(input.clone())
        }
        _ => Some(input.clone()),
    }
}

fn valid_key(key: &str) -> bool {
    key.len() == 44
        && STANDARD
            .decode(key)
            .is_ok_and(|bytes| bytes.len() == 32 && bytes.iter().any(|&byte| byte != 0))
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_file_reads_accept_executor_revision_shape() {
        let read = json!({
            "state": "present", "type": "file", "sha256": "a".repeat(64),
            "uid": 0, "gid": 0, "mode": "0600"
        });
        let observed = serde_json::from_value(read).expect("executor file.read");
        let revision = FileRevision {
            sha256: "a".repeat(64),
            uid: 0,
            gid: 0,
            mode: "0600".into(),
        };
        assert_eq!(
            peer_file_removal("/etc/wireguard/orbit-peers.d/42.conf", &revision, &observed)
                .unwrap()["from_revision"],
            json!(revision)
        );
    }

    fn key(byte: u8) -> String {
        STANDARD.encode([byte; 32])
    }

    fn qualify(count: u8, omit_neighbor: bool, link_up: bool) -> Result<OrderPayload, Refusal> {
        let hub = key(200);
        let admitted: PeerSet = (1..=count)
            .map(|id| (key(id), BTreeSet::from([format!("10.10.0.{id}/32")])))
            .collect();
        let mut live = admitted.clone();
        if omit_neighbor {
            live.remove(&key(2));
        }
        let order = serde_json::from_value(json!({
            "action": "wireguard.peers.ensure",
            "node": "18",
            "target": "18",
            "operation": "901:ensure-hub-peers",
            "nonce": "000102030405060708090a0b0c0d0e0f",
            "expires_ms": 1796230630000_u64,
        }))
        .unwrap();
        peer_update(
            order,
            &hub,
            Some(&hub),
            &HubLink {
                public_key: Some(hub.clone()),
                up: link_up,
                listen_port: 51820,
                fwmark: 51820,
            },
            51820,
            &key(1),
            &admitted,
            &live,
        )
    }

    #[test]
    fn removal_carries_the_full_file_revision_and_refuses_drift() {
        let revision = json!({"sha256": "a".repeat(64), "uid": 0, "gid": 0, "mode": "0600"});
        let admitted = serde_json::from_value(revision.clone()).unwrap();
        let mut read = revision.clone();
        read["state"] = json!("present");
        read["type"] = json!("file");
        let path = "/etc/wireguard/orbit-peers.d/departing.conf";
        let removal =
            |read| peer_file_removal(path, &admitted, &serde_json::from_value(read).unwrap());
        assert_eq!(
            removal(read.clone()).unwrap(),
            json!({"path": path, "state": "absent", "from_revision": revision})
        );
        read["mode"] = json!("0644");
        assert_eq!(removal(read), Err(Refusal::PeerFileChanged));
        assert_eq!(
            removal(json!({"state": "absent"})),
            Err(Refusal::PeerFileChanged)
        );
    }

    #[test]
    fn hub_config_uses_the_admitted_digest_and_refuses_unexpected_metadata() {
        let revision = json!({"sha256": "a".repeat(64), "uid": 0, "gid": 0, "mode": "0600"});
        let admitted = serde_json::from_value(revision.clone()).unwrap();
        let mut read = revision.clone();
        read["state"] = json!("present");
        read["type"] = json!("file");
        let desired = "b".repeat(64);
        let update =
            |read| hub_config_update(&admitted, &serde_json::from_value(read).unwrap(), &desired);
        let payload = update(read.clone()).unwrap();
        assert_eq!(payload["from_sha256"], revision["sha256"]);
        assert_eq!(payload["content"]["blob"]["sha256"], desired);
        read["uid"] = json!(1000);
        assert_eq!(update(read), Err(Refusal::HubConfigChanged));
    }

    #[test]
    fn hub_readback_requires_settings_neighbors_and_file_absence() {
        let hub = key(200);
        let mut link = HubLink {
            public_key: Some(hub.clone()),
            up: true,
            listen_port: 51820,
            fwmark: 51820,
        };
        let expected = PeerSet::from([(key(2), BTreeSet::from(["10.10.0.2/32".to_owned()]))]);
        let absent = FileObservation::Absent;
        let present = serde_json::from_value(json!({
            "state": "present", "type": "file", "sha256": "a".repeat(64), "uid": 0, "gid": 0, "mode": "0600"
        })).unwrap();
        let verify = |link: &HubLink, live: &PeerSet, file: &FileObservation| {
            verify_hub(link, &hub, 51820, &expected, live, file)
        };
        assert_eq!(verify(&link, &expected, &absent), Ok(()));
        assert_eq!(
            verify(&link, &expected, &present),
            Err(Refusal::PeerFileChanged)
        );
        assert_eq!(
            verify(&link, &PeerSet::new(), &absent),
            Err(Refusal::PeerSetChanged)
        );
        link.fwmark = 0;
        assert_eq!(verify(&link, &expected, &absent), Err(Refusal::HubNotReady));
    }

    #[test]
    fn dns_readback_requires_authoritative_neighbor_and_departure_answers() {
        let read = |rcode, authoritative, matches| {
            serde_json::from_value(
                json!({"rcode": rcode, "authoritative": authoritative, "matches": matches}),
            )
            .unwrap()
        };
        let neighbor = read("NOERROR", true, true);
        let departing = read("NXDOMAIN", true, false);
        let missing = read("NXDOMAIN", true, false);
        assert_eq!(
            verify_dns(&neighbor, Some(&departing), Some(&missing)),
            Ok(())
        );
        // A departing Node the before records named still answers before the cut.
        let named = read("NOERROR", true, true);
        assert_eq!(
            verify_dns(&neighbor, Some(&read("NOERROR", true, true)), Some(&named)),
            Ok(())
        );
        assert_eq!(
            verify_dns(&neighbor, Some(&departing), Some(&named)),
            Err(Refusal::DnsMismatch)
        );
        // A Node without a private name has no departing read.
        assert_eq!(verify_dns(&neighbor, None, None), Ok(()));
        assert_eq!(
            verify_dns(&neighbor, None, Some(&named)),
            Err(Refusal::DnsMismatch)
        );
        for invalid in [read("NOERROR", true, false), read("NXDOMAIN", false, false)] {
            assert_eq!(
                verify_dns(&neighbor, Some(&invalid), Some(&missing)),
                Err(Refusal::DnsMismatch)
            );
        }
        for invalid in [read("NOERROR", true, false), read("NOERROR", false, true)] {
            assert_eq!(
                verify_dns(&invalid, Some(&departing), Some(&missing)),
                Err(Refusal::DnsMismatch)
            );
        }
    }

    #[test]
    fn exact_live_peer_set_is_required_and_only_the_departing_peer_is_removed() {
        let order = qualify(2, false, true).unwrap();
        assert_eq!(
            order.input["peers"],
            json!([{
                "public_key": key(2), "allowed_ips": ["10.10.0.2/32"],
            }])
        );
        assert_eq!(qualify(2, true, true).unwrap_err(), Refusal::PeerSetChanged);
        assert_eq!(qualify(2, false, false).unwrap_err(), Refusal::HubNotReady);
    }

    #[test]
    fn guarded_order_carries_the_admitted_peers_and_desired_hub_settings() {
        let order = qualify(2, false, true).unwrap();
        assert_eq!(
            order.input["settings"],
            json!({"listen_port": 51820, "fwmark": 51820})
        );
        assert_eq!(order.input["from_peers"][key(1)], json!(["10.10.0.1/32"]));
    }

    #[test]
    fn a_set_below_the_primitive_peer_limit_can_exceed_the_signed_wire_limit() {
        let last_that_fits = (2..=128)
            .take_while(|count| qualify(*count, false, true).is_ok())
            .last()
            .unwrap();
        assert!(last_that_fits < 128);
        assert_eq!(
            qualify(last_that_fits + 1, false, true).unwrap_err(),
            Refusal::OversizeOrder
        );
    }
}

crate::families::engine_handler!(HANDLER);
