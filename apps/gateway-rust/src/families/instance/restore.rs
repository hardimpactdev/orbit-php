//! Executor graph for a Gateway-admitted interrupted instance removal.

use std::collections::BTreeSet;

use orbit_executor_core::action::Action;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    families::core_ops::route_caddy,
    route_engine::{self, Outputs, Step, observation, text},
};

pub(crate) const KIND: &str = "instance.restore";
const PROBE: &str = "probe-0";
const CHECK: &str = "check-databases";
const MARK_AWAKE: &str = "mark-awake";
const LABELS: [&str; 3] = ["orbit.managed", "orbit.container.kind", "orbit.process.id"];

#[derive(Deserialize)]
struct Server {
    server_id: i64,
    node_id: i64,
    process_id: i64,
    container: String,
    image: String,
    databases: Vec<String>,
}

fn invalid() -> laravel::Error {
    route_engine::invalid("instance.restore_plan_invalid")
}

fn servers(input: &Value) -> laravel::Result<Vec<Server>> {
    let servers: Vec<Server> =
        serde_json::from_value(input["rust_restore"]["servers"].clone()).map_err(|_| invalid())?;
    let mut ids = BTreeSet::new();
    for server in &servers {
        let distinct = server.databases.iter().collect::<BTreeSet<_>>();
        let name_prefix = format!("orbit-process-{}-", server.process_id);
        if server.node_id <= 0
            || server.process_id <= 0
            || server.server_id <= 0
            || !ids.insert(server.server_id)
            || server.image.is_empty()
            || !server
                .container
                .strip_prefix(&name_prefix)
                .is_some_and(|suffix| {
                    !suffix.is_empty()
                        && suffix
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                })
            || distinct.len() != server.databases.len()
            || !matches!(distinct.len(), 1..=128)
            || distinct.iter().any(|name| {
                name.is_empty()
                    || name.len() > 64
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err(invalid());
        }
    }
    Ok(servers)
}

pub(crate) fn build(input: &Value) -> laravel::Result<Vec<Step>> {
    let mut site = input["route_create"].clone();
    let domain = text(&site, "domain")?;
    let probe = &site["probes"][0];
    if input["route_id"].as_i64().is_none_or(|id| id <= 0)
        || input["route_id"] != site["route_id"]
        || !site["probes"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1)
        || probe["node_id"] != site["site_nodes"][0]
        || probe["domain"] != domain
        || site["leaves"][0]["domain"] != domain
        || !route_engine::valid_domain(domain)
        || text(probe, "address")?.parse::<std::net::IpAddr>().is_err()
        || site["url_lines"]
            .as_array()
            .is_none_or(|rows| !rows.is_empty())
    {
        return Err(invalid());
    }
    let awake = awake_marker(input)?;
    // The shared staged publisher stops at reload. Restore writes its awake marker
    // and probes the site before clearing a journal.
    site["probes"] = json!([]);
    site["awake"] = json!([]);
    let mut route = crate::route_create::build_site(&site, true)?;
    let servers = servers(input)?;
    let mut graph = Vec::new();
    let mut reads = Vec::new();
    for server in &servers {
        let inspect = format!("inspect-{}", server.server_id);
        let read = format!("availability-{}", server.server_id);
        graph.push(Step::host(
            &inspect,
            server.node_id,
            Action::DockerContainerRead,
            vec![],
            30_000,
            10_000,
        ));
        graph.push(Step::host(
            &read,
            server.node_id,
            Action::PostgresDatabaseAvailabilityRead,
            vec![inspect],
            90_000,
            40_000,
        ));
        reads.push(read);
    }
    if !reads.is_empty() {
        graph.push(Step::local(
            CHECK,
            "postgres.availability.check",
            reads,
            30_000,
        ));
        let csr = route
            .iter_mut()
            .find(|step| step.name == "csr-0")
            .ok_or_else(invalid)?;
        csr.after.push(CHECK.into());
    }
    graph.append(&mut route);
    let mut published = graph.last().ok_or_else(invalid)?.name.clone();
    if let Some((node, _)) = awake {
        graph.push(Step::host(
            MARK_AWAKE,
            node,
            Action::FileEnsure,
            vec![published],
            60_000,
            15_000,
        ));
        published = MARK_AWAKE.into();
    }
    graph.push(Step::local(PROBE, "route.probe", vec![published], 60_000));
    let mut previous = PROBE.to_owned();
    for server in servers {
        let clear = format!("clear-{}", server.server_id);
        graph.push(Step::host(
            &clear,
            server.node_id,
            Action::PostgresDatabaseJournalClear,
            vec![previous],
            90_000,
            40_000,
        ));
        previous = clear;
    }
    route_engine::validate(&graph)?;
    Ok(graph)
}

fn awake_marker(input: &Value) -> laravel::Result<Option<(i64, &str)>> {
    let site = &input["route_create"];
    let rows = site["awake"].as_array().ok_or_else(invalid)?;
    let row = match rows.as_slice() {
        [] => return Ok(None),
        [row] => row,
        _ => return Err(invalid()),
    };
    let instance = input["instance_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(invalid)?;
    let node = row["node_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(invalid)?;
    let path = text(row, "path")?;
    if row["instance_id"] != instance
        || site["site_nodes"][0] != node
        || path != format!("/dev/shm/orbit/hibernation/app-instance-{instance}.awake")
    {
        return Err(invalid());
    }
    Ok(Some((node, path)))
}

fn step_server(input: &Value, step: &Step) -> laravel::Result<Server> {
    let (_, id) = step.name.split_once('-').ok_or_else(invalid)?;
    let id: i64 = id.parse().map_err(|_| invalid())?;
    servers(input)?
        .into_iter()
        .find(|server| server.server_id == id && server.node_id == step.node_id)
        .ok_or_else(invalid)
}

pub(crate) fn order(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    match step.action.parse::<Action>() {
        Ok(Action::DockerContainerRead) => {
            let server = step_server(input, step)?;
            return Ok(Some(
                json!({"name": server.container, "labels": LABELS, "timeout_seconds": 5, "replay": "first"}),
            ));
        }
        Ok(Action::PostgresDatabaseAvailabilityRead | Action::PostgresDatabaseJournalClear) => {
            let server = step_server(input, step)?;
            let seen = observation(outputs, &format!("inspect-{}", server.server_id))?;
            let id = text(&seen, "id")?;
            let started = text(&seen, "started_at")?;
            let process_id = server.process_id.to_string();
            if !digest(id)
                || !started.ends_with('Z')
                || seen["labels"][LABELS[0]] != "true"
                || seen["labels"][LABELS[1]] != "process"
                || seen["labels"][LABELS[2]] != process_id.as_str()
                || seen["status"] != "running"
                || seen["image"] != server.image
            {
                return Err(invalid());
            }
            return Ok(Some(database_order(
                &server,
                id,
                started,
                step.action == Action::PostgresDatabaseJournalClear.name(),
            )));
        }
        _ => {}
    }
    if step.name == MARK_AWAKE {
        let (node, path) = awake_marker(input)?.ok_or_else(invalid)?;
        if node != step.node_id {
            return Err(invalid());
        }
        return Ok(Some(json!({"path": path, "state": "file",
            "content": route_engine::blob(""), "owner": route_engine::owner("root", "root", "0644")})));
    }
    let site = &input["route_create"];
    let read = format!("site-{}-read-caddy", step.node_id);
    if step.name == read {
        return Ok(Some(route_caddy::read_input()));
    }
    if step.name == format!("site-{}-caddy", step.node_id) {
        return route_caddy::publish_input(
            text(&site["caddy"][0], "content")?,
            &observation(outputs, &read)?,
            route_caddy::Replace::IfDifferent,
        )
        .map(Some);
    }
    crate::route_create::input_with_numeric_gid(site, step, outputs)
}

fn database_order(server: &Server, id: &str, started_at: &str, clear: bool) -> Value {
    let mut order = json!({
        "run": {"id": id, "started_at": started_at, "port": 5432, "user": "postgres"},
        "databases": server.databases,
    });
    if clear {
        order["journal"] = json!({"schema": "orbit_admin", "table": "database_removal_fences"});
    }
    order
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) async fn local_step(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    if step.name == CHECK {
        let mut missing = false;
        let mut closed = false;
        for server in servers(input)? {
            let read = observation(outputs, &format!("availability-{}", server.server_id))?;
            let rows = read["databases"]
                .as_array()
                .filter(|rows| rows.len() == server.databases.len())
                .ok_or_else(invalid)?;
            for (row, name) in rows.iter().zip(&server.databases) {
                if row["name"] != *name {
                    return Err(invalid());
                }
                match (row.get("oid"), row.get("allow_connections")) {
                    (Some(Value::Null), Some(Value::Null)) => missing = true,
                    (Some(oid), Some(Value::Bool(open)))
                        if oid
                            .as_u64()
                            .is_some_and(|oid| u32::try_from(oid).is_ok() && oid > 0) =>
                    {
                        closed |= !open;
                    }
                    _ => return Err(invalid()),
                }
            }
        }
        if missing {
            return Err(route_engine::invalid("instance.restore_database_missing"));
        }
        if closed {
            return Err(route_engine::invalid("instance.restore_database_closed"));
        }
        return Ok(None);
    }
    route_engine::local_step("route.create", &input["route_create"], step, outputs).await
}

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{CHECK, PROBE, build, local_step, order};
    use crate::route_engine::{Outputs, StepOutput};

    fn plan() -> serde_json::Value {
        json!({
            "instance_id": 73,
            "route_id": 41,
            "rust_restore": {"servers": [
                {"server_id": 9, "process_id": 90, "node_id": 2, "container": "orbit-process-90-postgres",
                 "image": "postgres:18", "databases": ["existing", "gone"]},
                {"server_id": 10, "process_id": 91, "node_id": 3, "container": "orbit-process-91-postgres",
                 "image": "postgres:18", "databases": ["closed"]}
            ]},
            "route_create": {
                 "route_id": 41, "domain": "restore.test", "site_nodes": [1], "nodes": {"1":{"account":"dev"}},
                "leaves": [{"node_id": 1, "domain": "restore.test"}], "trust": [1],
                "caddy": [{"node_id": 1}], "probes": [{"node_id": 1, "domain": "restore.test", "address": "10.45.0.2"}],
                "acl": [], "links": [], "url_lines": [], "php_files": [], "php_tests": [], "php_reloads": [],
                "dns": [], "lan": [],  "env_files": [], "ingress": [], "ingress_ports": [],
                "awake": [{"node_id":1,"instance_id":73,"path":"/dev/shm/orbit/hibernation/app-instance-73.awake"}],
                "cleanup": [], "lan_absent": []
            },
        })
    }

    #[tokio::test]
    async fn all_availability_reads_gate_csr_and_journals_follow_tls_readiness() {
        let input = plan();
        let graph = build(&input).unwrap();
        let step = |name| graph.iter().find(|step| step.name == name).unwrap();
        assert_eq!(step(CHECK).after, ["availability-9", "availability-10"]);
        assert!(step("csr-0").after.contains(&CHECK.to_owned()));
        assert_eq!(step("mark-awake").after, ["site-1-caddy"]);
        assert_eq!(step(PROBE).after, ["mark-awake"]);
        let marker = order(&input, step("mark-awake"), &Outputs::new())
            .unwrap()
            .unwrap();
        assert_eq!(
            marker["path"],
            "/dev/shm/orbit/hibernation/app-instance-73.awake"
        );
        assert_eq!(marker["content"], json!({"blob":{"content":""}}));
        assert_eq!(step("clear-9").after, [PROBE]);
        assert_eq!(step("clear-10").after, ["clear-9"]);
        assert!(graph.iter().all(|step| step.name != "site-1-unlink-caddy"));
        let mut unrelated_probe = input.clone();
        unrelated_probe["route_create"]["probes"][0]["domain"] = json!("unrelated.test");
        assert!(build(&unrelated_probe).is_err());

        let output = |v: serde_json::Value| StepOutput {
            output: Some(v.to_string()),
            done_ms: None,
        };
        let mut read_9 = json!({"databases":[
            {"name":"existing","oid":10001,"allow_connections":true},
            {"name":"gone","oid":null,"allow_connections":null}
        ]});
        let read_10 =
            json!({"databases":[{"name":"closed","oid":10002,"allow_connections":false}]});
        let mut outputs = Outputs::from([
            ("availability-9".into(), output(read_9.clone())),
            ("availability-10".into(), output(read_10)),
        ]);
        assert!(local_step(&input, step(CHECK), &outputs).await.is_err());
        read_9["databases"][1]["oid"] = json!(10003);
        read_9["databases"][1]["allow_connections"] = json!(true);
        outputs.insert("availability-9".into(), output(read_9));
        assert!(local_step(&input, step(CHECK), &outputs).await.is_err());

        let inspect = json!({"id":"f".repeat(64),"started_at":"2026-01-01T10:00:00Z",
        "image":"postgres:18","status":"running","labels":{
            "orbit.managed":"true","orbit.container.kind":"process","orbit.process.id":"90"
        }});
        outputs.insert("inspect-9".into(), output(inspect));
        let clear = order(&input, step("clear-9"), &outputs).unwrap().unwrap();
        assert_eq!(clear["databases"], json!(["existing", "gone"]));
        assert_eq!(clear["run"]["id"], "f".repeat(64));
        assert_eq!(clear["journal"]["table"], "database_removal_fences");
    }
}

pub(crate) fn availability_action(action: &str) -> bool {
    matches!(
        action.parse::<Action>(),
        Ok(Action::PostgresDatabaseAvailabilityRead | Action::PostgresDatabaseJournalClear)
    )
}

pub(crate) async fn sign(
    operation: i64,
    input: &Value,
    step: &Step,
    order: Value,
) -> laravel::Result<(String, String, u64)> {
    use crate::families::database::credentials;
    let server = step_server(input, step)?;
    let intent = json!({
        "server_id": server.server_id,
        "process_id": server.process_id,
        "recipient": credentials::recipient(server.node_id).await?.ok_or_else(invalid)?,
    });
    let credential = credentials::admin(server.node_id, &intent).await?;
    crate::engine::sign_order_with(
        operation,
        &step.name,
        step.node_id,
        &step.action,
        &step.target,
        order,
        |payload| credential.seal(payload),
    )
}

pub(crate) const PLAN: &str = "instance.restore.r1";
pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(crate::families::receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(crate::families::receipt_plan::on_receipt(node, line)),
};

#[derive(Deserialize)]
pub(crate) struct PlanInput {
    instance_id: i64,
    route_id: i64,
    route_create: Value,
    rust_restore: Value,
}

pub(crate) async fn plan(
    laravel::axum::Json(plan): laravel::axum::Json<PlanInput>,
) -> Result<laravel::axum::Json<Value>, laravel::axum::http::StatusCode> {
    use laravel::axum::http::StatusCode;
    let input = json!({"instance_id": plan.instance_id, "route_id": plan.route_id, "route_create": plan.route_create,
        "rust_restore": plan.rust_restore});
    let graph = build(&input).map_err(|_| StatusCode::PRECONDITION_FAILED)?;
    let mut reports = std::collections::BTreeMap::new();
    for step in graph.iter().filter(|step| step.node_id != 0) {
        use std::collections::btree_map::Entry;
        if let Entry::Vacant(slot) = reports.entry(step.node_id) {
            let report = crate::engine::node_report(step.node_id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            slot.insert(report);
        }
        let report = &reports[&step.node_id];
        let has = |group, value| {
            report
                .get(group)
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(|item| item == value))
        };
        if !has("actions", step.action.as_str()) || !has("node_targets", step.action.as_str()) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
        let features: &[&str] = match step.action.parse::<Action>() {
            Ok(Action::TlsEnsureCsr) => &["tls.csr_input"],
            Ok(Action::PosixAclEnsure) => &[
                "posix.acl.tree",
                "posix.acl.tree_options",
                "posix.acl.tree_hard_links",
            ],
            Ok(Action::ConfigApply) if step.name.ends_with("-caddy") => &[route_caddy::FEATURE],
            Ok(Action::DockerContainerRead) => &[
                "docker.container.read_membership",
                "docker.container.read_replay",
            ],
            _ => &[],
        };
        if !features.iter().all(|feature| has("features", feature)) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
        if availability_action(&step.action) {
            let server = step_server(&input, step).map_err(|_| StatusCode::PRECONDITION_FAILED)?;
            let order = database_order(
                &server,
                &"f".repeat(64),
                "9999-12-31T23:59:59.999999999Z",
                step.action == Action::PostgresDatabaseJournalClear.name(),
            );
            // Preflight the sealed order at the same wire-size limit as dispatch, with a bound
            // large enough for the final operation ID and Docker's nanosecond start timestamp.
            sign(i64::MAX, &input, step, order)
                .await
                .map_err(|_| StatusCode::PRECONDITION_FAILED)?;
        }
    }
    let body = graph.iter().map(|step| {
        let mode = match step.action.parse::<Action>() {
            _ if step.node_id == 0 => "local",
            Ok(Action::AccountRead | Action::FileRead) => "read",
            Ok(Action::DockerContainerRead | Action::PostgresDatabaseAvailabilityRead
                | Action::PostgresDatabaseJournalClear | Action::PosixAclEnsure | Action::TlsEnsureCsr) => "output",
            _ => "applied",
        };
        json!({"name": step.name, "node":step.node_id, "action":step.action, "target":step.target,
            "after":step.after, "budget_ms":step.budget_ms, "resend_ms":step.resend_ms, "mode":mode})
    }).collect::<Vec<_>>();
    Ok(laravel::axum::Json(json!({"steps":body})))
}

pub(in crate::families) fn outputs(steps: &[crate::engine::StepRow]) -> Outputs {
    steps
        .iter()
        .filter(|step| step.status == "done")
        .map(|step| {
            (
                step.name.clone(),
                route_engine::StepOutput {
                    output: step.output.clone(),
                    done_ms: step.done_ms,
                },
            )
        })
        .collect()
}

pub(in crate::families) fn output_evidence(action: &str, output: &str) -> bool {
    if action == Action::TlsEnsureCsr.name() {
        return output.starts_with("-----BEGIN CERTIFICATE REQUEST-----\n") && output.len() <= 4096;
    }
    let Ok(value) = serde_json::from_str::<Value>(output) else {
        return false;
    };
    match action.parse::<Action>() {
        Ok(Action::PostgresDatabaseJournalClear) => {
            value["committed"] == true && value["cleared"].as_u64().is_some()
        }
        Ok(Action::PostgresDatabaseAvailabilityRead) => value["databases"].is_array(),
        _ => value.is_object(),
    }
}

pub(in crate::families) async fn execute(
    operation: i64,
    step: &crate::engine::StepRow,
    spec: &Value,
    fence: &str,
    plan: &Value,
    outputs: &Outputs,
) -> laravel::Result<bool> {
    use crate::engine::{self, receipt_bound};
    use receipt_bound::Receipt;
    let mode = text(spec, "restore")?;
    let graph_step = step.spec()?;
    if mode == "local" || mode == "read" {
        engine::schedule_deadline(
            operation,
            &step.name,
            step.sends,
            step.resend_at_ms.unwrap_or_default(),
        )
        .await?;
    }
    let receipt = if mode == "local" {
        match local_step(plan, &graph_step, outputs).await {
            Ok(output) => Receipt::Done(output.unwrap_or_default()),
            Err(error) => {
                let reason = error.to_string();
                let code = if step.name != CHECK {
                    "instance.restore_publication_failed"
                } else if reason.contains("instance.restore_database_missing") {
                    "instance.restore_database_missing"
                } else if reason.contains("instance.restore_database_closed") {
                    "instance.restore_database_closed"
                } else {
                    "instance.restore_database_check_failed"
                };
                Receipt::Failed { code: code.into() }
            }
        }
    } else {
        let mut order = match order(plan, &graph_step, outputs) {
            Ok(Some(order)) => order,
            Ok(None) => return record(operation, step, Receipt::Done(String::new())).await,
            Err(_) => return receipt_bound::fail_unpublished(step).await,
        };
        if mode == "read" {
            let line =
                engine::request_read(operation, step.node_id, &step.name, &step.action, order)
                    .await;
            match line {
                Ok(Some(line)) if line["status"] == "output" => line["stdout"]
                    .as_str()
                    .filter(|stdout| output_evidence(&step.action, stdout))
                    .map_or_else(
                        || Receipt::Failed {
                            code: "engine.receipt_invalid".into(),
                        },
                        |stdout| Receipt::Done(stdout.into()),
                    ),
                _ if step
                    .first_sent_ms
                    .is_some_and(|first| first + step.budget_ms <= engine::now_ms()) =>
                {
                    Receipt::Failed {
                        code: "engine.step_budget_exceeded".into(),
                    }
                }
                _ => return Ok(false),
            }
        } else {
            engine::put_content(step.node_id, &mut order).await?;
            let signed = if availability_action(&step.action) {
                sign(operation, plan, &graph_step, order).await
            } else {
                engine::sign_order(
                    operation,
                    &step.name,
                    step.node_id,
                    &step.action,
                    &step.target,
                    order,
                )
            };
            return receipt_bound::publish_signed_step(operation, step, signed, fence, i64::MAX)
                .await;
        }
    };
    record(operation, step, receipt).await
}

pub(in crate::families) async fn record(
    operation: i64,
    step: &crate::engine::StepRow,
    result: crate::engine::receipt_bound::Receipt,
) -> laravel::Result<bool> {
    use crate::engine;
    let _writer = engine::WRITER.lock().await;
    let mut tx = crate::activity_http::gateway_db()?.begin().await?;
    engine::claim(&mut tx, operation).await?;
    let current = engine::steps(&mut tx, operation)
        .await?
        .into_iter()
        .find(|current| {
            current.id == step.id && current.status == "sent" && current.sends == step.sends
        });
    let recorded = current.is_some();
    if let Some(current) = current {
        engine::receipt_bound::record(&mut tx, &current, result).await?;
    }
    tx.commit().await?;
    Ok(recorded)
}
