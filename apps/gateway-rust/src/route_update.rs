//! An ordinary, private hostname replacement. The publication and withdrawal have
//! distinct guards, checks and Caddy reloads, even when their initial reads match.
use crate::route_engine::{Outputs, Step};
use crate::route_publication::certificates::{ACCOUNT_LEAF_DIRECTORIES, account_leaf_directory};
use laravel::db::AnyTransaction;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn refused(code: &str) -> laravel::Error {
    laravel::abort_with(422, code.to_owned())
}

fn array<'a>(object: &'a Value, key: &str) -> laravel::Result<&'a [Value]> {
    object[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| refused("route.plan_invalid"))
}

fn string<'a>(object: &'a Value, key: &str) -> laravel::Result<&'a str> {
    object[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| refused("route.plan_invalid"))
}

fn id(object: &Value, key: &str) -> laravel::Result<i64> {
    object[key]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| refused("route.plan_invalid"))
}

fn digest(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

/// Reserve a first private hostname change inside the caller’s projection lock
/// and admission transaction. The caller checks idempotency, reserved names and
/// placement/capabilities before committing the replacement, plan and Operation.
pub(crate) async fn reserve(
    tx: &mut AnyTransaction<'_>,
    source: i64,
    new_domain: &str,
) -> laravel::Result<i64> {
    if !valid_domain(new_domain) {
        return Err(refused("route.domain_invalid"));
    }
    let occupied = tx
        .query("select count(*) from routes where domain=?")
        .bind(new_domain.to_owned())
        .scalar::<i64>()
        .await?;
    if occupied != Some(0) {
        return Err(laravel::abort_with(409, "route.domain_conflict"));
    }
    let replacement=tx.query("insert into routes
        (kind,project_id,node_id,cluster_id,generation_basis_node_id,domain,web_root,provenance,publication,status,
         replaces_route_id,replacement_step,created_at,updated_at)
        select r.kind,r.project_id,r.node_id,r.cluster_id,r.generation_basis_node_id,?,r.web_root,r.provenance,r.publication,
               'pending',r.id,'reserved',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP
        from routes r join nodes n on n.id=r.node_id
        where r.id=? and r.kind='app' and r.status='active' and r.publication='private' and r.provenance='explicit'
          and r.web_root is null and r.cluster_id is null and r.replaced_by_route_id is null and r.replaces_route_id is null
          and substr(r.domain,-length(n.tld)-1)='.' || n.tld and substr(?,-length(n.tld)-1)='.' || n.tld
          and exists(select 1 from node_roles where node_id=n.id and role='app-dev' and status='active')
          and not exists(select 1 from node_roles where node_id=n.id and role='app-prod')
          and not exists(select 1 from websocket_app_targets where route_id=r.id)
          and (select count(*) from route_targets where route_id=r.id)=1
          and exists(select 1 from route_targets t join instances i on i.id=t.instance_id
                     where t.route_id=r.id and i.node_id=n.id and i.status='active' and i.source_is_laravel is not null)
        returning id").bind(new_domain.to_owned()).bind(source).bind(new_domain.to_owned()).scalar::<i64>().await?
        .ok_or_else(||refused("route.plan_unsupported"))?;
    tx.query("update routes set replaced_by_route_id=?, updated_at=CURRENT_TIMESTAMP where id=?")
        .bind(replacement)
        .bind(source)
        .update()
        .await?;
    tx.query("insert into route_targets (route_id,instance_id,position,created_at,updated_at)
        select ?,instance_id,position,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP from route_targets where route_id=?")
        .bind(replacement).bind(source).statement().await?;
    Ok(replacement)
}

/// Caller holds the transaction that acknowledges the local step. Both links
/// and both rows must still describe the admitted replacement.
pub(crate) async fn cutover(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
) -> laravel::Result<String> {
    let source = id(intent, "route_id")?;
    let replacement = id(intent, "result_route_id")?;
    let rows = tx
        .query(
            "update routes set status='retiring', updated_at=CURRENT_TIMESTAMP
        where id=? and replaced_by_route_id=? and exists
        (select 1 from routes where id=? and replaces_route_id=?)",
        )
        .bind(source)
        .bind(replacement)
        .bind(replacement)
        .bind(source)
        .update()
        .await?;
    if rows != 1 {
        return Err(refused("route.domain_change_conflict"));
    }
    tx.query("update routes set status='active', publication='private', sites_published=1,
        replacement_step='database-cutover', failed_step=null, error_code=null, updated_at=CURRENT_TIMESTAMP
        where id=?").bind(replacement).update().await?;
    Ok(format!("cutover {source} to {replacement}"))
}

/// Called only after withdrawal and sibling verification, in the same transaction
/// as terminal success and release of the Node's publication hold.
pub(crate) async fn settle(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<Value> {
    let source = id(intent, "route_id")?;
    let replacement = id(intent, "result_route_id")?;
    let rows = tx.query("update routes set replaces_route_id=null, replacement_step=null, updated_at=CURRENT_TIMESTAMP
        where id=? and status='active' and replaces_route_id=? and exists
        (select 1 from routes where id=? and status='retiring' and replaced_by_route_id=?)")
        .bind(replacement).bind(source).bind(source).bind(replacement).update().await?;
    if rows != 1 {
        return Err(refused("route.domain_change_conflict"));
    }
    tx.query(
        "update routes set replaced_by_route_id=null, updated_at=CURRENT_TIMESTAMP where id=?",
    )
    .bind(source)
    .update()
    .await?;
    tx.query("delete from routes where id=?")
        .bind(source)
        .delete()
        .await?;
    // This path admits a single development Instance whose authoritative Route
    // has just moved. Its pending development projection is now applied.
    tx.query(
        "update instances set development_projection_pending=0, updated_at=CURRENT_TIMESTAMP
        where id in (select instance_id from route_targets where route_id=?)
          and ? = (select r.id from routes r join route_targets t on t.route_id=r.id
                   where t.instance_id=instances.id and r.status in ('active','activating')
                   order by (r.web_root is not null),r.id limit 1)",
    )
    .bind(replacement)
    .bind(replacement)
    .update()
    .await?;
    Ok(json!({"ready":true, "route_id":replacement}))
}

const CADDY: &str = "/etc/caddy/Caddyfile";
const TRUST_NAME: &str = "orbit-managed-root-ca.crt";
const TRUST_PATH: &str = "/usr/local/share/ca-certificates/orbit-managed-root-ca.crt";
const CERTS: &str = "/etc/caddy/orbit-certificates";

fn step(
    name: String,
    node: i64,
    action: &str,
    after: &[String],
    budget_ms: i64,
    resend_ms: i64,
) -> Step {
    Step {
        name,
        node_id: node,
        target: if node == 0 {
            "gateway".into()
        } else {
            node.to_string()
        },
        action: action.into(),
        after: after.to_vec(),
        budget_ms,
        resend_ms,
    }
}

fn one_node(plan: &Value) -> laravel::Result<i64> {
    let [node] = array(plan, "retire_nodes")? else {
        return Err(refused("route.plan_unsupported"));
    };
    node.as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| refused("route.plan_invalid"))
}

fn accounts(phase: &Value, node: i64) -> laravel::Result<Vec<&str>> {
    let mut users = vec![string(&phase["nodes"][node.to_string()], "account")?];
    for link in array(phase, "links")? {
        let user = string(link, "owner")?;
        if !users.contains(&user) {
            users.push(user);
        }
    }
    Ok(users)
}

type ReadKey = (i64, &'static str, String);

/// The complete input of either read has exactly one field. The key includes the
/// action, its argument (user or path), and the destination Node.
fn preflight(plan: &Value, node: i64) -> laravel::Result<Vec<Step>> {
    let mut sources = std::collections::BTreeMap::<ReadKey, String>::new();
    let mut steps = vec![];
    for (phase, prefix) in [(&plan["publish"], "site"), (&plan["retire"], "lasting")] {
        let mut read = |action: &'static str, arg: &str, part: &str| {
            let name = format!("{prefix}-{node}-{part}");
            sources
                .entry((node, action, arg.into()))
                .or_insert_with(|| {
                    steps.push(step(
                        name.clone(),
                        node,
                        action,
                        &["current".into()],
                        30_000,
                        10_000,
                    ));
                    name
                })
                .clone()
        };
        let users = accounts(phase, node)?;
        let account_reads = users
            .iter()
            .enumerate()
            .map(|(i, user)| read("account.read", user, &format!("account-{i}")))
            .collect::<Vec<_>>();
        let trust_read = array(phase, "trust")?
            .contains(&json!(node))
            .then(|| read("file.read", TRUST_PATH, "read-trust"));
        steps.push(step(
            format!("{prefix}-{node}-accounts"),
            0,
            "account.check",
            &account_reads,
            10_000,
            60_000,
        ));
        if let Some(name) = trust_read {
            steps.push(step(
                format!("{prefix}-{node}-trustcheck"),
                0,
                "trust.check",
                &[name],
                10_000,
                60_000,
            ));
        }
    }
    Ok(steps)
}

fn scope(leaf: &Value) -> laravel::Result<&str> {
    let s = string(leaf, "scope")?;
    if !s.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !s
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err(refused("route.plan_invalid"));
    }
    Ok(s)
}

fn cleanup(plan: &Value, node: i64) -> laravel::Result<Vec<&str>> {
    let account = string(&plan["retire"]["nodes"][node.to_string()], "account")?;
    let mut scopes = vec![];
    for row in array(plan, "cleanup")? {
        let leaf = &row["leaf"];
        if id(row, "node_id")? != node || string(leaf, "user")? != account {
            return Err(refused("route.plan_invalid"));
        }
        let scope = scope(leaf)?;
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok(scopes)
}

fn phase_steps(
    phase: &Value,
    node: i64,
    prefix: &str,
    after: Vec<String>,
    steps: &mut Vec<Step>,
) -> laravel::Result<Vec<String>> {
    let mut after = after;
    let mut push = |part: String, action: &str, budget| {
        let name = format!("{prefix}-{node}-{part}");
        steps.push(step(name.clone(), node, action, &after, budget, 15_000));
        after = vec![name];
    };
    for (i, _) in array(phase, "links")?.iter().enumerate() {
        push(format!("link-{i}"), "file.ensure", 60_000);
    }
    let pools = array(phase, "php_files")?;
    if !pools.is_empty() {
        for i in 0..pools.len() {
            push(format!("read-pool-{i}"), "file.read", 30_000);
            push(format!("unlink-pool-{i}"), "file.ensure", 30_000);
        }
        push("pools".into(), "config.apply", 180_000);
        for i in 0..pools.len() {
            push(format!("unit-{i}"), "systemd.unit.ensure", 60_000);
        }
        push("reload".into(), "config.apply", 180_000);
    }
    for i in array(phase, "leaf_indexes")? {
        let i = i.as_u64().ok_or_else(|| refused("route.plan_invalid"))?;
        for part in ["cert", "current"]
            .into_iter()
            .chain(ACCOUNT_LEAF_DIRECTORIES)
            .chain(["key", "copy", "copylink"])
        {
            push(format!("{part}-{i}"), "file.ensure", 60_000);
        }
    }
    if array(phase, "trust")?.contains(&json!(node)) {
        push("trust".into(), "ca.trust.ensure", 120_000);
    }
    push("read-caddy".into(), "file.read", 30_000);
    push("unlink-caddy".into(), "file.ensure", 30_000);
    push("caddy".into(), "config.apply", 180_000);
    Ok(after)
}

pub(crate) fn build(plan: &Value) -> laravel::Result<Vec<Step>> {
    let node = one_node(plan)?;
    for key in [
        "dns",
        "grace",
        "ingress",
        "ingress_ports",
        "edge_nodes",
        "lan_absent",
    ] {
        if !array(plan, key)?.is_empty() {
            return Err(refused("route.plan_unsupported"));
        }
    }
    for phase in ["publish", "app_url", "retire"] {
        for key in ["url_lines", "env_files", "lan", "acl"] {
            if !array(&plan[phase], key)?.is_empty() {
                return Err(refused("route.plan_unsupported"));
            }
        }
    }
    for phase in [&plan["publish"], &plan["retire"]] {
        if phase["site_nodes"] != json!([node])
            || array(phase, "caddy")?.len() != 1
            || id(&phase["caddy"][0], "node_id")? != node
        {
            return Err(refused("route.plan_unsupported"));
        }
        for row in array(phase, "links")?
            .iter()
            .chain(array(phase, "php_files")?)
        {
            if id(row, "node_id")? != node {
                return Err(refused("route.plan_invalid"));
            }
        }
    }
    for phase in [&plan["publish"], &plan["retire"]] {
        let users = accounts(phase, node)?;
        if users.iter().any(|name| !valid_name(name))
            || phase["leaves"] != plan["leaves"]
            || array(phase, "trust")?
                .iter()
                .any(|n| n.as_i64() != Some(node))
        {
            return Err(refused("route.plan_invalid"));
        }
        let count = array(phase, "php_files")?.len();
        if array(phase, "php_tests")?.len() != count || array(phase, "php_reloads")?.len() != count
        {
            return Err(refused("route.plan_unsupported"));
        }
        for i in 0..count {
            pool(phase, i)?;
        }
        let mut indexes = std::collections::BTreeSet::new();
        for index in array(phase, "leaf_indexes")? {
            let i = index
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| refused("route.plan_invalid"))?;
            let leaf = lookup(phase, "leaves", i)?;
            if leaf["user"] != users[0] || !indexes.insert(i) {
                return Err(refused("route.plan_invalid"));
            }
        }
        string(&phase["caddy"][0], "content")?;
    }
    let mut steps = vec![step(
        "current".into(),
        0,
        "route.plan_check",
        &[],
        60_000,
        60_000,
    )];
    let reads = preflight(plan, node)?;
    let checks = reads
        .iter()
        .filter(|s| s.node_id == 0)
        .map(|s| s.name.clone())
        .collect::<Vec<_>>();
    steps.extend(reads);
    let mut signs = vec![];
    for (i, leaf) in array(plan, "leaves")?.iter().enumerate() {
        if id(leaf, "node_id")? != node {
            return Err(refused("route.plan_unsupported"));
        }
        leaf_paths(leaf)?;
        let csr = format!("csr-{i}");
        let sign = format!("sign-{i}");
        steps.push(step(
            csr.clone(),
            node,
            "tls.ensure_csr",
            &checks,
            60_000,
            15_000,
        ));
        steps.push(step(
            sign.clone(),
            0,
            "certificate.sign",
            &[csr],
            30_000,
            60_000,
        ));
        signs.push(sign);
    }
    if signs.is_empty() || array(plan, "probes")?.is_empty() {
        return Err(refused("route.plan_invalid"));
    }
    let published = phase_steps(&plan["publish"], node, "site", signs, &mut steps)?;
    let mut probes = vec![];
    for (i, probe) in array(plan, "probes")?.iter().enumerate() {
        if id(probe, "node_id")? != node {
            return Err(refused("route.plan_unsupported"));
        }
        let name = format!("probe-{i}");
        steps.push(step(
            name.clone(),
            0,
            "route.probe",
            &published,
            60_000,
            60_000,
        ));
        probes.push(name);
    }
    steps.push(step(
        "cutover".into(),
        0,
        "route.cutover",
        &probes,
        30_000,
        60_000,
    ));
    let mut after = phase_steps(
        &plan["retire"],
        node,
        "final",
        vec!["cutover".into()],
        &mut steps,
    )?;
    let mut withdraw = |part: String, action: &str, budget| {
        let name = format!("withdraw-{node}-{part}");
        steps.push(step(name.clone(), node, action, &after, budget, 15_000));
        after = vec![name];
    };
    withdraw("caddy".into(), "config.apply", 180_000);
    for i in 0..cleanup(plan, node)?.len() {
        withdraw(format!("leaf-{i}"), "file.ensure", 60_000);
        withdraw(format!("copy-{i}"), "file.ensure", 60_000);
    }
    withdraw("check".into(), "http.probe", 60_000);
    steps.push(step(
        format!("sibling-{node}"),
        0,
        "route.probe",
        &after,
        60_000,
        60_000,
    ));
    Ok(steps)
}

fn output<'a>(outputs: &'a Outputs, name: &str) -> laravel::Result<&'a str> {
    outputs
        .get(name)
        .and_then(|row| row.output.as_deref())
        .ok_or_else(|| refused("route.output_missing"))
}

fn read_output(outputs: &Outputs, name: &str) -> laravel::Result<Value> {
    serde_json::from_str(output(outputs, name)?).map_err(|_| refused("route.read_invalid"))
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && (s.as_bytes()[0].is_ascii_lowercase() || s.starts_with('_'))
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

fn owner(outputs: &Outputs, name: &str) -> laravel::Result<(String, String, String)> {
    let v = read_output(outputs, name)?;
    if v["state"] == "absent" {
        return Err(refused("route.account_missing"));
    }
    let valid = |v: &Value| v.as_str().is_some_and(valid_name);
    let home = v["home"]
        .as_str()
        .filter(|s| s.starts_with('/') && !s.contains(['\n', '\0']));
    if v["state"] != "present"
        || !valid(&v["user"])
        || !valid(&v["group"])
        || v["gid"].as_i64().is_none()
        || home.is_none()
    {
        return Err(refused("route.account_invalid"));
    }
    let path = home
        .unwrap_or_default()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    Ok((
        string(&v, "user")?.into(),
        string(&v, "group")?.into(),
        format!("/{path}"),
    ))
}

pub(crate) fn check(plan: &Value, step: &Step, outputs: &Outputs) -> laravel::Result<String> {
    let node = one_node(plan)?;
    match step.action.as_str() {
        "account.check" => {
            for source in &step.after {
                owner(outputs, source)?;
            }
            Ok(format!("accounts resolved on node {node}"))
        }
        "trust.check" => {
            let [source] = step.after.as_slice() else {
                return Err(refused("route.read_invalid"));
            };
            let answer = read_output(outputs, source)?;
            if answer["state"] == "absent" {
                return Ok(format!("no trust anchor on node {node} yet"));
            }
            let phase = if step.name.starts_with("lasting-") {
                "retire"
            } else {
                "publish"
            };
            if answer["state"] != "present"
                || answer["sha256"] != digest(string(&plan[phase], "root_certificate")?)
            {
                return Err(refused("route.trust_rotation"));
            }
            Ok(format!("node {node} trusts the root"))
        }
        _ => Err(refused("route.step_unknown")),
    }
}

fn file_guard(outputs: &Outputs, step: &str) -> laravel::Result<Option<String>> {
    let answer = read_output(outputs, step)?;
    match answer["state"].as_str() {
        Some("absent") => Ok(None),
        Some("present") => Ok(answer["sha256"]
            .as_str()
            .filter(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .map(str::to_owned)),
        _ => Err(refused("route.read_invalid")),
    }
}

fn owned(user: &str, group: &str, mode: &str) -> Value {
    json!({"user":user,"group":group,"mode":mode})
}

fn file(path: &str, content: &str, guard: Option<String>, owner: Value) -> Value {
    let mut value = json!({"path":path,"content":{"blob":{"content":content}},"owner":owner});
    if let Some(from) = guard {
        value["from_sha256"] = json!(from);
    }
    value
}

fn apply(part: &str, files: Vec<Value>, validators: Vec<Value>, units: Vec<Value>) -> Value {
    json!({"lock":"/etc/caddy/.orbit-publish.lock","recovery_dir":format!("/var/lib/orbit/executor/config-recovery/{part}"),
        "files":files,"validators":validators,"units":units})
}

fn caddy(content: &str, guard: Option<String>) -> Value {
    apply(
        "caddy",
        vec![file(CADDY, content, guard, owned("root", "caddy", "0640"))],
        vec![json!({"kind":"caddy","config":CADDY,"user":"caddy"})],
        vec![json!({"unit":"caddy.service","load":"reload"})],
    )
}

fn parsed_index(part: &str) -> laravel::Result<usize> {
    part.parse().map_err(|_| refused("route.step_unknown"))
}

fn lookup<'a>(object: &'a Value, key: &str, i: usize) -> laravel::Result<&'a Value> {
    array(object, key)?
        .get(i)
        .ok_or_else(|| refused("route.plan_invalid"))
}

fn valid_domain(domain: &str) -> bool {
    domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

fn leaf_paths(leaf: &Value) -> laravel::Result<(&str, &str, &str)> {
    let s = scope(leaf)?;
    let directory = string(leaf, "directory")?;
    let target = string(leaf, "target")?;
    let version = target
        .strip_prefix("versions/")
        .ok_or_else(|| refused("route.plan_invalid"))?;
    if version.len() != 16
        || !version
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || directory != format!("{CERTS}/{s}/{target}")
        || leaf["current"] != format!("{CERTS}/{s}/current")
        || !valid_domain(string(leaf, "domain")?)
    {
        return Err(refused("route.plan_invalid"));
    }
    Ok((s, directory, target))
}

fn leaf_install(
    leaf: &Value,
    kind: &str,
    i: usize,
    account: &(String, String, String),
    outputs: &Outputs,
) -> laravel::Result<Value> {
    let (scope, directory, target) = leaf_paths(leaf)?;
    let (user, group, home) = account;
    let copy = format!("{}/.orbit/certificates/{scope}", home.trim_end_matches('/'));
    let cert = || -> laravel::Result<&str> {
        let pem = output(outputs, &format!("sign-{i}"))?;
        let begin = "-----BEGIN CERTIFICATE-----";
        let rest = pem
            .strip_prefix(begin)
            .ok_or_else(|| refused("route.signed_certificate_missing"))?;
        let len = rest.find(begin).unwrap_or(rest.len());
        Ok(&pem[..begin.len() + len])
    };
    Ok(match kind {
        "cert" => {
            json!({"state":"file","path":format!("{directory}/cert.pem"),"content":{"blob":{"content":cert()?}},"owner":owned("root","caddy","0644")})
        }
        "current" => {
            json!({"state":"link","path":leaf["current"],"target":target,"user":"root","group":"root"})
        }
        step if ACCOUNT_LEAF_DIRECTORIES.contains(&step) => {
            account_leaf_directory(step, home, scope, target, user, group)?
        }
        "key" => {
            json!({"state":"file","path":format!("{copy}/{target}/key.pem"),"source_path":format!("{directory}/key.pem"),"owner":owned(user,group,"0600")})
        }
        "copy" => {
            json!({"state":"file","path":format!("{copy}/{target}/cert.pem"),"content":{"blob":{"content":cert()?}},"owner":owned(user,group,"0600")})
        }
        "copylink" => {
            json!({"state":"link","path":format!("{copy}/current"),"target":target,"user":user,"group":group})
        }
        _ => return Err(refused("route.step_unknown")),
    })
}

fn account_source(plan: &Value, node: i64, checks: &str, index: usize) -> laravel::Result<String> {
    // Use exactly the edge used by this phase's account check, including a
    // retire-only account when the two phase account lists differ.
    preflight(plan, node)?
        .into_iter()
        .find(|step| step.name == format!("{checks}-{node}-accounts"))
        .and_then(|step| step.after.get(index).cloned())
        .ok_or_else(|| refused("route.plan_invalid"))
}

fn pool(plan: &Value, i: usize) -> laravel::Result<(&str, &str, Value)> {
    let f = lookup(plan, "php_files", i)?;
    let path = string(f, "path")?;
    let unit = string(lookup(plan, "php_reloads", i)?, "unit")?;
    let shared = path
        .strip_prefix("/etc/php/")
        .and_then(|s| s.strip_suffix("/fpm/pool.d/orbit-scopes.conf"));
    let (version, expected, validator) = if let Some(v) = shared {
        if unit != format!("php{v}-fpm.service") {
            return Err(refused("route.plan_unsupported"));
        }
        (
            v,
            json!([format!("/usr/sbin/php-fpm{v}"), "-t"]),
            json!({"kind":"php-fpm","version":v}),
        )
    } else {
        let user = path
            .strip_prefix("/etc/orbit/php-fpm/")
            .and_then(|s| s.strip_suffix("/generated/pool.conf"))
            .filter(|s| valid_name(s))
            .ok_or_else(|| refused("route.plan_unsupported"))?;
        let version = unit
            .strip_prefix(&format!("orbit-{user}-php"))
            .and_then(|s| s.strip_suffix("-fpm.service"))
            .ok_or_else(|| refused("route.plan_unsupported"))?;
        let dir = format!("/etc/orbit/php-fpm/{user}/generated");
        let conf = format!("{dir}/php-fpm.conf");
        let scan = format!("/etc/php/{version}/fpm/conf.d");
        (
            version,
            json!([
                "/usr/bin/env",
                format!("PHP_INI_SCAN_DIR={scan}:{dir}"),
                format!("/usr/sbin/php-fpm{version}"),
                "-t",
                "--fpm-config",
                conf
            ]),
            json!({"kind":"php-fpm","version":version,"fpm_config":conf,"ini_scan_dir":[scan,dir]}),
        )
    };
    let (major, minor) = version
        .split_once('.')
        .ok_or_else(|| refused("route.plan_unsupported"))?;
    if major.len() != 1
        || !(1..=2).contains(&minor.len())
        || !major
            .bytes()
            .chain(minor.bytes())
            .all(|b| b.is_ascii_digit())
        || lookup(plan, "php_tests", i)?["argv"] != expected
    {
        return Err(refused("route.plan_unsupported"));
    }
    Ok((path, unit, validator))
}

fn pool_apply(
    phase: &Value,
    prefix: &str,
    node: i64,
    reload: bool,
    group: &str,
    home: &str,
    outputs: &Outputs,
) -> laravel::Result<Value> {
    let mut files = vec![];
    let mut validators = vec![];
    let mut units = vec![];
    for (i, f) in array(phase, "php_files")?.iter().enumerate() {
        let (path, unit, validator) = pool(phase, i)?;
        let content = string(f, "content")?
            .replace("__ORBIT_NODE_GROUP__", group)
            .replace("/__ORBIT_NODE_HOME__", home.trim_end_matches('/'));
        let guard = if reload {
            Some(digest(&content))
        } else {
            file_guard(outputs, &format!("{prefix}-{node}-read-pool-{i}"))?
        };
        files.push(file(path, &content, guard, owned("root", "root", "0644")));
        validators.push(validator);
        if reload {
            units.push(json!({"unit":unit,"load":"reload"}));
        }
    }
    Ok(apply(
        if reload {
            "pool-reload"
        } else {
            "pool-install"
        },
        files,
        validators,
        units,
    ))
}

/// The fresh catalog render is captured by the worker under the publication hold.
/// The step output also binds the old name to this attempt for the admin readback.
pub(crate) fn current(plan: &Value, fresh: &Value, old_domain: &str) -> laravel::Result<String> {
    if !valid_domain(old_domain) {
        return Err(refused("route.plan_invalid"));
    }
    for phase in ["publish", "retire"] {
        if array(&plan[phase], "caddy")? != array(&fresh[phase], "caddy")? {
            return Err(refused("route.publication_stale"));
        }
    }
    Ok(json!({"old_domain":old_domain}).to_string())
}

pub(crate) fn input(
    plan: &Value,
    step: &Step,
    outputs: &Outputs,
) -> laravel::Result<Option<Value>> {
    let node = one_node(plan)?;
    if node != step.node_id {
        return Err(refused("route.step_unknown"));
    }
    if let Some(i) = step.name.strip_prefix("csr-") {
        let leaf = lookup(plan, "leaves", parsed_index(i)?)?;
        let (_, dir, _) = leaf_paths(leaf)?;
        return Ok(Some(
            json!({"directory":dir,"key":format!("{dir}/key.pem"),"user":"root","group":"caddy","directory_mode":"0750","key_mode":"0640","subject":"/CN=Orbit","domain":leaf["domain"]}),
        ));
    }
    let mut parts = step.name.splitn(3, '-');
    let prefix = parts.next().unwrap_or_default();
    if parts.next() != Some(node.to_string().as_str()) {
        return Err(refused("route.step_unknown"));
    }
    let part = parts.next().ok_or_else(|| refused("route.step_unknown"))?;
    let (phase, checks) = match prefix {
        "site" => (&plan["publish"], "site"),
        "lasting" | "final" | "withdraw" => (&plan["retire"], "lasting"),
        _ => return Err(refused("route.step_unknown")),
    };
    let account = |i| owner(outputs, &account_source(plan, node, checks, i)?);
    let content = || string(&phase["caddy"][0], "content");
    let (kind, idx) = part.split_once('-').unwrap_or((part, ""));
    let index = || parsed_index(idx);
    let value = if prefix == "withdraw" {
        match kind {
            "caddy" => caddy(content()?, Some(digest(content()?))),
            "check" => {
                let current = read_output(outputs, "current")?;
                let old = string(&current, "old_domain")?;
                if !valid_domain(old) {
                    return Err(refused("route.plan_invalid"));
                }
                json!({"url":"http://127.0.0.1:2019/config/","budget_ms":5000,"lacks":[format!("\"{old}\"")]})
            }
            "leaf" | "copy" => {
                let scopes = cleanup(plan, node)?;
                let scope = scopes
                    .get(index()?)
                    .ok_or_else(|| refused("route.plan_invalid"))?;
                let base = if kind == "leaf" {
                    CERTS.into()
                } else {
                    format!(
                        "{}/.orbit/certificates",
                        account(0)?.2.trim_end_matches('/')
                    )
                };
                json!({"state":"absent","path":format!("{base}/{scope}"),"recursive":true})
            }
            _ => return Err(refused("route.step_unknown")),
        }
    } else {
        match kind {
            "account" => {
                json!({"user":accounts(phase,node)?.get(index()?).ok_or_else(||refused("route.plan_invalid"))?})
            }
            "trust" => {
                json!({"state":"present","name":TRUST_NAME,"certificate":{"blob":{"content":string(phase,"root_certificate")?}},"owner":owned("root","root","0644")})
            }
            "read" | "unlink" => {
                let path = match idx {
                    "trust" => TRUST_PATH,
                    "caddy" => CADDY,
                    pool_part => {
                        pool(
                            phase,
                            parsed_index(
                                pool_part
                                    .strip_prefix("pool-")
                                    .ok_or_else(|| refused("route.step_unknown"))?,
                            )?,
                        )?
                        .0
                    }
                };
                if kind == "read" {
                    json!({"path":path})
                } else {
                    let read = read_output(outputs, &format!("{prefix}-{node}-read-{idx}"))?;
                    if read["state"] != "present" || read["type"] != "symlink" {
                        return Ok(None);
                    }
                    json!({"state":"absent","path":path})
                }
            }
            "caddy" => caddy(
                content()?,
                file_guard(outputs, &format!("{prefix}-{node}-read-caddy"))?,
            ),
            "link" => {
                let link = lookup(phase, "links", index()?)?;
                let users = accounts(phase, node)?;
                let who = string(link, "owner")?;
                let (user, group, _) = account(
                    users
                        .iter()
                        .position(|u| *u == who)
                        .ok_or_else(|| refused("route.plan_invalid"))?,
                )?;
                json!({"state":"link","path":string(link,"path")?,"target":string(link,"target")?,"user":user,"group":group})
            }
            "pools" | "reload" => {
                let (_, group, home) = account(0)?;
                pool_apply(
                    phase,
                    prefix,
                    node,
                    kind == "reload",
                    &group,
                    &home,
                    outputs,
                )?
            }
            "unit" => {
                json!({"unit":pool(phase,index()?)?.1,"enabled":true,"state":"running","budget_ms":30000})
            }
            step if matches!(step, "cert" | "current" | "key" | "copy" | "copylink")
                || ACCOUNT_LEAF_DIRECTORIES.contains(&step) =>
            {
                leaf_install(
                    lookup(phase, "leaves", index()?)?,
                    kind,
                    index()?,
                    &account(0)?,
                    outputs,
                )?
            }
            _ => return Err(refused("route.step_unknown")),
        }
    };
    Ok(Some(value))
}

/// The shared renderer supplies the live Node's site names and WireGuard address.
pub(crate) fn sibling_probe(
    domains: &[String],
    address: Option<&str>,
    old: &str,
    new: &str,
) -> laravel::Result<Option<Value>> {
    let domain = domains
        .iter()
        .map(String::as_str)
        .filter(|s| *s != old && *s != new && !s.starts_with("*."))
        .min();
    let Some(domain) = domain else {
        return Ok(None);
    };
    let address = address
        .filter(|s| !s.is_empty())
        .ok_or_else(|| refused("route.probe_failed"))?;
    Ok(Some(json!({"address":address,"domain":domain})))
}

/// Settle the two Route rows on a failed step, in the engine's terminal
/// transaction. A refused fresh-render check has performed no Route mutation.
pub(crate) async fn failure(
    tx: &mut AnyTransaction<'_>,
    intent: &Value,
    name: &str,
    reason: &str,
) -> laravel::Result<Value> {
    let source = id(intent, "route_id")?;
    let replacement = id(intent, "result_route_id")?;
    if name == "current" {
        return Ok(json!({"error_code":reason,"failed_step":"Check the Route Nodes"}));
    }
    let retired = tx
        .query("select count(*) from routes where id=? and status='retiring'")
        .bind(source)
        .scalar::<i64>()
        .await?
        == Some(1);
    let (label, code) = match (retired, name.split('-').next()) {
        (true, _) => ("Withdraw the old site", "route.withdraw_failed"),
        (_, Some("site" | "lasting")) => ("Install cert, publish site", "route.publish_failed"),
        (_, Some("csr")) => (
            "Make a CSR on the Node",
            "app-dev.certificate_request_failed",
        ),
        (_, Some("sign")) => ("Sign the CSR", "app-dev.certificate_sign_failed"),
        (_, Some("probe")) => ("Probe the site over TLS", "route.probe_failed"),
        (_, Some("cutover")) => ("Move private DNS", "private_dns.publication_failed"),
        _ => return Err(refused("route.step_unknown")),
    };
    if retired {
        tx.query("update routes set replaces_route_id=null, replacement_step=null, updated_at=CURRENT_TIMESTAMP
            where id=? and status='active'").bind(replacement).update().await?;
        tx.query("update routes set failed_step=?, error_code=?, updated_at=CURRENT_TIMESTAMP where id=?")
            .bind(label).bind(code).bind(source).update().await?;
    } else {
        tx.query("update routes set status='failed', failed_step=?, error_code=?, updated_at=CURRENT_TIMESTAMP where id=?")
            .bind(label).bind(code).bind(replacement).update().await?;
    }
    Ok(json!({"error_code":code,"failed_step":label}))
}

#[cfg(test)]
#[path = "../tests/route_update/operation.rs"]
mod tests;
