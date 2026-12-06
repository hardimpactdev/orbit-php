//! Move a digest-bound private archive over the Gateway's pinned SSH connections.
use std::collections::BTreeMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::oneshot;

use crate::activity_http::gateway_db;
use crate::engine::{self, StepRow, receipt_bound};
use crate::families::{EngineHandler, core_ops::route_caddy, receipt_plan};
use crate::route_engine::{self, Outputs, Step};
use orbit_executor_core::action::Action;

const BYTE_LIMIT: u64 = 16 << 30;
const RELAY_SECONDS: u64 = 900;
pub(in crate::families) const KIND: &str = "instance.transfer";
pub(crate) const PLAN: &str = "instance.transfer.r1";
const RELAY: &str = "archive.relay.private";
const CONFIRM_PUBLICATION: &str = "route.transfer.confirm";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

type RunningRelay = BTreeMap<i64, Option<oneshot::Sender<()>>>;
static RUNNING: LazyLock<Mutex<RunningRelay>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn running() -> std::sync::MutexGuard<'static, RunningRelay> {
    RUNNING.lock().expect("transfer relay registry")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    source: Endpoint,
    destination: Endpoint,
    sha256: String,
    bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    address: IpAddr,
    port: u16,
    user: String,
    host_key: String,
    archive: String,
}

pub(in crate::families) fn is_local(step: &StepRow) -> bool {
    step.action == RELAY && step.node_id == 0 && step.target == "gateway"
}

pub(in crate::families) fn confirms_publication(step: &StepRow) -> bool {
    step.name == "confirm-forward-publication"
        && step.action == CONFIRM_PUBLICATION
        && step.node_id == 0
        && step.target == "gateway"
}

pub(in crate::families) fn route_restored(steps: &[StepRow]) -> bool {
    steps
        .iter()
        .filter(|step| step.status == "done")
        .all(|step| {
            step.name.strip_prefix("publish-caddy-").is_none_or(|node| {
                let name = format!("restore-caddy-{node}");
                steps
                    .iter()
                    .any(|step| step.name == name && step.status == "done")
            })
        })
}
fn output(steps: &[StepRow], name: &str) -> laravel::Result<Value> {
    let output = steps
        .iter()
        .find(|step| step.name == name && step.status == "done")
        .and_then(|step| step.output.as_deref())
        .ok_or_else(|| refused("instance.transfer_archive_binding_invalid"))?;
    serde_json::from_str(output).map_err(|_| refused("instance.transfer_archive_binding_invalid"))
}

/// Bind the relay and unpack to the exact archive evidence from the prior step.
pub(in crate::families) fn resolve(
    step: &StepRow,
    spec: &mut Value,
    steps: &[StepRow],
) -> laravel::Result<()> {
    match (step.action.as_str(), spec["transfer"].as_str()) {
        ("archive.pack", Some("pack")) => {
            let layout = output(steps, "read-checkout")?;
            if !checkout_layout(&layout, &spec["input"]) {
                return Err(refused("instance.transfer_archive_binding_invalid"));
            }
            for key in ["git_dir", "common_dir", "identity"] {
                spec["input"]["checkout"][key] = layout[key].clone();
            }
        }
        (RELAY, Some("relay")) => {
            let packed = output(steps, "pack-checkout")?;
            if !packed_receipt(&packed) {
                return Err(refused("instance.transfer_archive_binding_invalid"));
            }
            spec["input"]["source"]["archive"] = packed["archive"].clone();
            spec["input"]["sha256"] = packed["sha256"].clone();
            spec["input"]["bytes"] = packed["bytes"].clone();
        }
        ("archive.unpack.new", Some("unpack")) => {
            let delivery = output(steps, "relay-archive")?;
            if !packed_receipt(&delivery) {
                return Err(refused("instance.transfer_archive_binding_invalid"));
            }
            spec["input"]["archive"] = delivery["archive"].clone();
            spec["input"]["sha256"] = delivery["sha256"].clone();
        }
        ("directory.discard", Some("discard")) => {
            let name = spec["identity_from"]
                .as_str()
                .ok_or_else(|| refused("instance.transfer_archive_binding_invalid"))?;
            let receipt = output(steps, name)?;
            let identity = if matches!(name, "unpack-checkout" | "read-checkout") {
                &receipt["identity"]
            } else {
                &receipt
            };
            if !directory_identity(identity) {
                return Err(refused("instance.transfer_archive_binding_invalid"));
            }
            spec["input"]["identity"] = identity.clone();
        }
        ("directory.read", Some("destination")) => {
            let receipt = output(steps, "unpack-checkout")?;
            if receipt["path"] != spec["input"]["path"] || !directory_identity(&receipt["identity"])
            {
                return Err(refused("instance.transfer_archive_binding_invalid"));
            }
            spec["expect"]["identity"] = receipt["identity"].clone();
        }
        ("config.apply", Some("caddy")) => {
            let content = spec["input"]["content"]
                .as_str()
                .ok_or_else(|| refused("instance.transfer_publication_binding_invalid"))?;
            let prior = &spec["input"]["prior_sha256"];
            spec["input"] = route_caddy::publish_input(
                content,
                &json!({"state": "present", "type": "file", "sha256": prior}),
                route_caddy::Replace::IfDifferent,
            )?;
        }
        ("archive.checkout.read", Some("layout")) => {}
        ("directory.create.private", Some("stage")) => {}
        (
            _,
            Some(
                "caddy" | "destination" | "discard" | "layout" | "pack" | "relay" | "stage"
                | "unpack",
            ),
        ) => {
            return Err(refused("instance.transfer_archive_binding_invalid"));
        }
        _ => {}
    }
    Ok(())
}

pub(in crate::families) fn output_evidence(stdout: &str, phase: &str, input: &Value) -> bool {
    serde_json::from_str::<Value>(stdout).is_ok_and(|value| match phase {
        "layout" => {
            checkout_layout(&value, input)
                && match input["common_dir"].as_str() {
                    Some(common) => {
                        value["common_dir"] == common
                            && Path::new(value["git_dir"].as_str().unwrap_or_default()).parent()
                                == Some(Path::new(common).join("worktrees").as_path())
                    }
                    None => input["source"].as_str().is_some_and(|source| {
                        let git = format!("{source}/.git");
                        value["git_dir"] == git && value["common_dir"] == git
                    }),
                }
        }
        "pack" => packed_receipt(&value) && value["archive"] == input["archive"],
        "stage" => directory_identity(&value),
        "unpack" => {
            value["path"].is_string()
                && value["path"] == input["destination"]
                && directory_identity(&value["identity"])
        }
        _ => false,
    })
}

fn checkout_layout(layout: &Value, input: &Value) -> bool {
    layout["source"].is_string()
        && layout["source"] == input["source"]
        && ["git_dir", "common_dir"].into_iter().all(|key| {
            layout[key]
                .as_str()
                .is_some_and(|path| path.starts_with('/'))
        })
        && directory_identity(&layout["identity"])
}

fn directory_identity(identity: &Value) -> bool {
    identity["device"].is_u64() && identity["inode"].as_u64().is_some_and(|inode| inode > 0)
}

fn packed_receipt(value: &Value) -> bool {
    value["archive"]
        .as_str()
        .is_some_and(|path| path.starts_with('/'))
        && value["bytes"]
            .as_u64()
            .is_some_and(|bytes| (1..=BYTE_LIMIT).contains(&bytes))
        && value["sha256"].as_str().is_some_and(digest)
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Whether this worker still owns the staging connection for the Operation.
pub(in crate::families) fn relay_active(id: i64) -> bool {
    running().contains_key(&id)
}

/// Stop the current connection. The Worker records settlement after it closes the stream.
pub(in crate::families) fn stop_relay(id: i64) {
    if let Some(cancel) = running().get_mut(&id).and_then(Option::take) {
        let _ = cancel.send(());
    }
}

/// Start one private relay outside the bounded PHP-to-worker delivery request.
/// The immutable engine step supplies the attempt number and owns the output until settlement.
pub(in crate::families) async fn queue_relay(
    id: i64,
    step: &StepRow,
    fence: &str,
    input: Value,
) -> laravel::Result<()> {
    if step.action != RELAY
        || step.node_id != 0
        || step.target != "gateway"
        || step.status != "sent"
    {
        return Err(refused("instance.transfer_archive_binding_invalid"));
    }
    let attempt = u32::try_from(step.sends)
        .ok()
        .filter(|attempt| *attempt > 0)
        .ok_or_else(|| refused("instance.transfer_archive_binding_invalid"))?;
    let (cancel, stopped) = oneshot::channel();
    {
        let mut jobs = running();
        if jobs.contains_key(&id) {
            return Ok(());
        }
        jobs.insert(id, Some(cancel));
    }
    let guard = RelayGuard(id);
    let valid = {
        let _writer = engine::WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        engine::claim(&mut tx, id).await?;
        let row = engine::operation(&mut tx, id).await?;
        let now = engine::now_ms();
        let owns_operation = row.is_some_and(|row| {
            let state = engine::state_of(&row);
            row.kind == KIND
                && row.status == "running"
                && row.lock_key.as_deref() == Some(fence)
                && row.cancel_requested_at.is_none()
                && state["engine"]["owner"] == "rust"
                && state["engine"]["deadline_ms"]
                    .as_i64()
                    .is_some_and(|deadline| deadline > now)
        });
        let owns_attempt = engine::steps(&mut tx, id).await?.iter().any(|current| {
            current.id == step.id
                && current.status == "sent"
                && current.sends == step.sends
                && current.node_id == 0
                && current.target == "gateway"
                && current.action == RELAY
        });
        tx.commit().await?;
        owns_operation && owns_attempt
    };
    if !valid {
        return Ok(());
    }
    let context = laravel::context::Context::current()
        .ok_or_else(|| refused("instance.transfer_archive_worker_unavailable"))?;
    if engine::schedule_deadline(id, &step.name, step.sends, engine::now_ms() + 10_000)
        .await
        .is_err()
    {
        tracing::warn!(
            operation = id,
            sends = step.sends,
            "Transfer relay watchdog could not be scheduled"
        );
    }
    let step = step.clone();
    let fence = fence.to_owned();
    tokio::spawn(context.scope(async move {
        let receipt = tokio::select! {
            output = deliver(input, attempt) => match output {
                Ok(evidence) => receipt_bound::Receipt::Done(evidence.to_string()),
                Err(_) => failed_relay("instance.transfer_archive_delivery_failed"),
            },
            _ = stopped => failed_relay("operation.cancelled"),
        };
        let outcome = settle_relay(id, &step, &fence, receipt).await;
        drop(guard);
        if outcome.is_ok() {
            // The watchdog also remains available if this event cannot be published.
            let _ = engine::schedule_deadline(
                id,
                "archive-relay-settled",
                step.sends,
                engine::now_ms(),
            )
            .await;
        } else {
            tracing::warn!(
                operation = id,
                sends = step.sends,
                "Transfer relay settlement could not be recorded"
            );
        }
    }));
    Ok(())
}

fn failed_relay(code: &'static str) -> receipt_bound::Receipt {
    receipt_bound::Receipt::Failed { code: code.into() }
}

async fn settle_relay(
    id: i64,
    step: &StepRow,
    fence: &str,
    receipt: receipt_bound::Receipt,
) -> laravel::Result<()> {
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    engine::claim(&mut tx, id).await?;
    let Some(row) = engine::operation(&mut tx, id).await? else {
        return Ok(());
    };
    if row.kind != KIND
        || row.status != "running"
        || row.lock_key.as_deref() != Some(fence)
        || engine::state_of(&row)["engine"]["owner"] != "rust"
    {
        return Ok(());
    }
    let steps = engine::steps(&mut tx, id).await?;
    if let Some(current) = steps.iter().find(|current| {
        current.id == step.id
            && current.action == RELAY
            && current.sends == step.sends
            && current.status == "sent"
    }) {
        receipt_bound::record(&mut tx, current, receipt).await?;
    }
    tx.commit().await
}

struct RelayGuard(i64);

impl Drop for RelayGuard {
    fn drop(&mut self) {
        running().remove(&self.0);
    }
}

fn refused(detail: &'static str) -> laravel::Error {
    engine::fail(detail)
}

/// Plan the certificate and workload orders per host. Transfer publishes all Caddy
/// participants together after their preparations and destination Processes finish.
pub(crate) async fn preparation_plan(
    laravel::axum::Json(sites): laravel::axum::Json<BTreeMap<i64, Value>>,
) -> Result<laravel::axum::Json<Value>, laravel::axum::http::StatusCode> {
    use laravel::axum::http::StatusCode;

    let mut specs = Vec::new();
    for (node, site) in sites {
        let report = engine::node_report(node)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let has = |group: &str, value: &str| {
            report[group]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == value))
        };
        let graph = crate::route_create::build_site(&site, true)
            .map_err(|_| StatusCode::PRECONDITION_FAILED)?;
        for step in graph.into_iter().filter(|step| {
            step.name != format!("site-{node}-read-caddy")
                && step.name != format!("site-{node}-caddy")
        }) {
            let action = step.action.parse::<Action>();
            if step.node_id != 0
                && (step.node_id != node
                    || !has("actions", step.action.as_str())
                    || !has("node_targets", step.action.as_str()))
            {
                return Err(StatusCode::PRECONDITION_FAILED);
            }
            let features: &[&str] = match action {
                Ok(Action::TlsEnsureCsr) => &["tls.csr_input"],
                Ok(Action::PosixAclEnsure) => &[
                    "posix.acl.tree",
                    "posix.acl.tree_options",
                    "posix.acl.tree_hard_links",
                ],
                _ => &[],
            };
            if !features.iter().all(|feature| has("features", feature)) {
                return Err(StatusCode::PRECONDITION_FAILED);
            }
            let mode = match action {
                _ if step.node_id == 0 => "local",
                Ok(Action::AccountRead | Action::FileRead) => "read",
                Ok(Action::PosixAclEnsure | Action::TlsEnsureCsr) => "output",
                _ => "applied",
            };
            specs.push(json!({
                "name": format!("prepare-{node}-{}", step.name), "node": step.node_id,
                "action": step.action, "target": step.target, "budget_ms": step.budget_ms,
                "resend_ms": step.resend_ms,
                "transfer_preparation": {"node": node, "step": step.name, "mode": mode}
            }));
        }
    }
    Ok(laravel::axum::Json(json!({"steps": specs})))
}

pub(in crate::families) async fn prepare(
    operation: i64,
    step: &StepRow,
    spec: &Value,
    fence: &str,
    input: &Value,
    outputs: &Outputs,
) -> laravel::Result<bool> {
    use crate::families::instance::restore;
    use receipt_bound::Receipt;

    let invalid = || refused("instance.transfer_publication_binding_invalid");
    let reference = &spec["transfer_preparation"];
    let node = reference["node"]
        .as_i64()
        .filter(|node| *node > 0)
        .ok_or_else(invalid)?;
    let original = reference["step"].as_str().ok_or_else(invalid)?;
    let mode = reference["mode"].as_str().ok_or_else(invalid)?;
    let prefix = format!("prepare-{node}-");
    if step.name.strip_prefix(&prefix) != Some(original) {
        return Err(invalid());
    }
    let site = &input["rust_transfer_preparation"][node.to_string()];
    let graph_step = Step {
        name: original.into(),
        ..step.spec()?
    };
    let outputs = outputs
        .iter()
        .filter_map(|(name, result)| Some((name.strip_prefix(&prefix)?.to_owned(), result.clone())))
        .collect();
    if matches!(mode, "local" | "read") {
        engine::schedule_deadline(
            operation,
            &step.name,
            step.sends,
            step.resend_at_ms.unwrap_or_default(),
        )
        .await?;
    }
    let receipt = if mode == "local" {
        match route_engine::local_step("route.create", site, &graph_step, &outputs).await {
            Ok(output) => Receipt::Done(output.unwrap_or_default()),
            Err(_) => Receipt::Failed {
                code: "instance.transfer_workload_preparation_failed".into(),
            },
        }
    } else {
        let mut order =
            match crate::route_create::input_with_numeric_gid(site, &graph_step, &outputs) {
                Ok(Some(order)) => order,
                Ok(None) => {
                    return restore::record(operation, step, Receipt::Done(String::new())).await;
                }
                Err(_) => return receipt_bound::fail_unpublished(step).await,
            };
        if mode == "read" {
            match engine::request_read(operation, step.node_id, &step.name, &step.action, order)
                .await
            {
                Ok(Some(line)) if line["status"] == "output" => line["stdout"]
                    .as_str()
                    .filter(|stdout| restore::output_evidence(&step.action, stdout))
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
            return receipt_bound::publish_step(operation, step, order, fence).await;
        }
    };
    restore::record(operation, step, receipt).await
}

impl Endpoint {
    fn validate(&self) -> laravel::Result<()> {
        let username = self.user.as_bytes();
        let safe_user = username
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
            && username.len() <= 64
            && username
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-'));
        let safe_path = self.archive.len() <= 4096
            && self.archive.strip_prefix('/').is_some_and(|path| {
                path.split('/').all(|segment| {
                    !matches!(segment, "" | "." | "..")
                        && segment.len() <= 255
                        && segment.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                        })
                })
            });
        if self.port == 0
            || self.address.is_unspecified()
            || !safe_user
            || !safe_path
            || !key(&self.host_key)
        {
            return Err(refused("instance.transfer_archive_endpoint_invalid"));
        }
        Ok(())
    }

    fn connection(&self, alias: &str, known_hosts: &Path, identity: &Path) -> Command {
        let mut ssh = Command::new("/usr/bin/ssh");
        ssh.args([
            "-F",
            "/dev/null",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "IdentityAgent=none",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=20",
            "-o",
            "ServerAliveCountMax=3",
        ])
        .arg("-o")
        .arg(format!("HostKeyAlias={alias}"))
        .arg("-o")
        .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
        .arg("-o")
        .arg(format!("User={}", self.user))
        .arg("-i")
        .arg(identity)
        .arg("-p")
        .arg(self.port.to_string())
        .arg("--")
        .arg(self.address.to_string())
        .env_clear()
        .env("LANG", "C")
        .stderr(Stdio::null())
        .kill_on_drop(true);
        ssh
    }
}

fn key(value: &str) -> bool {
    let Some((kind, body)) = value.split_once(' ') else {
        return false;
    };
    if !matches!(
        kind,
        "ssh-ed25519"
            | "ssh-rsa"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
    ) || body.is_empty()
        || body.len() > 4096
    {
        return false;
    }
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .is_ok_and(|bytes| {
            let length = u32::try_from(kind.len())
                .expect("SSH key type length")
                .to_be_bytes();
            bytes.starts_with(&length) && bytes[4..].starts_with(kind.as_bytes())
        })
}

/// Relay the exact archive from the source receipt to a fresh name inside the
/// destination's private stage. The destination unpack independently checks the digest.
pub(super) async fn deliver(spec: Value, attempt: u32) -> laravel::Result<Value> {
    let mut delivery: Delivery = serde_json::from_value(spec)
        .map_err(|_| refused("instance.transfer_archive_binding_invalid"))?;
    delivery.source.validate()?;
    delivery.destination.archive = attempt_path(&delivery.destination.archive, attempt)?;
    delivery.destination.validate()?;
    if delivery.source.address == delivery.destination.address
        || !(1..=BYTE_LIMIT).contains(&delivery.bytes)
        || delivery.sha256.len() != 64
        || !delivery
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(refused("instance.transfer_archive_binding_invalid"));
    }

    let mut known_hosts = tempfile::NamedTempFile::new()
        .map_err(|_| refused("instance.transfer_archive_ssh_unavailable"))?;
    writeln!(
        known_hosts,
        "transfer-source {}\ntransfer-destination {}",
        delivery.source.host_key, delivery.destination.host_key
    )
    .map_err(|_| refused("instance.transfer_archive_ssh_unavailable"))?;
    let identity =
        PathBuf::from(crate::var("ORBIT_HOME", "/home/orbit/.orbit")).join("ssh/id_ed25519");
    let result = tokio::time::timeout(
        Duration::from_secs(RELAY_SECONDS),
        stream_between(&delivery, known_hosts.path(), &identity),
    )
    .await
    .map_err(|_| refused("instance.transfer_archive_timed_out"))??;
    Ok(json!({
        "sha256": result, "bytes": delivery.bytes, "archive": delivery.destination.archive,
    }))
}

fn attempt_path(path: &str, attempt: u32) -> laravel::Result<String> {
    if attempt == 0 {
        return Err(refused("instance.transfer_archive_binding_invalid"));
    }
    // A worker restart gets a vacant filename. An ambiguous attempt remains in
    // the same private staging directory until the fenced cleanup removes it.
    Ok(format!("{path}.attempt-{attempt}"))
}

async fn stream_between(
    delivery: &Delivery,
    hosts: &Path,
    identity: &Path,
) -> laravel::Result<String> {
    let failed = || refused("instance.transfer_archive_ssh_failed");
    let mut read = delivery
        .source
        .connection("transfer-source", hosts, identity)
        .args([
            "/usr/bin/sudo",
            "-n",
            "/usr/bin/dd",
            "bs=65536",
            "status=none",
            "iflag=nofollow",
        ])
        .arg(format!("if={}", delivery.source.archive))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    let mut write = delivery
        .destination
        .connection("transfer-destination", hosts, identity)
        .args([
            "/usr/bin/sudo",
            "-n",
            "/usr/bin/dd",
            "bs=65536",
            "status=none",
            "oflag=nofollow",
            "conv=excl,fsync",
        ])
        .arg(format!("of={}", delivery.destination.archive))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;
    let mut from = read.stdout.take().ok_or_else(failed)?;
    let mut to = write.stdin.take().ok_or_else(failed)?;
    let digest = copy_checked(&mut from, &mut to, delivery.bytes, &delivery.sha256).await?;
    drop(to);
    if !read.wait().await.map_err(|_| failed())?.success()
        || !write.wait().await.map_err(|_| failed())?.success()
    {
        return Err(failed());
    }
    Ok(digest)
}

async fn copy_checked(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    bytes: u64,
    expected: &str,
) -> laravel::Result<String> {
    let failed = || refused("instance.transfer_archive_copy_failed");
    let mut size = 0;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 65_536];
    loop {
        let seen = from.read(&mut buffer).await.map_err(|_| failed())?;
        if seen == 0 {
            break;
        }
        size += u64::try_from(seen).map_err(|_| failed())?;
        if size > bytes {
            return Err(refused("instance.transfer_archive_size_changed"));
        }
        let chunk = &buffer[..seen];
        hash.update(chunk);
        to.write_all(chunk).await.map_err(|_| failed())?;
    }
    let digest = hex::encode(hash.finalize());
    if size != bytes || digest != expected {
        return Err(refused("instance.transfer_archive_digest_changed"));
    }
    to.shutdown().await.map_err(|_| failed())?;
    Ok(digest)
}

crate::families::engine_handler!(HANDLER);
crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_evidence_binds_each_path_and_identity() {
        let layout = json!({
            "source": "/work/source", "git_dir": "/work/common/worktrees/source",
            "common_dir": "/work/common", "identity": {"device": 7, "inode": 9}
        });
        assert!(!output_evidence("", "layout", &json!({})));
        assert!(output_evidence(
            &layout.to_string(),
            "layout",
            &json!({"source": "/work/source", "common_dir": "/work/common"})
        ));
        assert!(!output_evidence(
            &layout.to_string(),
            "layout",
            &json!({"source": "/work/replacement"})
        ));

        let packed =
            json!({"archive": "/tmp/source/archive.tar", "bytes": 512, "sha256": "a".repeat(64)});
        assert!(output_evidence(
            &packed.to_string(),
            "pack",
            &json!({"archive": "/tmp/source/archive.tar"})
        ));
        assert!(!output_evidence(
            &packed.to_string(),
            "pack",
            &json!({"archive": "/tmp/other/archive.tar"})
        ));
        assert!(!output_evidence(
            &json!({"path": "/work/dest", "identity": {"device": 7, "inode": 0}}).to_string(),
            "unpack",
            &json!({"destination": "/work/dest"})
        ));
    }

    #[tokio::test]
    async fn relay_requires_the_exact_archive_and_bounds_the_copy() {
        let payload = b"private fixture bytes";
        let digest = hex::encode(Sha256::digest(payload));
        let mut written = Vec::new();
        let size = u64::try_from(payload.len()).expect("fixture size");
        assert_eq!(
            copy_checked(&mut payload.as_slice(), &mut written, size, &digest)
                .await
                .unwrap(),
            digest
        );
        assert_eq!(written, payload);
        let mut written = Vec::new();
        assert!(
            copy_checked(&mut payload.as_slice(), &mut written, size - 1, &digest)
                .await
                .is_err()
        );
        assert!(written.is_empty());
        assert!(
            copy_checked(&mut payload.as_slice(), &mut written, size, &"0".repeat(64))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn relay_refuses_unbound_delivery_before_opening_a_connection() {
        assert!(
            deliver(json!({"source": "not a bound endpoint"}), 1)
                .await
                .is_err()
        );
        assert!(attempt_path("/run/example/archive.tar", 0).is_err());
        assert_eq!(
            attempt_path("/run/example/archive.tar", 2).unwrap(),
            "/run/example/archive.tar.attempt-2"
        );
    }

    #[tokio::test]
    #[ignore = "requires two isolated app Nodes and a disposable pinned SSH identity"]
    async fn relay_transports_a_private_archive_between_nodes() {
        let input = std::env::var_os("ORBIT_TRANSFER_ARCHIVE_FIXTURE").expect("fixture path");
        let spec: Value = serde_json::from_slice(&std::fs::read(input).expect("fixture input"))
            .expect("fixture endpoints");
        let result = deliver(spec.clone(), 1)
            .await
            .expect("private archive delivery");
        assert_eq!(result["bytes"], spec["bytes"]);
        assert_eq!(result["sha256"], spec["sha256"]);
        assert_eq!(
            result["archive"],
            attempt_path(spec["destination"]["archive"].as_str().unwrap(), 1).unwrap()
        );
    }

    #[test]
    fn archive_paths_and_host_key_lines_cannot_be_remote_program_input() {
        use base64::Engine as _;
        let data = b"\0\0\0\x0bssh-ed25519\0\0\0\x20fake-public-key";
        let host_key = format!(
            "ssh-ed25519 {}",
            base64::engine::general_purpose::STANDARD.encode(data)
        );
        let mut endpoint = Endpoint {
            address: "192.0.2.1".parse().expect("address"),
            port: 22,
            user: "fixture".into(),
            host_key,
            archive: "/var/tmp/private/source.tar".into(),
        };
        assert!(endpoint.validate().is_ok());
        endpoint.archive = "/var/tmp/private/source.tar;id".into();
        assert!(endpoint.validate().is_err());
        endpoint.archive = "/var/tmp/private/source.tar".into();
        endpoint.host_key.push_str("\nother key");
        assert!(endpoint.validate().is_err());
    }
}
