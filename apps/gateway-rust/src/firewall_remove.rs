//! `POST /api/v1/nodes/{node}/firewall-rules/remove` (route `firewall:remove`, MCP tool `firewall-remove`) ported from the PHP
//! Gateway, on the approved chart docs/cli/firewall/remove.mmd. In PHP's order:
//!
//! 1. The shared prelude (crate::firewall::prelude): the peer, the `{node}` binding, node access, then the Idempotency-Key,
//!    whose replay answers the original Operation even after its rule record is gone.
//! 2. RemoveFirewallRuleRequest after TrimStrings and ConvertEmptyStringsToNull: `port` required, `source` and `protocol`
//!    (`tcp`, `udp` or `any`) optional, then StoreFirewallRuleRequest's source and port normalizers (422 `validation.failed`).
//! 3. The Linux check (422 `firewall.platform_unsupported`), then the Node's executor (409 `firewall.executor_unavailable`,
//!    `details.reason` `no_report` or `unsupported`; crate::firewall::executor_refusal), before any rule is read: a Node
//!    that cannot take the order refuses every removal alike, records nothing and leaves its rules active.
//! 4. FirewallRulesController::destroy: the Node's recorded rules on the port, narrowed by source and protocol when given,
//!    ordered by protocol then source; none is 404 `firewall.rule_not_found`, several is 409 `firewall.rule_ambiguous` with
//!    `details.matches`.
//! 5. RemoveFirewallRuleAction in one transaction: the queued Operation under the Node's firewall lock (409
//!    `operation.target_busy`) with the full intent (`ensure: absent`, the per-protocol `retain`), the rule marked
//!    `removing`, and the bound run with step `ensure-0`; after the commit the start event, then the 202.
//!
//! The engine's terminal projection for this kind (crate::engine) deletes the record on success.

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, Path, Request};
use laravel::axum::http::StatusCode;
use laravel::axum::response::Response;
use serde_json::{Map, Value, json};

use crate::activity_http::{Answer, error};
use crate::engine::WRITER;
#[cfg(test)]
use crate::firewall::fingerprint_for;
use crate::firewall::{self, Admission, Created, Kind};

/// The validated selection: RemoveFirewallRuleRequest::filters().
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filters {
    pub port: String,
    pub source: Option<String>,
    pub protocol: Option<String>,
}

#[derive(laravel::db::FromRow, Debug, Clone, PartialEq, Eq)]
pub struct RuleRow {
    pub id: i64,
    pub action: String,
    pub source: String,
    pub protocol: String,
    pub port: String,
    pub label: Option<String>,
}

pub async fn remove(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    request: Request,
) -> Response {
    firewall::http(Kind::Remove, peer, node, request).await
}

/// HTTP and MCP share this admission path. A new run publishes its start after the database commit.
pub async fn admitted(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> (StatusCode, Value) {
    firewall::started(
        admit(peer, node, content, key, request_id).await,
        Kind::Remove,
        request_id,
    )
    .await
}

async fn admit(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let prelude =
        match firewall::prelude(peer, node, content, key, Kind::Remove, request_id).await? {
            Ok(prelude) => prelude,
            Err(answer) => return Ok((answer, None)),
        };
    let filters = match validated(&prelude.input) {
        Ok(filters) => filters,
        Err(details) => {
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    details,
                ),
                None,
            ));
        }
    };
    let target = &prelude.target;
    if target.platform != "linux" {
        return Ok((
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "firewall.platform_unsupported",
                "Firewall rules require a Linux node.",
                json!({"step": "platform"}),
            ),
            None,
        ));
    }
    // The executor's report is a bus read, kept outside the transaction and before the Node's rules are read.
    if let Some(answer) = firewall::executor_refusal(target.id).await {
        return Ok((answer, None));
    }
    let _writer = WRITER.lock().await;
    let mut tx = firewall::admission_transaction().await?;
    let rows = tx
        .query(laravel::db::sqlx::AssertSqlSafe(format!(
            "select id, action, source, protocol, port, label from firewall_rules where node_id = ? and port = ?{}{} order by protocol, source",
            if filters.source.is_some() { " and source = ?" } else { "" },
            if filters.protocol.is_some() { " and protocol = ?" } else { "" })))
        .bind(target.id)
        .bind(filters.port.clone());
    let rows = match (&filters.source, &filters.protocol) {
        (Some(s), Some(p)) => rows.bind(s.clone()).bind(p.clone()),
        (Some(s), None) => rows.bind(s.clone()),
        (None, Some(p)) => rows.bind(p.clone()),
        (None, None) => rows,
    };
    let rows = rows.select_as::<RuleRow>().await?;
    let rule = match matched(rows, &target.name, &filters.port) {
        Ok(rule) => rule,
        Err(answer) => {
            tx.rollback().await?;
            return Ok((answer, None));
        }
    };
    let retain = match retained(&mut tx, target.id, &rule).await {
        Ok(retain) => retain,
        Err(answer) => {
            tx.rollback().await?;
            return Ok((answer, None));
        }
    };
    let input = intent(&rule, target.id, prelude.consumer, retain);
    let lock_key = format!("node_firewall:{}", target.id);
    let id = match firewall::create_operation(
        &mut tx,
        Kind::Remove,
        target.id,
        &lock_key,
        &input,
        prelude.keyed.as_ref(),
        request_id,
    )
    .await?
    {
        Created::New(id) => id,
        Created::Busy => {
            tx.rollback().await?;
            return Ok((
                error(
                    StatusCode::CONFLICT,
                    "operation.target_busy",
                    "Another Operation owns this target.",
                    json!({}),
                ),
                None,
            ));
        }
        Created::Replayed(answer) => {
            tx.rollback().await?;
            return Ok((answer, None));
        }
    };
    tx.query("update firewall_rules set status = 'removing', failed_step = null, error_code = null, updated_at = ? where id = ?")
        .bind(firewall::now())
        .bind(rule.id)
        .statement()
        .await?;
    if let Some(refused) = crate::firewall_policy::start(&mut tx, id, target.id).await? {
        tx.rollback().await?;
        return Ok((refused, None));
    }
    let body = firewall::operation_data(&mut tx, id, false).await?;
    tx.commit().await?;
    Ok((
        (
            StatusCode::ACCEPTED,
            json!({"data": body, "meta": {"request_id": request_id}}),
            None,
        ),
        Some(id),
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct RetainedProtocols {
    tcp: bool,
    udp: bool,
}

impl RetainedProtocols {
    fn removal(self, protocol: &str) -> (&str, bool) {
        match (protocol, self.tcp, self.udp) {
            ("any", true, false) => ("udp", false),
            ("any", false, true) => ("tcp", false),
            ("udp", _, udp) => (protocol, udp),
            (_, tcp, _) => (protocol, tcp),
        }
    }
}

/// Record the desired rules that share each ufw line. Read Node and role state while the writer holds the rule lock.
async fn retained(
    tx: &mut laravel::db::AnyTransaction<'_>,
    node: i64,
    rule: &RuleRow,
) -> Result<RetainedProtocols, Answer> {
    crate::firewall_desired::desired_rules(tx, node)
        .await
        .map(|desired| retains(rule, &desired))
        .map_err(|e| e.answer())
}

fn retains(rule: &RuleRow, desired: &[crate::firewall_desired::DesiredRule]) -> RetainedProtocols {
    let owned = |protocol| {
        desired.iter().any(|other| {
            other.action == rule.action
                && other.source == rule.source
                && other.port == rule.port
                && other.protocol == protocol
                && other.direction == "in"
                && other.destination == "any"
                && other.interface.is_none()
                && other.out_interface.is_none()
        })
    };
    RetainedProtocols {
        tcp: rule.protocol != "udp" && owned("tcp"),
        udp: matches!(rule.protocol.as_str(), "any" | "udp") && owned("udp"),
    }
}

/// The Operation's input as RemoveFirewallRuleAction records it.
fn intent(rule: &RuleRow, node: i64, caller: i64, retained: RetainedProtocols) -> Value {
    let (protocol, retain) = retained.removal(&rule.protocol);
    json!({"rule_id": rule.id, "node_id": node, "label": rule.label, "action": rule.action, "source": rule.source,
        "protocol": rule.protocol, "port": rule.port, "caller_node_id": caller,
        "firewall": {"rule": {"node_id": node, "action": rule.action, "port": rule.port, "protocol": protocol,
            "source": rule.source, "comment": firewall::comment(rule.label.as_deref()), "retain": retain}, "ensure": "absent"}})
}

/// FirewallRulesController::destroy's match over the rows already ordered by protocol then source.
pub fn matched(mut rows: Vec<RuleRow>, node_name: &str, port: &str) -> Result<RuleRow, Answer> {
    match rows.len() {
        0 => Err(error(
            StatusCode::NOT_FOUND,
            "firewall.rule_not_found",
            &format!("Node [{node_name}] has no firewall rule on port {port} that matches."),
            json!({}),
        )),
        1 => Ok(rows.remove(0)),
        _ => Err(error(
            StatusCode::CONFLICT,
            "firewall.rule_ambiguous",
            &format!(
                "Several firewall rules on port {port} match; narrow with --from or --protocol."
            ),
            json!({"matches": rows.iter().map(|r| json!({"port": r.port, "protocol": r.protocol, "source": r.source,
                "action": r.action, "label": r.label})).collect::<Vec<_>>()}),
        )),
    }
}

/// TrimStrings and ConvertEmptyStringsToNull on one input value.
fn prepared(input: &Value, key: &str) -> Option<Value> {
    input.get(key).map(|value| match value {
        Value::String(s) if s.trim().is_empty() => Value::Null,
        Value::String(s) => Value::String(s.trim().to_owned()),
        other => other.clone(),
    })
}

/// RemoveFirewallRuleRequest: its rules in order (port, source, protocol), then the inherited source and port after-hooks.
pub fn validated(input: &Value) -> Result<Filters, Value> {
    let mut errors: Map<String, Value> = Map::new();
    let mut add = |field: &str, message: &str| {
        if let Some(list) = errors
            .entry(field.to_owned())
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            list.push(json!(message));
        }
    };
    let chars = |s: &str| s.chars().count();
    let port = prepared(input, "port");
    match &port {
        None | Some(Value::Null) => add("port", "The port field is required."),
        Some(Value::String(p)) if chars(p) > 11 => add(
            "port",
            "The port field must not be greater than 11 characters.",
        ),
        Some(Value::String(_)) => {}
        Some(_) => add("port", "The port field must be a string."),
    }
    let source = prepared(input, "source");
    match &source {
        None => {}
        Some(Value::String(s)) if chars(s) > 255 => add(
            "source",
            "The source field must not be greater than 255 characters.",
        ),
        Some(Value::String(_)) => {}
        Some(_) => add("source", "The source field must be a string."),
    }
    let protocol = prepared(input, "protocol");
    match &protocol {
        None => {}
        Some(Value::String(p)) if matches!(p.as_str(), "tcp" | "udp" | "any") => {}
        Some(_) => add("protocol", "The selected protocol is invalid."),
    }
    // The after-hooks read the trimmed input, `source` defaulting to `any`; a non-string is left to the rules.
    let normal_source = match &source {
        None => Some(Ok("any".to_owned())),
        Some(Value::String(s)) => Some(firewall::normalize_source(s)),
        _ => None,
    };
    if let Some(Err(())) = normal_source {
        add(
            "source",
            "The source must be any or a valid IPv4 or IPv6 CIDR.",
        );
    }
    let normal_port = match &port {
        Some(Value::String(p)) => Some(firewall::normalize_port(p)),
        _ => None,
    };
    if let Some(Err(())) = normal_port {
        add(
            "port",
            "The port must be from 1 to 65535 or an ordered bounded range.",
        );
    }
    if !errors.is_empty() {
        return Err(Value::Object(errors));
    }
    Ok(Filters {
        port: normal_port.and_then(Result::ok).unwrap_or_default(),
        source: source
            .is_some()
            .then(|| normal_source.and_then(Result::ok))
            .flatten(),
        protocol: protocol.and_then(|p| p.as_str().map(str::to_owned)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values from PHP's RemoveFirewallRuleRequest after TrimStrings and ConvertEmptyStringsToNull (artisan tinker, this
    /// checkout): errors per field, and filters() on success.
    #[test]
    fn validation_matches_php() {
        assert_eq!(
            validated(&json!({})),
            Err(json!({"port": ["The port field is required."]}))
        );
        assert_eq!(
            validated(&json!({"port": "70000", "protocol": "icmp"})),
            Err(json!({
            "protocol": ["The selected protocol is invalid."], "port": ["The port must be from 1 to 65535 or an ordered bounded range."]}))
        );
        assert_eq!(
            validated(&json!({"port": "70000", "protocol": "any", "source": ""})),
            Err(json!({
            "source": ["The source field must be a string."], "port": ["The port must be from 1 to 65535 or an ordered bounded range."]}))
        );
        assert_eq!(
            validated(&json!({"port": "8443", "protocol": "any", "source": "10.0.0.300"})),
            Err(json!({"source": ["The source must be any or a valid IPv4 or IPv6 CIDR."]}))
        );
        assert_eq!(
            validated(&json!({"port": "8443", "source": "10.0.0.1/"})),
            Err(json!({"source": ["The source must be any or a valid IPv4 or IPv6 CIDR."]}))
        );
        assert_eq!(
            validated(&json!({"port": " 08443 ", "source": "10.231.0.9/24"})),
            Ok(Filters {
                port: "8443".into(),
                source: Some("10.231.0.0/24".into()),
                protocol: None
            })
        );
        assert_eq!(
            validated(&json!({"port": "8443", "protocol": "tcp", "source": "any", "label": 99})),
            Ok(Filters {
                port: "8443".into(),
                source: Some("any".into()),
                protocol: Some("tcp".into())
            })
        );
    }

    /// PHP's OperationRequestFingerprint::make for `firewall:remove` on Node 2 (artisan tinker, this checkout): the route has no
    /// `firewall_action` default, so the target is the Node alone.
    #[test]
    fn the_fingerprint_matches_php() {
        assert_eq!(
            fingerprint_for(
                Kind::Remove,
                2,
                br#"{"port":"8443","protocol":"tcp","source":"10.231.0.1"}"#
            ),
            "e21a70d6635345a023c034260e5f61264fad994b85e5a1c8f4376127a8244d38"
        );
    }

    fn row(id: i64, protocol: &str, source: &str) -> RuleRow {
        RuleRow {
            id,
            action: "allow".into(),
            source: source.into(),
            protocol: protocol.into(),
            port: "8447".into(),
            label: Some("proof".into()),
        }
    }

    #[test]
    fn one_match_is_the_rule_none_and_several_refuse() {
        assert_eq!(
            matched(vec![row(4, "tcp", "10.231.0.1")], "n", "8447").map(|r| r.id),
            Ok(4)
        );
        let (status, body, _) = matched(vec![], "spike-fw-target", "8999").unwrap_err();
        assert_eq!(
            (status, body),
            (
                StatusCode::NOT_FOUND,
                json!({"error": {"code": "firewall.rule_not_found",
            "message": "Node [spike-fw-target] has no firewall rule on port 8999 that matches.", "details": {}}})
            )
        );
        let (status, body, _) = matched(
            vec![row(4, "tcp", "10.231.0.1"), row(5, "tcp", "10.231.1.1")],
            "n",
            "8447",
        )
        .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "firewall.rule_ambiguous");
        assert_eq!(
            body["error"]["details"]["matches"],
            json!([
            {"port": "8447", "protocol": "tcp", "source": "10.231.0.1", "action": "allow", "label": "proof"},
            {"port": "8447", "protocol": "tcp", "source": "10.231.1.1", "action": "allow", "label": "proof"}])
        );
    }

    fn desired(
        protocol: &str,
        interface: Option<&str>,
        destination: &str,
    ) -> crate::firewall_desired::DesiredRule {
        crate::firewall_desired::DesiredRule {
            name: "orbit:role".into(),
            role: Some("app-prod".into()),
            comment: "orbit:role".into(),
            action: "allow".into(),
            direction: "in".into(),
            source: "10.231.0.1".into(),
            source_port: "any".into(),
            destination: destination.into(),
            port: "8447".into(),
            protocol: protocol.into(),
            interface: interface.map(str::to_owned),
            out_interface: None,
            family: None,
        }
    }

    #[test]
    fn a_role_rule_with_the_same_tuple_retains_the_line() {
        let tcp = row(4, "tcp", "10.231.0.1");
        let neither = RetainedProtocols {
            tcp: false,
            udp: false,
        };
        assert_eq!(
            retains(
                &tcp,
                &[desired("tcp", None, "any"), desired("udp", None, "any")]
            ),
            RetainedProtocols {
                tcp: true,
                udp: false
            }
        );
        for other in [
            desired("udp", None, "any"),
            desired("any", None, "any"),
            desired("tcp", Some("orbit"), "any"),
            desired("tcp", None, "10.0.0.1"),
        ] {
            assert_eq!(retains(&tcp, &[other]), neither);
        }
        assert_eq!(
            retains(&row(4, "tcp", "any"), &[desired("tcp", None, "any")]),
            neither
        );
    }

    #[test]
    fn any_records_rollback_compatible_intent_and_orders() {
        use orbit_executor_firewall::plan;

        let cases: Map<String, Value> = serde_json::from_str(include_str!(
            "../tests/fixtures/firewall-remove-rollback.json"
        ))
        .unwrap();
        let rows = plan::inventory(
            "Status: active\n[ 1] 443/tcp ALLOW IN Anywhere\n[ 2] 443/udp ALLOW IN Anywhere\n\
             [ 3] 443/tcp (v6) ALLOW IN Anywhere (v6)\n[ 4] 443/udp (v6) ALLOW IN Anywhere (v6)",
        )
        .unwrap();
        let rule = RuleRow {
            port: "443".into(),
            label: None,
            ..row(4, "any", "any")
        };
        for (name, case) in cases {
            let desired = case["owned"]
                .as_array()
                .unwrap()
                .iter()
                .map(|protocol| crate::firewall_desired::DesiredRule {
                    port: rule.port.clone(),
                    source: rule.source.clone(),
                    ..desired(protocol.as_str().unwrap(), None, "any")
                })
                .collect::<Vec<_>>();
            let input = intent(&rule, 2, 1, retains(&rule, &desired));
            assert_eq!(input["protocol"], "any", "{name}");
            let mut expected = case["intent"].clone();
            expected["rule"]["node_id"] = json!(2);
            assert_eq!(input["firewall"], expected, "{name}");

            let mut expected_order = case["intent"]["rule"].clone();
            expected_order["ensure"] = case["intent"]["ensure"].clone();
            let order = crate::engine::rule_input(&input).unwrap();
            assert_eq!(order, expected_order, "{name}");

            let node_rule = plan::validated(serde_json::from_value(order).unwrap()).unwrap();
            let deletes = plan::plan(&node_rule, rows.clone());
            let expected_deletes: Vec<_> = ["tcp", "udp"]
                .into_iter()
                .filter(|protocol| !desired.iter().any(|rule| rule.protocol == *protocol))
                .flat_map(|protocol| [(protocol, "0.0.0.0/0"), (protocol, "::/0")])
                .collect();
            let actual_deletes: Vec<_> = deletes
                .iter()
                .map(|args| {
                    assert_eq!(&args[..2], ["--force", "delete"], "{name}");
                    (args[5].as_str(), args[7].as_str())
                })
                .collect();
            assert_eq!(actual_deletes, expected_deletes, "{name}");
        }
    }

    #[test]
    fn the_intent_removes_the_rules_own_lines() {
        let input = intent(
            &row(4, "any", "10.231.0.1"),
            2,
            1,
            RetainedProtocols {
                tcp: false,
                udp: false,
            },
        );
        assert_eq!(
            input["firewall"],
            json!({"rule": {"node_id": 2, "action": "allow", "port": "8447", "protocol": "any",
            "source": "10.231.0.1", "comment": "orbit proof", "retain": false}, "ensure": "absent"})
        );
        assert_eq!(
            (input["rule_id"].clone(), input["caller_node_id"].clone()),
            (json!(4), json!(1))
        );
    }
}
