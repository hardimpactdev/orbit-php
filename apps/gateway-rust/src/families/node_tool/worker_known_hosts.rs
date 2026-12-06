#[cfg(test)]
use orbit_nats::machine::Outcome;
use orbit_nats::{ids::NodeId, subjects};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::route_engine::{Step, invalid};

use super::{matches_step, steps};

pub(crate) const KIND: &str = "node.worker_known_hosts";
pub(crate) const PLAN: &str = "worker_known_hosts.first_pin.v1";
const WRITE: &str = "write-known-hosts";
const VERIFY: &str = "verify-known-hosts";
const PATH: &str = "/home/orbit/.ssh/known_hosts";

#[derive(Deserialize)]
pub(crate) struct Input {
    intent: Intent,
    worker_known_hosts: Scope,
}

#[derive(Deserialize)]
struct Intent {
    control_node_id: i64,
    known_hosts_content: String,
    digest: String,
}

#[derive(Deserialize)]
struct Scope {
    worker_id: i64,
    group: String,
    uid: u32,
    gid: u32,
    previous_digest: String,
    signer_sha256: String,
    expires_ms: i64,
}

impl Input {
    pub(crate) fn matches(&self, node: Option<i64>, target: i64, deadline: &Value) -> bool {
        let scope = &self.worker_known_hosts;
        scope.worker_id > 0
            && node == Some(scope.worker_id)
            && target == scope.worker_id
            && self.intent.control_node_id == scope.worker_id
            && deadline.as_i64() == Some(scope.expires_ms)
    }

    pub(crate) fn steps(&self) -> [Step; 2] {
        steps(self.worker_known_hosts.worker_id, WRITE, VERIFY)
    }

    pub(crate) fn hold(&self) -> String {
        format!("worker_known_hosts:{}", self.worker_known_hosts.worker_id)
    }

    pub(crate) fn deadline(&self) -> i64 {
        self.worker_known_hosts.expires_ms
    }

    pub(crate) fn signer(&self) -> &str {
        &self.worker_known_hosts.signer_sha256
    }

    fn content(&self) -> laravel::Result<&[u8]> {
        let bytes = self.intent.known_hosts_content.as_bytes();
        if bytes.len() > 1_000_000 || sha256(bytes) != self.intent.digest {
            return Err(invalid("engine.order_invalid"));
        }
        Ok(bytes)
    }

    // The bound dispatcher stages the frozen bytes under this node-scoped key
    // before signing the write. Only the digest goes in the order.
    pub(crate) fn blob(&self, step: &Step) -> laravel::Result<(String, &[u8])> {
        if !matches_step(step, &self.steps()[0]) {
            return Err(invalid("engine.order_invalid"));
        }
        let node: NodeId = step
            .target
            .parse()
            .map_err(|_| invalid("engine.order_invalid"))?;
        Ok((
            subjects::node_content_key(&node, &self.intent.digest),
            self.content()?,
        ))
    }

    pub(crate) fn order_input(&self, step: &Step) -> laravel::Result<Value> {
        let [write, read] = self.steps();
        if matches_step(step, &read) {
            return Ok(json!({"path": PATH}));
        }
        if !matches_step(step, &write) {
            return Err(invalid("engine.order_invalid"));
        }
        self.content()?;
        let scope = &self.worker_known_hosts;
        Ok(json!({
            "state": "file",
            "path": PATH,
            "owner": {"user": "orbit", "group": scope.group, "mode": "0600"},
            "from_sha256": scope.previous_digest,
            "content": {"blob": {"sha256": self.intent.digest}},
        }))
    }

    // Outcomes are correlated to these steps by the bound engine before projection.
    #[cfg(test)]
    pub(crate) fn result(&self, write: &Outcome, read: &Outcome) -> Option<Value> {
        let Outcome::Output { stdout } = read else {
            return None;
        };
        (matches!(write, Outcome::Applied { .. }) && self.verified_metadata(stdout))
            .then(|| self.ready_result())
    }

    pub(crate) fn verified_metadata(&self, stdout: &str) -> bool {
        let scope = &self.worker_known_hosts;
        serde_json::from_str::<Value>(stdout).is_ok_and(|value| {
            value
                == json!({
                    "state": "present", "type": "file", "sha256": self.intent.digest,
                    "uid": scope.uid, "gid": scope.gid, "mode": "0600",
                })
        })
    }

    pub(crate) fn ready_result(&self) -> Value {
        json!({"known_hosts_ready":true,"digest":self.intent.digest})
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    fn input(content: &str) -> Input {
        serde_json::from_value(json!({
            "intent": {"control_node_id": 8, "known_hosts_content": content, "digest": sha256(content.as_bytes())},
            "worker_known_hosts": {"worker_id": 8, "uid": 1001, "gid": 1002, "group": "orbit",
                "previous_digest": sha256(b"old\n"), "signer_sha256": sha256(b"key"), "expires_ms": 10000}
        })).expect("admitted input")
    }

    #[test]
    fn exact_public_bytes_are_staged_for_the_bound_node() {
        let content = "10.0.0.10 ssh-ed25519 a\n10.0.0.2 ssh-ed25519 b\n";
        let mut input = input(content);
        assert!(input.matches(Some(8), 8, &json!(10000)));
        assert!(!input.matches(Some(8), 9, &json!(10000)));
        let [mut write, read] = input.steps();
        let digest = sha256(content.as_bytes());
        assert_eq!(
            input.blob(&write).unwrap(),
            (format!("n8.{digest}"), content.as_bytes()),
        );
        assert_eq!(input.hold(), "worker_known_hosts:8");
        assert_eq!(input.signer(), sha256(b"key"));
        assert_eq!(input.deadline(), 10000);
        assert!(input.blob(&read).is_err());
        assert_eq!(input.order_input(&read).unwrap(), json!({"path": PATH}));
        assert_eq!(
            input.order_input(&write).unwrap(),
            json!({
                "state": "file", "path": PATH,
                "owner": {"user":"orbit", "group":"orbit", "mode":"0600"},
                "from_sha256": sha256(b"old\n"),
                "content": {"blob": {"sha256": digest}},
            })
        );
        write.target = "9".into();
        assert!(input.order_input(&write).is_err());
        write.target = "8".into();
        input.intent.known_hosts_content.pop();
        assert!(input.blob(&write).is_err());
    }

    #[test]
    fn read_requires_all_six_fields_with_their_exact_types() {
        let input = input("");
        let applied = Outcome::Applied { changes: 0 };
        let exact = json!({"state":"present", "type":"file", "sha256":sha256(b""),
            "uid":1001, "gid":1002, "mode":"0600"});
        let read = |metadata: &Value| Outcome::Output {
            stdout: metadata.to_string(),
        };
        assert_eq!(
            input.result(&applied, &read(&exact)),
            Some(json!({"known_hosts_ready":true, "digest":sha256(b"")}))
        );
        assert!(
            input
                .result(&Outcome::failed("write_failed"), &read(&exact))
                .is_none()
        );
        for (field, wrong) in [
            ("state", json!("absent")),
            ("type", json!("symlink")),
            ("sha256", json!(sha256(b"wrong"))),
            ("uid", json!("1001")),
            ("gid", json!(1001)),
            ("mode", json!(600)),
        ] {
            let mut answer = exact.clone();
            answer[field] = wrong;
            assert!(input.result(&applied, &read(&answer)).is_none(), "{field}");
        }
    }
}
