//! The executor on NATS `JetStream` (ADR 0271): it pulls this Node's orders from its durable consumer, checks each one
//! exactly as the socket does, reads the content the order names, runs it, publishes the receipt, and acknowledges the
//! order only after `JetStream` stored the receipt. An order that is never acknowledged comes back after the consumer's
//! acknowledgement wait, and the journal answers it as a repeat. While an order runs, the bus sends progress
//! acknowledgements, so a short wait never redelivers a step that still runs. The order signature stays the boundary: a
//! NATS server cannot forge an order.

use orbit_nats::{ids::NodeId, machine::{NodeCapabilities, Receipt}, subjects};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::{self, AckKind};
use futures_util::StreamExt as _;
use orbit_executor_core::executor::{Executor, Run};
use orbit_executor_core::server::{self, Log, Settings};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

/// The bus's settings, written by the converge. Without the file the executor serves its socket alone.
pub const CONFIG_PATH: &str = "/etc/orbit/executor/nats.json";
/// Content read from the `CONTENT` bucket, by SHA-256. Root only: content may hold a secret, such as an env file.
pub const BLOBS_PATH: &str = "/var/lib/orbit/executor/blobs";
const PROGRESS_EVERY: Duration = Duration::from_secs(2);
const RECONNECT_AFTER: Duration = Duration::from_secs(1);
const CONSUMER_WAIT: Duration = Duration::from_secs(5);
/// The capability report is refreshed this often; the Gateway's `NODES` bucket forgets a report after five minutes, so a
/// stopped executor stops receiving kinds.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// The Node holds no bus credential: the Gateway's auth callout admits the connection by its `WireGuard` address and gives
/// it a short-lived user with only this Node's subjects.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// `nats://<gateway>:4222`, over `WireGuard`.
    url: String,
}

/// Orders running at once: two per CPU, between 2 and 8. In an Incus container the CPU quota sits on the host side and the
/// affinity mask can name more CPUs than the container may use; lxcfs shows the real count in `/proc/cpuinfo`, so the
/// smaller of the two counts.
fn slots() -> usize {
    let affinity = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let listed = std::fs::read_to_string("/proc/cpuinfo")
        .map_or(affinity, |text| text.lines().filter(|line| line.starts_with("processor")).count());
    affinity.min(listed.max(1)).saturating_mul(2).clamp(2, 8)
}

/// Starts the bus in its own thread when the Node has a bus configuration; it reconnects after every failure.
pub fn start<R: Run + 'static>(settings: Arc<Settings>, executor: Arc<Executor<R>>, log: Log) {
    let text = match std::fs::read_to_string(CONFIG_PATH) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => return log(&format!("{CONFIG_PATH}: {error}")),
    };
    let config: Config = match serde_json::from_str(&text) {
        Ok(config) => config,
        Err(error) => return log(&format!("{CONFIG_PATH} is not valid: {error}")),
    };
    let spawned = std::thread::Builder::new().name("nats-bus".to_owned()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => return log(&format!("nats bus runtime failed: {error}")),
        };
        runtime.block_on(async move {
            loop {
                if let Err(error) = consume(&config, &settings, &executor, log).await {
                    log(&format!("nats bus ended: {error}"));
                }
                tokio::time::sleep(RECONNECT_AFTER).await;
            }
        });
    });
    if let Err(error) = spawned {
        log(&format!("nats bus thread failed: {error}"));
    }
}

async fn consume<R: Run + 'static>(
    config: &Config,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let node = settings.node.clone();
    // The Node's NATS user may subscribe only to its own inbox prefix, so it never sees another Node's replies.
    let client = async_nats::ConnectOptions::new()
        .custom_inbox_prefix(subjects::node_inbox(&node))
        .connect(config.url.as_str())
        .await?;
    let context = jetstream::new(client.clone());
    // The report comes first, and it keeps coming while the bus waits: the Gateway starts a kind on the state machine only
    // for a Node with a fresh report, and makes the Node's consumer with its first order. Until then the consumer is
    // missing, and the bus waits for it quietly.
    report_actions(&context, settings, &node).await?;
    let reporter = tokio::spawn({
        let (context, settings, node) = (context.clone(), Arc::clone(settings), node.clone());
        async move {
            let mut every = tokio::time::interval(REPORT_EVERY);
            every.tick().await;
            loop {
                every.tick().await;
                if let Err(error) = report_actions(&context, &settings, &node).await {
                    log(&format!("capability report failed: {error}"));
                }
            }
        }
    });
    let reads = tokio::spawn(answer_reads(job_for(&client, &context, &node), Arc::clone(settings), Arc::clone(executor), log));
    let result = serve(&context, client, &node, settings, executor, log).await;
    reporter.abort();
    reads.abort();
    result
}

fn job_for(client: &async_nats::Client, context: &jetstream::Context, node: &NodeId) -> Job {
    Job { client: client.clone(), context: context.clone(), node: node.to_owned() }
}

/// Answers signed read orders on core NATS request/reply, `orbit.node.<node>.reads` (docs/reference/executor.md#signed-reads):
/// a read changes nothing, so it needs no stream, no receipt and no acknowledgement. Only a read that stays outside the journal
/// is answered here ([`orbit_executor_core::action::Action::outside_journal`]); any other order is refused, so a change, and a
/// read that journals its first answer, always takes the durable order stream.
async fn answer_reads<R: Run + 'static>(job: Job, settings: Arc<Settings>, executor: Arc<Executor<R>>, log: Log) {
    if !orbit_executor_core::action::Action::ALL.iter().copied().any(|action| action.read_only() && settings.enabled.allows(action)) {
        return;
    }
    let mut requests = match job.client.subscribe(subjects::node_reads(&job.node)).await {
        Ok(requests) => requests,
        Err(error) => return log(&format!("read subscription failed: {error}")),
    };
    while let Some(request) = requests.next().await {
        let (job, settings, executor) = (job.clone(), Arc::clone(&settings), Arc::clone(&executor));
        tokio::spawn(async move {
            let Some(reply) = request.reply.clone() else { return };
            let line = job.read(&request.payload, &settings, &executor, log).await;
            if let Err(error) = job.client.publish(reply, line.to_string().into()).await {
                log(&format!("read reply failed: {error}"));
            }
        });
    }
}

/// Waits for the Node's consumer, then pulls its orders.
async fn serve<R: Run + 'static>(
    context: &jetstream::Context,
    client: async_nats::Client,
    node: &NodeId,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let consumer_name = subjects::node_consumer(node);
    let mut waited = false;
    let consumer: jetstream::consumer::PullConsumer = loop {
        match context.get_consumer_from_stream(&consumer_name, subjects::ORDERS).await {
            Ok(consumer) => break consumer,
            Err(error) if consumer_missing(&error) => {
                if !waited {
                    log(&format!("nats bus waits for consumer {consumer_name}: {error}"));
                    waited = true;
                }
                tokio::time::sleep(CONSUMER_WAIT).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let width = slots();
    log(&format!("nats bus joined as {consumer_name} with {width} slots"));
    let job = job_for(&client, context, node);
    pull(&consumer, &job, width, settings, executor, log).await
}

/// Pulls orders while a slot is free: an order is taken only when it can start, so a busy Node never lets a pulled order
/// wait past its acknowledgement wait.
async fn pull<R: Run + 'static>(
    consumer: &jetstream::consumer::PullConsumer,
    job: &Job,
    width: usize,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let permits = Arc::new(tokio::sync::Semaphore::new(width));
    // One message per pull: at most one order waits in the client for a free slot.
    let mut messages = consumer.stream().max_messages_per_batch(1).messages().await?;
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await?;
        let Some(message) = messages.next().await else { break };
        let message = message?;
        let job = job.clone();
        let (settings, executor) = (Arc::clone(settings), Arc::clone(executor));
        tokio::spawn(async move {
            job.handle(message, &settings, &executor, log).await;
            drop(permit);
        });
    }
    Ok(())
}

/// The Node's consumer does not exist yet: the Gateway has sent this Node no order so far.
fn consumer_missing(error: &jetstream::stream::ConsumerError) -> bool {
    matches!(error.kind(), jetstream::stream::ConsumerErrorKind::JetStream(inner)
        if inner.error_code() == jetstream::ErrorCode::CONSUMER_NOT_FOUND)
}

/// Whether the kernel's clock follows a time source, as chrony or timesyncd set it; None when the kernel cannot say. A
/// read-only `adjtimex`: it changes nothing. Signed orders expire seconds after the Gateway signs them, so the Gateway's
/// Doctor warns about a Node whose clock drifts unsynchronized.
fn clock_synchronized() -> Option<bool> {
    // SAFETY: `timex` is a plain C struct of integers, for which all zero bytes are a valid value.
    let mut timex: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: `modes` is 0, so adjtimex only reads the kernel's clock state into the struct, which is a valid, exclusive
    // reference for the call.
    let state = unsafe { libc::adjtimex(&raw mut timex) };
    if state < 0 {
        return None;
    }
    Some(state != libc::TIME_ERROR && timex.status & libc::STA_UNSYNC == 0)
}

/// One family's optional inputs, each with its block of the report and the wire name of the action that takes it.
type Features = fn() -> &'static [(u8, &'static str, &'static [&'static str])];

/// Each family's optional inputs, which its own crate registers. The report lists them block by block, in the order the
/// report has always had: 1 instance, 2 power, 3 route, 4 firewall, 5 host, 6 the git work tree read, 7 docker, 8 the git
/// history read and fetch, 9 incus. Within a block, a family's own order holds.
const FEATURES: [Features; 8] = [
    orbit_executor_instance::features,
    orbit_executor_power::features,
    orbit_executor_route::features,
    orbit_executor_firewall::features,
    orbit_executor_host::features,
    orbit_executor_git::features,
    orbit_executor_docker::features,
    orbit_executor_incus::features,
];

/// Builds the capability report stored in KV `NODES`: enabled actions, which of them accept `<node>:<part>` targets,
/// the optional inputs its actions take (`features`), version, and kernel clock synchronization state.
fn capability_report(settings: &Settings) -> serde_json::Value {
    let mut report = capability_report_with(settings, super::transient_runtime_identity().as_ref());
    if settings.enabled.allows(orbit_executor_core::action::Action::ConnGuestThreadSend) {
        if let Some(fingerprint) = super::conn_recipient_fingerprint() {
            report["features"].as_array_mut().expect("capability features are an array")
                .push(serde_json::json!(format!("conn.guest_thread.recipient.{fingerprint}")));
        }
    }
    report
}

fn capability_report_with(settings: &Settings, transient: Option<&(String, String)>) -> serde_json::Value {
    let actions = orbit_executor_core::action::Action::ALL
        .iter()
        .copied()
        .filter(|action| settings.enabled.allows(*action))
        .map(|action| action.name().to_owned())
        .collect();
    let node_targets = orbit_executor_core::action::Action::ALL
        .iter()
        .copied()
        .filter(|action| {
            settings.enabled.allows(*action)
                && action.target_kind() == orbit_executor_core::action::TargetKind::Node
        })
        .map(|action| action.name().to_owned())
        .collect();
    // An older executor refuses an input it does not know, so the Gateway sends one only to a Node that names it here.
    let mut enabled: Vec<&(u8, &str, &[&str])> = FEATURES
        .iter()
        .flat_map(|family| family())
        .filter(|(_, action, _)| action.parse().is_ok_and(|action| settings.enabled.allows(action)))
        .collect();
    // A stable sort: each block keeps its family's order.
    enabled.sort_by_key(|(block, _, _)| *block);
    let mut features: Vec<String> = enabled.iter().flat_map(|(_, _, features)| features.iter().map(|name| (*name).to_owned())).collect();
    if let Some((catalogue, recipient)) = transient.filter(|_| settings.enabled.allows(orbit_executor_core::action::Action::SystemdTransientExecStart)) {
        features.extend([
            "systemd.transient.exec.protected_stdin".to_owned(),
            format!("systemd.transient.exec.catalogue.{catalogue}"),
            format!("systemd.transient.exec.recipient.{recipient}"),
        ]);
    }
    serde_json::json!(NodeCapabilities {
        actions,
        node_targets,
        features,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        clock_synchronized: clock_synchronized(),
    })
}

/// The bytes of a capability report as the executor publishes it to KV `NODES`.
fn report_body(report: &serde_json::Value) -> String {
    report.to_string()
}

/// Tells the Gateway which primitives this Node runs: every action whose family the Node's roles enable, in KV `NODES` under
/// `n<node>`, with its clock's state. The Gateway starts a kind on the state machine only when every Node it touches reported
/// its primitives.
async fn report_actions(
    context: &jetstream::Context,
    settings: &Settings,
    node: &NodeId,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let body = report_body(&capability_report(settings));
    context.publish(subjects::capabilities_subject(node), body.into()).await?.await?;
    Ok(())
}

/// What one order needs from the bus.
#[derive(Clone)]
struct Job {
    client: async_nats::Client,
    context: jetstream::Context,
    node: NodeId,
}

impl Job {
    async fn handle<R: Run + 'static>(&self, message: jetstream::Message, settings: &Arc<Settings>, executor: &Arc<Executor<R>>, log: Log) {
        let now = server::now_ms();
        let wire = message.payload.to_vec();
        // The check may ask Incus whether the target exists: it runs on a blocking thread.
        let checked = tokio::task::spawn_blocking({
            let (wire, settings, executor) = (wire.clone(), Arc::clone(settings), Arc::clone(executor));
            move || server::verify(&wire, &settings, &executor, now, log, "nats")
        })
        .await
        .unwrap_or_else(|_| Err(serde_json::json!({"status": "refused", "reason": "executor.panicked", "node_clock_ms": now})));
        let (line, dedup) = match checked {
            Err(refused) => (with_unverified_identity(refused, &wire), format!("refused-{}", short_digest(&wire))),
            Ok(verified) => {
                let dedup = verified.nonce().to_string();
                let blob = if let Some(field) = private_blob_field(verified.action(), verified.input()) {
                    let left = verified.expires_ms().saturating_sub(server::now_ms());
                    tokio::time::timeout(Duration::from_millis(left), self.fetch_private_blob(verified.input(), field)).await
                        .unwrap_or(Err(orbit_executor_core::executor::ORDER_EXPIRED))
                        .map(Some)
                } else {
                    self.fetch_blobs(verified.action(), verified.input()).await.map(|()| None)
                };
                match blob {
                    Err(code) => {
                        log(&format!("content of {} unavailable: {code}", verified.operation()));
                        let line = serde_json::json!({"status": "failed", "code": code, "operation": verified.operation(),
                            "action": verified.action(), "target": verified.target(), "node_clock_ms": now});
                        (line, dedup)
                    }
                    Ok(blob) => {
                        let line = self.run(&message, executor, verified, now, log, blob).await;
                        // Only the order's own result uses the nonce as its message id. A refusal, such as the replay of a
                        // redelivered order, must never take that id, or JetStream would drop the real result as a duplicate.
                        let dedup = if line["status"] == "refused" { format!("refused-{dedup}") } else { dedup };
                        (line, dedup)
                    }
                }
            }
        };
        if self.publish_receipt(line, &dedup).await {
            if let Err(error) = message.ack().await {
                log(&format!("order ack failed: {error}"));
            }
        } else {
            log("receipt not stored; the order comes back and the journal answers it");
        }
    }

    /// One signed read: checked as every order is, its content read, then run on a blocking thread. The line is the reply.
    async fn read<R: Run + 'static>(&self, wire: &[u8], settings: &Arc<Settings>, executor: &Arc<Executor<R>>, log: Log) -> serde_json::Value {
        let now = server::now_ms();
        let wire = wire.to_vec();
        let checked = tokio::task::spawn_blocking({
            let (wire, settings, executor) = (wire.clone(), Arc::clone(settings), Arc::clone(executor));
            move || server::verify(&wire, &settings, &executor, now, log, "nats-read")
        })
        .await
        .unwrap_or_else(|_| Err(serde_json::json!({"status": "refused", "reason": "executor.panicked", "node_clock_ms": now})));
        let verified = match checked {
            Ok(verified) if verified.action().outside_journal(verified.input()) => verified,
            Ok(_) => return serde_json::json!({"status": "refused", "reason": "executor.not_a_read", "node_clock_ms": now}),
            Err(refused) => return with_unverified_identity(refused, &wire),
        };
        // The content is read within the order's life: the Gateway takes no reply after it, and the read itself stops by then too.
        let left = verified.expires_ms().saturating_sub(server::now_ms());
        let fetched = tokio::time::timeout(Duration::from_millis(left), self.fetch_blobs(verified.action(), verified.input())).await;
        let failed = match fetched {
            Ok(Ok(())) => None,
            Ok(Err(code)) => Some(code),
            Err(_) => Some(orbit_executor_core::executor::ORDER_EXPIRED),
        };
        if let Some(code) = failed {
            return serde_json::json!({"status": "failed", "code": code, "operation": verified.operation(), "action": verified.action(),
                "target": verified.target(), "node_clock_ms": now});
        }
        let executor = Arc::clone(executor);
        tokio::task::spawn_blocking(move || server::run_line(&executor, &verified, server::now_ms(), log, "nats-read"))
            .await
            .unwrap_or_else(|_| serde_json::json!({"status": "failed", "code": "executor.panicked", "node_clock_ms": now}))
    }

    /// Runs the order on a blocking thread and sends progress acknowledgements until it ends.
    async fn run<R: Run + 'static>(
        &self,
        message: &jetstream::Message,
        executor: &Arc<Executor<R>>,
        verified: orbit_executor_core::order::VerifiedOrder,
        now: u64,
        log: Log,
        private_blob: Option<(String, Vec<u8>)>,
    ) -> serde_json::Value {
        let executor = Arc::clone(executor);
        let mut work = tokio::task::spawn_blocking(move || {
            let run = |started| server::run_line(&executor, &verified, started, log, "nats");
            match private_blob {
                Some((digest, bytes)) => orbit_executor_host::NodeSystem::with_private_blob(digest, bytes, || run(server::now_ms())),
                None => run(now),
            }
        });
        let mut progress = tokio::time::interval(PROGRESS_EVERY);
        progress.tick().await;
        loop {
            tokio::select! {
                done = &mut work => {
                    return done.unwrap_or_else(|_| serde_json::json!({"status": "failed", "code": "executor.panicked", "node_clock_ms": now}));
                }
                _ = progress.tick() => {
                    if let Err(error) = message.ack_with(AckKind::Progress).await {
                        log(&format!("progress ack failed: {error}"));
                    }
                }
            }
        }
    }

    /// Publishes the receipt to `orbit.receipts.<node>` and waits until `JetStream` stored it.
    async fn publish_receipt(&self, line: serde_json::Value, dedup: &str) -> bool {
        let body = serde_json::json!(Receipt { node: self.node.clone(), line }).to_string();
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Msg-Id", dedup);
        match self.context.publish_with_headers(subjects::node_receipts(&self.node), headers, body.into()).await {
            Ok(ack) => ack.await.is_ok(),
            Err(_) => false,
        }
    }

    /// Reads every blob the order names (`{"blob": {"sha256": …}}` anywhere in its input) from the `CONTENT` bucket into the
    /// local cache, by a direct get of this Node's own key, and checks its hash. A cached blob is not read again.
    async fn fetch_blobs(&self, action: orbit_executor_core::action::Action, input: &serde_json::Value) -> Result<(), &'static str> {
        if !prefetched(action, input) {
            return Ok(());
        }
        let mut digests = Vec::new();
        collect_blobs(input, &mut digests);
        for digest in digests {
            if !valid_digest(&digest) {
                return Err("blob.input_invalid");
            }
            let path = blob_path(&digest);
            if path.exists() {
                continue;
            }
            let reply = self
                .client
                .request(subjects::content_get_subject(&self.node, &digest), "".into())
                .await
                .map_err(|_| "blob.fetch_failed")?;
            if reply.status.is_some_and(|status| status != async_nats::StatusCode::OK) {
                return Err("blob.missing");
            }
            if hex_digest(&reply.payload) != digest {
                return Err("blob.hash_mismatch");
            }
            let payload = reply.payload.clone();
            tokio::task::spawn_blocking(move || store_blob(&path, &payload))
                .await
                .map_err(|_| "blob.cache_failed")?
                .map_err(|_| "blob.cache_failed")?;
        }
        Ok(())
    }

    async fn fetch_private_blob(&self, input: &serde_json::Value, field: &str) -> Result<(String, Vec<u8>), &'static str> {
        let digest = input.pointer(field).and_then(serde_json::Value::as_str)
            .filter(|value| valid_digest(value)).ok_or("blob.input_invalid")?;
        let reply = self.client.request(subjects::content_get_subject(&self.node, digest), "".into())
            .await.map_err(|_| "blob.fetch_failed")?;
        if reply.status.is_some_and(|status| status != async_nats::StatusCode::OK) {
            return Err("blob.missing");
        }
        if reply.payload.len() > 1024 * 1024 || hex_digest(&reply.payload) != digest {
            return Err("blob.hash_mismatch");
        }
        Ok((digest.to_owned(), reply.payload.to_vec()))
    }
}

/// A refusal before verification carries the unverified Operation, action and target when the payload decodes, so the
/// Gateway can route it. The Gateway treats it as a refusal only; nothing acts on it.
fn with_unverified_identity(mut line: serde_json::Value, wire: &[u8]) -> serde_json::Value {
    use base64::Engine as _;
    let payload = std::str::from_utf8(wire)
        .ok()
        .and_then(|text| text.split('.').next())
        .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    if let Some(payload) = payload {
        for field in ["operation", "action", "target"] {
            if let Some(value) = payload.get(field) {
                line[field] = value.clone();
            }
        }
    }
    line
}

/// Whether the executor fetches an order's blobs before it runs. A `git.history.read` whose `count_set` or `reached` query
/// has a shape the read refuses fetches none, so the read refuses it `git.input_invalid` whatever the cache or the store
/// holds. A `file.read` takes no blob, so it fetches none and its `content` refuses `host.input_invalid` alike. Every other
/// order fetches as before.
fn prefetched(action: orbit_executor_core::action::Action, input: &serde_json::Value) -> bool {
    use orbit_executor_core::action::Action;
    action != Action::FileRead && (action != Action::GitHistoryRead || !orbit_executor_git::history_shape_refused(input))
}

fn private_blob_field(action: orbit_executor_core::action::Action, input: &serde_json::Value) -> Option<&'static str> {
    use orbit_executor_core::action::Action;
    match action {
        Action::FileEnsure if input["state"] == "account_file" => Some("/content/blob/sha256"),
        Action::DotenvEnsure if input.get("content").is_some() => Some("/content/blob/sha256"),
        Action::DatabaseRoleEnsure => Some("/private_secret/blob/sha256"),
        Action::DotenvGuestMerge => Some("/content/blob/sha256"),
        Action::JsonEnsure if input["stopped"] == true && input.get("private_keys").is_some() => {
            Some("/private_keys/blob/sha256")
        }
        Action::FileEnsure if input["state"] == "file" && input["at"].is_object() && input["private"] == true => {
            Some("/content/blob/sha256")
        }
        Action::GitFetch if input.pointer("/source/url/private_credential").is_some() => {
            Some("/source/url/private_credential/blob/sha256")
        }
        _ => None,
    }
}

fn collect_blobs(value: &serde_json::Value, digests: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(digest) = map.get("blob").and_then(|blob| blob.get("sha256")).and_then(serde_json::Value::as_str) {
                digests.push(digest.to_owned());
            }
            map.values().for_each(|inner| collect_blobs(inner, digests));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|inner| collect_blobs(inner, digests)),
        _ => {}
    }
}

/// A lowercase SHA-256 in hex.
#[must_use]
pub fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The lowercase hex SHA-256 of some bytes.
#[must_use]
pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut hex, byte| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

fn short_digest(bytes: &[u8]) -> String {
    hex_digest(bytes).chars().take(32).collect()
}

/// Where a blob with this digest is cached.
#[must_use]
pub fn blob_path(digest: &str) -> PathBuf {
    Path::new(BLOBS_PATH).join(digest)
}

/// Reads a cached blob and checks its digest again, so a primitive never uses bytes that changed on disk.
///
/// # Errors
///
/// `blob.input_invalid`, `blob.missing` or `blob.hash_mismatch`.
pub fn read_blob(digest: &str) -> Result<Vec<u8>, &'static str> {
    if !valid_digest(digest) {
        return Err("blob.input_invalid");
    }
    let bytes = std::fs::read(blob_path(digest)).map_err(|_| "blob.missing")?;
    if hex_digest(&bytes) != digest {
        return Err("blob.hash_mismatch");
    }
    Ok(bytes)
}

fn store_blob(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(BLOBS_PATH)?;
    std::fs::set_permissions(BLOBS_PATH, std::fs::Permissions::from_mode(0o700))?;
    let partial = path.with_extension("part");
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_feature_is_under_an_action_of_the_executor() {
        for (_, action, features) in FEATURES.iter().flat_map(|family| family()) {
            assert!(action.parse::<orbit_executor_core::action::Action>().is_ok(), "{action} is no action; its features {features:?} would never be reported");
        }
    }

    #[test]
    fn blobs_are_found_anywhere_in_an_input() {
        let input = serde_json::json!({"files": [{"blob": {"sha256": "a"}}, {"nested": {"blob": {"sha256": "b"}}}], "blob": {"sha256": "c"}});
        let mut digests = Vec::new();
        collect_blobs(&input, &mut digests);
        digests.sort();
        assert_eq!(digests, ["a", "b", "c"]);
    }

    #[test]
    fn a_history_read_whose_set_list_has_a_refused_shape_fetches_no_blob() {
        use orbit_executor_core::action::Action;
        let d = hex_digest(b"orbit");
        let id = "a".repeat(40);
        let shapes = [
            serde_json::json!({"blob": {"sha256": d}, "extra": 1}),
            serde_json::json!({"blob": {"sha256": d, "size": 1}}),
            serde_json::json!([id, {"blob": {"sha256": d}}]),
            serde_json::json!({"blob": {"sha256": d.to_uppercase()}}),
        ];
        for shape in &shapes {
            for query in [
                serde_json::json!({"count_set": {"tips": shape, "not_remotes": true, "ignore_missing": true}}),
                serde_json::json!({"count_set": {"tips": [id], "not": shape, "not_remotes": true, "ignore_missing": true}}),
                serde_json::json!({"count_set": {"tips": [id], "not_remotes": true, "ignore_missing": true, "minus": shape}}),
                serde_json::json!({"reached": {"commits": shape, "from": [id]}}),
                serde_json::json!({"reached": {"commits": [id], "from": shape}}),
                serde_json::json!({"reached": {"commits": [id], "from": [id], "not": shape}}),
            ] {
                let input = serde_json::json!({"repository": "/srv/r", "budget_ms": 100, "queries": [query]});
                assert!(!prefetched(Action::GitHistoryRead, &input), "{input}");
                // Every other action fetches as before.
                assert!(prefetched(Action::FileEnsure, &input), "{input}");
            }
            // So does an older query of the same action.
            let older = serde_json::json!({"repository": "/srv/r", "budget_ms": 100, "queries": [
                {"common_paths": {"to": id, "base": id, "against": shape, "names": 0}},
            ]});
            assert!(prefetched(Action::GitHistoryRead, &older), "{older}");
        }
        let valid = serde_json::json!({"blob": {"sha256": d}});
        let input = serde_json::json!({"repository": "/srv/r", "budget_ms": 100, "queries": [
            {"count_set": {"tips": valid, "not": valid, "not_remotes": true, "ignore_missing": true, "minus": valid}},
            {"reached": {"commits": valid, "from": valid, "not": valid}},
        ]});
        assert!(prefetched(Action::GitHistoryRead, &input));
    }

    #[tokio::test]
    async fn a_signed_file_read_with_a_blob_in_its_content_refuses_host_input_invalid_and_fetches_nothing() {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        use orbit_executor_core::action::{Action, Enabled};
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;
        // The real read handler, `Job::read`, on a client whose server never answers: a blob fetch could only fail or time
        // out, never answer `host.input_invalid`, and an uncached digest stays uncached.
        let client = async_nats::ConnectOptions::new().retry_on_initial_connect().connect("nats://127.0.0.1:1").await.expect("client");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Caddyfile");
        std::fs::write(&path, b"example.test {\n}\n").expect("write");
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let settings = Arc::new(Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes())).expect("key"),
            enabled: Enabled::parse("host").expect("families"),
            node: "7".parse().expect("node"),
        });
        let job = job_for(&client, &jetstream::new(client.clone()), &settings.node);
        let families = crate::Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let executor = Arc::new(Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start").0);
        let uncached = hex_digest(b"file.read content: a digest no Node has cached");
        assert!(!blob_path(&uncached).exists(), "the digest starts uncached");
        let shapes = [
            serde_json::json!([{"blob": {"sha256": "bad"}}, 1]),
            serde_json::json!([{"blob": {"sha256": uncached}}, 1]),
            serde_json::json!({"blob": {"sha256": "bad"}}),
            serde_json::json!({"blob": {"sha256": uncached}}),
            serde_json::json!({"offset": 0, "length": 32_769, "blob": {"sha256": "bad"}}),
            serde_json::json!({"offset": 0, "length": 32_769, "blob": {"sha256": uncached}}),
            serde_json::json!({"offset": 0, "length": 1, "blob": {"sha256": uncached}}),
        ];
        for (nonce, content) in shapes.iter().enumerate() {
            let input = serde_json::json!({"path": path.to_str().expect("utf-8"), "content": content});
            assert!(!prefetched(Action::FileRead, &input), "{input}");
            let payload = serde_json::json!({"action": "file.read", "node": "7", "target": "7", "operation": "read:7",
                "nonce": format!("{:032x}", nonce + 1), "expires_ms": server::now_ms() + 4_000, "input": input});
            let bytes = serde_json::to_vec(&payload).expect("json");
            let engine = base64::engine::general_purpose::STANDARD;
            let wire = format!("{}.{}", engine.encode(&bytes), engine.encode(key.sign(&bytes).to_bytes()));
            let line = job.read(wire.as_bytes(), &settings, &executor, |_| {}).await;
            assert_eq!((line["status"].as_str(), line["code"].as_str()), (Some("failed"), Some("host.input_invalid")), "{content}: {line}");
            assert!(!blob_path(&uncached).exists(), "{content}: nothing is written to the cache");
        }
        // Another read that names blobs still fetches them.
        assert!(prefetched(Action::InstanceWorkRead, &serde_json::json!({"state": {"blob": {"sha256": uncached}}})));
    }

    #[test]
    fn a_digest_is_lowercase_hex_of_sixty_four_characters() {
        assert!(valid_digest(&hex_digest(b"orbit")));
        assert!(!valid_digest(&hex_digest(b"orbit").to_uppercase()));
        assert!(!valid_digest("../../etc/passwd"));
    }

    #[test]
    fn an_unverified_refusal_names_the_operation_for_routing() {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::STANDARD.encode(br#"{"operation":"41:allow-0","action":"ufw.ensure_rule","target":"3"}"#);
        let line = with_unverified_identity(serde_json::json!({"status": "refused", "reason": "expired"}), format!("{payload}.sig").as_bytes());
        assert_eq!(line["operation"], "41:allow-0");
        assert_eq!(line["target"], "3");
        assert_eq!(line["status"], "refused");
    }

    #[test]
    fn slots_stay_between_two_and_eight() {
        assert!((2..=8).contains(&slots()));
    }

    /// A report for a Node whose roles enable `families`, one per line.
    fn report(families: &str) -> serde_json::Value {
        report_with_transient(families, false)
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "The fixture selects whether the transient runtime probe succeeds")]
    fn report_with_transient(families: &str, transient_ready: bool) -> serde_json::Value {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let identity = ("a".repeat(64), "b".repeat(64));
        capability_report_with(&Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            // RFC 8032 test vector 1 public key (32 bytes, base64).
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse(families).expect("families"),
            node: "7".parse().expect("node"),
        }, transient_ready.then_some(&identity))
    }

    #[test]
    fn protected_transient_stdin_is_advertised_only_with_host_ready() {
        let feature = "systemd.transient.exec.protected_stdin";
        assert!(!names(&report_with_transient("host", false), "features", feature));
        assert!(!names(&report_with_transient("route", true), "features", feature));
        assert!(names(&report_with_transient("host", true), "features", feature));
        let ready = report_with_transient("host", true);
        assert!(names(&ready, "features", &format!("systemd.transient.exec.catalogue.{}", "a".repeat(64))));
        assert!(names(&ready, "features", &format!("systemd.transient.exec.recipient.{}", "b".repeat(64))));
    }

    /// Whether the report's `list` (`actions`, `node_targets` or `features`) names `name`.
    fn names(report: &serde_json::Value, list: &str, name: &str) -> bool {
        report[list].as_array().expect("a list").contains(&serde_json::json!(name))
    }

    const FAMILIES: [&str; 11] = ["proof", "power", "firewall", "route", "dns", "instance", "process", "host", "git", "incus", "docker"];

    /// Every feature the report can list, block by block in the report's order (`FEATURES`), each block with the family that
    /// enables it, and each family's features in its own order. The git family has two blocks. Every family has a block, empty
    /// while it has no feature, so a new feature is one line here, the first one of a family too. The proof, dns and process
    /// families have no block of the report yet; their blocks come after incus, in this order.
    const BLOCKS: &[(&str, &[&str])] = &[
        ("instance", &[
            "instance.t3_pairing",
            "instance.fetch_seed",
        ]),
        ("power", &[
            "discard.fenced",
            "discard.legacy",
        ]),
        ("route", &[
            "tls.csr_input",
        ]),
        ("firewall", &[
            "ufw.ensure_rule_tuple",
            "ufw.ensure_rule_fenced",
            "ufw.ensure_rule_placed",
            "ufw.ensure_rule_untagged_input",
            "ufw.ensure_rule_interface_ipv4_any",
            "ufw.rule.list_untagged",
        ]),
        ("host", &[
            "database.sql.write_receipt",
            "account.ensure_assigned",
            "account.ensure_guest_member",
            "account.read_group",
            "account.read_guest_memberships",
            "valkey.acl_user.ensure_verify_closed",
            "laravel.config.cache_node",
            "archive.pack.checkout",
            "archive.pack.source_identity",
            "archive.unpack.new.at",
            "archive.unpack.new.replace_empty",
            "posix.acl.tree",
            "posix.acl.tree_options",
            "posix.acl.tree_hard_links",
            "config.apply_sudoers",
            "config.caddy_staged_publication",
            "config.apply_guarded_link",
            "config.apply_native_reload",
            "systemd.unit.strict",
            "systemd.unit.strict_parity",
            "systemd.unit.restart_parity",
            "systemd.unit.restart_guest_guard",
            "systemd.unit.restart_guest_members",
            "systemd.unit.read_replay",
            "systemd.unit.read_runtime",
            "systemd.unit.read_guest_processes",
            "systemd.unit.read_template",
            "systemd.unit.read_stability",
            "systemd.unit.read_stability_at",
            "file.download.ensure_expected_digest",
            "systemd.unit.read_guest_diagnostics",
            "systemd.unit.read_effective",
            "systemd.unit.read_unit_drop_ins",
            "systemd.unit.read_effective_timer",
            "systemd.unit.wait_idle",
            "tcp.listen.read_at",
            "tcp.listen.read_guest_init",
            "systemd.unit.read_guest_runtime",
            "systemd.unit.read_guest_active_services",
            "file.read_content",
            "file.read_link_revision",
            "file.read_root",
            "dns.private.query_native",
            "file.read.guest_dotenv_keys",
            "http.probe.at",
            "http.probe.namespace",
            "tcp.connect.read_at",
            "tcp.connect.read_namespace",
            "http.probe.guest_exec",
            "http.probe.guest_account",
            "http.probe.request",
            "http.probe.prefix",
            "http.probe.body",
            "http.probe.expect",
            "http.probe.status_mode",
            "file.read_at",
            "file.read_guest_prefix",
            "file.ensure_metadata",
            "file.ensure.path_guard",
            "file.ensure.absent_link_revision",
            "file.read.owner_line",
            "file.ensure.owner_line",
            "file.ensure.expected_revision",
            "file.read.owned_revision",
            "file.sealed.ensure_numeric_owner",
            "file.sealed.ensure_recipient_base64",
            "file.private.match_numeric_owner",
            "postgres.role.create_attempt",
            "postgres.database.create_attempt",
            "database.owner.create_attempt",
            "database.role.ensure_attempt",
            "database.role.ensure_restore_grants",
            "database.schema.create_attempt",
            "postgres.database.guard_create_binding",
            "postgres.role.drop_create_binding",
            "file.ensure.guest_move",
            "file.ensure.guest_metadata",
            "file.ensure.guest_directory_publish_account",
            "file.ensure.guest_directory_copy",
            "file.ensure.link_guard",
            "file.ensure.guest_path_guard",
            "file.ensure.guest_stopped",
            "file.ensure.guest_link",
            "file.ensure.account",
            "systemd.unit.read_at",
            "systemd.unit.restart_at",
            "systemd.unit.restart_reset_failed",
            "systemd.unit.signal_at",
            "file.line.ensure_at",
            "file.line.ensure_existing",
            "file.line.ensure_first_key",
            "file.line.ensure_section_insert",
            "wireguard.dns_hook.insert",
            "json.ensure_at",
            "json.ensure_stopped",
            "systemd.unit.ensure_at",
            "systemd.unit.ensure_uuid",
            "systemd.unit.ensure_activity_at",
            "systemd.unit.ensure_preserve_enabled",
            "systemd.unit.ensure_reset_failed",
            "systemd.unit.ensure_expected_identity",
            "systemd.unit.ensure_guarded_stop",
            "systemd.unit.ensure_try_restart",
            "systemd.unit.ensure_try_restart_at",
            "file.read_filesystem",
            "file.read_sealed",
            "file.read_sealed_guard",
            "file.read_entries",
            "file.read_guest_entries",
            "file.read_resolve",
            "file.executable.version_typed_probe",
            "archive.unpack_owner",
            "file.ensure_expected_link",
            "file.read.guest_entries",
            "file.read.guest_line_prefix",
            "vite.node.guest_proxy",
            "conn.project.guest",
            "conn.guest_session.verify",
            "ca.trust.ensure_guest_bundle",
            "ca.trust.ensure_guest_nss",
            "file.ensure.link_at",
            "file.ensure.private_at",
            "file.read_entries_at",
            "file.stat.guest_revision",
            "file.stat.guest_permissions",
            "file.stat.guest_metadata",
            "apt.index_refresh_require_packages",
            "apt.index_refresh_all_sources",
            "apt.apply_local_archive",
            "package.ensure_verify_only",
            "hostname.ensure_at",
            "dotenv.ensure_at",
            "dotenv.ensure_guest_report",
            "dotenv.ensure_guest_literal",
            "dotenv.ensure_guest_revision",
            "systemd.unit.restart_at_nested",
            "systemd.manager.ensure_files",
            "systemd.manager.ensure_force",
            "systemd.manager.ensure_force_at",
            "systemd.manager.ensure_environment_at",
            "resolved.link.ensure_revert",
            "ssh.authorized_key.ensure_absent",
        ]),
        ("git", &[
            "git.host_account",
            "git.checkout.lock_worktree",
            "git.checkout.guard_head",
            "git.worktree.renames",
            "git.worktree.counts_only",
            "git.worktree.others_page",
            "git.worktree.index_flags",
            "git.worktree.head_tree",
            "git.worktree.lossy_names",
            "git.worktree.untracked_except",
            "git.worktree.heads_bound",
            "git.worktree.stashes_except",
        ]),
        ("docker", &[
            "docker.container.configured_database",
            "docker.promtool.validate_rules",
            "docker.container.parity",
            "docker.container.parity_expected_id",
            "docker.container.restart_parity",
            "docker.container.restart_by_id",
            "docker.container.read_replay",
            "docker.container.create",
            "docker.container.expected_id",
            "docker.container.stop_expected",
            "docker.container.read_presence",
            "docker.container.read_owner_labels",
            "docker.container.read_membership",
            "docker.volume.ensure_unlabelled",
            "docker.container.read_runtime",
        ]),
        ("git", &[
            "git.history.ref",
            "git.history.common_paths",
            "git.history.count_set",
            "git.history.reached",
            "git.history.reachable_not_remotes",
            "git.history.reachable_skip",
            "git.history.reachable_sets",
            "git.fetch.objects_only",
            "git.bundle.from_guest",
            "git.ref.push_stable_base",
            "git.at_safe_directory",
            "git.checkout.recreate",
            "git.checkout.clean_excludes",
            "git.worktree.excludes_file",
            "git.worktree.source_identity",
            "git.worktree.host_user",
            "git.checkout.detach",
            "git.checkout.worktree",
            "git.checkout.guarded_rename",
            "git.fetch.init",
            "git.fetch.host_user",
            "git.fetch.private_credential",
            "git.fetch.tracking_heads",
            "git.checkout.host_user",
            "git.config.file",
            "git.config.file_origin",
            "git.at_overridden_keys",
            "git.worktree.tracked",
        ]),
        ("incus", &[
            "incus.acl.ensure_fenced",
            "incus.device.ensure_fenced",
            "incus.device.grow_only",
            "incus.volume.ensure_fenced",
            "incus.instance.read_expanded",
            "incus.instance.stop_frozen",
            "incus.volume.absent_snapshots",
            "incus.instance.read_ready",
            "incus.socket_root",
            "incus.instance.unshift",
            "incus.instance.ensure_config",
            "incus.instance.inherit_snapshot_settings",
            "incus.instance.read_devices",
            "incus.instance.read_ipv4",
            "incus.instance.read_last_used_at",
            "incus.snapshot.ensure_created_at",
            "incus.volume.ensure_take",
            "incus.acl.ensure_etag",
            "systemd.guest_service.environment",
        ]),
        ("proof", &[
        ]),
        ("dns", &[
        ]),
        ("process", &[
        ]),
    ];

    /// The features of the families named one per line in `families`, in the report's order.
    fn declared(families: &str) -> Vec<&'static str> {
        BLOCKS
            .iter()
            .filter(|(family, _)| families.lines().any(|on| on == *family))
            .flat_map(|(_, features)| features.iter().copied())
            .collect()
    }

    /// The family's own report names its features in `BLOCKS` order; a report of every other family names none of them.
    fn family_reports(family: &str) {
        let features = declared(family);
        assert_eq!(report(family)["features"], serde_json::json!(features), "{family} reports its features in order");
        let off = report(&FAMILIES.iter().filter(|other| **other != family).copied().collect::<Vec<_>>().join("\n"));
        for feature in &features {
            assert!(!names(&off, "features", feature), "only {family} reports {feature}");
        }
    }

    /// Whether `serde_json` keeps a map's insertion order (its `preserve_order` feature, which a build with the observer turns on)
    /// or sorts its keys.
    fn preserve_order() -> bool {
        serde_json::json!({"b": 1, "a": 2}).to_string().starts_with("{\"b\"")
    }

    /// The report of `families` as the executor publishes it (`report_body`), with `version` and `clock_synchronized` set to
    /// fixed values so the text depends on the families alone. Each of the two must first be there with its type: `version` a
    /// string, `clock_synchronized` a bool, or null when the kernel cannot say.
    fn written_report(families: &str) -> String {
        let mut report = report(families);
        assert!(report["version"].is_string(), "the report's version is a string: {report}");
        let clock = report.get("clock_synchronized").expect("the report has clock_synchronized");
        assert!(clock.is_boolean() || clock.is_null(), "the report's clock_synchronized is a bool or null: {report}");
        report["version"] = serde_json::json!("<version>");
        report["clock_synchronized"] = serde_json::json!(null);
        report_body(&report)
    }

    /// The text `written_report` must give, generated without `serde_json` from the sources of truth: the action table, whose
    /// enabled actions the report lists in wire-name order (`node_targets` the ones that take a Node target), and `BLOCKS`.
    /// The keys come in the report's insertion order under `preserve_order`, and sorted otherwise.
    fn expected_report(families: &str) -> String {
        use orbit_executor_core::action::{Action, Enabled, TargetKind};

        let enabled = Enabled::parse(families).expect("families");
        let mut actions: Vec<Action> = Action::ALL.iter().copied().filter(|action| enabled.allows(*action)).collect();
        actions.sort_by_key(|action| action.name());
        let node_targets: Vec<&str> = actions.iter().filter(|action| action.target_kind() == TargetKind::Node).map(|action| action.name()).collect();
        let actions: Vec<&str> = actions.iter().map(|action| action.name()).collect();
        // A wire name needs no JSON escape, so each one is written as it is.
        let list = |names: &[&str]| {
            for name in names {
                assert!(name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._".contains(&byte)), "{name} is a wire name");
            }
            format!("[{}]", names.iter().map(|name| format!("\"{name}\"")).collect::<Vec<_>>().join(","))
        };
        let mut fields = [
            ("actions", list(&actions)),
            ("node_targets", list(&node_targets)),
            ("features", list(&declared(families))),
            ("version", "\"<version>\"".to_string()),
            ("clock_synchronized", "null".to_string()),
        ];
        if !preserve_order() {
            fields.sort_by_key(|(key, _)| *key);
        }
        format!("{{{}}}", fields.iter().map(|(key, value)| format!("\"{key}\":{value}")).collect::<Vec<_>>().join(","))
    }

    /// The report keeps its shape, order and serialisation, byte for byte, in the serde mode of the build: run
    /// `cargo test --locked -p orbit-executor` (sorted keys) and `cargo test --locked -p orbit-executor -p orbit-agent`
    /// (`preserve_order`). The expected text is generated at test time from `expected_report`'s sources of truth, so nothing is
    /// regenerated or committed: a new action is its table row, a new feature its line in `BLOCKS`.
    #[test]
    fn the_capability_report_is_byte_identical_to_its_generated_text() {
        let mut every: Vec<&str> = BLOCKS.iter().flat_map(|(_, features)| features.iter().copied()).collect();
        every.sort_unstable();
        every.dedup();
        assert_eq!(every.len(), BLOCKS.iter().map(|(_, features)| features.len()).sum::<usize>(), "BLOCKS declares each feature once");

        let mut sets = vec![String::new()];
        sets.extend(FAMILIES.iter().map(|family| (*family).to_string()));
        sets.push(FAMILIES.join("\n"));
        for families in &sets {
            assert_eq!(written_report(families), expected_report(families), "the report of {:?}", families.replace('\n', "+"));
        }
    }

    #[test]
    fn the_instance_family_reports_its_features() {
        family_reports("instance");
    }

    #[test]
    fn the_power_family_reports_its_features() {
        family_reports("power");
    }

    #[test]
    fn the_route_family_reports_its_features() {
        family_reports("route");
    }

    #[test]
    fn the_firewall_family_reports_its_features() {
        family_reports("firewall");
    }

    #[test]
    fn the_host_family_reports_its_features() {
        family_reports("host");
    }

    #[test]
    fn the_git_family_reports_its_features() {
        family_reports("git");
    }

    #[test]
    fn the_docker_family_reports_its_features() {
        family_reports("docker");
    }

    #[test]
    fn the_incus_family_reports_its_features() {
        family_reports("incus");
    }

    #[test]
    fn the_proof_family_reports_no_feature() {
        family_reports("proof");
    }

    #[test]
    fn the_dns_family_reports_no_feature() {
        family_reports("dns");
    }

    #[test]
    fn the_process_family_reports_no_feature() {
        family_reports("process");
    }

    #[test]
    fn capability_report_lists_the_ufw_rule_list_with_the_firewall_family() {
        let firewall = report("firewall");
        assert!(names(&firewall, "actions", "ufw.ensure_rule"));
        assert!(names(&firewall, "actions", "ufw.rule.list"));
        assert_eq!(report("host")["actions"].as_array().expect("actions").iter().filter(|action| action.as_str().is_some_and(|name| name.starts_with("ufw."))).count(), 0);
    }

    #[test]
    fn capability_report_lists_the_csr_with_the_route_family() {
        assert!(names(&report("dns\nroute"), "actions", "tls.ensure_csr"));
    }

    #[test]
    fn capability_report_lists_the_volume_list_with_the_incus_family() {
        let incus = report("incus");
        assert!(names(&incus, "actions", "incus.volume.list"));
        assert!(names(&incus, "node_targets", "incus.volume.list"));
        assert!(!names(&report("host\ngit"), "actions", "incus.volume.list"));
        for read in ["incus.pool.read", "incus.volume.read"] {
            assert!(names(&incus, "actions", read), "{read}");
            assert!(names(&incus, "node_targets", read), "{read}");
            assert!(!names(&report("host\ngit"), "actions", read), "{read}");
        }
    }
}
