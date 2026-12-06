//! `node.base_inventory` on the executor (phase 1): the services and router profiles, read with typed, signed point reads over the
//! Node's NATS read subject and assembled here in the stock receipt's shape (`base_inventory_receipt.json`). Nothing on the
//! Node runs a program for it beyond what each read action itself does. Reads only; a missing file, unit or container is
//! an observation (`missing`), and a failed read is `read_error`, as the retired collector reported them.
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::EngineHandler;
use super::inventory_receipt;
use crate::{
    activity_http::gateway_db,
    engine::{
        self, TERMINAL, WRITER, change, claim, fail, now, now_ms, operation, request_read, state_of,
    },
};

const KIND: &str = "node.base_inventory";
pub(crate) const PLAN: &str = "node.base_inventory.executor.v1";
const SERVICES: &str = "services";
const ROUTER: &str = "router";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

const AGENT: &str = "/usr/local/bin/orbit-agent";
const SECRET: &str = "/etc/orbit/agent/secret";
const EXECUTOR: &str = "/usr/local/libexec/orbit-executor";
const AGENT_UNIT: &str = "orbit-agent.service";
const EXECUTOR_UNIT: &str = "orbit-executor.service";
const SYSCTL: &str = "/etc/sysctl.d/60-orbit-nonlocal-bind.conf";
/// The public files of every profile: their digests go in the receipt.
const COMMON_PUBLIC: &[&str] = &[
    AGENT,
    "/etc/orbit/agent/config.toml",
    "/etc/orbit/agent/ca.pem",
    "/etc/systemd/system/orbit-agent.service",
    "/etc/modprobe.d/orbit-no-sctp.conf",
    SYSCTL,
    "/etc/apt/apt.conf.d/20auto-upgrades",
    "/etc/apt/apt.conf.d/52orbit-unattended-upgrades",
    "/etc/apt/apt.conf.d/53orbit-reboot-due",
    "/etc/needrestart/conf.d/50-orbit.conf",
    "/usr/local/lib/orbit/reboot-due",
];
/// The services profile's further public files: the executor's and the WebSocket unit.
const SERVICES_PUBLIC: &[&str] = &[
    EXECUTOR,
    "/etc/orbit/executor/gateway.pub",
    "/etc/orbit/executor/node",
    "/etc/orbit/executor/enabled",
    "/etc/orbit/executor/restore-threads",
    "/etc/systemd/system/orbit-executor.service",
    "/etc/sudoers.d/orbit-executor-relay",
    "/etc/systemd/system/orbit-websocket.service",
];
/// The files of every profile whose metadata alone goes in the receipt.
const COMMON_METADATA: &[&str] = &[
    "/etc/orbit/agent",
    SECRET,
    "/root/.orbit/config.json",
    "/run/orbit-executor.sock",
];
const SERVICES_METADATA: &[&str] = &[
    "/usr/local/libexec",
    "/etc/orbit/executor",
    "/var/lib/orbit/executor",
    "/var/lib/orbit/executor/journal",
];
/// The router profile reads the executor binary's metadata only, as the retired collector's common files did.
const ROUTER_METADATA: &[&str] = &[EXECUTOR];
const COMMON_UNITS: &[&str] = &[
    AGENT_UNIT,
    EXECUTOR_UNIT,
    "apt-daily.timer",
    "apt-daily-upgrade.timer",
    "wg-quick@orbit.service",
];
const SERVICES_UNITS: &[&str] = &[
    "docker.service",
    "containerd.service",
    "orbit-websocket.service",
];
const ROUTER_UNITS: &[&str] = &[
    "caddy.service",
    "orbit-node-worker.service",
    "docker.service",
    "containerd.service",
    "incus.service",
    "dnsmasq.service",
    "systemd-resolved.service",
    "orbit-cluster-dns.service",
];
const POWERSYNC: &[&str] = &[
    "orbit-process-264-powersync-hauzer-dev",
    "orbit-process-265-powersync-mealou-dev",
    "orbit-process-267-powersync-mealou",
    "orbit-process-268-powersync-hauzer",
];
const SERVICES_ACTIVE: &[&str] = &[
    "postgresql*.service",
    "mysql*.service",
    "clickhouse*.service",
    "plausible*.service",
];
const ROUTER_ACTIVE: &[&str] = &[
    "php*-fpm.service",
    "orbit-process-*.service",
    "incus*.service",
    "orbit-*-dns*.service",
    "orbit-*-ingress*.service",
];
/// The router's Caddyfile, and the first line Orbit's Node Caddy build writes in it.
const CADDYFILE: &str = "/etc/caddy/Caddyfile";
const CADDY_HEADER: &str = "# Managed by Orbit: Node Caddy build";
/// The WireGuard interface every managed Node joins.
const WIREGUARD: &str = "orbit";
const PACKAGES: &[&str] = &["unattended-upgrades", "needrestart"];
const READ_ERROR: &str = "read_error";
const MISSING: &str = "missing";

/// `orbit-0.<n>.0`, the managed CLI release names: `n` from 1 with at most ten digits and no leading zero.
fn managed_cli(name: &str) -> bool {
    name.strip_prefix("orbit-0.")
        .and_then(|rest| rest.strip_suffix(".0"))
        .is_some_and(|n| {
            (1..=10).contains(&n.len())
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
}

fn managed_target(target: &str) -> bool {
    managed_cli(target.strip_prefix("/usr/local/bin/").unwrap_or(target))
}

/// The active database and analytics services the services profile lists.
fn active_name(name: &str) -> bool {
    ["postgresql", "mysql", "clickhouse", "plausible"]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(".service"))
                .is_some_and(|middle| {
                    middle
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(&b))
                })
        })
}

fn unit_chars(middle: &str) -> bool {
    !middle.is_empty()
        && middle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(&b))
}

/// The active services the router profile lists: PHP-FPM pools, Process units, Incus, and Orbit's DNS and ingress units.
fn router_active_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".service") else {
        return false;
    };
    let php = stem
        .strip_prefix("php")
        .and_then(|rest| rest.strip_suffix("-fpm"))
        .is_some_and(|version| {
            !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        });
    let process = stem.strip_prefix("orbit-process-").is_some_and(|rest| {
        rest.split_once('-').is_some_and(|(id, unit)| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && unit_chars(unit)
        })
    });
    let incus = stem
        .strip_prefix("incus")
        .is_some_and(|rest| rest.is_empty() || unit_chars(rest));
    // `orbit-<any>-dns<any>` or `orbit-<any>-ingress<any>`, as the collector's pattern: the marker may follow `orbit-` at once.
    let orbit = stem.strip_prefix("orbit-").is_some_and(|rest| {
        unit_chars(rest) && (rest.contains("-dns") || rest.contains("-ingress"))
    });
    php || process || incus || orbit
}

/// The canonical text of a value: object keys sorted at every depth, so the same state always hashes the same.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", Value::String(key.clone()), canonical(&fields[key])))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

fn sha256_hex(text: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(text.as_bytes()))
}

/// `orbit-process-<id>-<name>`, a Docker Process's container.
fn container_name(name: &str) -> bool {
    name.len() <= 100
        && name.strip_prefix("orbit-process-").is_some_and(|rest| {
            rest.split_once('-').is_some_and(|(id, slug)| {
                !id.is_empty()
                    && !id.starts_with('0')
                    && id.bytes().all(|b| b.is_ascii_digit())
                    && !slug.is_empty()
                    && slug
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
        })
}

/// The values of every `net.ipv4.ip_nonlocal_bind = 0|1` line, as the collector's multiline pattern read them.
fn sysctl_values(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "net.ipv4.ip_nonlocal_bind")
                .then(|| value.trim())
                .filter(|value| matches!(*value, "0" | "1"))
        })
        .collect()
}

/// An RFC 3339 time with microseconds and `Z`, from the clock in milliseconds.
fn rfc3339(ms: i64) -> String {
    laravel::time::Timestamp::from_millisecond(ms).map_or_else(
        |_| String::new(),
        |time| time.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
    )
}

/// The frozen intent PHP admitted: the expected public digests, the WebSocket port and the backing containers.
#[derive(Deserialize)]
struct Intent {
    node_id: i64,
    profile: String,
    expected: BTreeMap<String, String>,
    /// The services profile's WebSocket port; 0 for the router profile.
    #[serde(default)]
    websocket_port: u16,
    #[serde(default)]
    backing_containers: Vec<String>,
    /// `Crypt::encryptString` of `[operation, node, [current, pending|null]]`: the agent verifiers, never stored readable.
    verifiers: String,
}

struct Verifiers {
    current: String,
    pending: Option<String>,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn missing() -> Value {
    json!({"status": MISSING})
}

fn read_error() -> Value {
    json!({"status": READ_ERROR})
}

fn ok(mut fields: Value) -> Value {
    fields["status"] = json!("ok");
    fields
}

/// One failed or refused point read.
struct Unread;

struct Reader {
    operation: i64,
    node: i64,
    deadline_ms: i64,
    count: u32,
}

impl Reader {
    /// One signed point read; its `stdout` as JSON. A refusal, a failed read, a timeout or the end of the Operation's
    /// budget answers [`Unread`].
    async fn read(&mut self, action: &str, input: Value) -> Result<Value, Unread> {
        self.count += 1;
        let remaining = (self.deadline_ms - now_ms()).clamp(0, 8_000);
        if remaining == 0 {
            return Err(Unread);
        }
        let name = format!("inventory-{}", self.count);
        let line = tokio::time::timeout(
            Duration::from_millis(remaining as u64),
            request_read(self.operation, self.node, &name, action, input),
        )
        .await
        .map_err(|_| Unread)?
        .map_err(|_| Unread)?
        .ok_or(Unread)?;
        // A read that answers no output, such as a met `http.probe`, answers `applied`.
        if line["status"] == "applied" {
            return Ok(Value::Null);
        }
        if line["status"] != "output" {
            return Err(Unread);
        }
        line["stdout"]
            .as_str()
            .and_then(|stdout| serde_json::from_str(stdout).ok())
            .ok_or(Unread)
    }

    /// The bytes of one small file, read whole by `file.read`'s `content`. `None` when the path is absent.
    async fn content(&mut self, path: &str, limit: usize) -> Result<Option<Vec<u8>>, Unread> {
        let answer = self
            .read(
                "file.read",
                json!({"path": path, "content": {"offset": 0, "length": limit.min(32_768)}}),
            )
            .await?;
        if answer["state"] == "absent" {
            return Ok(None);
        }
        let bytes = answer["content"]["base64"]
            .as_str()
            .and_then(|text| STANDARD.decode(text).ok())
            .ok_or(Unread)?;
        Ok(Some(bytes))
    }
}

/// Names for numeric owners, from `/etc/passwd` and `/etc/group`; an unknown ID keeps its number, as the collector did.
struct Names {
    users: HashMap<u64, String>,
    groups: HashMap<u64, String>,
    user_rows: HashMap<String, (u64, u64)>,
    group_rows: HashMap<String, u64>,
}

impl Names {
    fn parse(passwd: &[u8], group: &[u8]) -> Self {
        let mut names = Self {
            users: HashMap::new(),
            groups: HashMap::new(),
            user_rows: HashMap::new(),
            group_rows: HashMap::new(),
        };
        for line in String::from_utf8_lossy(passwd).lines() {
            let fields: Vec<&str> = line.split(':').collect();
            if let [name, _, uid, gid, ..] = fields.as_slice()
                && let (Ok(uid), Ok(gid)) = (uid.parse::<u64>(), gid.parse::<u64>())
            {
                names.users.entry(uid).or_insert_with(|| (*name).to_owned());
                names
                    .user_rows
                    .entry((*name).to_owned())
                    .or_insert((uid, gid));
            }
        }
        for line in String::from_utf8_lossy(group).lines() {
            let fields: Vec<&str> = line.split(':').collect();
            if let [name, _, gid, ..] = fields.as_slice()
                && let Ok(gid) = gid.parse::<u64>()
            {
                names
                    .groups
                    .entry(gid)
                    .or_insert_with(|| (*name).to_owned());
                names.group_rows.entry((*name).to_owned()).or_insert(gid);
            }
        }
        names
    }

    fn user(&self, uid: u64) -> String {
        self.users
            .get(&uid)
            .cloned()
            .unwrap_or_else(|| uid.to_string())
    }

    fn group(&self, gid: u64) -> String {
        self.groups
            .get(&gid)
            .cloned()
            .unwrap_or_else(|| gid.to_string())
    }
}

fn kind(file_type: &str) -> &'static str {
    match file_type {
        "file" => "regular",
        "directory" => "directory",
        "symlink" => "symlink",
        "socket" => "socket",
        _ => "other",
    }
}

/// One `file.read` answer as the receipt's file observation: metadata, and for a public path the digest of a root-owned
/// plain file with `matches_intent` against the admitted digest.
fn file_observation(
    answer: &Value,
    public: bool,
    expected: Option<&String>,
    names: &Names,
) -> Value {
    if answer["state"] == "absent" {
        return missing();
    }
    let (Some(uid), Some(gid), Some(mode), Some(file_type)) = (
        answer["uid"].as_u64(),
        answer["gid"].as_u64(),
        answer["mode"].as_str(),
        answer["type"].as_str(),
    ) else {
        return read_error();
    };
    let mut entry = ok(json!({
        "owner": names.user(uid), "group": names.group(gid), "mode": mode, "type": kind(file_type),
    }));
    if public {
        entry["digest"] = match answer["sha256"].as_str() {
            Some(sha) if file_type == "file" && uid == 0 => {
                let mut value = ok(json!({"sha256": sha}));
                if let Some(expected) = expected {
                    value["matches_intent"] = json!(expected == sha);
                }
                value
            }
            _ => read_error(),
        };
    }
    entry
}

/// One unit from `systemd.unit.read`'s `runtime` answer, with a service's restart count from its `stability` answer.
fn unit_observation(runtime: &Value, stability: Option<&Value>) -> Value {
    if runtime["load_state"] == "not-found" {
        return missing();
    }
    let (Some(load), Some(active)) = (
        runtime["load_state"].as_str(),
        runtime["active_state"].as_str(),
    ) else {
        return read_error();
    };
    let mut unit = ok(json!({"load": load, "active": active}));
    if let Some(enabled) = runtime["unit_file_state"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        unit["enabled"] = json!(enabled);
    }
    if let Some(sub) = runtime["sub_state"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        unit["sub"] = json!(sub);
    }
    if let Some(pid) = runtime["main_pid"].as_u64() {
        unit["pid"] = json!(pid);
    }
    if let Some(restarts) = stability.and_then(|value| value["n_restarts"].as_u64()) {
        unit["restarts"] = json!(restarts);
    }
    unit
}

async fn unit(reader: &mut Reader, name: &str) -> Value {
    let Ok(runtime) = reader
        .read(
            "systemd.unit.read",
            json!({"unit": name, "budget_ms": 5_000, "runtime": true}),
        )
        .await
    else {
        return read_error();
    };
    let stability = if name.ends_with(".service") && runtime["load_state"] != "not-found" {
        match reader
            .read(
                "systemd.unit.read",
                json!({"unit": name, "budget_ms": 5_000, "stability": true}),
            )
            .await
        {
            Ok(value) => Some(value),
            Err(Unread) => return read_error(),
        }
    } else {
        None
    };
    unit_observation(&runtime, stability.as_ref())
}

/// The running executable of a unit: its digest bound to the unit's run, and `matches_intent` against the admitted one.
async fn running(
    reader: &mut Reader,
    name: &str,
    state: &Value,
    expected: Option<&String>,
) -> Value {
    if state["status"] != "ok" {
        return json!({"status": state["status"]});
    }
    if state["pid"].as_u64().unwrap_or(0) == 0 {
        return missing();
    }
    match reader
        .read(
            "systemd.unit.executable.read",
            json!({"unit": name, "budget_ms": 10_000, "max_bytes": 134_217_728}),
        )
        .await
    {
        Ok(answer) => match answer["sha256"].as_str() {
            Some(sha) => {
                let mut value = ok(json!({"sha256": sha}));
                if let Some(expected) = expected {
                    value["matches_intent"] = json!(expected == sha);
                }
                value
            }
            None => read_error(),
        },
        Err(Unread) => read_error(),
    }
}

/// One Docker container: its run, status, main process, restart count and the process start in clock ticks.
async fn container(reader: &mut Reader, name: &str) -> Value {
    let Ok(answer) = reader
        .read(
            "docker.container.read",
            json!({"name": name, "timeout_seconds": 5, "presence": true, "runtime": true}),
        )
        .await
    else {
        return read_error();
    };
    if answer.is_null() {
        return missing();
    }
    let runtime = &answer["runtime"];
    let (Some(id), Some(state), Some(started), Some(running), Some(pid), Some(restarts)) = (
        answer["id"].as_str(),
        answer["status"].as_str(),
        answer["started_at"].as_str(),
        runtime["running"].as_bool(),
        runtime["pid"].as_u64(),
        runtime["restart_count"].as_u64(),
    ) else {
        return read_error();
    };
    let start_ticks = if pid == 0 {
        missing()
    } else {
        match reader.content(&format!("/proc/{pid}/stat"), 8_192).await {
            Ok(Some(bytes)) => String::from_utf8_lossy(&bytes)
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.split_whitespace().nth(19)?.parse::<u64>().ok())
                .map_or_else(read_error, |ticks| ok(json!({"value": ticks}))),
            Ok(None) => missing(),
            Err(Unread) => read_error(),
        }
    };
    ok(json!({
        "id": id, "state": state, "running": running, "pid": pid, "started_at": started,
        "restarts": restarts, "start_ticks": start_ticks,
    }))
}

async fn package(reader: &mut Reader, name: &str) -> Value {
    match reader.read("package.read", json!({"package": name})).await {
        Ok(answer) if answer["present"] == false => missing(),
        Ok(answer) => match answer["coordinate"].as_str() {
            Some(coordinate) => {
                let version = coordinate
                    .rsplit_once('=')
                    .map_or(coordinate, |(_, version)| version);
                ok(json!({"installed": true, "state": "installed", "version": version}))
            }
            None => read_error(),
        },
        Err(Unread) => read_error(),
    }
}

async fn sysctl(reader: &mut Reader) -> Value {
    let effective = match reader
        .content("/proc/sys/net/ipv4/ip_nonlocal_bind", 16)
        .await
    {
        Ok(Some(bytes)) => match String::from_utf8_lossy(&bytes).trim() {
            "0" => ok(json!({"value": 0, "matches_intent": false})),
            "1" => ok(json!({"value": 1, "matches_intent": true})),
            _ => read_error(),
        },
        Ok(None) => missing(),
        Err(Unread) => read_error(),
    };
    let recorded = match reader.content(SYSCTL, 8_193).await {
        Ok(Some(bytes)) if bytes.len() <= 8_192 => {
            let text = String::from_utf8_lossy(&bytes);
            let found = sysctl_values(&text);
            match found.as_slice() {
                ["0"] => ok(json!({"value": 0, "matches_intent": false})),
                ["1"] => ok(json!({"value": 1, "matches_intent": true})),
                _ => read_error(),
            }
        }
        Ok(Some(_)) => read_error(),
        Ok(None) => missing(),
        Err(Unread) => read_error(),
    };
    json!({"effective": effective, "recorded": recorded})
}

/// `/usr/local/bin/orbit`: the link's metadata and, when it is a link, whether it names a managed release; then each managed
/// release file with its digest.
async fn cli(reader: &mut Reader, names: &Names, expected: &BTreeMap<String, String>) -> Value {
    let path = "/usr/local/bin/orbit";
    let mut link = match reader.read("file.read", json!({"path": path})).await {
        Ok(answer) => file_observation(&answer, false, None, names),
        Err(Unread) => read_error(),
    };
    if link["type"] == "symlink" {
        link["link"] = match reader
            .read("file.read", json!({"path": path, "entries": {"limit": 1}}))
            .await
        {
            Ok(answer) if answer["listing"]["state"] == "target" => {
                let target = answer["listing"]["target"].as_str().unwrap_or_default();
                if managed_target(target) {
                    ok(json!({"managed": true, "target": target}))
                } else {
                    ok(json!({"managed": false}))
                }
            }
            _ => read_error(),
        };
    }
    let versions = async {
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut entries = json!({"limit": 64});
            if let Some(after) = &after {
                entries["after"] = json!(after);
            }
            let answer = reader
                .read(
                    "file.read",
                    json!({"path": "/usr/local/bin", "entries": entries}),
                )
                .await?;
            if answer["listing"]["state"] == "absent" {
                return Ok(None);
            }
            let page: Vec<String> = answer["listing"]["names"]
                .as_array()
                .ok_or(Unread)?
                .iter()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect();
            found.extend(page.iter().filter(|name| managed_cli(name)).cloned());
            if found.len() > 64 {
                return Err(Unread);
            }
            if answer["listing"]["truncated"] != true || page.is_empty() {
                break;
            }
            after = page.last().cloned();
        }
        let mut files = Map::new();
        for name in found {
            let full = format!("/usr/local/bin/{name}");
            let answer = reader.read("file.read", json!({"path": full})).await?;
            if answer["type"] == "file" {
                files.insert(
                    full.clone(),
                    file_observation(&answer, true, expected.get(&full), names),
                );
            }
        }
        Ok::<_, Unread>(Some(files))
    }
    .await;
    json!({"link": link, "versions": match versions {
        Ok(Some(files)) => ok(json!({"files": files})),
        Ok(None) => missing(),
        Err(Unread) => read_error(),
    }})
}

/// Whether the agent key on the Node matches the current verifier or, while a rekey is pending, the pending one. Only a
/// boolean leaves the executor (`file.private.match`).
async fn secret_match(reader: &mut Reader, file: &Value, verifiers: &Verifiers) -> Value {
    if file["status"] != "ok" {
        return json!({"status": file["status"]});
    }
    let mut answers = Vec::new();
    for verifier in std::iter::once(&verifiers.current).chain(verifiers.pending.as_ref()) {
        let answer = match reader
            .read(
                "file.private.match",
                json!({"path": SECRET, "sha256": verifier}),
            )
            .await
        {
            Ok(answer) => answer["matches"].as_bool(),
            Err(Unread) => None,
        };
        answers.push(answer);
        if answer != Some(false) {
            break;
        }
    }
    key_match(&answers)
}

/// The receipt's `agent_secret_match` from the match answers, current verifier first: true on the first match, false when
/// every verifier answered no, and `read_error` when a match could not be read before one matched.
fn key_match(answers: &[Option<bool>]) -> Value {
    for answer in answers {
        match answer {
            Some(true) => return ok(json!({"match": true})),
            Some(false) => {}
            None => return read_error(),
        }
    }
    ok(json!({"match": false}))
}

fn account_user(names: &Names, name: &str) -> Value {
    names
        .user_rows
        .get(name)
        .map_or_else(missing, |(uid, gid)| {
            ok(json!({"id": uid, "primary_gid": gid}))
        })
}

fn account_group(names: &Names, name: &str) -> Value {
    names
        .group_rows
        .get(name)
        .map_or_else(missing, |gid| ok(json!({"id": gid})))
}

/// The capture: every read of the retired collector's services or router profile, in its receipt shape.
async fn collect(
    reader: &mut Reader,
    intent: &Intent,
    verifiers: &Verifiers,
) -> Result<Value, Unread> {
    let captured_at = rfc3339(now_ms());
    let passwd = reader
        .content("/etc/passwd", 32_768)
        .await?
        .unwrap_or_default();
    let group = reader
        .content("/etc/group", 32_768)
        .await?
        .unwrap_or_default();
    let names = Names::parse(&passwd, &group);

    let platform = reader
        .read(
            "platform.read",
            json!({"os_release": "/usr/lib/os-release"}),
        )
        .await?;
    let architecture = platform["architecture"].as_str().ok_or(Unread)?.to_owned();
    let os = match (platform["id"].as_str(), platform["version_id"].as_str()) {
        (Some(id), Some(release)) => ok(json!({"id": id, "release": release})),
        _ => read_error(),
    };
    let kernel = reader.read("machine.kernel.read", json!({})).await?["release"]
        .as_str()
        .ok_or(Unread)?
        .to_owned();
    let boot_id = match reader.read("machine.boot.read", json!({})).await {
        Ok(answer) => answer["boot_id"]
            .as_str()
            .map_or_else(read_error, |value| ok(json!({"value": value}))),
        Err(Unread) => read_error(),
    };
    let uptime = match reader.content("/proc/uptime", 128).await {
        Ok(Some(bytes)) => String::from_utf8_lossy(&bytes)
            .split_whitespace()
            .next()
            .and_then(|seconds| seconds.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map_or_else(read_error, |seconds| ok(json!({"seconds": seconds as u64}))),
        Ok(None) => missing(),
        Err(Unread) => read_error(),
    };

    let router = intent.profile == ROUTER;
    let mut files = Map::new();
    let mut paths: Vec<(&str, bool)> = COMMON_PUBLIC.iter().map(|path| (*path, true)).collect();
    paths.extend(COMMON_METADATA.iter().map(|path| (*path, false)));
    if router {
        paths.extend(ROUTER_METADATA.iter().map(|path| (*path, false)));
    } else {
        paths.extend(SERVICES_PUBLIC.iter().map(|path| (*path, true)));
        paths.extend(SERVICES_METADATA.iter().map(|path| (*path, false)));
    }
    paths.sort_by_key(|(path, _)| *path);
    for (path, public) in paths {
        let observation = match reader.read("file.read", json!({"path": path})).await {
            Ok(answer) => file_observation(&answer, public, intent.expected.get(path), &names),
            Err(Unread) => read_error(),
        };
        files.insert(path.to_owned(), observation);
    }

    let mut units = Map::new();
    for name in COMMON_UNITS
        .iter()
        .chain(if router { ROUTER_UNITS } else { SERVICES_UNITS })
    {
        units.insert((*name).to_owned(), unit(reader, name).await);
    }
    let agent_running = running(
        reader,
        AGENT_UNIT,
        &units[AGENT_UNIT],
        intent.expected.get(AGENT),
    )
    .await;
    let executor_running = running(
        reader,
        EXECUTOR_UNIT,
        &units[EXECUTOR_UNIT],
        intent.expected.get(EXECUTOR),
    )
    .await;

    let mut packages = Map::new();
    for name in PACKAGES {
        packages.insert((*name).to_owned(), package(reader, name).await);
    }
    let apt_cache = match reader
        .read(
            "file.stat",
            json!({"path": "/var/lib/apt/periodic/update-success-stamp"}),
        )
        .await
    {
        Ok(answer) if answer["status"] == "absent" => missing(),
        Ok(answer) => answer["mtime_unix_seconds"]
            .as_i64()
            .map_or_else(read_error, |mtime| {
                ok(json!({"age_seconds": (now_ms() / 1_000 - mtime).max(0)}))
            }),
        Err(Unread) => read_error(),
    };

    let active_services = match reader
        .read(
            "systemd.unit.active_list",
            json!({"patterns": if router { ROUTER_ACTIVE } else { SERVICES_ACTIVE }, "timeout_seconds": 5}),
        )
        .await
    {
        Ok(answer) => {
            let names_found: Vec<String> = answer["units"]
                .as_array()
                .map(|units| {
                    units
                        .iter()
                        .filter_map(|unit| unit.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let listed = |name: &String| if router { router_active_name(name) } else { active_name(name) };
            if names_found.len() > 128 || !names_found.iter().all(listed) {
                read_error()
            } else {
                let mut found = Map::new();
                for name in names_found {
                    let observation = unit(reader, &name).await;
                    found.insert(name, observation);
                }
                ok(json!({"units": found}))
            }
        }
        Err(Unread) => read_error(),
    };

    let agent_secret_match = secret_match(reader, &files[SECRET], verifiers).await;
    let cli = cli(reader, &names, &intent.expected).await;
    let sysctl = sysctl(reader).await;
    let mut report = json!({
        "node_id": intent.node_id, "profile": intent.profile, "captured_at": captured_at,
        "os": os, "architecture": architecture, "kernel": kernel, "boot_id": boot_id, "uptime": uptime,
        "files": files, "units": units, "cli": cli, "sysctl": sysctl, "packages": packages,
        "apt_cache": apt_cache,
        "orbit_env_group": account_group(&names, "orbit-env"),
        "agent_secret_match": agent_secret_match,
        "agent_running": agent_running, "executor_running": executor_running,
        "active_services": active_services,
    });
    if router {
        report["wireguard"] = wireguard(reader).await;
        report["firewall"] = firewall(reader).await;
        report["publication"] = publication(reader).await;
        return Ok(report);
    }

    let mut powersync = Map::new();
    for name in POWERSYNC {
        powersync.insert((*name).to_owned(), container(reader, name).await);
    }
    let mut backing = Map::new();
    for name in &intent.backing_containers {
        backing.insert(name.clone(), container(reader, name).await);
    }
    report["websocket_ready"] = match reader
        .read(
            "http.probe",
            json!({"url": format!("http://127.0.0.1:{}/", intent.websocket_port), "budget_ms": 5_000, "status": "any"}),
        )
        .await
    {
        Ok(_) => ok(json!({"ready": true})),
        Err(Unread) => ok(json!({"ready": false})),
    };
    report["backing_containers"] = Value::Object(backing);
    report["executor_relay_user"] = account_user(&names, "orbit-executor-relay");
    report["executor_relay_group"] = account_group(&names, "orbit-executor-relay");
    report["powersync"] = Value::Object(powersync);
    Ok(report)
}

/// The router's `WireGuard` state as one digest: the device's public key, port and peers (allowed IPs, keepalive, endpoint)
/// and the link's MTU, state, addresses and routes, from `wireguard.device.read` and `network.link.read`. No private key is
/// read: the device read never answers one.
async fn wireguard(reader: &mut Reader) -> Value {
    let link = reader
        .read("network.link.read", json!({"interface": WIREGUARD}))
        .await;
    let device = reader
        .read("wireguard.device.read", json!({"interface": WIREGUARD}))
        .await;
    match (link, device) {
        (Ok(link), Ok(device)) if link["state"] == "absent" || device["state"] == "absent" => {
            missing()
        }
        (Ok(link), Ok(device))
            if link["state"] == "present"
                && device["state"] == "present"
                && link["kind"] == "wireguard" =>
        {
            let state = json!([
                device["public_key"],
                device["listen_port"],
                link["mtu"],
                link["up"],
                link["addresses"],
                link["routes"],
                device["peers"],
            ]);
            ok(json!({"sha256": sha256_hex(&canonical(&state))}))
        }
        _ => read_error(),
    }
}

/// The digest of the whole `nf_tables` ruleset, from `nft.ruleset.read` on the Node.
async fn firewall(reader: &mut Reader) -> Value {
    match reader.read("nft.ruleset.read", json!({})).await {
        Ok(answer) => answer["sha256"]
            .as_str()
            .filter(|sha| digest(sha))
            .map_or_else(read_error, |sha| ok(json!({"sha256": sha}))),
        Err(Unread) => read_error(),
    }
}

/// The Caddyfile's digest, when it is a plain file that Orbit's Node Caddy build wrote: its first line says so.
async fn publication(reader: &mut Reader) -> Value {
    let head = match reader.content(CADDYFILE, 256).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return missing(),
        Err(Unread) => return read_error(),
    };
    let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
    if String::from_utf8_lossy(first).trim() != CADDY_HEADER {
        return read_error();
    }
    match reader.read("file.read", json!({"path": CADDYFILE})).await {
        Ok(answer) if answer["type"] == "file" => answer["sha256"]
            .as_str()
            .filter(|sha| digest(sha))
            .map_or_else(read_error, |sha| ok(json!({"sha256": sha}))),
        _ => read_error(),
    }
}

fn failed(code: &str) -> Value {
    json!({"status": "failed", "error_code": code})
}

fn checked(row: &engine::OpRow, state: &Value) -> laravel::Result<(Value, Intent, i64)> {
    let saved: Value = serde_json::from_str(&row.input).map_err(fail)?;
    let intent: Intent = serde_json::from_value(saved["inventory"].clone()).map_err(fail)?;
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(|| fail("engine.owner_mismatch"))?;
    if state["engine"]["owner"] != "rust"
        || state["engine"]["plan"] != PLAN
        || state["swamp_run_id"] != format!("engine-{}", row.id)
        || row.lock_key.is_some()
        || ![SERVICES, ROUTER].contains(&intent.profile.as_str())
        || saved["profile"] != intent.profile.as_str()
        || intent.backing_containers.len() > 64
        || !intent
            .backing_containers
            .iter()
            .all(|name| container_name(name))
        || !intent.expected.values().all(|sha| digest(sha))
    {
        return Err(fail("engine.owner_mismatch"));
    }
    Ok((saved, intent, deadline))
}

fn verifiers(intent: &Intent, id: i64) -> Option<Verifiers> {
    let private = laravel::crypt::decrypt_string(&intent.verifiers).ok()?;
    let (operation, node, keys): (i64, i64, (String, Option<String>)) =
        serde_json::from_str(&private).ok()?;
    (operation == id
        && node == intent.node_id
        && digest(&keys.0)
        && keys.1.as_deref().is_none_or(digest))
    .then_some(Verifiers {
        current: keys.0,
        pending: keys.1,
    })
}

async fn finish(id: i64, outcome: Value) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else {
        return Ok(());
    };
    let mut state = state_of(&row);
    if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    let (mut saved, _, deadline) = checked(&row, &state)?;
    let outcome = if row.cancel_requested_at.is_some() {
        json!({"status": "cancelled", "error_code": "operation.cancelled"})
    } else if now_ms() >= deadline {
        failed("operation.timed_out")
    } else {
        outcome
    };
    // The verifiers served this capture only.
    saved["inventory"]
        .as_object_mut()
        .ok_or_else(|| fail("engine.owner_mismatch"))?
        .remove("verifiers");
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["finished_ms"] = json!(now_ms());
    state["engine"]["node_outcome"] = outcome;
    change(
        &mut tx,
        id,
        false,
        "status='running', started_at=coalesce(started_at,?), input=?, state=?, current_step=null",
        vec![json!(now()), saved, state],
    )
    .await?;
    tx.commit().await
}

async fn advance(id: i64) -> laravel::Result<()> {
    let (intent, deadline) = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let mut state = state_of(&row);
        if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let (_, intent, deadline) = checked(&row, &state)?;
        // A capture already runs, or ran in a worker that stopped: only its deadline ends it from here.
        if state["engine"]["collecting"] == true {
            drop(tx);
            drop(_writer);
            return if now_ms() >= deadline {
                finish(id, failed("operation.timed_out")).await
            } else {
                Ok(())
            };
        }
        if state["engine"]["started_ms"].is_null() {
            state["engine"]["started_ms"] = json!(now_ms());
        }
        state["engine"]["start_pending"] = json!(false);
        state["engine"]["collecting"] = json!(true);
        change(
            &mut tx,
            id,
            false,
            "status='running', started_at=coalesce(started_at,?), state=?, current_step=?",
            vec![json!(now()), state, json!("collect-inventory")],
        )
        .await?;
        tx.commit().await?;
        (intent, deadline)
    };
    let outcome = match verifiers(&intent, id) {
        None => failed("node.base_inventory_read_error"),
        Some(verifiers) => {
            let mut reader = Reader {
                operation: id,
                node: intent.node_id,
                deadline_ms: deadline,
                count: 0,
            };
            match collect(&mut reader, &intent, &verifiers).await {
                Ok(report) if inventory_receipt::valid(&report) => {
                    json!({"status": "succeeded", "result": report})
                }
                Ok(_) => failed("node.base_inventory_invalid_receipt"),
                Err(Unread) => failed("node.base_inventory_read_error"),
            }
        }
    };
    finish(id, outcome).await
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn maps_file_reads_to_receipt_observations() {
        let names = Names::parse(
            b"root:x:0:0::/root:/bin/sh\norbit:x:1000:1000::/home/orbit:/bin/sh\n",
            b"root:x:0:\norbit-env:x:998:\n",
        );
        let expected = "a".repeat(64);
        let plain = json!({"state": "present", "type": "file", "sha256": expected, "uid": 0, "gid": 0, "mode": "0644"});
        assert_eq!(
            file_observation(&plain, true, Some(&expected), &names),
            json!({"status": "ok", "owner": "root", "group": "root", "mode": "0644", "type": "regular",
                   "digest": {"status": "ok", "sha256": expected, "matches_intent": true}})
        );
        let foreign = json!({"state": "present", "type": "file", "sha256": expected, "uid": 1000, "gid": 4242, "mode": "0644"});
        assert_eq!(
            file_observation(&foreign, true, None, &names)["digest"],
            json!({"status": "read_error"})
        );
        assert_eq!(
            file_observation(&foreign, false, None, &names)["group"],
            "4242"
        );
        assert_eq!(
            file_observation(&json!({"state": "absent"}), true, None, &names),
            json!({"status": "missing"})
        );
        let socket =
            json!({"state": "present", "type": "socket", "uid": 0, "gid": 0, "mode": "0660"});
        assert_eq!(
            file_observation(&socket, false, None, &names)["type"],
            "socket"
        );
        assert_eq!(
            account_group(&names, "orbit-env"),
            json!({"status": "ok", "id": 998})
        );
        assert_eq!(
            account_user(&names, "orbit-executor-relay"),
            json!({"status": "missing"})
        );
    }

    #[test]
    fn matches_the_collector_names_and_sysctl_lines() {
        assert!(managed_cli("orbit-0.42.0") && managed_target("/usr/local/bin/orbit-0.7.0"));
        assert!(
            !managed_cli("orbit-0.042.0")
                && !managed_cli("orbit-0..0")
                && !managed_cli("orbit-0.12345678901.0")
        );
        assert!(active_name("postgresql@16-main.service") && active_name("plausible.service"));
        assert!(
            !active_name("postgres.service")
                && !active_name("mysql.socket")
                && !active_name("mysql x.service")
        );
        assert!(
            container_name("orbit-process-12-pg-main")
                && !container_name("orbit-process-012-pg")
                && !container_name("orbit-process-1-PG")
        );
        assert_eq!(
            sysctl_values("# c\n net.ipv4.ip_nonlocal_bind = 1 \nnet.ipv4.ip_forward=1\n"),
            ["1"]
        );
        assert_eq!(
            sysctl_values("net.ipv4.ip_nonlocal_bind=2\n"),
            Vec::<&str>::new()
        );
        assert!(rfc3339(1_765_000_000_123).ends_with(".123000Z"));
    }

    #[test]
    fn matches_the_current_or_the_pending_verifier() {
        let yes = json!({"status": "ok", "match": true});
        let no = json!({"status": "ok", "match": false});
        assert_eq!(key_match(&[Some(true)]), yes, "the current verifier");
        assert_eq!(
            key_match(&[Some(false), Some(true)]),
            yes,
            "the pending verifier"
        );
        assert_eq!(key_match(&[Some(false), Some(false)]), no, "neither");
        assert_eq!(key_match(&[Some(false)]), no, "no pending verifier");
        assert_eq!(key_match(&[None]), json!({"status": "read_error"}));
        assert_eq!(
            key_match(&[Some(false), None]),
            json!({"status": "read_error"})
        );
    }

    #[test]
    fn maps_unit_reads_and_keeps_missing_units_apart() {
        let runtime = json!({"load_state": "loaded", "active_state": "active", "sub_state": "running",
                             "unit_file_state": "enabled", "main_pid": 42});
        assert_eq!(
            unit_observation(
                &runtime,
                Some(&json!({"active_state": "active", "n_restarts": 3}))
            ),
            json!({"status": "ok", "load": "loaded", "active": "active", "sub": "running", "enabled": "enabled",
                   "pid": 42, "restarts": 3})
        );
        let timer = json!({"load_state": "loaded", "active_state": "active", "sub_state": "waiting", "unit_file_state": "", "main_pid": 0});
        assert_eq!(unit_observation(&timer, None)["enabled"], Value::Null);
        assert_eq!(
            unit_observation(&json!({"load_state": "not-found"}), None),
            json!({"status": "missing"})
        );
        assert_eq!(
            unit_observation(&json!({}), None),
            json!({"status": "read_error"})
        );
    }
}

crate::families::engine_handler!(HANDLER);

#[cfg(test)]
mod router_tests {
    use serde_json::json;

    use super::{canonical, router_active_name, sha256_hex};

    #[test]
    fn lists_only_the_router_services_the_collector_listed() {
        for name in [
            "php8.4-fpm.service",
            "orbit-process-12-web.service",
            "incus.service",
            "incus-user.service",
            "orbit-cluster-dns.service",
            "orbit--dns.service",
            "orbit-edge-ingress.service",
        ] {
            assert!(router_active_name(name), "{name}");
        }
        for name in [
            "php-fpm.service",
            "orbit-process-x-web.service",
            "orbit-dns.service",
            "postgresql.service",
            "orbit-cluster-dns.socket",
            "orbit-a b-dns.service",
        ] {
            assert!(!router_active_name(name), "{name}");
        }
    }

    #[test]
    fn the_wireguard_digest_does_not_depend_on_key_order() {
        let a = json!([{"b": 1, "a": [2, {"y": 1, "x": 0}]}]);
        let b = json!([{"a": [2, {"x": 0, "y": 1}], "b": 1}]);
        assert_eq!(canonical(&a), canonical(&b));
        assert_eq!(sha256_hex(&canonical(&a)), sha256_hex(&canonical(&b)));
        assert_ne!(
            canonical(&a),
            canonical(&json!([{"a": [{"x": 0, "y": 1}, 2], "b": 1}])),
            "array order counts"
        );
    }
}
