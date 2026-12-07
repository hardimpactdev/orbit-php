//! `analytics.update`: pin another Plausible version and replace the `plausible` Process container through the Orbit
//! executor (docs/reference/analytics.md#update-plausible). There is no Swamp path: a Node whose executor cannot run the
//! steps is refused with `409 analytics.executor_unavailable` and nothing is recorded.
//!
//! Admission pins the version's multi-platform index digest from the registry, outside any transaction and before the
//! writer lock; a registry it cannot reach answers `503 analytics.registry_unavailable`. It also refuses while another
//! Operation's `createdb` or `migrate` one-shot still runs on the Node. The steps are planned one at a time ([`next`]):
//! settle leftovers of an earlier run, run `createdb` and `migrate` in one-shot containers, move the current container aside, create the new one and check
//! its health. Rollback steps are engine cleanup steps, so they run on a failure, a timeout or a cancellation alike, and
//! each one checks what it finds before it acts. The worker projects the terminal result ([`project`]).

use std::{collections::BTreeMap, time::Duration};

use crate::process_admission::digest::SpecKey;
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use orbit_executor_core::seal;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine::{self, OpRow, StepRow},
    families::receipt_plan::Next,
    public_http,
};

pub(crate) const KIND: &str = "analytics.update";
/// The other kind whose container create carries a sealed Process environment.
const PROCESS_CREATE: &str = "process.create";
const REPOSITORY: &str = "ghcr.io/plausible/community-edition";
const REGISTRY_PATH: &str = "plausible/community-edition";
const LABELS: [&str; 4] = [
    "orbit.managed",
    "orbit.container.kind",
    "orbit.process.id",
    "orbit.process.spec",
];
/// The label that makes a one-shot container one Operation's own.
const OWNER_LABEL: &str = "orbit.analytics.operation";
const ONESHOT_PREFIX: &str = "orbit-analytics-";
/// The actions the Node's executor must report, each with the Node as its target.
const REQUIRED: [&str; 9] = [
    "docker.container.ensure",
    "docker.container.oneshot",
    "docker.container.process.create",
    "docker.container.read",
    "docker.container.rename",
    "docker.container.sweep",
    "docker.image.ensure",
    "docker.container.owned.read",
    "http.probe",
];
/// The optional inputs those actions must take.
const FEATURES: [&str; 3] = [
    "docker.container.read_membership",
    "docker.container.read_presence",
    "docker.container.expected_id",
];
/// How long a health check reads before it fails. Plausible refuses connections until it has started.
const HEALTH_MS: u64 = 60_000;
/// How long a one-shot `createdb` or `migrate` may run before it answers that it is still running.
const ONESHOT_SECONDS: u64 = 170;
/// The largest environment sealed into one order.
const MAX_ENVIRONMENT: usize = 4096;
/// The most time admission gives the registry.
const REGISTRY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(laravel::db::FromRow, PartialEq, Eq)]
struct Target {
    assignment_id: i64,
    node_id: i64,
    name: String,
    platform: String,
    status: String,
    user: String,
    wireguard_ip: Option<String>,
    process_id: Option<i64>,
    desired_state: Option<String>,
    runtime_config: Option<String>,
    restart_policy: Option<String>,
    working_directory: Option<String>,
}

const TARGET: &str = r"select r.id as assignment_id,n.id as node_id,n.name,n.platform,n.status,n.user,n.wireguard_ip,
        p.id as process_id,p.desired_state,p.runtime_config,p.restart_policy,p.working_directory
        from node_roles r join nodes n on n.id = r.node_id
        left join processes p on p.owner_id = n.id and p.owner_type = 'App\Models\Node' and p.name = 'plausible' and p.runtime = 'docker'
        where r.role = 'analytics' and r.status = 'active' order by r.id limit 1";

fn reject(status: StatusCode, code: &'static str, message: &str) -> Answer {
    error(status, code, message, json!({}))
}

async fn target(tx: &mut AnyTransaction<'_>) -> laravel::Result<Result<Target, Answer>> {
    let candidate = tx.query(TARGET).select_one_as::<Target>().await?;
    let Some(target) = candidate else {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.role_missing",
            "No Node has an active analytics role.",
        )));
    };
    if target.process_id.is_none() {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.runtime_missing",
            "The analytics role has no Plausible Process.",
        )));
    }
    if target.desired_state.as_deref() != Some("running") {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.runtime_stopped",
            "Start the Plausible Process before updating its version.",
        )));
    }
    if target.platform != "linux" {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "process.platform_unsupported",
            &format!(
                "Processes are not supported on [{}] nodes yet.",
                target.platform
            ),
        )));
    }
    if target.status != "active" || target.wireguard_ip.as_deref().is_none_or(str::is_empty) {
        return Ok(Err(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "process.target_inactive",
            &format!("Node [{}] is not active.", target.name),
        )));
    }
    if !valid_user(&target.user) {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "process.target_unavailable",
            &format!("Node [{}] has no valid Process placement.", target.name),
        )));
    }
    Ok(Ok(target))
}

fn valid_user(user: &str) -> bool {
    (1..=32).contains(&user.len())
        && user
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_lowercase() || *c == b'_')
        && user
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
}

fn string_list(value: &Value) -> Vec<&str> {
    let items = value.as_array().into_iter().flatten();
    items
        .map(Value::as_str)
        .collect::<Option<_>>()
        .unwrap_or_default()
}

fn mounts(config: &Value) -> Option<Vec<Value>> {
    config["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|mount| {
            Some(json!({
                "source":mount["source"].as_str()?, "target":mount["target"].as_str()?,
                "read_only":mount["read_only"] == true,
            }))
        })
        .collect()
}

/// The public definition of the Process container for `config`, and its spec: the digest PHP's `DockerProcessRenderer`
/// labels the container with.
fn spec_json(config: &Value, target: &Target) -> String {
    let spec = json!({
        "runtime_config": config, "working_directory": target.working_directory,
        "restart_policy": target.restart_policy, "node_id": target.node_id,
    });
    crate::php_json::encode(&spec).replace("\\/", "/")
}

fn container(config: &Value, target: &Target, id: i64, key: &SpecKey) -> Option<Value> {
    let image = config["image"].as_str()?;
    if !image.as_bytes().first()?.is_ascii_alphanumeric()
        || !image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._/:@-".contains(&c))
    {
        return None;
    }
    let command = string_list(&config["command"]);
    if command.is_empty() {
        return None;
    }
    let restart = match target.restart_policy.as_deref()? {
        "never" => "no",
        policy @ ("on-failure" | "always" | "unless-stopped") => policy,
        _ => return None,
    };
    Some(json!({
        "image":image,"command":command,"restart":restart,"working_directory":target.working_directory,
        "ports":string_list(&config["ports"]),"mounts":mounts(config)?,
        "process_id":id,"container":format!("orbit-process-{id}-plausible"),
        "desired":"running","spec":key.sign(spec_json(config, target).as_bytes()),
    }))
}

/// The Process's runtime configuration with its environment in key order, and that environment. `None` for a
/// configuration Orbit cannot render or seal.
fn normalized(target: &Target) -> Option<(Value, BTreeMap<String, String>)> {
    let mut config: Value = serde_json::from_str(target.runtime_config.as_ref()?).ok()?;
    let mut environment = BTreeMap::new();
    for (name, value) in config["environment"].as_object()? {
        let value = value.as_str()?;
        if !name
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || value.contains(['\n', '\r', '\0'])
        {
            return None;
        }
        environment.insert(name.clone(), value.to_owned());
    }
    if environment
        .iter()
        .map(|(name, value)| name.len() + value.len() + 2)
        .sum::<usize>()
        > MAX_ENVIRONMENT
    {
        return None;
    }
    config["environment"] = if environment.is_empty() {
        json!([])
    } else {
        json!(environment)
    };
    Some((config, environment))
}

/// The runtime configuration the update stores on success: the pinned digest as the image, Plausible's startup command,
/// and no agent mount. The spec label of the new container is the spec of exactly this configuration, so later updates
/// and Process operations read no drift.
fn after_config(target: &Target, digest: &str) -> Option<Value> {
    let (mut config, _) = normalized(target)?;
    let before = mounts(&config)?;
    config["image"] = json!(format!("{REPOSITORY}@{digest}"));
    config["command"] = json!(["/entrypoint.sh", "run"]);
    let kept: Vec<_> = before
        .iter()
        .filter(|mount| {
            mount["source"] != "/usr/local/bin/orbit-agent"
                && mount["target"] != "/usr/local/bin/orbit-agent"
        })
        .cloned()
        .collect();
    config["volumes"] = json!(kept);
    Some(config)
}

fn digest_ok(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn version_parts(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    let parsed = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(parsed)
}

/// Whether `version` is older than `previous`: an update never downgrades, because migrations are not reversed.
fn downgrade(version: &str, previous: &str) -> bool {
    matches!((version_parts(version), version_parts(previous)), (Some(v), Some(p)) if v < p)
}

/// The public Operation input: no environment value is in it.
fn render(
    target: &Target,
    version: &str,
    previous: &str,
    digest: Option<&str>,
    key: &SpecKey,
) -> Option<Value> {
    let id = target.process_id?;
    let (config, _) = normalized(target)?;
    let before = container(&config, target, id, key)?;
    let after = match digest {
        Some(digest) => container(&after_config(target, digest)?, target, id, key)?,
        None => Value::Null,
    };
    Some(json!({
        "version":version,"previous_version":previous,"assignment_id":target.assignment_id,"process_id":id,
        "node_id":target.node_id,"before":before,"after":after,"digest":digest,
        "legacy_before_spec":key.legacy_label(&legacy_spec(&config, target)),
        "health_url":format!("http://{}:8000/api/health",target.wireguard_ip.as_ref()?),
    }))
}

fn legacy_spec(config: &Value, target: &Target) -> String {
    hex::encode(Sha256::digest(spec_json(config, target)))
}

/// What the registry answered for one version.
#[derive(Debug, PartialEq, Eq)]
enum Registry {
    Digest(String),
    /// The registry has no such manifest.
    Unknown,
    /// The registry could not be reached or answered with an error or a rate limit, or its answer could not be read.
    Unavailable,
}

/// One manifest answer: only a missing manifest is an unknown version.
fn classify(status: u16, digest: Option<&str>) -> Registry {
    match status {
        200 => digest
            .filter(|digest| digest_ok(digest))
            .map_or(Registry::Unavailable, |digest| {
                Registry::Digest(digest.to_owned())
            }),
        404 => Registry::Unknown,
        _ => Registry::Unavailable,
    }
}

/// The file whose `HTTPS_PROXY` and `NO_PROXY` the registry lookup honours.
const ENVIRONMENT_FILE: &str = "/etc/environment";

/// The egress proxy settings of the Gateway's `/etc/environment`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Egress {
    https_proxy: Option<String>,
    no_proxy: Option<String>,
}

/// Reads `KEY=value` and `KEY="value"` lines (an `export ` prefix, comments and blank lines allowed). An upper-case key wins
/// over its lower-case twin; an empty value is no value.
fn egress(text: &str) -> Egress {
    let mut found: [(Option<String>, Option<String>); 2] = Default::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = ['"', '\'']
            .iter()
            .find_map(|quote| {
                value
                    .strip_prefix(*quote)
                    .and_then(|rest| rest.strip_suffix(*quote))
            })
            .unwrap_or(value);
        let value = (!value.is_empty()).then(|| value.to_owned());
        match key.trim() {
            "HTTPS_PROXY" => found[0].0 = value,
            "https_proxy" => found[1].0 = value,
            "NO_PROXY" => found[0].1 = value,
            "no_proxy" => found[1].1 = value,
            _ => {}
        }
    }
    let [upper, lower] = found;
    Egress {
        https_proxy: upper.0.or(lower.0),
        no_proxy: upper.1.or(lower.1),
    }
}

/// Whether `NO_PROXY` sends `host` direct: `*`, the host itself, or a domain it ends in (with or without a leading dot).
fn bypassed(no_proxy: Option<&str>, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    no_proxy
        .into_iter()
        .flat_map(|list| list.split(','))
        .any(|entry| {
            let entry = entry.trim().trim_end_matches('.').to_ascii_lowercase();
            let domain = entry.trim_start_matches('.');
            entry == "*"
                || (!domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}"))))
        })
}

/// The proxy the registry lookup of `base` takes, from the Gateway's environment file: `None` for direct egress, which is also
/// the answer for a missing or unreadable file, an empty `HTTPS_PROXY`, a host `NO_PROXY` covers, or a malformed proxy URL. A
/// malformed one is logged without its value, which may hold credentials.
fn registry_proxy(file: Option<&str>, base: &str) -> Option<reqwest::Proxy> {
    let egress = egress(file?);
    let host = reqwest::Url::parse(base).ok()?.host_str()?.to_owned();
    let url = egress.https_proxy?;
    if bypassed(egress.no_proxy.as_deref(), &host) {
        return None;
    }
    let parsed = reqwest::Url::parse(&url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some());
    match parsed.and_then(|url| reqwest::Proxy::all(url).ok()) {
        Some(proxy) => Some(proxy),
        None => {
            tracing::warn!(
                file = ENVIRONMENT_FILE,
                "The HTTPS_PROXY for the analytics registry lookup is not a valid URL; using direct egress"
            );
            None
        }
    }
}

/// Resolves `v<version>` to the digest the registry serves for it: for a multi-platform image, its index digest. Only this
/// lookup honours the `HTTPS_PROXY` and `NO_PROXY` of the Gateway's `/etc/environment`, so a Gateway whose only way out is its
/// egress proxy reaches the registry; no other client or child process gets them.
async fn resolve(version: &str) -> Registry {
    let base = crate::var("ORBIT_ANALYTICS_REGISTRY_URL", "https://ghcr.io");
    let base = base.trim_end_matches('/');
    let file = tokio::fs::read_to_string(ENVIRONMENT_FILE).await.ok();
    let mut builder = reqwest::Client::builder().no_proxy();
    if let Some(proxy) = registry_proxy(file.as_deref(), base) {
        builder = builder.proxy(proxy);
    }
    let mut builder = builder
        .redirect(reqwest::redirect::Policy::limited(3))
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(2))
        .timeout(REGISTRY_TIMEOUT);
    if base.starts_with("https://") {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let Ok(bundle) = tokio::fs::read("/etc/ssl/certs/ca-certificates.crt").await else {
            return Registry::Unavailable;
        };
        let Ok(roots) = reqwest::Certificate::from_pem_bundle(&bundle) else {
            return Registry::Unavailable;
        };
        builder = builder.tls_certs_only(roots);
    }
    let Ok(client) = builder.build() else {
        return Registry::Unavailable;
    };
    let work = async {
        let token = match client
            .get(format!(
                "{base}/token?scope=repository:{REGISTRY_PATH}:pull"
            ))
            .send()
            .await
        {
            Ok(answer) if answer.status().is_success() => answer
                .json::<Value>()
                .await
                .ok()
                .and_then(|body| body["token"].as_str().map(str::to_owned)),
            Ok(_) => return Registry::Unavailable,
            Err(_) => return Registry::Unavailable,
        };
        let Some(token) = token else {
            return Registry::Unavailable;
        };
        let accept = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, \
            application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
        match client
            .head(format!("{base}/v2/{REGISTRY_PATH}/manifests/v{version}"))
            .bearer_auth(token)
            .header("Accept", accept)
            .send()
            .await
        {
            Ok(answer) => classify(
                answer.status().as_u16(),
                answer
                    .headers()
                    .get("docker-content-digest")
                    .and_then(|value| value.to_str().ok()),
            ),
            Err(_) => Registry::Unavailable,
        }
    };
    tokio::time::timeout(REGISTRY_TIMEOUT + Duration::from_secs(1), work)
        .await
        .unwrap_or(Registry::Unavailable)
}

/// Whether the Node's executor reports every action and input the steps use, each with the Node as its target.
async fn executor_ready(node: i64) -> bool {
    let report = tokio::time::timeout(Duration::from_secs(4), engine::node_report(node)).await;
    let Ok(Ok(report)) = report else {
        return false;
    };
    let listed = |field: &str, names: &[&str]| {
        report[field]
            .as_array()
            .is_some_and(|have| names.iter().all(|name| have.contains(&json!(name))))
    };
    listed("actions", &REQUIRED)
        && listed("node_targets", &REQUIRED)
        && listed("features", &FEATURES)
}

async fn ensure_available(
    tx: &mut AnyTransaction<'_>,
    target: &Target,
    process: i64,
) -> laravel::Result<bool> {
    tx.query(
        "select id from operations where status in ('queued','running','waiting') and
         ((target_type='process' and target_id=?) or
          (node_id=? and (kind='node.remove' or
          (kind in ('node.role_add','node.role_converge','node.role_remove','node.role_relocate')
           and json_extract(input,'$.role')='analytics'))) or lock_key = ?) limit 1",
    )
    .bind(process)
    .bind(target.node_id)
    .bind(format!("process:{process}"))
    .scalar::<i64>()
    .await
    .map(|row| row.is_none())
}

fn busy() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns the Plausible Process or Analytics role.",
    )
}

fn migration_running() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "analytics.migration_running",
        "An earlier update's createdb or migrate still runs on the analytics Node. Try again once it has ended.",
    )
}

/// The read of the one-shot containers on the Node: `{"containers": [{"name", "owner", "status"}]}`.
fn owned_read() -> Value {
    json!({"prefix":ONESHOT_PREFIX,"label":OWNER_LABEL,"timeout_seconds":5})
}

/// Whether a one-shot `createdb` or `migrate` of another Operation still runs on the Node, from a read of the Node's
/// one-shot containers. `None` when the Node does not answer.
fn others_running(observed: &Value, operation: Option<i64>) -> Option<bool> {
    let keep = operation.map(|id| id.to_string());
    Some(observed["containers"].as_array()?.iter().any(|found| {
        found["status"] != "exited"
            && found["status"] != "created"
            && found["status"] != "dead"
            && found["owner"]
                .as_str()
                .is_some_and(|owner| Some(owner) != keep.as_deref())
            && found["name"]
                .as_str()
                .is_some_and(|name| name.ends_with("-migrate") || name.ends_with("-createdb"))
    }))
}

async fn oneshots_running(node: i64) -> Option<bool> {
    let name = format!("analytics-oneshots-{}", uuid::Uuid::new_v4());
    let read = engine::request_read(
        node,
        node,
        &name,
        "docker.container.owned.read",
        owned_read(),
    );
    let line = tokio::time::timeout(Duration::from_secs(8), read)
        .await
        .ok()?
        .ok()??;
    if line["status"] != "output" {
        return None;
    }
    let observed: Value = serde_json::from_str(line["stdout"].as_str()?).ok()?;
    others_running(&observed, None)
}

fn executor_unavailable() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "analytics.executor_unavailable",
        "The analytics Node's executor cannot run this update. Converge the Node and try again.",
    )
}

pub(crate) async fn admit(
    version: &str,
    request_id: &str,
    identity: Option<Replay>,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    if let Some(identity) = &identity
        && let Some(reply) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(reply);
    }
    let initial = match target(&mut tx).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let process = initial
        .process_id
        .ok_or_else(|| engine::fail("analytics.runtime_missing"))?;
    if !ensure_available(&mut tx, &initial, process).await? {
        return Ok(busy());
    }
    let previous = tx.query("select value from settings where scope_type = 'node' and scope_id = ? and key = 'analytics.plausible_version' and is_secret = 0")
        .bind(initial.node_id).scalar::<String>().await?
        .unwrap_or_else(|| crate::var("ORBIT_ANALYTICS_PLAUSIBLE_VERSION", "3.2.1"));
    let recipient =
        crate::families::database::credentials::recipient_in(&mut tx, initial.node_id).await?;
    tx.rollback().await?;
    if downgrade(version, &previous) {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.version_downgrade",
            &format!(
                "Plausible {version} is older than the pinned {previous}; an update never downgrades."
            ),
        ));
    }
    let key = SpecKey::load()?;
    if render(&initial, version, &previous, None, &key).is_none() {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.runtime_invalid",
            "The Plausible Process configuration is invalid.",
        ));
    }
    if recipient.is_none() || !executor_ready(initial.node_id).await {
        return Ok(executor_unavailable());
    }
    match oneshots_running(initial.node_id).await {
        Some(false) => {}
        Some(true) => return Ok(migration_running()),
        None => return Ok(executor_unavailable()),
    }
    let digest = match resolve(version).await {
        Registry::Digest(digest) => digest,
        Registry::Unknown => {
            return Ok(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "analytics.version_unknown",
                &format!("The registry has no Plausible {version}."),
            ));
        }
        Registry::Unavailable => {
            return Ok(reject(
                StatusCode::SERVICE_UNAVAILABLE,
                "analytics.registry_unavailable",
                "The registry could not confirm that version. Try again.",
            ));
        }
    };
    let Some(intent) = render(&initial, version, &previous, Some(&digest), &key) else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.runtime_invalid",
            "The Plausible Process configuration is invalid.",
        ));
    };

    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    if let Some(identity) = &identity
        && let Some(reply) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(reply);
    }
    match target(&mut tx).await? {
        Ok(current)
            if current == initial && ensure_available(&mut tx, &current, process).await? => {}
        Ok(_) => return Ok(busy()),
        Err(answer) => return Ok(answer),
    }
    let lock = format!("process:{process}");
    let now = engine::now();
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
            request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'node',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(initial.node_id).bind(initial.node_id).bind(intent.to_string()).bind(request_id)
        .bind(identity.as_ref().map(|value| &value.key)).bind(identity.as_ref().map(|value| &value.fingerprint))
        .bind(&lock).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| engine::fail("analytics.operation_missing"))?;
    let admitted = engine::now_ms();
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":admitted,"budget_seconds":1800,
        "deadline_ms":admitted+1_800_000,
        "receipt_plan":{"kind":KIND,"fence":lock,"dynamic":true,"steps":{},"intent":{"operation":id}}
    }});
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    // The Operation's status also goes out on private-orbit, as PHP's broadcaster sends analytics.update.
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let response = public_http::operation_receipt(&mut tx, id, request_id).await?;
    crate::credential_admission::commit(tx).await?;
    drop(writer);
    if engine::publish_start(id).await.is_err() {
        tracing::warn!(operation = id, "Analytics update start remains pending");
    }
    Ok(response)
}

/// How a container the plan read relates to this update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Absent,
    /// The Process's own container, with the spec before or after the update.
    Before,
    After,
    /// A container at that name that is not the Process's own: never touched.
    Foreign,
}

fn seen(observed: Option<&Value>, input: &Value) -> Seen {
    let Some(container) = observed.filter(|value| value.is_object()) else {
        return Seen::Absent;
    };
    let labels = &container["labels"];
    let process = input["process_id"]
        .as_i64()
        .map(|id| id.to_string())
        .unwrap_or_default();
    if labels["orbit.managed"] != "true"
        || labels["orbit.container.kind"] != "process"
        || labels["orbit.process.id"] != process.as_str()
    {
        return Seen::Foreign;
    }
    // After first: an update to the version that already runs has the same spec before and after, and is applied.
    if labels["orbit.process.spec"] == input["after"]["spec"] {
        Seen::After
    } else if labels["orbit.process.spec"] == input["before"]["spec"]
        || input["legacy_before_spec"]
            .as_str()
            .is_some_and(|expected| {
                labels["orbit.process.spec"].as_str().is_some_and(|label| {
                    SpecKey::load().is_ok_and(|key| key.legacy_label(label) == expected)
                })
            })
    {
        Seen::Before
    } else {
        Seen::Foreign
    }
}

fn read(name: &str) -> Value {
    json!({"action":"docker.container.read","observe":true,
        "input":{"name":name,"labels":LABELS,"presence":true,"timeout_seconds":5}})
}

fn probe(input: &Value) -> Value {
    json!({"action":"http.probe","input":{"url":input["health_url"],"budget_ms":HEALTH_MS}})
}

fn remove(name: &str, id: &Value) -> Value {
    json!({"action":"docker.container.ensure","input":{
        "name":name,"state":"absent","expected_id":id,"force":true,"timeout_seconds":60}})
}

fn rename(from: &str, to: &str, id: &Value, start: bool) -> Value {
    let mut input = json!({"from":from,"to":to,"expected_id":id,"timeout_seconds":90});
    input[if start { "start" } else { "stop" }] = json!(true);
    json!({"action":"docker.container.rename","input":input})
}

fn oneshot(input: &Value, operation: i64, phase: &str) -> Value {
    json!({"action":"docker.container.oneshot","seal_environment":true,"receipt_expect":{},"input":{
        "name":format!("{ONESHOT_PREFIX}{operation}-{phase}"),"image":input["after"]["image"],
        "command":["/entrypoint.sh","db",phase],"mounts":input["after"]["mounts"],
        "labels":{OWNER_LABEL: operation.to_string()},"timeout_seconds":ONESHOT_SECONDS,
    }})
}

/// A health check in two reads: an optional first read of the budget a started Plausible may need, then the read whose
/// failure fails the step. A new container refuses connections until it has started and migrated its caches.
fn health<'a>(
    step: &impl Fn(&str) -> Option<&'a StepRow>,
    input: &Value,
    name: &str,
) -> Option<Next> {
    let first = format!("{name}-wait");
    if step(&first).is_none() {
        let mut spec = probe(input);
        spec["optional"] = json!(true);
        return Some(Next::Step { name: first, spec });
    }
    let waited = step(&first).is_some_and(|first| first.status == "done");
    if step(name).is_none() && !waited {
        return Some(Next::Step {
            name: name.to_owned(),
            spec: probe(input),
        });
    }
    None
}

/// The next step of one update, from its input and the steps it ran.
pub(in crate::families) fn next(input: &Value, steps: &[StepRow]) -> laravel::Result<Next> {
    let step = |name: &str| steps.iter().find(|step| step.name == name);
    let done = |name: &str| step(name).is_some_and(|step| step.status == "done");
    let output = |name: &str| {
        step(name)
            .filter(|step| step.status == "done")
            .and_then(|step| step.output.as_deref())
            .and_then(|output| serde_json::from_str::<Value>(output).ok())
    };
    let emit = |name: &str, spec: Value| {
        Ok(Next::Step {
            name: name.to_owned(),
            spec,
        })
    };
    let operation = input["operation"]
        .as_i64()
        .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
    let main = input["before"]["container"]
        .as_str()
        .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
    let previous = format!("{main}-previous");

    // Admission pinned the version's digest; there is no other source.
    if !input["digest"].is_string() {
        return Ok(Next::Fail("analytics.runtime_invalid"));
    }
    if !input["after"]["spec"].is_string() {
        return Ok(Next::Fail("analytics.runtime_invalid"));
    }

    // Settle what an earlier run may have left: the Process container moved aside, or both containers.
    for (name, container) in [("read-main", main), ("read-previous", previous.as_str())] {
        if step(name).is_none() {
            return emit(name, read(container));
        }
    }
    let at_main = output("read-main");
    let at_previous = output("read-previous");
    let id_of = |seen: &Option<Value>| seen.as_ref().map_or(Value::Null, |seen| seen["id"].clone());
    let restore_previous = || -> Option<Next> {
        if step("settle-restore").is_none() {
            return Some(Next::Step {
                name: "settle-restore".into(),
                spec: rename(&previous, main, &id_of(&at_previous), true),
            });
        }
        if step("settle-read").is_none() {
            return Some(Next::Step {
                name: "settle-read".into(),
                spec: read(main),
            });
        }
        None
    };
    let current = match (
        seen(at_main.as_ref(), input),
        seen(at_previous.as_ref(), input),
    ) {
        (Seen::Foreign, _) | (_, Seen::Foreign) | (Seen::Absent, Seen::Absent) => {
            return Ok(Next::Fail("analytics.runtime_changed"));
        }
        (Seen::Absent, _) => {
            if let Some(next) = restore_previous() {
                return Ok(next);
            }
            output("settle-read")
        }
        (_, Seen::Before | Seen::After) => {
            if step("settle-probe").is_none() {
                let mut spec = probe(input);
                spec["optional"] = json!(true);
                return emit("settle-probe", spec);
            }
            if done("settle-probe") {
                if step("settle-remove").is_none() {
                    return emit("settle-remove", remove(&previous, &id_of(&at_previous)));
                }
                at_main
            } else {
                if step("settle-remove-main").is_none() {
                    return emit("settle-remove-main", remove(main, &id_of(&at_main)));
                }
                if let Some(next) = restore_previous() {
                    return Ok(next);
                }
                output("settle-read")
            }
        }
        (_, Seen::Absent) => at_main,
    };
    let running = current
        .as_ref()
        .is_some_and(|seen| seen["status"] == "running");
    let result = json!({"ready":true,"version":input["version"],"previous_version":input["previous_version"]});
    match seen(current.as_ref(), input) {
        // Already on the new version: check its health and change nothing.
        Seen::After if running => {
            if let Some(next) = health(&step, input, "check-health") {
                return Ok(next);
            }
            return Ok(Next::Finish(result));
        }
        Seen::Before if running => {}
        _ => return Ok(Next::Fail("analytics.runtime_changed")),
    }
    let before_id = id_of(&current);

    if step("check-oneshots").is_none() {
        return emit(
            "check-oneshots",
            json!({"action":"docker.container.owned.read","observe":true,"input":owned_read()}),
        );
    }
    if output("check-oneshots").and_then(|observed| others_running(&observed, Some(operation)))
        != Some(false)
    {
        return Ok(Next::Fail("analytics.migration_running"));
    }
    if step("sweep").is_none() {
        return emit(
            "sweep",
            json!({"action":"docker.container.sweep","input":{
                "prefix":ONESHOT_PREFIX,"label":OWNER_LABEL,"keep":operation.to_string(),"timeout_seconds":60}}),
        );
    }
    if step("pull-image").is_none() {
        return emit(
            "pull-image",
            json!({"action":"docker.image.ensure","input":{
                "name":REPOSITORY,"digest":input["digest"],"state":"present","timeout_seconds":540}}),
        );
    }
    for phase in ["createdb", "migrate"] {
        if step(phase).is_none() {
            return emit(phase, oneshot(input, operation, phase));
        }
        if output(phase).is_none_or(|ran| ran["exit_code"] != 0) {
            return Ok(Next::Fail("analytics.migration_failed"));
        }
    }
    // The rollback, staged before the move: engine cleanup that runs only after its own step was published.
    if step("rollback-remove-new").is_none() {
        return emit(
            "rollback-remove-new",
            json!({"action":"docker.container.ensure","cleanup_only":true,
                "cleanup_after":"create","cleanup_published":true,"require_done":["create"],
                "input_from":{"step":"create","field":"id","target":"expected_id"},
                "input":{"name":main,"state":"absent","expected_id":Value::Null,"force":true,"timeout_seconds":60}}),
        );
    }
    if step("rollback-restore").is_none() {
        let mut spec = rename(&previous, main, &before_id, true);
        spec["cleanup_only"] = json!(true);
        spec["cleanup_after"] = json!("stop-aside");
        spec["cleanup_published"] = json!(true);
        return emit("rollback-restore", spec);
    }
    if step("rollback-probe").is_none() {
        let mut spec = probe(input);
        spec["cleanup_only"] = json!(true);
        spec["cleanup_after"] = json!("rollback-restore");
        spec["require_done"] = json!(["rollback-restore"]);
        spec["ignore_failure"] = json!(true);
        spec["optional"] = json!(true);
        return emit("rollback-probe", spec);
    }
    if step("stop-aside").is_none() {
        return emit("stop-aside", rename(main, &previous, &before_id, false));
    }
    if step("create").is_none() {
        let after = &input["after"];
        let labels = json!({"orbit.managed":"true","orbit.container.kind":"process",
            "orbit.process.id":input["process_id"].as_i64().unwrap_or_default().to_string(),
            "orbit.process.spec":after["spec"]});
        let mut create = json!({"name":main,"image":after["image"],"command":after["command"],"restart":after["restart"],
            "ports":after["ports"],"mounts":after["mounts"],"labels":labels,"timeout_seconds":90});
        if after["working_directory"].is_string() {
            create["working_directory"] = after["working_directory"].clone();
        }
        return emit(
            "create",
            json!({"action":"docker.container.process.create","seal_environment":true,
                "receipt_expect":{},"input":create}),
        );
    }
    if let Some(next) = health(&step, input, "health") {
        return Ok(next);
    }
    if step("remove-previous").is_none() {
        return emit("remove-previous", remove(&previous, &before_id));
    }
    Ok(Next::Finish(result))
}

/// Signs one order whose sealed box carries the Process environment, bound to that exact order and opened only by the
/// Node's recipient key. The environment is read from the Process now and is never in the Operation. `analytics.update`'s
/// replacement container and `process.create`'s container use it.
pub(crate) async fn sign_sealed(
    id: i64,
    step: &StepRow,
    input: Value,
) -> laravel::Result<(String, String, u64)> {
    #[derive(laravel::db::FromRow)]
    struct Sealing {
        runtime_config: Option<String>,
        recipient: Option<String>,
        restart_policy: Option<String>,
        working_directory: Option<String>,
        node_id: i64,
        process_id: i64,
        kind: String,
    }
    let found = gateway_db()?
        .query(
            "select p.runtime_config, n.executor_database_recipient as recipient, p.restart_policy, p.working_directory,
                n.id as node_id, p.id as process_id, o.kind
             from operations o join processes p on p.id = json_extract(o.input,'$.process_id')
             join nodes n on n.id = o.node_id where o.id = ? and o.kind in (?, ?) and o.status = 'running'",
        )
        .bind(id)
        .bind(KIND)
        .bind(PROCESS_CREATE)
        .select_one_as::<Sealing>()
        .await?
        .ok_or_else(|| engine::fail("analytics.environment_unavailable"))?;
    let code = if found.kind == KIND {
        "analytics.environment_unavailable"
    } else {
        "process.environment_unavailable"
    };
    let unavailable = || engine::fail(code);
    let recipient = found
        .recipient
        .filter(|key| seal::contributory(key))
        .ok_or_else(unavailable)?;
    let target = Target {
        assignment_id: 0,
        node_id: found.node_id,
        name: String::new(),
        platform: String::new(),
        status: String::new(),
        user: String::new(),
        wireguard_ip: None,
        process_id: Some(found.process_id),
        desired_state: None,
        runtime_config: found.runtime_config,
        restart_policy: found.restart_policy,
        working_directory: found.working_directory,
    };
    let (_, environment) = normalized(&target).ok_or_else(unavailable)?;
    engine::sign_order_with(
        id,
        &step.name,
        step.node_id,
        &step.action,
        &step.target,
        input,
        |order| {
            let binding = json!({
                "action": order.action,
                "operation": order.operation.as_str(),
                "node": order.node.as_str(),
                "nonce": order.nonce.to_string(),
                "input": order.input,
            });
            let plaintext = serde_json::to_vec(
                &json!({"binding": binding, "secret": {"environment": environment}}),
            )
            .map_err(|_| unavailable())?;
            order.input["sealed"] =
                json!(seal::seal(&recipient, &plaintext).map_err(|_| unavailable())?);
            Ok(())
        },
    )
}

/// The error code of a failed run, from the step that failed.
fn failure_code(steps: &[StepRow], failed: Option<&str>) -> &'static str {
    let step = failed.and_then(|name| steps.iter().find(|step| step.name == name));
    match (failed, step.and_then(|step| step.error_code.as_deref())) {
        (Some("pull-image"), _) => "analytics.image_pull_failed",
        (Some("createdb" | "migrate"), Some("docker.oneshot_running")) => {
            "analytics.migration_unknown"
        }
        (Some("createdb" | "migrate"), _) => "analytics.migration_failed",
        _ => "analytics.update_failed",
    }
}

/// The code a planner refusal ends the run with.
fn planned_code(code: &str) -> &'static str {
    match code {
        "analytics.version_unknown" => "analytics.version_unknown",
        "analytics.runtime_changed" => "analytics.runtime_changed",
        "analytics.runtime_invalid" => "analytics.runtime_invalid",
        "analytics.migration_failed" => "analytics.migration_failed",
        "analytics.migration_running" => "analytics.migration_running",
        _ => "analytics.update_failed",
    }
}

/// The terminal projection: the Operation's status and result, and on success the Process's new runtime configuration
/// and the pinned version. A failure whose restore did not leave a healthy previous container marks the Process failed.
pub(crate) async fn project(
    tx: &mut AnyTransaction<'_>,
    row: &OpRow,
    state: &Value,
    steps: &[StepRow],
    intent: &Value,
) -> laravel::Result<()> {
    let outcome = &state["engine"]["receipt_outcome"];
    let mut input: Value =
        serde_json::from_str(&row.input).map_err(|_| engine::fail("engine.plan_input_invalid"))?;
    if let (Some(object), Some(fields)) = (input.as_object_mut(), intent.as_object()) {
        object.extend(fields.clone());
    }
    let process = input["process_id"]
        .as_i64()
        .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
    let node = input["node_id"]
        .as_i64()
        .ok_or_else(|| engine::fail("engine.plan_input_invalid"))?;
    let mut status = outcome["status"].as_str().unwrap_or("failed").to_owned();
    let mut failed_step = outcome["failed_step"].as_str().map(str::to_owned);
    let mut code = None;
    if status == "succeeded" {
        let target = tx.query(TARGET).select_one_as::<Target>().await?;
        let key = SpecKey::load()?;
        let stored = target
            .as_ref()
            .filter(|target| target.process_id == Some(process))
            .zip(input["digest"].as_str())
            .and_then(|(target, digest)| {
                after_config(target, digest).filter(|config| {
                    if input.get("legacy_before_spec").is_some() {
                        container(config, target, process, &key)
                            .is_some_and(|after| after["spec"] == input["after"]["spec"])
                    } else {
                        input["after"]["spec"] == legacy_spec(config, target)
                    }
                })
            });
        if let Some(config) = stored {
            tx.query("update processes set runtime_config = ?, status = 'active', failed_step = null, error_code = null,
                      updated_at = datetime('now') where id = ?")
                .bind(crate::php_json::encode(&config))
                .bind(process)
                .statement()
                .await?;
            tx.query("insert into settings (scope_type,scope_id,key,value,is_secret,created_at,updated_at)
                      values ('node',?,'analytics.plausible_version',?,0,datetime('now'),datetime('now'))
                      on conflict(scope_type,scope_id,key) do update set value = excluded.value, is_secret = 0,
                      updated_at = excluded.updated_at")
                .bind(node)
                .bind(input["version"].as_str().unwrap_or_default())
                .statement()
                .await?;
            let result = json!({"ready":true,"version":input["version"],"previous_version":input["previous_version"]});
            return engine::change(
                tx,
                row.id,
                true,
                "status='succeeded', finished_at=?, lock_key=null, current_step=null, failed_step=null,
                 error_code=null, result=?",
                vec![json!(engine::now()), result],
            )
            .await;
        }
        // The Process changed under the fence: keep its record and report the drift.
        status = "failed".into();
        failed_step = Some("project".into());
        code = Some("analytics.runtime_changed");
    }
    let code = code.unwrap_or_else(|| {
        if outcome["timed_out"] == true {
            "operation.timed_out"
        } else if let Some(planned) = outcome["error_code"].as_str() {
            planned_code(planned)
        } else {
            failure_code(steps, failed_step.as_deref())
        }
    });
    let moved = steps
        .iter()
        .any(|step| step.name == "stop-aside" && step.first_order_expires_ms.is_some());
    let restored = steps
        .iter()
        .any(|step| step.name == "rollback-restore" && step.status == "done");
    let healthy = steps
        .iter()
        .any(|step| step.name == "rollback-probe" && step.status == "done");
    let failed = status == "failed";
    let mut result = json!([]);
    if failed {
        result = json!({"error_code":code,"rolled_back":!moved || restored});
        if moved {
            result["restored_healthy"] = json!(restored && healthy);
        }
    }
    if moved && !(restored && healthy) {
        tx.query(
            "update processes set status = 'failed', failed_step = null, error_code = ?,
                  updated_at = datetime('now') where id = ?",
        )
        .bind(code)
        .bind(process)
        .statement()
        .await?;
    }
    engine::change(
        tx,
        row.id,
        true,
        "status=?, finished_at=?, lock_key=null, current_step=null, failed_step=?, error_code=?, result=?",
        vec![
            json!(status),
            json!(engine::now()),
            json!(failed_step.filter(|_| failed)),
            json!(failed.then_some(code)),
            result,
        ],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:33e60bfb40f2df5da00f8753b76fad04f67dba3abe6d73eb516e440e3fb62985";

    fn target() -> Target {
        Target {
            assignment_id: 8,
            node_id: 7,
            name: "analytics".into(),
            platform: "linux".into(),
            status: "active".into(),
            user: "orbit".into(),
            wireguard_ip: Some("10.0.0.7".into()),
            process_id: Some(12),
            desired_state: Some("running".into()),
            runtime_config: Some(
                r#"{"image":"ghcr.io/plausible/community-edition:v3.2.0","command":["/entrypoint.sh","run"],"environment":{"SECRET_KEY_BASE":"fixture","BASE_URL":"https://analytics.orbit"},"ports":[],"volumes":[]}"#.into(),
            ),
            restart_policy: Some("unless-stopped".into()),
            working_directory: None,
        }
    }

    fn step(id: i64, name: &str, status: &str, output: Option<&str>) -> StepRow {
        StepRow {
            id,
            name: name.into(),
            node_id: 7,
            action: String::new(),
            target: "7".into(),
            after: "[]".into(),
            status: status.into(),
            sends: 1,
            budget_ms: 0,
            resend_ms: 0,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: output.map(str::to_owned),
            error_code: None,
            first_order_expires_ms: Some(1),
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    fn input() -> Value {
        let mut input = render(
            &target(),
            "3.2.1",
            "3.2.0",
            Some(DIGEST),
            &SpecKey::fixture(),
        )
        .expect("rendered");
        input["operation"] = json!(41);
        input
    }

    fn observed(input: &Value, which: &str, id: char) -> String {
        json!({"id":id.to_string().repeat(64),"status":"running","started_at":"t","image":"i","labels":{
            "orbit.managed":"true","orbit.container.kind":"process","orbit.process.id":"12",
            "orbit.process.spec":input[which]["spec"]}})
        .to_string()
    }

    /// Walks the planner, answering each new step from `answers`, or `done` with no output.
    fn walk(input: &Value, answers: &[(&str, &str, Option<String>)]) -> Vec<String> {
        let mut steps = Vec::new();
        let mut planned = Vec::new();
        for id in 1..=40 {
            match next(input, &steps).expect("planned") {
                Next::Step { name, .. } => {
                    let (status, output) =
                        answers.iter().find(|(step, _, _)| *step == name).map_or(
                            (
                                "done",
                                (name == "check-oneshots")
                                    .then(|| r#"{"containers":[]}"#.to_owned()),
                            ),
                            |(_, status, output)| (*status, output.clone()),
                        );
                    steps.push(step(id, &name, status, output.as_deref()));
                    planned.push(name);
                }
                Next::Finish(_) => {
                    planned.push("finish".into());
                    return planned;
                }
                Next::Fail(code) | Next::FailObserved { code, .. } => {
                    planned.push(format!("fail:{code}"));
                    return planned;
                }
            }
        }
        planned
    }

    #[test]
    fn the_after_spec_is_the_spec_of_the_configuration_the_projection_stores() {
        let target = target();
        let input =
            render(&target, "3.2.1", "3.2.0", Some(DIGEST), &SpecKey::fixture()).expect("rendered");
        let stored = after_config(&target, DIGEST).expect("config");
        assert_eq!(stored["image"], format!("{REPOSITORY}@{DIGEST}"));
        assert_eq!(
            container(&stored, &target, 12, &SpecKey::fixture()).expect("after")["spec"],
            input["after"]["spec"]
        );
        assert_eq!(input["after"]["image"], format!("{REPOSITORY}@{DIGEST}"));
        assert!(
            !input.to_string().contains("fixture"),
            "no environment value in the public input"
        );
    }

    #[test]
    fn the_spec_matches_phps_spec_for_the_same_configuration() {
        // PHP's DockerProcessRenderer::specHash of this configuration, with the image the Swamp path pinned.
        let target = target();
        let (mut config, _) = normalized(&target).expect("normalized");
        config["image"] = json!("ghcr.io/plausible/community-edition:v3.2.1");
        assert_eq!(
            container(&config, &target, 12, &SpecKey::fixture()).expect("container")["spec"],
            "6c0d24a37dad72f42d41357457277e1c21569d26b7d4b71803d960607b11e8c3"
        );
    }

    #[tokio::test]
    async fn a_matching_legacy_label_is_replaceable_on_update() {
        let app = laravel::Application::configure()
            .with_config(|config, _| {
                config.app.key = Some("base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into());
            })
            .create();
        app.scope(async || {
            let target = target();
            let input = input();
            let (config, _) = normalized(&target).expect("normalized");
            let old = legacy_spec(&config, &target);
            assert!(!input.to_string().contains(&old));
            let mut observed: Value =
                serde_json::from_str(&observed(&input, "before", 'a')).expect("observation");
            observed["labels"]["orbit.process.spec"] = json!(old);
            assert!(matches!(seen(Some(&observed), &input), Seen::Before));
            observed["labels"]["orbit.process.id"] = json!("13");
            assert!(matches!(seen(Some(&observed), &input), Seen::Foreign));
        })
        .await;
    }

    #[test]
    fn downgrades_are_refused_and_equal_or_newer_versions_are_not() {
        assert!(downgrade("3.2.0", "3.2.1"));
        assert!(downgrade("2.9.9", "3.0.0"));
        assert!(!downgrade("3.2.1", "3.2.1"));
        assert!(!downgrade("3.10.0", "3.9.9"));
    }

    #[test]
    fn only_a_missing_manifest_is_an_unknown_version() {
        assert_eq!(classify(200, Some(DIGEST)), Registry::Digest(DIGEST.into()));
        assert_eq!(classify(404, None), Registry::Unknown);
        assert_eq!(classify(429, None), Registry::Unavailable);
        assert_eq!(classify(503, None), Registry::Unavailable);
        assert_eq!(classify(200, Some("sha256:short")), Registry::Unavailable);
        assert_eq!(classify(401, None), Registry::Unavailable);
    }

    #[test]
    fn a_full_update_plans_every_step_and_stages_the_rollback_before_the_move() {
        let input = input();
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some(observed(&input, "before", 'a'))),
                ("read-previous", "done", Some("null".into())),
                ("createdb", "done", Some(r#"{"exit_code":0}"#.into())),
                ("migrate", "done", Some(r#"{"exit_code":0}"#.into())),
                (
                    "create",
                    "done",
                    Some(format!(r#"{{"id":"{}","started_at":"t"}}"#, "b".repeat(64))),
                ),
            ],
        );
        assert_eq!(
            planned,
            [
                "read-main",
                "read-previous",
                "check-oneshots",
                "sweep",
                "pull-image",
                "createdb",
                "migrate",
                "rollback-remove-new",
                "rollback-restore",
                "rollback-probe",
                "stop-aside",
                "create",
                "health-wait",
                "remove-previous",
                "finish",
            ]
        );
    }

    #[test]
    fn the_rollback_removes_only_the_container_the_create_step_answered() {
        let input = input();
        let mut steps = Vec::new();
        for (id, name) in [
            "read-main",
            "read-previous",
            "check-oneshots",
            "sweep",
            "pull-image",
            "createdb",
            "migrate",
        ]
        .into_iter()
        .enumerate()
        {
            let output = match name {
                "read-main" => Some(observed(&input, "before", 'a')),
                "read-previous" => Some("null".into()),
                "createdb" | "migrate" => Some(r#"{"exit_code":0}"#.into()),
                "check-oneshots" => Some(r#"{"containers":[]}"#.into()),
                _ => None,
            };
            steps.push(step(
                i64::try_from(id).unwrap_or(0) + 1,
                name,
                "done",
                output.as_deref(),
            ));
        }
        let Next::Step { name, spec } = next(&input, &steps).expect("planned") else {
            panic!("a step");
        };
        assert_eq!(name, "rollback-remove-new");
        assert_eq!(spec["require_done"], json!(["create"]));
        assert_eq!(spec["input_from"]["step"], "create");
        assert_eq!(spec["cleanup_only"], true);
    }

    #[test]
    fn a_failed_migration_stops_before_anything_moves() {
        let input = input();
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some(observed(&input, "before", 'a'))),
                ("read-previous", "done", Some("null".into())),
                ("migrate", "done", Some(r#"{"exit_code":1}"#.into())),
            ],
        );
        assert_eq!(
            planned.last().map(String::as_str),
            Some("fail:analytics.migration_failed")
        );
        assert!(!planned.iter().any(|name| name == "stop-aside"));
    }

    #[test]
    fn an_already_applied_version_only_checks_health_and_stages_no_removal() {
        let input = input();
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some(observed(&input, "after", 'a'))),
                ("read-previous", "done", Some("null".into())),
            ],
        );
        assert_eq!(
            planned,
            ["read-main", "read-previous", "check-health-wait", "finish"]
        );
    }

    #[test]
    fn the_pinned_version_again_is_already_applied_even_when_before_and_after_share_a_spec() {
        let mut input = input();
        input["before"]["spec"] = input["after"]["spec"].clone();
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some(observed(&input, "after", 'a'))),
                ("read-previous", "done", Some("null".into())),
            ],
        );
        assert_eq!(
            planned,
            ["read-main", "read-previous", "check-health-wait", "finish"]
        );
    }

    #[test]
    fn a_leftover_previous_container_is_restored_before_the_update() {
        let input = input();
        let previous = observed(&input, "before", 'c');
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some("null".into())),
                ("read-previous", "done", Some(previous.clone())),
                ("settle-read", "done", Some(previous)),
            ],
        );
        assert_eq!(
            &planned[..5],
            [
                "read-main",
                "read-previous",
                "settle-restore",
                "settle-read",
                "check-oneshots"
            ]
        );
    }

    #[test]
    fn both_containers_keep_the_healthy_main_or_restore_the_previous_one() {
        let input = input();
        let main = observed(&input, "after", 'a');
        let previous = observed(&input, "before", 'c');
        let healthy = walk(
            &input,
            &[
                ("read-main", "done", Some(main.clone())),
                ("read-previous", "done", Some(previous.clone())),
            ],
        );
        assert_eq!(
            healthy,
            [
                "read-main",
                "read-previous",
                "settle-probe",
                "settle-remove",
                "check-health-wait",
                "finish"
            ]
        );
        let unhealthy = walk(
            &input,
            &[
                ("read-main", "done", Some(main)),
                ("read-previous", "done", Some(previous.clone())),
                ("settle-probe", "failed", None),
                ("settle-read", "done", Some(previous)),
            ],
        );
        assert_eq!(
            &unhealthy[..7],
            [
                "read-main",
                "read-previous",
                "settle-probe",
                "settle-remove-main",
                "settle-restore",
                "settle-read",
                "check-oneshots"
            ]
        );
    }

    #[test]
    fn a_foreign_container_is_never_touched() {
        let input = input();
        let foreign =
            json!({"id":"f".repeat(64),"status":"running","labels":{"orbit.managed":"true"}})
                .to_string();
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some(foreign)),
                ("read-previous", "done", Some("null".into())),
            ],
        );
        assert_eq!(
            planned,
            [
                "read-main",
                "read-previous",
                "fail:analytics.runtime_changed"
            ]
        );
    }

    #[test]
    fn an_unpinned_input_never_reaches_the_node() {
        let mut input =
            render(&target(), "3.2.1", "3.2.0", None, &SpecKey::fixture()).expect("rendered");
        input["operation"] = json!(41);
        assert!(matches!(
            next(&input, &[]).expect("planned"),
            Next::Fail("analytics.runtime_invalid")
        ));
    }

    #[test]
    fn another_operations_running_migration_stops_the_update_before_createdb() {
        let input = input();
        let running = json!({"containers":[{"name":"orbit-analytics-7-migrate","owner":"7","status":"running"}]})
            .to_string();
        let planned = walk(
            &input,
            &[
                ("read-main", "done", Some(observed(&input, "before", 'a'))),
                ("read-previous", "done", Some("null".into())),
                ("check-oneshots", "done", Some(running)),
            ],
        );
        assert_eq!(
            planned,
            [
                "read-main",
                "read-previous",
                "check-oneshots",
                "fail:analytics.migration_running"
            ]
        );
        let own = json!({"containers":[
            {"name":"orbit-analytics-41-migrate","owner":"41","status":"running"},
            {"name":"orbit-analytics-7-migrate","owner":"7","status":"exited"}]});
        assert_eq!(others_running(&own, Some(41)), Some(false));
        assert_eq!(others_running(&own, None), Some(true));
        assert_eq!(others_running(&json!({}), Some(41)), None);
    }

    #[test]
    fn the_environment_file_parses_plain_quoted_exported_and_commented_lines() {
        let text = "# egress\n\nPATH=/usr/bin\nexport https_proxy='http://lower:3128'\nHTTPS_PROXY=\"http://10.253.0.1:3128\"\n  NO_PROXY = localhost,.orbit \nno_proxy=ignored\nnot a line\n";
        assert_eq!(
            egress(text),
            Egress {
                https_proxy: Some("http://10.253.0.1:3128".into()),
                no_proxy: Some("localhost,.orbit".into()),
            }
        );
        assert_eq!(
            egress("https_proxy=http://lower:3128\n")
                .https_proxy
                .as_deref(),
            Some("http://lower:3128")
        );
        assert_eq!(egress("HTTPS_PROXY=\"\"\n"), Egress::default());
        assert_eq!(egress(""), Egress::default());
    }

    #[test]
    fn no_proxy_sends_ghcr_direct_by_host_domain_or_wildcard() {
        for list in [
            "ghcr.io",
            ".ghcr.io",
            "localhost, ghcr.io",
            "io",
            "*",
            "GHCR.IO",
        ] {
            assert!(bypassed(Some(list), "ghcr.io"), "{list}");
        }
        for list in [
            "localhost,127.0.0.1,.orbit,10.45.0.0/24",
            "xghcr.io",
            "",
            ",",
        ] {
            assert!(!bypassed(Some(list), "ghcr.io"), "{list}");
        }
        assert!(!bypassed(None, "ghcr.io"));
    }

    #[test]
    fn the_registry_proxy_comes_only_from_a_readable_file_with_a_valid_url() {
        let base = "https://ghcr.io";
        assert!(registry_proxy(None, base).is_none(), "no file: direct");
        assert!(registry_proxy(Some("PATH=/usr/bin\n"), base).is_none());
        let proxied = "HTTPS_PROXY=http://10.253.0.1:3128\nNO_PROXY=localhost,.orbit\n";
        assert!(registry_proxy(Some(proxied), base).is_some());
        let bypass = "HTTPS_PROXY=http://10.253.0.1:3128\nNO_PROXY=ghcr.io\n";
        assert!(registry_proxy(Some(bypass), base).is_none());
        for malformed in [
            "HTTPS_PROXY=not a url\n",
            "HTTPS_PROXY=ftp://user:secret@proxy:21\n",
            "HTTPS_PROXY=http://\n",
        ] {
            assert!(
                registry_proxy(Some(malformed), base).is_none(),
                "{malformed}"
            );
        }
        assert!(
            registry_proxy(Some("HTTPS_PROXY=http://user:secret@10.0.0.1:3128\n"), base).is_some()
        );
    }

    #[test]
    fn failure_codes_name_what_failed() {
        let mut migrate = step(1, "migrate", "failed", None);
        migrate.error_code = Some("docker.oneshot_running".into());
        assert_eq!(
            failure_code(&[migrate], Some("migrate")),
            "analytics.migration_unknown"
        );
        let mut pull = step(1, "pull-image", "failed", None);
        pull.error_code = Some("docker.pull_failed".into());
        assert_eq!(
            failure_code(&[pull], Some("pull-image")),
            "analytics.image_pull_failed"
        );
        assert_eq!(failure_code(&[], Some("health")), "analytics.update_failed");
    }
}
