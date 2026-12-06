//! Signed engine withdrawal of one private secondary web-root Route.
use crate::route_engine::{Outputs, Step};
use laravel::{Result, db::AnyTransaction};
use orbit_executor_core::action::Action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

const CADDY: &str = "/etc/caddy/Caddyfile";
const RECORDS: &str = "/etc/dnsmasq.d/orbit-records.conf";
const CATALOG: &str = "/var/lib/orbit/private-dns/catalog.json";
const CERTS: &str = "/etc/caddy/orbit-certificates";
const CONFLICT: &str = "owned_revision_conflict";

fn error(code: &str) -> laravel::Error {
    laravel::abort_with(409, code.to_owned())
}
fn invalid() -> laravel::Error {
    error("route.withdrawal_unsupported")
}
fn list<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v[key].as_array().ok_or_else(invalid)
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().ok_or_else(invalid)
}
fn id(v: &Value) -> Result<i64> {
    v.as_i64().filter(|n| *n > 0).ok_or_else(invalid)
}
fn digest(bytes: &str) -> String {
    hex::encode(Sha256::digest(bytes.as_bytes()))
}
fn hash(v: &Value, key: &str) -> Result<String> {
    let s = string(v, key)?;
    if s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(s.to_owned())
    } else {
        Err(invalid())
    }
}
fn valid_domain(s: &str) -> bool {
    s.contains('.')
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}
fn require_empty(plan: &Value, keys: &[&str]) -> Result<()> {
    for k in keys {
        if !list(plan, k)?.is_empty() {
            return Err(invalid());
        }
    }
    Ok(())
}
/// One serving node. Site and leaf cleanup may independently contribute the same ID.
struct Withdrawal<'a> {
    node: i64,
    domain: &'a str,
    account: &'a str,
    caddy: &'a str,
    guard: &'a Value,
    dns: &'a [Value],
    guards: &'a Value,
    leaves: BTreeSet<&'a str>,
}
impl<'a> Withdrawal<'a> {
    fn from(input: &'a Value) -> Result<Self> {
        let p = &input["route_lifecycle"]["plan"];
        if input["route_private_development"] != true
            || input["offline"] != false
            || p["offline"] != false
            || !input["production_control"].is_null()
        {
            return Err(invalid());
        }
        require_empty(
            p,
            &["lan_remove", "ingress_close", "lan_absent", "answer_nodes"],
        )?;
        require_empty(
            &p["retire"],
            &["url_lines", "env_files", "lan", "acl", "links"],
        )?;
        // The worked example has static web roots. Pool changes require a tested failure-only caddyback edge.
        require_empty(
            &p["pools"],
            &["site_nodes", "php_files", "php_tests", "php_reloads"],
        )?;
        let [route] = list(&input["route_removal"], "routes")?.as_slice() else {
            return Err(invalid());
        };
        let rid = id(&input["route_id"])?;
        let domain = string(route, "domain")?;
        if route["route_id"] != rid || !route["replacement_of"].is_null() || !valid_domain(domain) {
            return Err(invalid());
        }
        let nodes = list(p, "retire_nodes")?
            .iter()
            .map(id)
            .collect::<Result<BTreeSet<_>>>()?;
        let node = *nodes
            .first()
            .filter(|_| nodes.len() == 1)
            .ok_or_else(invalid)?;
        let [member] = list(&input["route_removal"], "nodes")?.as_slice() else {
            return Err(invalid());
        };
        if member["node_id"] != node {
            return Err(invalid());
        }
        require_empty(member, &["production_instance_ids"])?;
        let key = node.to_string();
        let account = string(&p["nodes"][&key], "account")?;
        let name_char = |b: u8| b.is_ascii_lowercase() || b == b'_';
        if !account.as_bytes().first().is_some_and(|b| name_char(*b))
            || account.len() > 32
            || !account
                .bytes()
                .all(|b| name_char(b) || b.is_ascii_digit() || b == b'-')
        {
            return Err(invalid());
        }
        let [site] = list(&p["retire"], "caddy")?.as_slice() else {
            return Err(invalid());
        };
        if site["node_id"] != node {
            return Err(invalid());
        }
        let caddy = string(site, "content")?;
        let guards = &input["route_guards"];
        let guard = &guards[&key];
        if hash(guard, "caddy")? != digest(string(guard, "caddy_content")?)
            || string(guard, "php_versions")? != string(guard, "php_versions_after")?
        {
            return Err(invalid());
        }
        let mut leaves = BTreeSet::new();
        for row in list(p, "cleanup")? {
            let leaf = &row["leaf"];
            let scope = string(leaf, "scope")?;
            if row["node_id"] != node || leaf["user"] != account || scope != format!("route-{rid}")
            {
                return Err(invalid());
            }
            leaves.insert(scope);
        }
        let dns = list(p, "dns")?.as_slice();
        let held = list(input, "node_ids")?;
        if !held.contains(&json!(node)) {
            return Err(invalid());
        }
        let mut vpns = BTreeSet::new();
        for row in dns {
            let vpn = id(&row["node_id"])?;
            if !held.contains(&json!(vpn)) || !vpns.insert(vpn) {
                return Err(invalid());
            }
            let prior = &guards[vpn.to_string()];
            hash(prior, "records")?;
            hash(prior, "catalog_file")?;
            string(row, "records")?;
            serde_json::from_str::<Value>(string(row, "catalog")?).map_err(|_| invalid())?;
        }
        Ok(Self {
            node,
            domain,
            account,
            caddy,
            guard,
            dns,
            guards,
            leaves,
        })
    }
}

fn step(
    name: String,
    node: i64,
    action: &str,
    after: Vec<String>,
    budget: i64,
    resend: i64,
) -> Step {
    Step {
        name,
        node_id: node,
        action: action.to_owned(),
        target: if node == 0 {
            "gateway".to_owned()
        } else {
            node.to_string()
        },
        after,
        budget_ms: budget,
        resend_ms: resend,
    }
}
pub(crate) fn build(plan: &Value) -> Result<Vec<Step>> {
    let w = Withdrawal::from(plan)?;
    // Refuse a plan that changes any site besides the retiring one before a DNS order can be sent.
    let before = string(w.guard, "caddy_content")?;
    compose(&w, before)?;
    let n = w.node;
    let mut steps = Vec::new();
    let mut identities = Vec::new();
    if !w.leaves.is_empty() {
        let account = format!("account-{n}");
        let identity = format!("identity-{n}");
        steps.push(step(
            account.clone(),
            n,
            Action::AccountRead.name(),
            vec![],
            60_000,
            10_000,
        ));
        steps.push(step(
            identity.clone(),
            0,
            "route.guard",
            vec![account],
            30_000,
            5_000,
        ));
        identities.push(identity);
    }
    let mut applied = Vec::new();
    for (index, row) in w.dns.iter().enumerate() {
        let vpn = id(&row["node_id"])?;
        let mut unlinks = Vec::new();
        for file in ["records", "catalog"] {
            let read = format!("dnsread-{index}-{file}");
            let unlink = format!("dnsunlink-{index}-{file}");
            steps.push(step(
                read.clone(),
                vpn,
                Action::FileRead.name(),
                vec![],
                60_000,
                10_000,
            ));
            let mut after = vec![read];
            after.extend(identities.iter().cloned());
            steps.push(step(
                unlink.clone(),
                vpn,
                Action::FileEnsure.name(),
                after,
                60_000,
                10_000,
            ));
            unlinks.push(unlink);
        }
        let apply = format!("dns-{index}");
        steps.push(step(
            apply.clone(),
            vpn,
            Action::ConfigApply.name(),
            unlinks,
            120_000,
            20_000,
        ));
        applied.push(apply);
    }
    let after = if applied.is_empty() {
        identities.clone()
    } else {
        steps.push(step(
            "grace".into(),
            0,
            "route.dns_grace",
            applied,
            60_000,
            5_000,
        ));
        vec!["grace".into()]
    };
    let read = format!("caddyread-{n}");
    let guard = format!("guard-{n}");
    let unlink = format!("caddyunlink-{n}");
    let withdraw = format!("withdraw-{n}");
    let poll = format!("poll-{n}");
    steps.push(step(
        read.clone(),
        n,
        Action::FileRead.name(),
        after,
        60_000,
        10_000,
    ));
    let mut guard_deps = vec![read];
    guard_deps.extend(identities);
    steps.push(step(
        guard.clone(),
        0,
        "route.guard",
        guard_deps,
        30_000,
        5_000,
    ));
    steps.push(step(
        unlink.clone(),
        n,
        Action::FileEnsure.name(),
        vec![guard],
        60_000,
        10_000,
    ));
    steps.push(step(
        withdraw.clone(),
        n,
        Action::ConfigApply.name(),
        vec![unlink],
        600_000,
        30_000,
    ));
    steps.push(step(
        poll.clone(),
        n,
        Action::HttpProbe.name(),
        vec![withdraw],
        60_000,
        10_000,
    ));
    let mut last = Vec::new();
    for index in 0..w.leaves.len() {
        for prefix in ["leaf", "leafhome"] {
            let leaf = format!("{prefix}-{n}-{index}");
            steps.push(step(
                leaf.clone(),
                n,
                Action::FileEnsure.name(),
                vec![poll.clone()],
                60_000,
                10_000,
            ));
            last.push(leaf);
        }
    }
    if last.is_empty() {
        last.push(poll)
    }
    steps.push(step(
        format!("sibling-{n}"),
        0,
        "route.probe",
        last,
        60_000,
        5_000,
    ));
    Ok(steps)
}

fn output<'a>(outputs: &'a Outputs, name: &str) -> Result<&'a str> {
    outputs
        .get(name)
        .and_then(|row| row.output.as_deref())
        .ok_or_else(|| error("route.receipt_missing"))
}
fn receipt(outputs: &Outputs, name: &str) -> Result<Value> {
    serde_json::from_str(output(outputs, name)?).map_err(|_| error("route.invalid_receipt"))
}
enum FileRead {
    Absent,
    Link,
    File(String),
    Other,
}
fn read(outputs: &Outputs, name: &str) -> Result<FileRead> {
    let v = receipt(outputs, name)?;
    match (v["state"].as_str(), v["type"].as_str()) {
        (Some("absent"), _) => Ok(FileRead::Absent),
        (Some("present"), Some("file")) => Ok(FileRead::File(hash(&v, "sha256")?)),
        (Some("present"), Some("symlink")) => Ok(FileRead::Link),
        (Some("present"), _) => Ok(FileRead::Other),
        _ => Err(error("route.invalid_receipt")),
    }
}
fn account_home(outputs: &Outputs, n: i64) -> Result<String> {
    let a = receipt(outputs, &format!("account-{n}"))?;
    if a["state"] != "present" {
        return Err(error("account.absent"));
    }
    let home = string(&a, "home")?;
    if !home.starts_with('/')
        || home.contains("..")
        || a["gid"].as_u64().is_none()
        || a["group"].as_str().is_none()
    {
        return Err(error("route.invalid_receipt"));
    }
    Ok(home.trim_end_matches('/').to_owned())
}
fn path(name: &str) -> Result<&'static str> {
    match name {
        "records" => Ok(RECORDS),
        "catalog" => Ok(CATALOG),
        _ => Err(invalid()),
    }
}
fn unlink(read: FileRead, path: &str) -> Result<Option<Value>> {
    match read {
        FileRead::Link => Ok(Some(json!({"path":path,"state":"absent"}))),
        FileRead::File(_) | FileRead::Absent => Ok(None),
        FileRead::Other => Err(error(CONFLICT)),
    }
}
fn file(path: &str, content: &str, from: Option<String>, group: &str, mode: &str) -> Value {
    json!({"path":path,"content":{"blob":{"content":content}},"from_sha256":from,"owner":{"user":"root","group":group,"mode":mode}})
}
pub(crate) fn canonical_catalog(value: &mut Value) {
    match value {
        Value::Array(a) if a.is_empty() => *value = json!({}),
        Value::Array(a) => a.iter_mut().for_each(canonical_catalog),
        Value::Object(o) => o.values_mut().for_each(canonical_catalog),
        _ => (),
    }
}
fn dns_input(w: &Withdrawal, outputs: &Outputs, index: usize, op: i64) -> Result<Value> {
    let dns = w.dns.get(index).ok_or_else(invalid)?;
    let guard = &w.guards[id(&dns["node_id"])?.to_string()];
    let mut files = Vec::new();
    for (name, key) in [("records", "records"), ("catalog", "catalog_file")] {
        let mut content = string(dns, name)?.to_owned();
        let observed = read(outputs, &format!("dnsread-{index}-{name}"))?;
        let from = match observed {
            FileRead::Link => None,
            FileRead::File(d) => {
                if name == "catalog" {
                    let mut catalog: Value =
                        serde_json::from_str(&content).map_err(|_| invalid())?;
                    canonical_catalog(&mut catalog);
                    catalog.sort_all_objects();
                    let canonical = format!("{catalog}\n");
                    if digest(&canonical) == d {
                        content = canonical;
                    }
                }
                let allowed = d == digest(&content)
                    || d == hash(guard, key)?
                    || (name == "catalog"
                        && ["catalog", "catalog_swamp"]
                            .iter()
                            .any(|k| guard[*k].as_str() == Some(d.as_str())));
                if !allowed {
                    return Err(error(CONFLICT));
                }
                Some(d)
            }
            FileRead::Absent | FileRead::Other => return Err(error(CONFLICT)),
        };
        files.push(file(path(name)?, &content, from, "root", "0644"));
    }
    Ok(
        json!({"lock":"/run/lock/orbit-dnsmasq.lock","recovery_dir":format!("/var/lib/orbit/executor/recovery/operation-{op}/dns-{index}"),
        "files":files,"validators":[{"kind":"dnsmasq","conf_file":"/etc/dnsmasq.conf","conf_dir":"/etc/dnsmasq.d","skip_suffixes":[".dpkg-dist",".dpkg-old",".dpkg-new"]}],
        "units":[{"unit":"dnsmasq.service","load":"restart"},{"unit":"orbit-private-dns.service","load":"restart"}]}),
    )
}
pub(crate) fn input(plan: &Value, step: &Step, outputs: &Outputs) -> Result<Option<Value>> {
    let w = Withdrawal::from(plan)?;
    let n = w.node;
    let parts: Vec<_> = step.name.split('-').collect();
    let value = match parts.as_slice() {
        ["account", _] => json!({"user":w.account}),
        ["dnsread", _, what] => json!({"path":path(what)?}),
        ["dnsunlink", index, what] => {
            return unlink(
                read(outputs, &format!("dnsread-{index}-{what}"))?,
                path(what)?,
            );
        }
        ["dns", index] => dns_input(
            &w,
            outputs,
            index.parse().map_err(|_| invalid())?,
            id(&plan["operation_id"])?,
        )?,
        ["caddyread", _] => json!({"path":CADDY}),
        ["caddyunlink", _] => return unlink(read(outputs, &format!("caddyread-{n}"))?, CADDY),
        ["withdraw", _] => {
            let op = id(&plan["operation_id"])?;
            let guard = receipt(outputs, &format!("guard-{n}"))?;
            let content = string(&guard, "content")?;
            let from = if guard["sha256"].is_null() {
                None
            } else {
                Some(hash(&guard, "sha256")?)
            };
            json!({"lock":"/etc/caddy/.orbit-publish.lock","recovery_dir":format!("/var/lib/orbit/executor/recovery/operation-{op}/withdraw-{n}"),
                "files":[file(CADDY,content,from,"caddy","0640")],"validators":[{"kind":"caddy","config":CADDY,"user":"caddy"}],
                "units":[{"unit":"caddy.service","load":"reload"}]})
        }
        ["poll", _] => {
            json!({"url":"http://127.0.0.1:2019/config/","budget_ms":5000,"lacks":[format!("\"{}\"",w.domain)]})
        }
        [kind @ ("leaf" | "leafhome"), _, index] => {
            let scope = w
                .leaves
                .iter()
                .nth(index.parse().map_err(|_| invalid())?)
                .ok_or_else(invalid)?;
            let root = if *kind == "leafhome" {
                format!("{}/.orbit/certificates", account_home(outputs, n)?)
            } else {
                CERTS.to_owned()
            };
            json!({"state":"absent","recursive":true,"path":format!("{root}/{scope}")})
        }
        _ => return Err(invalid()),
    };
    Ok(Some(value))
}
pub(crate) fn wait_until(step: &Step, outputs: &Outputs) -> Result<Option<i64>> {
    if step.name != "grace" {
        return Ok(None);
    }
    let mut last = None;
    for name in &step.after {
        let t = outputs
            .get(name)
            .and_then(|s| s.done_ms)
            .filter(|v| *v > 0)
            .ok_or_else(|| error("route.dns_grace_failed"))?;
        last = Some(last.unwrap_or(0).max(t));
    }
    last.and_then(|t| t.checked_add(31_000))
        .map(Some)
        .ok_or_else(|| error("route.dns_grace_failed"))
}

pub(crate) fn identity(plan: &Value, outputs: &Outputs) -> Result<String> {
    let w = Withdrawal::from(plan)?;
    Ok(format!(
        "the account resolves: home {}",
        account_home(outputs, w.node)?
    ))
}

// A secondary removes complete rendered blocks. Check the names in a live top-level site address,
// including a renamed marker or a different scheme/port. Quoted braces and comments do not nest blocks.
pub(crate) fn serves(text: &str, domain: &str) -> bool {
    let mut depth = 0_i32;
    for line in text.lines() {
        let mut bare = String::new();
        let mut code = String::new();
        let mut quote = None;
        let mut escaped = false;
        for c in line.chars() {
            if let Some(q) = quote {
                code.push(c);
                if escaped {
                    escaped = false
                } else if c == '\\' {
                    escaped = true
                } else if c == q {
                    quote = None
                }
            } else if c == '#' && (code.is_empty() || code.ends_with(char::is_whitespace)) {
                break;
            } else {
                code.push(c);
                if c == '"' || c == '\u{60}' {
                    quote = Some(c)
                } else {
                    bare.push(c)
                }
            }
        }
        if depth == 0
            && let Some(addresses) = code.trim().strip_suffix('{')
            && !addresses.starts_with('(')
        {
            for address in addresses.split(|c: char| c == ',' || c.is_whitespace()) {
                let address = address.split_once("://").map_or(address, |(_, s)| s);
                let host = address.split(['/', ':']).next().unwrap_or("");
                if host.eq_ignore_ascii_case(domain) {
                    return true;
                }
            }
        }
        depth =
            (depth + bare.matches('{').count() as i32 - bare.matches('}').count() as i32).max(0);
    }
    false
}
fn pieces(content: &str) -> Result<Vec<&str>> {
    if !content.starts_with("# Managed by Orbit: Node Caddy build\n") || content.contains('\0') {
        return Err(error(CONFLICT));
    }
    let mut starts = vec![0];
    starts.extend(content.match_indices("\n# orbit: ").map(|(i, _)| i + 1));
    starts.push(content.len());
    Ok(starts.windows(2).map(|p| &content[p[0]..p[1]]).collect())
}
fn compose(w: &Withdrawal, live: &str) -> Result<String> {
    let before = pieces(string(w.guard, "caddy_content")?)?;
    let desired = pieces(w.caddy)?;
    let same = |a: &str, b: &str| a.trim_end_matches('\n') == b.trim_end_matches('\n');
    if !same(before[0], desired[0]) || serves(w.caddy, w.domain) {
        return Err(invalid());
    }
    let mut kept = desired[1..].to_vec();
    let mut retired = Vec::new();
    for block in &before[1..] {
        if let Some(at) = kept.iter().position(|b| same(b, block)) {
            kept.remove(at);
        } else if serves(block, w.domain) {
            retired.push(*block);
        } else {
            return Err(invalid());
        }
    }
    if !kept.is_empty() || retired.is_empty() {
        return Err(invalid());
    }
    let mut live = pieces(live)?
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for block in retired {
        if let Some(i) = live.iter().position(|b| same(b, block)) {
            let removed = live.remove(i);
            let strip = live[i - 1].trim_end_matches('\n').len();
            live[i - 1].truncate(strip);
            live[i - 1].push_str(&removed[removed.trim_end_matches('\n').len()..]);
        }
    }
    let composed = live.concat();
    if serves(&composed, w.domain) {
        return Err(error(CONFLICT));
    }
    Ok(composed)
}

/// For a plain file, the caller must supply a fresh feature observation: Some(bytes) after a
/// verified complete signed read, None only if the report explicitly lacks file.read_content.
pub(crate) fn guard(plan: &Value, outputs: &Outputs, live: Option<&str>) -> Result<String> {
    let w = Withdrawal::from(plan)?;
    let (from, content) = match read(outputs, &format!("caddyread-{}", w.node))? {
        FileRead::Link => (None, w.caddy.to_owned()),
        FileRead::File(d) => match live {
            Some(bytes) => (Some(digest(bytes)), compose(&w, bytes)?),
            None if d == hash(w.guard, "caddy")? || d == digest(w.caddy) => {
                (Some(d), w.caddy.to_owned())
            }
            None => return Err(error(CONFLICT)),
        },
        _ => return Err(error(CONFLICT)),
    };
    Ok(json!({"sha256":from,"content":content}).to_string())
}

/// Fetch Caddy's complete file on the core signed-read subject. The transport signs each call's
/// input, verifies the response subject, and returns the executor result line or None on a lost reply.
pub(crate) async fn read_caddy<F, Fut>(send: F) -> Result<String>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Value>>>,
{
    read_published_file(CADDY, send).await
}

pub(crate) async fn read_published_file<F, Fut>(path: &str, mut send: F) -> Result<String>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Value>>>,
{
    use base64::Engine as _;
    use std::time::Duration;
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut bytes = Vec::new();
    let mut revision = None;
    while let Some(left) = end.checked_duration_since(tokio::time::Instant::now()) {
        let offset = bytes.len();
        let request = json!({"path":path,"content":{"offset":offset,"length":32768}});
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(left.min(Duration::from_secs(4)), send(request)).await
        else {
            continue;
        };
        if line["status"] != "output" {
            break;
        }
        let v: Value = serde_json::from_str(string(&line, "stdout")?)
            .map_err(|_| error("route.withdraw_failed"))?;
        let piece = &v["content"];
        let chunk = base64::engine::general_purpose::STANDARD
            .decode(string(piece, "base64")?)
            .map_err(|_| error("route.withdraw_failed"))?;
        if v["state"] != "present"
            || v["type"] != "file"
            || piece["offset"] != offset as u64
            || piece["length"] != chunk.len() as u64
            || chunk.len() > 32768
        {
            break;
        }
        let size = v["size"]
            .as_u64()
            .ok_or_else(|| error("route.withdraw_failed"))?;
        let hash = hash(&v, "sha256")?;
        if revision.as_ref().is_some_and(|s| s != &hash) {
            bytes.clear();
            revision = None;
            continue;
        }
        revision = Some(hash.clone());
        bytes.extend(chunk);
        if bytes.len() as u64 == size && hex::encode(Sha256::digest(&bytes)) == hash {
            return String::from_utf8(bytes).map_err(|_| error("route.withdraw_failed"));
        }
        if offset == bytes.len() || bytes.len() as u64 >= size {
            bytes.clear();
            revision = None
        }
    }
    Err(error("route.withdraw_failed"))
}

/// Probe the live sibling selected from the current private site catalog with the Gateway's Orbit CA.
pub(crate) async fn probe_sibling(
    address: std::net::IpAddr,
    domain: &str,
    ca: &std::path::Path,
) -> Result<String> {
    use std::process::{Command, Stdio};
    if !valid_domain(domain) {
        return Err(error("route.probe_failed"));
    }
    let endpoint = std::net::SocketAddr::new(address, 443).to_string();
    let domain = domain.to_owned();
    let ca = ca.to_owned();
    tokio::task::spawn_blocking(move || {
        for attempt in 1..=3 {
            let status = Command::new("timeout")
                .args([
                    "5",
                    "openssl",
                    "s_client",
                    "-brief",
                    "-verify_return_error",
                    "-no-CApath",
                    "-no-CAstore",
                    "-CAfile",
                ])
                .arg(&ca)
                .args([
                    "-connect",
                    &endpoint,
                    "-servername",
                    &domain,
                    "-verify_hostname",
                    &domain,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|_| error("route.probe_failed"))?;
            if status.success() {
                return Ok(format!("verified {domain} at {address}"));
            }
            if attempt < 3 {
                std::thread::sleep(std::time::Duration::from_secs(1))
            }
        }
        Err(error("route.probe_failed"))
    })
    .await
    .map_err(|_| error("route.probe_failed"))?
}

/// Called in the same write transaction as the terminal operation update. Admission checked this
/// was a secondary. Refuse if it has since become an authoritative Route needed by an active Instance.
pub(crate) async fn project_success(tx: &mut AnyTransaction<'_>, plan: &Value) -> Result<Value> {
    let rid = id(&plan["route_id"])?;
    #[derive(laravel::db::FromRow)]
    struct Refusal {
        blocked: i64,
    }
    let row=tx.query("select case when exists(select 1 from websocket_app_targets ws where ws.route_id=r.id) then 2 when exists(select 1 from route_targets t join instances i on i.id=t.instance_id where t.route_id=r.id and i.status='active') then 1 else 0 end as blocked
            from routes r where r.id=? and r.status in ('active','activating') and r.web_root is null and exists(select 1 from route_targets t where t.route_id=r.id)")
        .bind(rid).select_one_as::<Refusal>().await?;
    match row.map(|r| r.blocked) {
        Some(2) => return Err(error("websocket.route_in_use")),
        Some(1) => return Err(error("route.target_conflict")),
        _ => (),
    }
    tx.query("update routes set status='retiring', sites_published=0 where id=?")
        .bind(rid)
        .statement()
        .await?;
    crate::route_publication::stage_deletion(tx, rid).await?;
    tx.query("delete from routes where id=?")
        .bind(rid)
        .statement()
        .await?;
    Ok(json!({"ready":true,"route_id":rid,"retained_on_nodes":[]}))
}
pub(crate) fn failure(step: &Step) -> (&'static str, &'static str) {
    match step.name.split('-').next() {
        Some("dns" | "dnsunlink" | "dnsread") => {
            ("Remove private DNS", "private_dns.publication_failed")
        }
        Some("grace") => ("Wait the DNS grace", "route.dns_grace_failed"),
        Some("sibling") => ("Check nothing is left", "route.removal_check_failed"),
        _ => ("Withdraw site, remove cert", "route.withdraw_failed"),
    }
}

#[cfg(test)]
#[path = "../route-destroy/tests/withdrawal.rs"]
mod tests;
