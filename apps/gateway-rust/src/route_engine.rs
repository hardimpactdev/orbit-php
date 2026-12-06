//! Shared representation of a bound Route graph. The executor wire types still belong to executor-core.
use std::collections::{BTreeMap, BTreeSet};

use orbit_executor_core::action::Action;

use crate::families::core_ops::{analytics_disable, route_caddy, route_target_set};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub name: String,
    pub node_id: i64,
    pub action: String,
    pub target: String,
    pub after: Vec<String>,
    pub budget_ms: i64,
    pub resend_ms: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct StepOutput {
    pub output: Option<String>,
    pub done_ms: Option<i64>,
}

pub(crate) type Outputs = BTreeMap<String, StepOutput>;

pub(crate) fn invalid(code: &str) -> laravel::Error {
    laravel::abort_with(422, code.to_owned())
}

impl Step {
    pub(crate) fn host(
        name: &str,
        node_id: i64,
        action: Action,
        after: Vec<String>,
        budget_ms: i64,
        resend_ms: i64,
    ) -> Self {
        Self {
            name: name.into(),
            node_id,
            action: action.to_string(),
            target: node_id.to_string(),
            after,
            budget_ms,
            resend_ms,
        }
    }

    pub(crate) fn local(name: &str, action: &str, after: Vec<String>, budget_ms: i64) -> Self {
        Self {
            name: name.into(),
            node_id: 0,
            action: action.into(),
            target: "gateway".into(),
            after,
            budget_ms,
            resend_ms: 10_000,
        }
    }
}

pub(crate) fn validate(graph: &[Step]) -> laravel::Result<()> {
    let mut resolved = BTreeSet::<&str>::new();
    if graph.is_empty() {
        return Err(invalid("route.empty_engine_plan"));
    }
    for step in graph {
        if step.name.is_empty()
            || step.name.len() > 100
            || !step
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
            || step.node_id < 0
            || step.resend_ms <= 0
            || step.budget_ms <= 0
            || (step.node_id > 0 && step.action.parse::<Action>().is_err())
            || step
                .after
                .iter()
                .any(|name| !resolved.contains(name.as_str()))
            || !resolved.insert(&step.name)
        {
            return Err(invalid("route.invalid_engine_plan"));
        }
    }
    Ok(())
}

pub(crate) fn result<'a>(outputs: &'a Outputs, name: &str) -> laravel::Result<&'a str> {
    outputs
        .get(name)
        .and_then(|row| row.output.as_deref())
        .ok_or_else(|| invalid("route.step_output_missing"))
}

pub(crate) fn observation(outputs: &Outputs, name: &str) -> laravel::Result<Value> {
    serde_json::from_str(result(outputs, name)?).map_err(|_| invalid("route.step_output_invalid"))
}

pub(crate) fn text<'a>(value: &'a Value, key: &str) -> laravel::Result<&'a str> {
    value[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("route.engine_input_invalid"))
}

pub(crate) fn file_guard(observation: &Value) -> laravel::Result<Option<&str>> {
    match (observation["state"].as_str(), observation["type"].as_str()) {
        (Some("absent"), _) | (Some("present"), Some("symlink")) => Ok(None),
        (Some("present"), Some("file")) => {
            let hash = text(observation, "sha256")?;
            if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(invalid("route.file_digest_invalid"));
            }
            Ok(Some(hash))
        }
        _ => Err(invalid("route.file_type_invalid")),
    }
}

pub(crate) const CADDYFILE: &str = "/etc/caddy/Caddyfile";
pub(crate) const CADDY_LOCK: &str = "/etc/caddy/.orbit-publish.lock";
pub(crate) const TRUST_NAME: &str = "orbit-managed-root-ca.crt";
pub(crate) const TRUST_FILE: &str = "/usr/local/share/ca-certificates/orbit-managed-root-ca.crt";

pub(crate) fn owner(user: &str, group: &str, mode: &str) -> Value {
    json!({"user": user, "group": group, "mode": mode})
}

pub(crate) fn blob(content: &str) -> Value {
    json!({"blob": {"content": content}})
}

pub(crate) fn config_file(
    path: &str,
    content: &str,
    ownership: Value,
    digest: Option<&str>,
) -> Value {
    let mut file = json!({"path": path, "content": blob(content), "owner": ownership});
    if let Some(digest) = digest {
        file["from_sha256"] = json!(digest);
    }
    file
}

pub(crate) fn config_apply(
    lock: &str,
    recovery: &str,
    files: Vec<Value>,
    validators: Vec<Value>,
    units: Vec<Value>,
) -> Value {
    json!({
        "lock": lock, "recovery_dir": format!("/var/lib/orbit/executor/config-recovery/{recovery}"),
        "files": files, "validators": validators, "units": units
    })
}

pub(crate) fn for_kind(kind: &str) -> bool {
    route_kind(kind) || kind == analytics_disable::KIND
}

pub(crate) fn route_kind(kind: &str) -> bool {
    matches!(
        kind,
        "route.create"
            | "route.destroy"
            | "route.update"
            | route_caddy::KIND
            | route_target_set::KIND
    )
}

pub(crate) fn plan<'a>(kind: &str, input: &'a Value) -> Option<&'a Value> {
    match kind {
        "route.create" => input.get("route_create"),
        analytics_disable::KIND => input.get("analytics_disable"),
        "route.destroy" | "route.update" | route_caddy::KIND | route_target_set::KIND => {
            Some(input)
        }
        _ => None,
    }
}

/// Persist the graph in the same transaction that reserves the Route and takes its publication hold.
pub(crate) async fn bind(
    tx: &mut laravel::db::AnyTransaction<'_>,
    operation: i64,
    steps: &[Step],
) -> laravel::Result<()> {
    bind_steps(tx, operation, steps).await?;
    let timestamp = laravel::time::Timestamp::now();
    let state: Option<String> = tx
        .query("select state from operations where id = ?")
        .bind(operation)
        .scalar()
        .await?;
    let mut state = state
        .as_deref()
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    state["swamp_run_id"] = json!(format!("engine-{operation}"));
    state["engine"] =
        json!({"owner":"rust", "admitted_ms":timestamp.as_millisecond(),"finished_ms":null});
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}

pub(crate) async fn bind_steps(
    tx: &mut laravel::db::AnyTransaction<'_>,
    operation: i64,
    steps: &[Step],
) -> laravel::Result<()> {
    validate(steps)?;
    let timestamp = laravel::time::Timestamp::now();
    let at = timestamp.strftime("%Y-%m-%d %H:%M:%S").to_string();
    for step in steps {
        tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after, status, sends,
                 budget_ms, resend_ms, on_failure, optional, created_at, updated_at)
                 values (?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?, 0, 0, ?, ?)")
            .bind(operation).bind(&step.name).bind(step.node_id).bind(&step.action).bind(&step.target)
            .bind(json!(step.after).to_string()).bind(step.budget_ms).bind(step.resend_ms)
            .bind(&at).bind(&at).statement().await?;
    }
    Ok(())
}

pub(crate) async fn local_step(
    kind: &str,
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    if kind == analytics_disable::KIND {
        return analytics_disable::local_step(plan, step, outputs).await;
    }
    if kind == route_caddy::KIND {
        return route_caddy::local_step(plan, step).await;
    }
    if kind == route_target_set::KIND {
        return Box::pin(route_target_set::local_step(plan, step, outputs)).await;
    }
    if kind == "route.destroy" {
        return local_withdrawal(plan, step, outputs).await;
    }
    if kind == "route.update" {
        return local_update(plan, step, outputs).await;
    }
    match step.action.as_str() {
        "certificate.sign" => {
            let leaf = &plan["leaves"][0];
            let domain = text(leaf, "domain")?;
            if leaf["root_hash"]
                != hex::encode(sha2::Sha256::digest(
                    text(plan, "root_certificate")?.as_bytes(),
                ))
            {
                return Err(invalid("certificate.root_changed"));
            }
            crate::route_publication::sign_leaf(
                domain,
                result(outputs, "csr-0")?,
                text(plan, "root_certificate")?,
            )
            .await
            .map(Some)
        }
        "route.probe" => {
            let probe = &plan["probes"][0];
            probe_tls(
                text(probe, "address")?,
                text(probe, "domain")?,
                text(plan, "root_certificate")?,
            )
            .await?;
            Ok(None)
        }
        _ => crate::route_create::check(plan, step, outputs).map(|()| None),
    }
}

use sha2::Digest as _;
use std::{io::Write as _, net::IpAddr, path::PathBuf, process::Stdio, time::Duration};
use tokio::process::Command;

pub(crate) fn valid_domain(domain: &str) -> bool {
    domain.len() <= 253
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0] != b'-'
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

pub(crate) async fn openssl(
    args: &[&str],
    input: Option<&[u8]>,
    limit: Duration,
) -> laravel::Result<std::process::Output> {
    let mut command = Command::new("/usr/bin/openssl");
    command
        .args(args)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = command
        .spawn()
        .map_err(|_| invalid("route.openssl_unavailable"))?;
    let output = tokio::time::timeout(limit, async {
        if let Some(input) = input {
            use tokio::io::AsyncWriteExt as _;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| invalid("route.openssl_input_failed"))?;
            stdin
                .write_all(input)
                .await
                .map_err(|_| invalid("route.openssl_input_failed"))?;
        }
        child
            .wait_with_output()
            .await
            .map_err(|_| invalid("route.openssl_unavailable"))
    })
    .await
    .map_err(|_| invalid("route.openssl_timed_out"))??;
    if output.stdout.len() > 32768 || output.stderr.len() > 32768 {
        return Err(invalid("route.openssl_output_invalid"));
    }
    Ok(output)
}

pub(crate) async fn probe_tls(address: &str, domain: &str, root: &str) -> laravel::Result<()> {
    let address = address
        .parse::<IpAddr>()
        .map_err(|_| invalid("route.probe_address_invalid"))?;
    if !valid_domain(domain) {
        return Err(invalid("route.domain_invalid"));
    }
    let endpoint = std::net::SocketAddr::new(address, 443).to_string();
    let mut ca = tempfile::NamedTempFile::new().map_err(|_| invalid("route.probe_failed"))?;
    ca.write_all(root.as_bytes())
        .map_err(|_| invalid("route.probe_failed"))?;
    for attempt in 0..3 {
        let out = openssl(
            &[
                "s_client",
                "-connect",
                &endpoint,
                "-servername",
                domain,
                "-verify_hostname",
                domain,
                "-verify_return_error",
                "-no-CAfile",
                "-no-CApath",
                "-no-CAstore",
                "-verifyCAfile",
                &ca.path().to_string_lossy(),
                "-brief",
            ],
            None,
            Duration::from_secs(5),
        )
        .await;
        if out.is_ok_and(|reply| {
            reply.status.success()
                && [reply.stdout, reply.stderr].iter().any(|text| {
                    String::from_utf8_lossy(text)
                        .lines()
                        .any(|line| line == "CONNECTION ESTABLISHED")
                })
        }) {
            return Ok(());
        }
        if attempt != 2 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Err(invalid("route.probe_failed"))
}

pub(crate) fn host_input(
    kind: &str,
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    match kind {
        "route.create" => crate::route_create::input(plan, step, outputs),
        route_caddy::KIND => route_caddy::input(step, outputs).map(Some),
        route_target_set::KIND => route_target_set::input(plan, step, outputs),
        "route.destroy" => crate::route_destroy::input(plan, step, outputs),
        analytics_disable::KIND => analytics_disable::host_input(plan, step, outputs),
        "route.update" => crate::route_update::input(&plan["route_update"]["plan"], step, outputs),
        _ => Err(invalid("route.unknown_kind")),
    }
}

async fn local_withdrawal(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    use crate::{engine, route_destroy};
    if step.name.starts_with("identity-") {
        return route_destroy::identity(plan, outputs).map(Some);
    }
    if step.name == "grace" {
        return Ok(None);
    }
    if step.name.starts_with("guard-") {
        let node = step
            .name
            .strip_prefix("guard-")
            .and_then(|value| value.parse::<i64>().ok())
            .ok_or_else(|| invalid("route.unknown_gateway_step"))?;
        let read = observation(outputs, &format!("caddyread-{node}"))?;
        let mut content = None;
        if read["type"] != "symlink" {
            let report = engine::node_report(node).await?;
            let features = report["features"]
                .as_array()
                .ok_or_else(|| invalid("route.capability_report_missing"))?;
            if features
                .iter()
                .any(|feature| feature == "file.read_content")
            {
                let operation = plan["operation_id"]
                    .as_i64()
                    .ok_or_else(|| invalid("route.operation_missing"))?;
                content = Some(
                    route_destroy::read_caddy(|input| engine::request_file(operation, node, input))
                        .await?,
                );
            }
        }
        return route_destroy::guard(plan, outputs, content.as_deref()).map(Some);
    }
    if step.name.starts_with("sibling-") {
        let sibling = &plan["rust_sibling"];
        if !sibling.is_null() {
            let home = std::env::var_os("ORBIT_HOME")
                .map(PathBuf::from)
                .ok_or_else(|| invalid("route.probe_failed"))?;
            let ca = home.join("ca/root.pem");
            if std::fs::read(&ca).map_err(|_| invalid("route.probe_failed"))?
                != text(plan, "rust_root_certificate")?.as_bytes()
            {
                return Err(invalid("certificate.root_changed"));
            }
            return route_destroy::probe_sibling(
                text(sibling, "address")?
                    .parse()
                    .map_err(|_| invalid("route.probe_address_invalid"))?,
                text(sibling, "domain")?,
                &ca,
            )
            .await
            .map(Some);
        }
        return Ok(None);
    }
    Err(invalid("route.unknown_gateway_step"))
}

async fn local_update(
    input: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<String>> {
    let intent = &input["route_update"];
    let plan = &intent["plan"];
    let root = text(&plan["publish"], "root_certificate")?;
    if step.name == "current" {
        let script = std::env::var_os("SPIKE_ROUTE_PLAN_CHECK")
            .ok_or_else(|| invalid("route.plan_checker_unavailable"))?;
        let gateway = std::env::var_os("SPIKE_ROUTE_PHP_ROOT")
            .ok_or_else(|| invalid("route.plan_checker_unavailable"))?;
        let operation = input["operation_id"]
            .as_i64()
            .ok_or_else(|| invalid("route.operation_missing"))?;
        let mut command = Command::new("php");
        command
            .arg(script)
            .arg(operation.to_string())
            .current_dir(gateway)
            .kill_on_drop(true)
            .stdin(Stdio::null());
        let reply = tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .map_err(|_| invalid("route.publication_stale"))?
            .map_err(|_| invalid("route.plan_checker_unavailable"))?;
        if !reply.status.success() || reply.stdout.trim_ascii() != b"current" {
            return Err(invalid("route.publication_stale"));
        }
        let old_domain = crate::activity_http::gateway_db()?
            .query("select domain from routes where id=?")
            .bind(
                intent["route_id"]
                    .as_i64()
                    .ok_or_else(|| invalid("route.target_missing"))?,
            )
            .scalar::<String>()
            .await?
            .ok_or_else(|| invalid("route.target_missing"))?;
        return crate::route_update::current(plan, plan, &old_domain).map(Some);
    }
    if let Some(i) = step.name.strip_prefix("sign-") {
        let i: usize = i
            .parse()
            .map_err(|_| invalid("route.unknown_gateway_step"))?;
        let leaf = &plan["leaves"][i];
        if leaf["root_hash"] != hex::encode(sha2::Sha256::digest(root.as_bytes())) {
            return Err(invalid("certificate.root_changed"));
        }
        return crate::route_publication::sign_leaf(
            text(leaf, "domain")?,
            result(outputs, &format!("csr-{i}"))?,
            root,
        )
        .await
        .map(Some);
    }
    if let Some(i) = step.name.strip_prefix("probe-") {
        let i: usize = i
            .parse()
            .map_err(|_| invalid("route.unknown_gateway_step"))?;
        let probe = &plan["probes"][i];
        probe_tls(text(probe, "address")?, text(probe, "domain")?, root).await?;
        return Ok(None);
    }
    if let Some(node) = step.name.strip_prefix("sibling-") {
        let node: i64 = node
            .parse()
            .map_err(|_| invalid("route.unknown_gateway_step"))?;
        let db = crate::activity_http::gateway_db()?;
        #[derive(laravel::db::FromRow)]
        struct Domain {
            domain: String,
        }
        let domains: Vec<_> = db.query("select domain from routes where node_id=? and status='active' and sites_published=1 and publication='private'")
            .bind(node).select_as::<Domain>().await?.into_iter().map(|row| row.domain).collect();
        let address = db
            .query("select wireguard_ip from nodes where id=?")
            .bind(node)
            .scalar::<String>()
            .await?;
        let who = observation(outputs, "current")?;
        if let Some(probe) = crate::route_update::sibling_probe(
            &domains,
            address.as_deref(),
            text(&who, "old_domain")?,
            text(input, "domain")?,
        )? {
            probe_tls(text(&probe, "address")?, text(&probe, "domain")?, root).await?;
        }
        return Ok(None);
    }
    crate::route_update::check(plan, step, outputs).map(Some)
}
