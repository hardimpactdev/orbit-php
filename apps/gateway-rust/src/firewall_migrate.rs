//! `POST /api/v1/nodes/{node}/firewall/migrate` (route `firewall:migrate`, MCP tool `firewall-migrate`): moves one Node from
//! ufw to Orbit's nftables table (docs/reference/firewall-nftables.md#migration).
//!
//! Admission, under the writer and the Node's firewall lock:
//!
//! 1. The shared prelude (crate::firewall::prelude), the Linux check and the executor's report: it must list
//!    `firewall.policy.apply`, `firewall.policy.read` and `firewall.policy.confirm` (409 `firewall.executor_unavailable`).
//! 2. A Node already on `nft` answers a succeeded Operation with `skipped: firewall.backend_nft`.
//! 3. **The complete-diff gate** ([`sort`]): every live ufw rule in the agent's `ufw` fact is sorted into the catalog, a
//!    recorded rule, the executor's floor, retired (covered by a catalog allow), adopted
//!    (an operator rule Orbit can express: it becomes a firewall rule with `origin` `ufw-adopted`), or unsupported. Any
//!    unsupported rule refuses the migration with 409 `firewall.migration_unsupported_rule` and records nothing; ufw stays.
//! 4. The adopted rules are recorded `active`; the shadow and the enforcing policy are computed (two generations).
//!
//! The run's steps, each after the one before:
//!
//! | Step | Action | What it does |
//! | --- | --- | --- |
//! | `docker-forward` | `json.ensure` | Only with Docker: `ip-forward-no-drop` in `/etc/docker/daemon.json`, so a Docker restart never drops forwarded traffic again |
//! | `boot-unit`, `boot-enable` | `file.ensure`, `systemd.unit.ensure` | `orbit-firewall.service`: loads the applied table at boot, after `nftables.service` and before the network |
//! | `shadow` | `firewall.policy.apply` | The policy in shadow mode: it records what it would drop and drops nothing |
//! | `soak` | `firewall.policy.read` | After `soak_seconds`: the would-drop record |
//! | `enforce` | `firewall.policy.apply` | Only when the soak saw no would-drop: the enforcing policy, pending for 60 s |
//! | `confirm` | `firewall.policy.confirm` | Only after the Gateway opened a new TCP connection to SSH over `WireGuard`; else the executor restores the shadow policy |
//! | `ufw-off` | `systemd.unit.ensure` | `ufw.service` stopped (ufw flushes its chains) and disabled |
//! | `flag` | `file.ensure` | `/etc/orbit/firewall-backend` reads `nft`: ufw and its writers are refused from here on |
//!
//! ufw is off before the flag is written. On success the Node's backend is `nft`.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use laravel::axum::extract::{ConnectInfo, Path, Request};
use laravel::axum::http::StatusCode;
use laravel::axum::response::Response;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error, gateway_db};
use crate::engine::{self, StepRow, WRITER};
use crate::firewall::{self, Admission, Created, Kind};
use crate::firewall_desired::{self, DesiredError, DesiredRule};
use crate::firewall_policy::{self, Computed, Mode};
use crate::route_engine::Outputs;

#[derive(laravel::db::FromRow)]
struct Text {
    value: Option<String>,
}

pub(crate) const KIND: &str = "firewall.migrate";
/// The boot unit's name and path.
const UNIT: &str = "orbit-firewall.service";
const UNIT_PATH: &str = "/etc/systemd/system/orbit-firewall.service";
/// The Node's backend flag (docs/reference/executor.md#the-nftables-policy).
const FLAG_PATH: &str = "/etc/orbit/firewall-backend";
/// The `WireGuard` port the boot unit names for a Node that never applied a policy; the kernel's joins it.
const BOOT_PORT: u16 = 51820;
/// The default soak: a day of real traffic.
const SOAK_DEFAULT: u64 = 86_400;
/// The migration list: the `WireGuard` networks whose Nodes `firewall:migrate` may move. Phase 1 holds only the nested
/// proof fleet's network; a Node anywhere else is refused with 409 `firewall.migration_not_allowed` and nothing is recorded,
/// so no real Node migrates by accident (docs/reference/firewall-nftables.md#migration).
const MIGRATION_NETWORKS: [(std::net::Ipv4Addr, u8); 1] =
    [(std::net::Ipv4Addr::new(10, 45, 0, 0), 24)];

/// Whether a Node's `WireGuard` address is on the migration list.
fn on_migration_list(wireguard_ip: Option<&str>) -> bool {
    let Some(ip) = wireguard_ip.and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok()) else {
        return false;
    };
    MIGRATION_NETWORKS.iter().any(|(network, prefix)| {
        let mask = u32::MAX.checked_shl(32 - u32::from(*prefix)).unwrap_or(0);
        u32::from(ip) & mask == u32::from(*network) & mask
    })
}

/// The actions a Node's executor must report.
const NEEDED: [&str; 3] = [
    "firewall.policy.apply",
    "firewall.policy.read",
    "firewall.policy.confirm",
];

pub async fn migrate(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    request: Request,
) -> Response {
    firewall::http(Kind::Migrate, peer, node, request).await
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
        Kind::Migrate,
        request_id,
    )
    .await
}

/// The request body: an optional `soak_seconds`, 1 to 86400.
fn validated(input: &Value) -> Result<u64, Value> {
    let Some(fields) = input.as_object() else {
        return Err(json!({"body": ["The body must be an object."]}));
    };
    if let Some(unknown) = fields.keys().find(|k| *k != "soak_seconds") {
        return Err(json!({unknown.clone(): ["This field is not accepted."]}));
    }
    match fields.get("soak_seconds") {
        None => Ok(SOAK_DEFAULT),
        Some(value) => value
            .as_u64()
            .filter(|s| (1..=SOAK_DEFAULT).contains(s))
            .ok_or_else(|| json!({"soak_seconds": ["The soak seconds must be an integer from 1 to 86400."]})),
    }
}

fn unavailable(reason: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "firewall.executor_unavailable",
        "The Node's executor cannot apply firewall rules.",
        json!({"reason": reason}),
    )
}

async fn admit(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let prelude =
        match firewall::prelude(peer, node, content, key, Kind::Migrate, request_id).await? {
            Ok(prelude) => prelude,
            Err(answer) => return Ok((answer, None)),
        };
    let soak = match validated(&prelude.input) {
        Ok(soak) => soak,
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
    let pre_wireguard_ip = gateway_db()?
        .query("select wireguard_ip as value from nodes where id = ? limit 1")
        .bind(target.id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value);
    if !on_migration_list(pre_wireguard_ip.as_deref()) {
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_not_allowed",
                "The Node is not on the firewall migration list.",
                json!({}),
            ),
            None,
        ));
    }
    let report = engine::node_report(target.id).await.unwrap_or(Value::Null);
    let Some(actions) = report["actions"].as_array() else {
        return Ok((unavailable("no_report"), None));
    };
    if !NEEDED
        .iter()
        .all(|needed| actions.iter().any(|a| a.as_str() == Some(needed)))
    {
        return Ok((unavailable("unsupported"), None));
    }
    let _writer = WRITER.lock().await;
    let mut tx = firewall::admission_transaction().await?;
    let wireguard_ip = tx
        .query("select wireguard_ip as value from nodes where id = ? limit 1")
        .bind(target.id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value);
    if !on_migration_list(wireguard_ip.as_deref()) {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_not_allowed",
                "The Node is not on the firewall migration list.",
                json!({}),
            ),
            None,
        ));
    }
    let already = firewall_policy::backend(&mut tx, target.id).await? == "nft";
    let input =
        json!({"node_id": target.id, "caller_node_id": prelude.consumer, "soak_seconds": soak});
    let id = match firewall::create_operation(
        &mut tx,
        Kind::Migrate,
        target.id,
        &firewall::lock_key(target.id),
        &input,
        prelude.keyed.as_ref(),
        request_id,
    )
    .await?
    {
        Created::New(id) => id,
        Created::Busy => {
            tx.rollback().await?;
            return Ok((firewall::busy(), None));
        }
        Created::Replayed(answer) => {
            tx.rollback().await?;
            return Ok((answer, None));
        }
    };
    if already {
        firewall::skip(
            &mut tx,
            id,
            json!({"backend": "nft", "skipped": "firewall.backend_nft"}),
        )
        .await?;
        let body = firewall::operation_data(&mut tx, id, false).await?;
        tx.commit().await?;
        return Ok((
            (
                StatusCode::ACCEPTED,
                json!({"data": body, "meta": {"request_id": request_id}}),
                None,
            ),
            None,
        ));
    }
    // The complete-diff gate.
    let fact = tx
        .query("select data as value from node_facts where node_id = ? and kind = 'ufw' limit 1")
        .bind(target.id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let Some(fact) = fact else {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_fact_missing",
                "The Node's agent has not reported its ufw rules.",
                json!({}),
            ),
            None,
        ));
    };
    let catalog = match firewall_desired::desired_rules(&mut tx, target.id).await {
        Ok(catalog) => catalog,
        Err(DesiredError::Db(e)) => return Err(e),
        Err(other) => {
            tx.rollback().await?;
            return Ok((other.answer(), None));
        }
    };
    let rows = tx
        .query("select id, action, port, protocol, source, status from firewall_rules where node_id = ? order by id")
        .bind(target.id)
        .select_as::<ExistingRow>()
        .await?;
    let hub: u16 = firewall::vpn_port(&mut tx)
        .await?
        .parse()
        .unwrap_or(BOOT_PORT);
    let sorted = sort(&fact, &catalog, &rows, &[BOOT_PORT, hub]);
    let unsupported: Vec<&Sorted> = sorted
        .iter()
        .filter(|s| s.class == Class::Unsupported)
        .collect();
    if !unsupported.is_empty() {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_unsupported_rule",
                "The Node has ufw rules Orbit's nftables table cannot express; ufw stays its firewall.",
                json!({"rules": unsupported.iter().map(|s| s.report()).collect::<Vec<_>>()}),
            ),
            None,
        ));
    }
    let at = firewall::now();
    let mut adopted = Vec::new();
    for rule in sorted.iter().filter(|s| s.class == Class::Adopt) {
        let row = rule
            .row
            .as_ref()
            .ok_or_else(|| laravel::abort_with(500, "firewall.adoption_missing"))?;
        let id = tx
            .query("insert into firewall_rules (node_id, action, source, protocol, port, status, label, origin, created_at, updated_at)
                    values (?, ?, ?, ?, ?, 'active', ?, 'ufw-adopted', ?, ?) returning id")
            .bind(target.id).bind(row.action.clone()).bind(row.source.clone()).bind(row.protocol.clone()).bind(row.port.clone())
            .bind(row.label.clone()).bind(at.clone()).bind(at.clone())
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::abort_with(500, "firewall rule insert returned no id"))?;
        adopted.push(id);
    }
    let shadow = firewall_policy::compute(&mut tx, target.id, Mode::Shadow, None).await?;
    let Computed::Policy(shadow) = shadow else {
        tx.rollback().await?;
        return Ok((
            firewall_policy::refusal(shadow).unwrap_or_else(firewall::busy),
            None,
        ));
    };
    let enforce = firewall_policy::compute(
        &mut tx,
        target.id,
        Mode::Enforce,
        Some(firewall_policy::CONFIRM_SECONDS),
    )
    .await?;
    let Computed::Policy(enforce) = enforce else {
        tx.rollback().await?;
        return Ok((
            firewall_policy::refusal(enforce).unwrap_or_else(firewall::busy),
            None,
        ));
    };
    let docker = has_docker(&mut tx, target.id).await?;
    let wireguard = target_wireguard(&mut tx, target.id).await?;
    let (steps, inputs) = plan(docker, &shadow, &enforce, wireguard.as_deref());
    let names: Vec<(&str, &str)> = steps.iter().map(|(n, a)| (*n, *a)).collect();
    engine::record_start_with(&mut tx, id, target.id, &names, Some(inputs)).await?;
    engine::merge_state(&mut tx, id, json!({
        "firewall_delays": {"soak": soak.saturating_mul(1000)},
        "firewall_migration": {"adopted": adopted, "sorted": sorted.iter().map(Sorted::report).collect::<Vec<_>>(),
            "generations": {"shadow": shadow["generation"], "enforce": enforce["generation"]}},
    })).await?;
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

/// Whether the Node runs Docker: its `units` fact names `docker.service`.
async fn has_docker(tx: &mut laravel::db::AnyTransaction<'_>, node: i64) -> laravel::Result<bool> {
    let units = tx
        .query("select data as value from node_facts where node_id = ? and kind = 'units' limit 1")
        .bind(node)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .unwrap_or_default();
    Ok(units.contains("\"docker.service\""))
}

async fn target_wireguard(
    tx: &mut laravel::db::AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Option<String>> {
    Ok(tx
        .query("select wireguard_ip as value from nodes where id = ?")
        .bind(node)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .filter(|ip| ip.parse::<IpAddr>().is_ok()))
}

/// The boot unit (docs/reference/executor.md#the-nftables-policy).
fn unit() -> String {
    format!(
        "# Managed by Orbit: firewall\n[Unit]\nDescription=Orbit's nftables firewall, loaded before the network\n\
         DefaultDependencies=no\nAfter=nftables.service systemd-modules-load.service local-fs.target\n\
         Before=network-pre.target shutdown.target\nWants=network-pre.target\nConflicts=shutdown.target\n\n\
         [Service]\nType=oneshot\nRemainAfterExit=yes\n\
         ExecStart=/usr/local/libexec/orbit-executor firewall-restore {} {} {BOOT_PORT}\n\n\
         [Install]\nWantedBy=sysinit.target\n",
        firewall_policy::TABLE,
        firewall_policy::WIREGUARD_INTERFACE,
    )
}

/// The steps and their order inputs. `confirm` carries the address the Gateway connects to before it signs.
pub(crate) fn plan(
    docker: bool,
    shadow: &Value,
    enforce: &Value,
    wireguard: Option<&str>,
) -> (Vec<(&'static str, &'static str)>, Value) {
    let root = |mode: &str| json!({"user": "root", "group": "root", "mode": mode});
    let mut steps = Vec::new();
    let mut inputs = serde_json::Map::new();
    if docker {
        steps.push(("docker-forward", "json.ensure"));
        inputs.insert(
            "docker-forward".into(),
            json!({"path": "/etc/docker/daemon.json", "owner": root("0644"),
            "keys": [{"pointer": "/ip-forward-no-drop", "state": "present", "value": true}]}),
        );
    }
    steps.push(("boot-unit", "file.ensure"));
    inputs.insert("boot-unit".into(), json!({"state": "file", "path": UNIT_PATH, "content": {"blob": {"content": unit()}}, "owner": root("0644")}));
    steps.push(("boot-enable", "systemd.unit.ensure"));
    inputs.insert(
        "boot-enable".into(),
        json!({"unit": UNIT, "enabled": true, "state": "running", "budget_ms": 30_000}),
    );
    steps.push(("shadow", "firewall.policy.apply"));
    inputs.insert("shadow".into(), shadow.clone());
    steps.push(("soak", "firewall.policy.read"));
    inputs.insert("soak".into(), json!({}));
    steps.push(("enforce", "firewall.policy.apply"));
    inputs.insert("enforce".into(), enforce.clone());
    steps.push(("confirm", "firewall.policy.confirm"));
    inputs.insert(
        "confirm".into(),
        json!({"generation": enforce["generation"], "_ssh": wireguard}),
    );
    steps.push(("ufw-off", "systemd.unit.ensure"));
    inputs.insert(
        "ufw-off".into(),
        json!({"unit": "ufw.service", "enabled": false, "state": "stopped", "budget_ms": 60_000}),
    );
    steps.push(("flag", "file.ensure"));
    inputs.insert("flag".into(), json!({"state": "file", "path": FLAG_PATH, "content": {"blob": {"content": "nft\n"}}, "owner": root("0644")}));
    (steps, Value::Object(inputs))
}

/// The order a step signs, from its recorded input. `Err(code)` fails the step with that code before any order.
///
/// - `enforce` goes only when the soak read recorded no would-drop at all.
/// - `confirm` goes only after a new TCP connection to the Node's SSH over `WireGuard` succeeded: without the confirm the
///   executor restores the shadow policy by itself.
/// - A file step's inline content is published to the Node's content store first.
/// - A policy goes as a blob of its JSON: a Node's whole policy outgrows an order's 4096 bytes. Its digest is its content's,
///   so a resend names the same blob.
pub(crate) async fn order_input(
    _id: i64,
    step: &StepRow,
    recorded: &Value,
    outputs: &Outputs,
) -> laravel::Result<Result<Value, &'static str>> {
    let mut order = recorded.clone();
    match step.name.as_str() {
        "enforce" => {
            let soak = outputs
                .get("soak")
                .and_then(|o| o.output.as_deref())
                .and_then(|o| serde_json::from_str::<Value>(o).ok());
            let quiet = soak.as_ref().is_some_and(|read| {
                read["would_drop"]["packets"] == 0
                    && read["would_drop"]["flow_count"] == 0
                    && read["live"]["mode"] == "shadow"
            });
            if !quiet {
                return Ok(Err("firewall.migration_would_drop"));
            }
        }
        "confirm" => {
            let address = order.as_object_mut().and_then(|o| o.remove("_ssh"));
            let Some(ip) = address
                .as_ref()
                .and_then(Value::as_str)
                .and_then(|ip| ip.parse::<IpAddr>().ok())
            else {
                return Ok(Err("firewall.migration_ssh_unreachable"));
            };
            let reached = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::TcpStream::connect((ip, 22)),
            )
            .await;
            if !matches!(reached, Ok(Ok(_))) {
                return Ok(Err("firewall.migration_ssh_unreachable"));
            }
        }
        _ => {}
    }
    if step.action == engine::POLICY_ACTION {
        order = json!({"blob": {"content": order.to_string()}});
    }
    if step.action == "file.ensure" || step.action == engine::POLICY_ACTION {
        engine::put_content(step.node_id, &mut order).await?;
    }
    Ok(Ok(order))
}

/// The success projection: the Node's backend is `nft`.
pub(crate) async fn succeeded(
    tx: &mut laravel::db::AnyTransaction<'_>,
    node: i64,
    state: &Value,
) -> laravel::Result<Value> {
    tx.query("update nodes set firewall_backend = 'nft' where id = ?")
        .bind(node)
        .statement()
        .await?;
    Ok(
        json!({"backend": "nft", "generation": state["firewall_migration"]["generations"]["enforce"],
        "adopted": state["firewall_migration"]["adopted"], "sorted": state["firewall_migration"]["sorted"]}),
    )
}

// ---------------------------------------------------------------------------------------------------------------------
// The complete-diff gate

/// Where a live ufw rule goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Catalog,
    Row,
    Floor,
    Retire,
    Adopt,
    Unsupported,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Row => "row",
            Self::Floor => "floor",
            Self::Retire => "retire",
            Self::Adopt => "adopt",
            Self::Unsupported => "unsupported",
        }
    }
}

/// An operator rule to adopt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Adopted {
    pub action: String,
    pub port: String,
    pub protocol: String,
    pub source: String,
    pub label: Option<String>,
}

/// One live rule and where it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sorted {
    pub class: Class,
    pub rule: Value,
    pub note: String,
    pub row: Option<Adopted>,
}

impl Sorted {
    fn report(&self) -> Value {
        json!({"class": self.class.name(), "comment": self.rule["comment"], "rule": self.rule, "note": self.note})
    }
}

/// One recorded `firewall_rules` row, including its status so `sort` distinguishes rows the nftables policy will render
/// (`provisioning` and `active`) from unrendered `failed`/`removing` rows.
#[derive(Debug, Clone, PartialEq, Eq, laravel::db::FromRow)]
pub(crate) struct ExistingRow {
    pub id: i64,
    pub action: String,
    pub port: String,
    pub protocol: String,
    pub source: Option<String>,
    pub status: String,
}

impl ExistingRow {
    fn is_rendered(&self) -> bool {
        matches!(self.status.as_str(), "provisioning" | "active")
    }

    fn operator_row(&self) -> firewall_policy::OperatorRow {
        firewall_policy::OperatorRow {
            id: self.id,
            action: self.action.clone(),
            port: self.port.clone(),
            protocol: self.protocol.clone(),
            source: self.source.clone(),
        }
    }
}

fn any_address(value: &str) -> bool {
    matches!(value, "any" | "0.0.0.0/0" | "::/0" | "")
}

fn source_of(value: &str) -> String {
    if any_address(value) {
        "any".to_owned()
    } else if value.contains(':') {
        value.trim_end_matches("/128").to_owned()
    } else {
        value.trim_end_matches("/32").to_owned()
    }
}

fn text<'a>(rule: &'a Value, key: &str) -> &'a str {
    rule[key].as_str().unwrap_or("")
}

/// Whether a catalog allow already admits everything this live allow admits.
fn covered(rule: &Value, by: &DesiredRule) -> bool {
    let port = text(rule, "port");
    by.action == "allow"
        && text(rule, "action") == "allow"
        && by.direction == text(rule, "direction")
        && by.interface.as_deref() == rule["in_interface"].as_str()
        && by.out_interface.as_deref() == rule["out_interface"].as_str()
        && (by.source == "any" || by.source == source_of(text(rule, "source")))
        && (any_address(&by.destination) || by.destination == source_of(text(rule, "destination")))
        && (by.port == "any" || by.port == port)
        && (by.protocol == "any" || by.protocol == text(rule, "protocol"))
}

/// Sorts every live ufw rule of the agent's `ufw` fact. Both families of one tuple are one rule.
///
/// After classifying every rule, verifies that the resulting nftables policy (floor, ordered operator rows, and ordered
/// catalog rules) preserves the exact effective decision of every live rule across overlapping allows and denies. Any rule
/// whose decision would change — or that collides with another rule's database tuple or widens an active IP family — is
/// marked [`Class::Unsupported`], refusing the migration with nothing changed.
pub(crate) fn sort(
    fact: &Value,
    catalog: &[DesiredRule],
    rows: &[ExistingRow],
    ports: &[u16],
) -> Vec<Sorted> {
    let mut seen: Vec<Value> = Vec::new();
    let mut out: Vec<Sorted> = Vec::new();
    let mut families: Vec<(bool, bool)> = Vec::new();
    let mut raw_entries: Vec<(usize, &Value)> = Vec::new();
    let mut has_v4 = false;
    let mut has_v6 = false;

    for rule in fact["rules"].as_array().into_iter().flatten() {
        let fam = text(rule, "family");
        if fam == "v4" {
            has_v4 = true;
        } else if fam == "v6" {
            has_v6 = true;
        }
        let mut key = rule.clone();
        if let Some(object) = key.as_object_mut() {
            object.remove("family");
            for field in ["source", "destination"] {
                if let Some(value) = object.get(field).and_then(Value::as_str).map(source_of) {
                    object.insert(field.into(), json!(value));
                }
            }
        }
        let idx = if let Some(idx) = seen.iter().position(|k| k == &key) {
            idx
        } else {
            let idx = out.len();
            seen.push(key);
            out.push(sort_one(rule, catalog, rows, ports));
            families.push((false, false));
            idx
        };
        if fam == "v4" {
            families[idx].0 = true;
        } else if fam == "v6" {
            families[idx].1 = true;
        }
        raw_entries.push((idx, rule));
    }

    // Check database tuple uniqueness and single-family `any`-source widening among adopted rules.
    let mut taken_tuples: Vec<(String, String, String)> = rows
        .iter()
        .map(|r| {
            (
                r.port.clone(),
                r.protocol.clone(),
                r.source.as_deref().unwrap_or("any").to_owned(),
            )
        })
        .collect();
    for (idx, item) in out.iter_mut().enumerate() {
        if item.class != Class::Adopt {
            continue;
        }
        let Some(adopted) = item.row.as_ref() else {
            continue;
        };
        let tuple = (
            adopted.port.clone(),
            adopted.protocol.clone(),
            adopted.source.clone(),
        );
        if taken_tuples.contains(&tuple) {
            item.class = Class::Unsupported;
            item.note = "conflicts with another firewall rule on the same tuple".to_owned();
            item.row = None;
            continue;
        }
        if has_v4 && has_v6 && adopted.source == "any" && families[idx] != (true, true) {
            item.class = Class::Unsupported;
            item.note =
                "applies to only one IP family; Orbit's any-source rules apply to both".to_owned();
            item.row = None;
            continue;
        }
        taken_tuples.push(tuple);
    }

    verify_order_equivalence(&raw_entries, &mut out, catalog, rows, ports);
    out
}

fn sort_one(rule: &Value, catalog: &[DesiredRule], rows: &[ExistingRow], ports: &[u16]) -> Sorted {
    let sorted = |class, note: &str, row| Sorted {
        class,
        rule: rule.clone(),
        note: note.to_owned(),
        row,
    };
    if rule["unreadable"] == true {
        return sorted(
            Class::Unsupported,
            "the agent could not read this rule",
            None,
        );
    }
    let comment = text(rule, "comment");
    let action = text(rule, "action");
    let direction = text(rule, "direction");
    let port = text(rule, "port");
    let protocol = text(rule, "protocol");
    let source = source_of(text(rule, "source"));
    let plain = direction == "in"
        && rule["in_interface"].is_null()
        && rule["out_interface"].is_null()
        && any_address(text(rule, "destination"))
        && matches!(text(rule, "source_port"), "any" | "")
        && rule["app"] != true
        && matches!(protocol, "tcp" | "udp" | "any");
    if catalog
        .iter()
        .any(|c| c.comment == comment && c.action == action && c.direction == direction)
    {
        return sorted(Class::Catalog, "rendered from the role catalog", None);
    }
    if plain && matches!(action, "allow" | "deny") {
        let row_port = if port == "any" {
            "1:65535".to_owned()
        } else {
            port.to_owned()
        };
        if let Some(matched) = rows.iter().find(|r| {
            r.action == action
                && r.port == row_port
                && r.protocol == protocol
                && r.source.as_deref().unwrap_or("any") == source
        }) {
            if matched.is_rendered() {
                return sorted(Class::Row, "a recorded firewall rule", None);
            }
            return sorted(Class::Unsupported, "its record's last change failed", None);
        }
    }
    let floor_port = port.parse::<u16>().ok();
    if action == "allow"
        && direction == "in"
        && protocol == "udp"
        && source == "any"
        && floor_port.is_some_and(|p| ports.contains(&p))
    {
        return sorted(
            Class::Floor,
            "the executor's floor opens the WireGuard port",
            None,
        );
    }
    if action == "allow"
        && direction == "in"
        && protocol == "tcp"
        && port == "22"
        && rule["in_interface"].as_str() == Some(firewall_policy::WIREGUARD_INTERFACE)
    {
        return sorted(
            Class::Floor,
            "the executor's floor allows SSH over WireGuard",
            None,
        );
    }
    if let Some(by) = catalog.iter().find(|c| covered(rule, c)) {
        return sorted(Class::Retire, &format!("covered by {}", by.comment), None);
    }
    if comment.starts_with("orbit:") || comment == "orbit" || comment.starts_with("orbit ") {
        return sorted(
            Class::Unsupported,
            "an Orbit rule the catalog does not render",
            None,
        );
    }
    if plain
        && matches!(action, "allow" | "deny")
        && (port == "any"
            || port
                .split(':')
                .all(|p| p.parse::<u16>().is_ok_and(|n| n > 0)))
    {
        let row = Adopted {
            action: action.to_owned(),
            port: if port == "any" {
                "1:65535".to_owned()
            } else {
                port.to_owned()
            },
            protocol: protocol.to_owned(),
            source,
            label: (!comment.is_empty()).then(|| comment.to_owned()),
        };
        return sorted(Class::Adopt, "adopted as a firewall rule", Some(row));
    }
    // A deny Orbit cannot express is never retired: a catalog, recorded or adopted allow comes before the drop policy and
    // could admit the very traffic it dropped (`deny in on eth0 to any port 5432` beside `allow 5432/tcp`).
    sorted(
        Class::Unsupported,
        "a shape Orbit's firewall rules cannot express",
        None,
    )
}

// ---------------------------------------------------------------------------------------------------------------------
// Exact order and overlap preservation check

/// Cap on box splits during equivalence verification; exceeding it fails safe (refuses migration).
const MAX_BOXES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleAction {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proto {
    Tcp,
    Udp,
    Any,
}

impl Proto {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "tcp" => Some(Self::Tcp),
            "udp" => Some(Self::Udp),
            "any" | "" => Some(Self::Any),
            _ => None,
        }
    }

    fn intersects(self, other: Self) -> bool {
        self == Self::Any || other == Self::Any || self == other
    }

    fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Any, x) | (x, Self::Any) => x,
            (x, _) => x,
        }
    }

    fn subtract(self, other: Self) -> Vec<Self> {
        match (self, other) {
            (Self::Any, Self::Tcp) => vec![Self::Udp],
            (Self::Any, Self::Udp) => vec![Self::Tcp],
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IfaceFilter {
    Only(String),
    Not(Vec<String>),
}

impl IfaceFilter {
    fn any() -> Self {
        Self::Not(Vec::new())
    }

    fn from_opt(value: Option<&str>) -> Self {
        match value {
            Some(name) if !name.is_empty() => Self::Only(name.to_owned()),
            _ => Self::any(),
        }
    }

    fn intersects(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Only(a), Self::Only(b)) => a == b,
            (Self::Only(x), Self::Not(excluded)) | (Self::Not(excluded), Self::Only(x)) => {
                !excluded.iter().any(|e| e == x)
            }
            (Self::Not(_), Self::Not(_)) => true,
        }
    }

    fn intersect(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Only(x), _) | (_, Self::Only(x)) => Self::Only(x.clone()),
            (Self::Not(a), Self::Not(b)) => {
                let mut merged = a.clone();
                for item in b {
                    if !merged.contains(item) {
                        merged.push(item.clone());
                    }
                }
                Self::Not(merged)
            }
        }
    }

    fn subtract(&self, other: &Self) -> Vec<Self> {
        match (self, other) {
            (_, Self::Not(excluded)) if excluded.is_empty() => Vec::new(),
            (Self::Only(_), _) => Vec::new(),
            (Self::Not(excluded), Self::Only(name)) => {
                let mut next = excluded.clone();
                if !next.contains(name) {
                    next.push(name.clone());
                }
                vec![Self::Not(next)]
            }
            (Self::Not(a), Self::Not(b)) => b
                .iter()
                .filter(|item| !a.contains(item))
                .cloned()
                .map(Self::Only)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cidr {
    V4(u32, u8),
    V6(u128, u8),
}

fn v4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn v6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

impl Cidr {
    fn any(family: Family) -> Self {
        match family {
            Family::V4 => Self::V4(0, 0),
            Family::V6 => Self::V6(0, 0),
        }
    }

    fn parse(value: &str, family: Family) -> Option<Self> {
        if any_address(value) {
            return Some(Self::any(family));
        }
        let (addr, bits) = value
            .split_once('/')
            .map_or((value, None), |(a, b)| (a, Some(b)));
        let ip: IpAddr = addr.parse().ok()?;
        match (ip, family) {
            (IpAddr::V4(v4), Family::V4) => {
                let prefix = match bits {
                    None => 32,
                    Some(b) => b.parse::<u8>().ok().filter(|p| *p <= 32)?,
                };
                Some(Self::V4(u32::from(v4) & v4_mask(prefix), prefix))
            }
            (IpAddr::V6(v6), Family::V6) => {
                let prefix = match bits {
                    None => 128,
                    Some(b) => b.parse::<u8>().ok().filter(|p| *p <= 128)?,
                };
                Some(Self::V6(u128::from(v6) & v6_mask(prefix), prefix))
            }
            _ => None,
        }
    }

    fn intersects(self, other: Self) -> bool {
        match (self, other) {
            (Self::V4(a, al), Self::V4(b, bl)) => {
                let m = v4_mask(al.min(bl));
                (a & m) == (b & m)
            }
            (Self::V6(a, al), Self::V6(b, bl)) => {
                let m = v6_mask(al.min(bl));
                (a & m) == (b & m)
            }
            _ => false,
        }
    }

    fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::V4(_, al), Self::V4(_, bl)) => {
                if al >= bl {
                    self
                } else {
                    other
                }
            }
            (Self::V6(_, al), Self::V6(_, bl)) => {
                if al >= bl {
                    self
                } else {
                    other
                }
            }
            _ => self,
        }
    }

    fn subtract(self, other: Self) -> Vec<Self> {
        match (self, other) {
            (Self::V4(_, al), Self::V4(b, bl)) => {
                if bl <= al {
                    return Vec::new();
                }
                (al..bl)
                    .map(|bit| {
                        let shift = 31 - u32::from(bit);
                        let prefix = bit + 1;
                        Self::V4((b ^ (1u32 << shift)) & v4_mask(prefix), prefix)
                    })
                    .collect()
            }
            (Self::V6(_, al), Self::V6(b, bl)) => {
                if bl <= al {
                    return Vec::new();
                }
                (al..bl)
                    .map(|bit| {
                        let shift = 127 - u32::from(bit);
                        let prefix = bit + 1;
                        Self::V6((b ^ (1u128 << shift)) & v6_mask(prefix), prefix)
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

fn parse_port_range(value: &str) -> Option<(u16, u16)> {
    if value.is_empty() || value == "any" {
        return Some((1, 65_535));
    }
    let (a, b) = match value.split_once(':') {
        None => {
            let p = value.parse::<u16>().ok().filter(|p| *p > 0)?;
            (p, p)
        }
        Some((lo, hi)) => (
            lo.parse::<u16>().ok().filter(|p| *p > 0)?,
            hi.parse::<u16>().ok().filter(|p| *p > 0)?,
        ),
    };
    (a <= b).then_some((a, b))
}

fn port_intersects(a: (u16, u16), b: (u16, u16)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

fn port_subtract(a: (u16, u16), b: (u16, u16)) -> Vec<(u16, u16)> {
    let mut out = Vec::new();
    if a.0 < b.0 {
        out.push((a.0, b.0 - 1));
    }
    if a.1 > b.1 {
        out.push((b.1 + 1, a.1));
    }
    out
}

#[derive(Debug, Clone)]
struct PacketBox {
    iif: IfaceFilter,
    oif: IfaceFilter,
    src: Cidr,
    dst: Cidr,
    proto: Proto,
    dport: (u16, u16),
    sport: (u16, u16),
}

impl PacketBox {
    fn intersects(&self, other: &Self) -> bool {
        self.proto.intersects(other.proto)
            && port_intersects(self.dport, other.dport)
            && port_intersects(self.sport, other.sport)
            && self.iif.intersects(&other.iif)
            && self.oif.intersects(&other.oif)
            && self.src.intersects(other.src)
            && self.dst.intersects(other.dst)
    }

    fn subtract(&self, other: &Self) -> Vec<Self> {
        if !self.intersects(other) {
            return vec![self.clone()];
        }
        let mut out = Vec::new();
        let mut rem = self.clone();

        for part in rem.iif.subtract(&other.iif) {
            out.push(Self {
                iif: part,
                ..rem.clone()
            });
        }
        rem.iif = rem.iif.intersect(&other.iif);

        for part in rem.oif.subtract(&other.oif) {
            out.push(Self {
                oif: part,
                ..rem.clone()
            });
        }
        rem.oif = rem.oif.intersect(&other.oif);

        for part in rem.proto.subtract(other.proto) {
            out.push(Self {
                proto: part,
                ..rem.clone()
            });
        }
        rem.proto = rem.proto.intersect(other.proto);

        for part in port_subtract(rem.dport, other.dport) {
            out.push(Self {
                dport: part,
                ..rem.clone()
            });
        }
        rem.dport = (
            rem.dport.0.max(other.dport.0),
            rem.dport.1.min(other.dport.1),
        );

        for part in port_subtract(rem.sport, other.sport) {
            out.push(Self {
                sport: part,
                ..rem.clone()
            });
        }
        rem.sport = (
            rem.sport.0.max(other.sport.0),
            rem.sport.1.min(other.sport.1),
        );

        for part in rem.src.subtract(other.src) {
            out.push(Self {
                src: part,
                ..rem.clone()
            });
        }
        rem.src = rem.src.intersect(other.src);

        for part in rem.dst.subtract(other.dst) {
            out.push(Self {
                dst: part,
                ..rem.clone()
            });
        }
        out
    }
}

#[derive(Debug, Clone)]
struct PolicyRule {
    action: RuleAction,
    region: PacketBox,
}

#[derive(Debug, Clone)]
struct UfwEntry {
    sorted_idx: usize,
    action: RuleAction,
    region: PacketBox,
}

fn live_to_entry(sorted_idx: usize, rule: &Value, family: Family) -> Option<UfwEntry> {
    let action = match text(rule, "action") {
        "allow" => RuleAction::Allow,
        "deny" => RuleAction::Deny,
        _ => return None,
    };
    let region = PacketBox {
        iif: IfaceFilter::from_opt(rule["in_interface"].as_str()),
        oif: IfaceFilter::from_opt(rule["out_interface"].as_str()),
        src: Cidr::parse(text(rule, "source"), family)?,
        dst: Cidr::parse(text(rule, "destination"), family)?,
        proto: Proto::parse(text(rule, "protocol"))?,
        dport: parse_port_range(text(rule, "port"))?,
        sport: parse_port_range(text(rule, "source_port"))?,
    };
    Some(UfwEntry {
        sorted_idx,
        action,
        region,
    })
}

fn operator_to_policy(row: &firewall_policy::OperatorRow, family: Family) -> Option<PolicyRule> {
    let action = match row.action.as_str() {
        "allow" => RuleAction::Allow,
        "deny" => RuleAction::Deny,
        _ => return None,
    };
    let src = Cidr::parse(row.source.as_deref().unwrap_or("any"), family)?;
    let region = PacketBox {
        iif: IfaceFilter::any(),
        oif: IfaceFilter::any(),
        src,
        dst: Cidr::any(family),
        proto: Proto::parse(&row.protocol)?,
        dport: parse_port_range(&row.port)?,
        sport: (1, 65_535),
    };
    Some(PolicyRule { action, region })
}

fn desired_to_policy(rule: &DesiredRule, family: Family) -> Option<PolicyRule> {
    match (rule.family.as_deref(), family) {
        (Some("v4"), Family::V6) | (Some("v6"), Family::V4) => return None,
        _ => {}
    }
    let action = match rule.action.as_str() {
        "allow" => RuleAction::Allow,
        "deny" => RuleAction::Deny,
        _ => return None,
    };
    let region = PacketBox {
        iif: IfaceFilter::from_opt(rule.interface.as_deref()),
        oif: IfaceFilter::from_opt(rule.out_interface.as_deref()),
        src: Cidr::parse(&rule.source, family)?,
        dst: Cidr::parse(&rule.destination, family)?,
        proto: Proto::parse(&rule.protocol)?,
        dport: parse_port_range(&rule.port)?,
        sport: parse_port_range(&rule.source_port)?,
    };
    Some(PolicyRule { action, region })
}

fn subtract_region(boxes: Vec<PacketBox>, mask: &PacketBox) -> Option<Vec<PacketBox>> {
    let mut next = Vec::with_capacity(boxes.len());
    for item in boxes {
        next.extend(item.subtract(mask));
        if next.len() > MAX_BOXES {
            return None;
        }
    }
    Some(next)
}

/// Whether `nft` disagrees with `expected` on any packet in `effective`.
///
/// - For `Deny`: disagrees iff any packet hits an `Allow` in `nft` before a `Deny`.
/// - For `Allow`: disagrees iff any packet hits a `Deny` in `nft` before an `Allow`, or (when `require_explicit_allow`)
///   falls through to default drop.
fn nft_disagrees(
    effective: &[PacketBox],
    nft: &[PolicyRule],
    expected: RuleAction,
    require_explicit_allow: bool,
) -> bool {
    let mut pending = effective.to_vec();
    for rule in nft {
        if pending.is_empty() {
            return false;
        }
        if rule.action != expected {
            if pending.iter().any(|p| p.intersects(&rule.region)) {
                return true;
            }
        } else {
            let Some(next) = subtract_region(pending, &rule.region) else {
                return true;
            };
            pending = next;
        }
    }
    expected == RuleAction::Allow && require_explicit_allow && !pending.is_empty()
}

fn build_nft_seq(
    direction: &str,
    family: Family,
    ports: &[u16],
    ordered_ops: &[firewall_policy::OperatorRow],
    managed: &[&DesiredRule],
) -> Vec<PolicyRule> {
    let mut nft_seq = Vec::new();
    if direction == "in" {
        for &p in ports {
            if p > 0 {
                nft_seq.push(PolicyRule {
                    action: RuleAction::Allow,
                    region: PacketBox {
                        iif: IfaceFilter::any(),
                        oif: IfaceFilter::any(),
                        src: Cidr::any(family),
                        dst: Cidr::any(family),
                        proto: Proto::Udp,
                        dport: (p, p),
                        sport: (1, 65_535),
                    },
                });
            }
        }
        nft_seq.push(PolicyRule {
            action: RuleAction::Allow,
            region: PacketBox {
                iif: IfaceFilter::Only(firewall_policy::WIREGUARD_INTERFACE.to_owned()),
                oif: IfaceFilter::any(),
                src: Cidr::any(family),
                dst: Cidr::any(family),
                proto: Proto::Tcp,
                dport: (22, 22),
                sport: (1, 65_535),
            },
        });
        for row in ordered_ops {
            if let Some(rule) = operator_to_policy(row, family) {
                nft_seq.push(rule);
            }
        }
    }
    for rule in managed {
        if let Some(policy) = desired_to_policy(rule, family) {
            nft_seq.push(policy);
        }
    }
    nft_seq
}

fn verify_order_equivalence(
    raw_entries: &[(usize, &Value)],
    out: &mut [Sorted],
    catalog: &[DesiredRule],
    rows: &[ExistingRow],
    ports: &[u16],
) {
    let mut all_rows: Vec<firewall_policy::OperatorRow> = rows
        .iter()
        .filter(|r| r.is_rendered())
        .map(ExistingRow::operator_row)
        .collect();
    let mut next_id = rows.iter().map(|r| r.id).max().unwrap_or(0) + 1;
    for item in out.iter() {
        if item.class == Class::Adopt
            && let Some(adopted) = item.row.as_ref()
        {
            all_rows.push(firewall_policy::OperatorRow {
                id: next_id,
                action: adopted.action.clone(),
                port: adopted.port.clone(),
                protocol: adopted.protocol.clone(),
                source: Some(adopted.source.clone()),
            });
            next_id += 1;
        }
    }
    let ordered_ops = firewall_policy::order(&all_rows);
    let managed_in = firewall_policy::managed_order(catalog, "in");
    let managed_fwd = firewall_policy::managed_order(catalog, "fwd");

    let mut violations: Vec<(usize, &'static str)> = Vec::new();
    for (family_name, family) in [("v4", Family::V4), ("v6", Family::V6)] {
        for (direction, managed) in [("in", &managed_in), ("fwd", &managed_fwd)] {
            let ufw_seq: Vec<UfwEntry> = raw_entries
                .iter()
                .filter(|&&(idx, rule)| {
                    out[idx].class != Class::Unsupported
                        && text(rule, "family") == family_name
                        && text(rule, "direction") == direction
                })
                .filter_map(|&(idx, rule)| live_to_entry(idx, rule, family))
                .collect();
            if ufw_seq.is_empty() {
                continue;
            }
            let nft_seq = build_nft_seq(direction, family, ports, &ordered_ops, managed);
            for (pos, entry) in ufw_seq.iter().enumerate() {
                let mut effective = Some(vec![entry.region.clone()]);
                for earlier in &ufw_seq[..pos] {
                    effective = effective.and_then(|boxes| subtract_region(boxes, &earlier.region));
                    if effective.as_ref().is_none_or(Vec::is_empty) {
                        break;
                    }
                }
                let Some(effective) = effective else {
                    violations.push((
                        entry.sorted_idx,
                        "rule overlaps are too complex to verify order equivalence",
                    ));
                    continue;
                };
                if effective.is_empty() {
                    continue;
                }
                let require_explicit_allow =
                    !matches!(out[entry.sorted_idx].class, Class::Catalog | Class::Retire);
                if nft_disagrees(&effective, &nft_seq, entry.action, require_explicit_allow) {
                    let note = match entry.action {
                        RuleAction::Deny => {
                            "rule order changes the effective decision with an overlapping allow"
                        }
                        RuleAction::Allow => {
                            "rule order changes the effective decision with an overlapping deny"
                        }
                    };
                    violations.push((entry.sorted_idx, note));
                }
            }
        }
    }

    for (idx, note) in violations {
        if out[idx].class != Class::Unsupported {
            out[idx].class = Class::Unsupported;
            out[idx].note = note.to_owned();
            out[idx].row = None;
        }
    }
}

crate::firewall_notices::activity_command!("firewall:migrate");

#[cfg(test)]
#[path = "firewall_migrate_tests.rs"]
mod tests;
