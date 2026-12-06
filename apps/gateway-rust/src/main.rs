//! SendOperationOverdueAlert as a laravel-rust 0.1.2 application: a registered job on the framework's own Redis queue.
//!
//!   orbit-alerts alert:dispatch < alert.json      the producer PHP runs after commit: one native `dispatch`
//!   orbit-alerts alert:serve --socket PATH        a persistent producer: one native `dispatch` per JSON line
//!   orbit-alerts queue:work [--concurrency N] ...  the framework's worker
//!   orbit-alerts queue:failed | queue:retry all    the framework's failed-job commands
//!   orbit-alerts serve                             HTTP: GET /api/v1/activities/{activity} (src/activity_http.rs),
//!                                                  POST /api/v1/nodes/{node}/firewall-rules/allow (src/firewall.rs)
//!   orbit-alerts engine:consume                    the firewall engine's bus consumer (src/engine.rs)
//!                                                  and POST /mcp with the one tool activity-show (src/mcp.rs)
//!
//! Environment (read explicitly, nothing else): REDIS_URL, REDIS_DB, DB_DATABASE (the Gateway SQLite file, for
//! Activity rows), SPIKE_NATIVE_DB (this app's SQLite file, for `rust_failed_jobs`), ORBIT_RELEASE_ALERT_WEBHOOK_URL,
//! ORBIT_RELEASE_ALERT_WEBHOOK_SECRET, SPIKE_HTTP_HOST and SPIKE_HTTP_PORT (default 127.0.0.1:18400); for the firewall engine
//! SPIKE_NATS_URL, ORBIT_ENGINE_KINDS and ORBIT_EXECUTOR_SIGNING_KEY.

mod activity_http;
mod activity_list;
mod broadcast_stage;
mod ci_runners;
mod credential_admission;
mod doctor_role;
mod engine;
mod engine_worker;
mod extension_read;
mod extension_write;
mod families;
mod firewall;
mod firewall_deny;
mod firewall_desired;
mod firewall_ingress;
mod firewall_list;
mod firewall_notices;
mod firewall_remove;
pub mod gateway_config;
mod gateway_sqlite_file;
mod gateway_sqlite_write;
mod github_app;
mod mcp;
mod node_work_admission;
mod operation_show;
mod php_json;
pub mod process_admission;
mod public_http;
mod read_audit;
mod record_broadcast;
mod route_admission;
mod route_create;
mod route_destroy;
mod route_engine;
mod route_ingress;
#[allow(
    dead_code,
    reason = "Shared native Route plan for registration and standalone admission"
)]
mod route_plan;
pub mod route_publication;
mod route_update;
mod sanitizer;
mod swamp_start;
mod task_cancel;
mod unix_descriptor;
mod worker_rpc;
mod writable_gateway;

use std::io::Read as _;
use std::process::ExitCode;

use hmac::{Hmac, KeyInit, Mac};
use laravel::Application;
use laravel::config::database::ConnectionConfig as DatabaseConnection;
use laravel::config::queue::{DatabaseFailedJobs, RedisQueue};
use laravel::config::redis::ConnectionConfig;
use laravel::console::{Console, clap};
use laravel::queue::{Attempt, Next, Queueable, job, middleware};
use laravel::time::ToSpan;
use serde_json::{Map, Value, json};
use sha2::Sha256;

/// The queue this job owns, beside the Gateway's six. A dedicated name keeps the framework's keys
/// (`queues:{orbit-alerts}...`) apart from Laravel's `orbit-gateway:queues:*`.
const QUEUE: &str = "orbit-alerts";

#[derive(Queueable)]
pub struct SendOperationOverdueAlert {
    pub payload: Map<String, Value>,
}

/// Opt-in durable origin guard (SPIKE_ALERT_IDEMPOTENCY=1 in the worker's environment), around `handle`: the first
/// attempt to claim an origin request id in `spike_alert_claims` (an atomic insert, ON CONFLICT(request_id) DO NOTHING)
/// runs the job, then marks the claim `completed`, which means only that `handle` returned: the webhook's outcome,
/// delivered or rejected, stays in the Activity row's receipt; any later dispatch of that origin is skipped and counted on the claim row, as
/// `skipped_after_completed` or, when the claim was never confirmed, `skipped_unresolved`. An unresolved claim alone
/// cannot tell a worker that died before the send from one that died after it.
///
/// An operator replays an unresolved claim by setting its state to `replay-requested` and dispatching the origin again:
/// exactly one such dispatch is let through (atomically `replaying`), and then the claim is `completed`.
///
/// SPIKE_GUARD_CRASH=after-claim:<origin> or after-send:<origin> aborts the worker process at that point, for probes.
#[middleware]
pub async fn once_per_origin(next: Next, request_id: String) -> laravel::Result<()> {
    let guarded =
        std::env::var("SPIKE_ALERT_IDEMPOTENCY").as_deref() == Ok("1") && !request_id.is_empty();
    tracing::info!(request_id, guarded, "overdue alert attempt");
    // Probe instrumentation: a durable record of every attempt, written first, so a worker that dies still leaves one
    // (log lines can be lost with the process). Only when the probe created the table.
    if std::env::var("SPIKE_ALERT_ATTEMPTS").as_deref() == Ok("1") {
        laravel::db::connection("gateway")?
            .query("insert into spike_alert_attempts (request_id, at) values (?, ?)")
            .bind(request_id.clone())
            .bind(laravel::time::Timestamp::now().as_millisecond())
            .statement()
            .await?;
    }
    if !guarded {
        return next.run().await;
    }
    let now = || laravel::time::Timestamp::now().as_millisecond();
    let claimed = laravel::db::connection("gateway")?
        // Only a conflict on the origin key means "already claimed"; any other constraint failure is an error.
        .query("insert into spike_alert_claims (request_id, state, claimed_at, skipped_after_completed, skipped_unresolved)
                values (?, 'claimed', ?, 0, 0) on conflict(request_id) do nothing")
        .bind(request_id.clone())
        .bind(now())
        .statement()
        .await?
        .rows_affected()
        == 1;
    // An operator's explicit replay of an unresolved claim: state `replay-requested` lets exactly one dispatch through.
    let replay = !claimed
        && laravel::db::connection("gateway")?
            .query("update spike_alert_claims set state = 'replaying' where request_id = ? and state = 'replay-requested'")
            .bind(request_id.clone())
            .statement()
            .await?
            .rows_affected()
            == 1;
    if !claimed && !replay {
        laravel::db::connection("gateway")?
            .query("update spike_alert_claims set skipped_after_completed = skipped_after_completed + (state = 'completed'),
                    skipped_unresolved = skipped_unresolved + (state = 'claimed'), last_skip_at = ? where request_id = ?")
            .bind(now())
            .bind(request_id.clone())
            .statement()
            .await?;
        tracing::warn!(
            request_id,
            "overdue alert already claimed: this dispatch is skipped"
        );
        return Ok(());
    }
    crash_point("after-claim", &request_id);
    next.run().await?;
    crash_point("after-send", &request_id);
    laravel::db::connection("gateway")?
        .query("update spike_alert_claims set state = 'completed', completed_at = ? where request_id = ?")
        .bind(now())
        .bind(request_id)
        .statement()
        .await?;
    Ok(())
}

/// Aborts the process (no unwinding, no cleanup) when SPIKE_GUARD_CRASH names this point and origin.
fn crash_point(point: &str, request_id: &str) {
    if std::env::var("SPIKE_GUARD_CRASH").is_ok_and(|v| v == format!("{point}:{request_id}")) {
        std::process::abort();
    }
}

#[job(name = "orbit.operation_overdue_alert", queue = "orbit-alerts", tries = 1, timeout = 30.seconds())]
impl SendOperationOverdueAlert {
    fn middleware(&self) -> once_per_origin {
        once_per_origin(
            self.payload
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )
    }

    /// OperationOverdueAlerts::send(): a running Activity row, the webhook, then the outcome on the row. As in PHP, a
    /// failed Activity write is reported and the webhook still goes out; the job itself never fails.
    async fn handle(self, attempt: &Attempt) -> laravel::Result<()> {
        let activity = match record_running(&self.payload).await {
            Ok(id) => id,
            Err(error) => {
                tracing::error!(%error, "activity insert failed");
                None
            }
        };
        let receipt = send(&self.payload).await;
        tracing::info!(attempt = attempt.number(), outcome = %receipt["outcome"], "overdue alert");
        if let Some(id) = activity
            && let Err(error) = record_outcome(id, self.payload, receipt).await
        {
            tracing::error!(%error, "activity update failed");
        }
        Ok(())
    }
}

fn now() -> String {
    laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

async fn record_running(payload: &Map<String, Value>) -> laravel::Result<Option<i64>> {
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let at = now();
    laravel::db::connection("gateway")?
        .query(
            "insert into activity_log (log_name, description, command, request_id, status, properties, created_at, updated_at)
             values ('operations', 'operation.overdue', 'operation:overdue-alert', ?, 'running', ?, ?, ?) returning id",
        )
        .bind(request_id)
        .bind(php_json::encode(&Value::Object(payload.clone())))
        .bind(at.clone())
        .bind(at)
        .insert_returning_id()
        .await
}

async fn record_outcome(
    id: i64,
    mut payload: Map<String, Value>,
    receipt: Value,
) -> laravel::Result<()> {
    let failed = receipt["outcome"] == "failed";
    payload.insert("webhook".into(), receipt);
    laravel::db::connection("gateway")?
        .query("update activity_log set status = ?, error_code = ?, properties = ?, updated_at = ? where id = ?")
        .bind(if failed { "failed" } else { "succeeded" })
        .bind(failed.then_some("operation.alert_webhook_failed"))
        .bind(php_json::encode(&Value::Object(payload)))
        .bind(now())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// HttpReleaseAlertWebhook::send() → ReleaseAlertStep::toArray(): HMAC-SHA256 over "<timestamp>.<body>", 10 s.
async fn send(payload: &Map<String, Value>) -> Value {
    let (Ok(url), Ok(secret)) = (
        std::env::var("ORBIT_RELEASE_ALERT_WEBHOOK_URL"),
        std::env::var("ORBIT_RELEASE_ALERT_WEBHOOK_SECRET"),
    ) else {
        return json!({"outcome": "skipped", "reason": "not_configured"});
    };
    let Ok(body) = serde_json::to_string(payload) else {
        return json!({"outcome": "failed", "reason": "error"});
    };
    let timestamp = laravel::time::Timestamp::now().as_second().to_string();
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return json!({"outcome": "failed", "reason": "error"});
    };
    mac.update(format!("{timestamp}.{body}").as_bytes());
    let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    let sent = laravel::http::client::post(url)
        .timeout(10.seconds())
        .header("X-Orbit-Timestamp", &timestamp)
        .header("X-Orbit-Signature", &signature)
        .body(body, "application/json")
        .send()
        .await;
    match sent {
        Ok(response) if response.successful() => json!({"outcome": "done"}),
        Ok(response) => {
            json!({"outcome": "failed", "reason": "rejected", "http_status": response.status().as_u16()})
        }
        Err(_) => json!({"outcome": "failed", "reason": "unreachable"}),
    }
}

/// Reads one alert payload (a JSON object) from stdin and dispatches it natively.
#[derive(clap::Parser)]
#[command(name = "alert:dispatch")]
struct DispatchAlert;

#[laravel::console::command]
impl DispatchAlert {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .map_err(|e| laravel::abort_with(400, e.to_string()))?;
        let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&input) else {
            return Err(laravel::abort_with(400, "stdin must hold one JSON object"));
        };
        laravel::queue::dispatch(SendOperationOverdueAlert { payload }).await?;
        console.info("dispatched");
        Ok(())
    }
}

/// A persistent producer: listens on a private Unix socket and dispatches one alert per JSON line, answering `ok` or
/// `err <reason>` per line. Connections are served one at a time, inside this command's application context, so
/// each dispatch is the same native call `alert:dispatch` makes. Stops on SIGTERM or Ctrl+C, also while a client is
/// connected and idle.
#[derive(clap::Parser)]
#[command(name = "alert:serve")]
struct ServeAlerts {
    /// The socket path, which must not exist yet. Its directory must be private (mode 0700); the socket is made 0600.
    #[arg(long)]
    socket: std::path::PathBuf,
}

/// The longest request line, and how long a started request may take to arrive in full.
const MAX_LINE: u64 = 64 * 1024;
const LINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

enum NextLine {
    Line(Vec<u8>),
    Closed,
    Refused(&'static str),
    Stop,
}

/// Waits for a request's first byte as long as the client stays idle, unless SIGTERM or Ctrl+C arrives; then reads the
/// rest of its line within LINE_TIMEOUT and MAX_LINE.
async fn next_line(
    reader: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
    term: &mut tokio::signal::unix::Signal,
) -> NextLine {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};
    let started = tokio::select! {
        filled = reader.fill_buf() => matches!(filled, Ok(buf) if !buf.is_empty()),
        _ = term.recv() => return NextLine::Stop,
        _ = tokio::signal::ctrl_c() => return NextLine::Stop,
    };
    if !started {
        return NextLine::Closed;
    }
    let mut line = Vec::new();
    match tokio::time::timeout(
        LINE_TIMEOUT,
        reader.take(MAX_LINE + 1).read_until(b'\n', &mut line),
    )
    .await
    {
        Err(_) => NextLine::Refused("err request line not complete within 5 s\n"),
        Ok(Err(_)) => NextLine::Closed,
        Ok(Ok(_)) if line.last() != Some(&b'\n') => {
            if line.len() as u64 > MAX_LINE {
                NextLine::Refused("err request line longer than 64 KiB\n")
            } else {
                NextLine::Closed
            }
        }
        Ok(Ok(_)) => NextLine::Line(line),
    }
}

#[laravel::console::command]
impl ServeAlerts {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let fail = |e: std::io::Error| laravel::abort_with(500, e.to_string());
        let dir = self
            .socket
            .parent()
            .ok_or_else(|| laravel::abort_with(400, "socket has no directory"))?;
        if std::fs::metadata(dir).map_err(fail)?.permissions().mode() & 0o077 != 0 {
            return Err(laravel::abort_with(
                400,
                "the socket directory must not be group or world accessible",
            ));
        }
        // bind() refuses an existing path (EADDRINUSE): nothing already there is removed or replaced.
        let listener = tokio::net::UnixListener::bind(&self.socket).map_err(|e| {
            laravel::abort_with(409, format!("cannot bind {}: {e}", self.socket.display()))
        })?;
        let ours = std::fs::symlink_metadata(&self.socket)
            .map(|m| (m.dev(), m.ino()))
            .map_err(fail)?;
        let result = self.serve(&listener, console).await;
        // Remove the path only while it is still the socket this process bound.
        if std::fs::symlink_metadata(&self.socket).is_ok_and(|m| (m.dev(), m.ino()) == ours) {
            let _ = std::fs::remove_file(&self.socket);
        }
        result
    }
}

impl ServeAlerts {
    async fn serve(
        &self,
        listener: &tokio::net::UnixListener,
        console: &mut Console,
    ) -> laravel::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use tokio::io::AsyncWriteExt as _;

        let fail = |e: std::io::Error| laravel::abort_with(500, e.to_string());
        std::fs::set_permissions(&self.socket, std::fs::Permissions::from_mode(0o600))
            .map_err(fail)?;
        console.info(format!("serving {}", self.socket.display()));
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(fail)?;
        loop {
            let stream = tokio::select! {
                accepted = listener.accept() => accepted.map_err(fail)?.0,
                _ = term.recv() => return Ok(()),
                _ = tokio::signal::ctrl_c() => return Ok(()),
            };
            let (read, mut write) = stream.into_split();
            let mut reader = tokio::io::BufReader::new(read);
            loop {
                let reply = match next_line(&mut reader, &mut term).await {
                    NextLine::Stop => return Ok(()),
                    NextLine::Closed => break,
                    NextLine::Refused(reason) => {
                        let _ = write.write_all(reason.as_bytes()).await;
                        break;
                    }
                    NextLine::Line(line) => match serde_json::from_slice::<Value>(&line) {
                        Ok(Value::Object(payload)) => {
                            match laravel::queue::dispatch(SendOperationOverdueAlert { payload })
                                .await
                            {
                                Ok(_) => "ok\n".to_owned(),
                                Err(e) => format!("err {}\n", e.to_string().replace('\n', " ")),
                            }
                        }
                        _ => "err not a JSON object\n".to_owned(),
                    },
                };
                if write.write_all(reply.as_bytes()).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// The engine's consumer (EngineConsumeCommand): the streams, then receipts and engine events until stopped.
#[derive(clap::Parser)]
#[command(name = "engine:consume")]
struct EngineConsume;

#[laravel::console::command]
impl EngineConsume {
    async fn handle(self, _console: &mut Console) -> laravel::Result<()> {
        if broadcast_stage::enabled() {
            laravel::task::spawn(record_broadcast::drain());
        }
        engine::consume().await
    }
}

/// A probe: every order, receipt and engine event on the bus, one JSON line each (src/engine.rs).
#[derive(clap::Parser)]
#[command(name = "bus:tap")]
struct BusTap;

#[laravel::console::command]
impl BusTap {
    async fn handle(self, _console: &mut Console) -> laravel::Result<()> {
        engine::tap().await
    }
}

/// One reconciler pass (src/engine.rs), as engine:consume runs every SPIKE_RECONCILE_MS.
#[derive(clap::Parser)]
#[command(name = "engine:reconcile")]
struct EngineReconcile;

#[laravel::console::command]
impl EngineReconcile {
    async fn handle(self, _console: &mut Console) -> laravel::Result<()> {
        engine::reconcile_runs().await
    }
}

/// A probe: publishes stdin to a JetStream subject with a message id, as a duplicate receipt (src/engine.rs).
#[derive(clap::Parser)]
#[command(name = "bus:publish")]
struct BusPublish {
    subject: String,
    msg_id: String,
}

#[laravel::console::command]
impl BusPublish {
    async fn handle(self, _console: &mut Console) -> laravel::Result<()> {
        let mut body = Vec::new();
        std::io::stdin()
            .read_to_end(&mut body)
            .map_err(|e| laravel::abort_with(400, e.to_string()))?;
        engine::publish_raw(self.subject, self.msg_id, body).await
    }
}

fn var(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        let version =
            option_env!("ORBIT_RUST_GATEWAY_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
        println!("{} {version}", env!("CARGO_PKG_NAME"));
        return ExitCode::SUCCESS;
    }
    let redis = var("REDIS_URL", "redis://127.0.0.1:6379");
    let database: u32 = var("REDIS_DB", "2").parse().unwrap_or(2);
    let gateway_db = var("DB_DATABASE", "gateway.sqlite");
    let native_db = var("SPIKE_NATIVE_DB", "native.sqlite");
    let block_for: Option<i64> = std::env::var("SPIKE_BLOCK_FOR")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| *s > 0);
    let http_host = var("SPIKE_HTTP_HOST", "127.0.0.1");
    let http_port: u16 = var("SPIKE_HTTP_PORT", "18400").parse().unwrap_or(18400);
    let command = std::env::args().nth(1);
    let executor_proof_socket =
        std::env::var_os("SPIKE_EXECUTOR_PROOF_SOCKET").filter(|p| !p.is_empty());
    let private_executor_proof =
        command.as_deref() == Some("serve") && executor_proof_socket.is_some();
    let worker = command.as_deref() == Some("engine:worker");
    let serving = command.as_deref() == Some("serve");
    let gateway_socket = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").filter(|p| !p.is_empty());
    let managed_gateway = serving && gateway_socket.is_some();
    let activity_socket = std::env::var_os("SPIKE_ACTIVITY_SOCKET");
    let instance_socket = std::env::var_os("SPIKE_INSTANCE_SOCKET");
    let firewall_socket = std::env::var_os("SPIKE_FIREWALL_SOCKET");
    let vault_socket = std::env::var_os("SPIKE_VAULT_SOCKET");
    let conn_socket =
        std::env::var_os("ORBIT_RUST_CONN_OPERATIONS_SOCKET").filter(|path| !path.is_empty());
    let task_cancel_socket =
        std::env::var_os("ORBIT_RUST_TASK_CANCEL_SOCKET").filter(|p| !p.is_empty());
    let private_task_cancel = serving && task_cancel_socket.is_some();
    let task_cancel_store = std::path::PathBuf::from(&gateway_db);
    let private_conn = serving && conn_socket.is_some();
    let route_socket = std::env::var_os("SPIKE_ROUTE_SOCKET");
    let websocket_socket = std::env::var_os("SPIKE_WEBSOCKET_SYNC_SOCKET");
    let node_roles_socket = std::env::var_os("SPIKE_NODE_ROLES_SOCKET");
    let doctor_socket = std::env::var_os("SPIKE_DOCTOR_ROLE_SOCKET");
    let ci_socket = std::env::var_os("SPIKE_CI_RUNNERS_SOCKET");
    let extension_socket =
        std::env::var_os("SPIKE_EXTENSION_READ_SOCKET").map(std::path::PathBuf::from);
    let write_socket =
        std::env::var_os("SPIKE_EXTENSION_WRITE_SOCKET").map(std::path::PathBuf::from);
    if serving
        && [
            managed_gateway,
            private_task_cancel,
            private_executor_proof,
            vault_socket.is_some(),
            activity_socket.is_some(),
            firewall_socket.is_some(),
            instance_socket.is_some(),
            route_socket.is_some(),
            conn_socket.is_some(),
            websocket_socket.is_some(),
            node_roles_socket.is_some(),
            extension_socket.is_some(),
            doctor_socket.is_some(),
            ci_socket.is_some(),
            write_socket.is_some(),
        ]
        .into_iter()
        .filter(|enabled| *enabled)
        .count()
            > 1
    {
        eprintln!("configure one family socket per serve process");
        return ExitCode::FAILURE;
    }
    let private_instance = serving && instance_socket.is_some();
    let private_activity = serving && activity_socket.is_some();
    let private_vault = serving && vault_socket.is_some();
    let private_route = serving && route_socket.is_some();
    let private_websocket = serving && websocket_socket.is_some();
    if (private_websocket || managed_gateway)
        && ["APP_KEY", "APP_PREVIOUS_KEYS"]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
    {
        eprintln!(
            "WebSocket admission requires a process environment without Gateway encryption keys"
        );
        return ExitCode::FAILURE;
    }
    if managed_gateway
        && [
            "ORBIT_EXECUTOR_SIGNING_KEY",
            "SPIKE_NATS_SEED_FILE",
            "ORBIT_NATS_SEED",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        eprintln!("Public Gateway admission requires a keyless process environment");
        return ExitCode::FAILURE;
    }
    let private_node_roles = serving && node_roles_socket.is_some();
    let private_doctor = serving && doctor_socket.is_some();
    let private_ci = serving && ci_socket.is_some();
    let extension_boot = extension_socket.clone().filter(|_| serving);
    let private_extension = extension_boot.is_some();
    let extension_store = std::path::PathBuf::from(&gateway_db);
    let write_boot = write_socket.clone().filter(|_| serving);
    let private_write = write_boot.is_some();
    let write_store = extension_store.clone();
    let encryption_env = laravel::config::Env::from_iter(
        ["APP_KEY", "APP_CIPHER", "APP_PREVIOUS_KEYS"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    let relay_firewall_activity = serving
        && (managed_gateway || firewall_socket.is_some())
        && firewall_notices::shared_worker();
    let app = Application::configure()
        // laravel-rust reads Laravel's variable names (LOG_CHANNEL, DB_*, REDIS_*, QUEUE_CONNECTION) with its own
        // allowed values. Pass only the Gateway's encryption settings and configure other services explicitly.
        .replace_env(encryption_env)
        .with_config(move |config, _| {
            config
                .redis
                .add_connection("default", ConnectionConfig::new(redis).database(database));
            let mut gateway = if private_extension {
                use laravel::db::sqlx::sqlite::SqliteConnectOptions;
                DatabaseConnection::sqlite(
                    SqliteConnectOptions::new()
                        .filename(&gateway_db)
                        .read_only(true),
                )
            } else if private_write
                || private_conn
                || private_task_cancel
                || private_executor_proof
                || worker
                || managed_gateway
            {
                use laravel::db::sqlx::sqlite::{
                    SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous,
                };
                DatabaseConnection::sqlite(
                    SqliteConnectOptions::new()
                        .filename(&gateway_db)
                        .read_only(false)
                        .create_if_missing(false)
                        .journal_mode(SqliteJournalMode::Wal)
                        .synchronous(SqliteSynchronous::Normal)
                        .busy_timeout(std::time::Duration::from_secs(5)),
                )
            } else {
                DatabaseConnection::new(format!("sqlite://{gateway_db}"))
            };
            // A firewall serve that writes beside the shared engine worker stages its Operation and Activity
            // snapshots in the same outbox as the managed Gateway, so operation.created is not lost while Rust
            // owns the family's broadcasts.
            if (managed_gateway || worker || relay_firewall_activity) && broadcast_stage::enabled()
            {
                gateway.init_sql.extend(
                    broadcast_stage::HOOKS
                        .iter()
                        .copied()
                        .map(laravel::db::sqlx::SqlStr::from_static),
                );
            } else if relay_firewall_activity {
                gateway.init_sql.extend(firewall_notices::activity_hooks());
            }
            config.database.add_connection("gateway", gateway);
            config.database.add_connection(
                "native",
                DatabaseConnection::new(format!("sqlite://{native_db}?mode=rwc")),
            );
            config.database.default = "native".into();
            config.queue.default = "redis".into();
            // SPIKE_BLOCK_FOR (seconds) makes idle workers BLPOP like the Gateway's queue (block_for 5); unset, they
            // poll every --sleep seconds, the framework default used by the earlier benchmarks.
            let mut connection = RedisQueue::new().queue(QUEUE);
            if let Some(seconds) = block_for {
                connection = connection.block_for(seconds.seconds());
            }
            config.queue.add_connection("redis", connection);
            config.queue.failed = DatabaseFailedJobs::new()
                .connection("native")
                .table("rust_failed_jobs")
                .into();
            // The read-audit sample window (src/read_audit.rs): the framework's database cache store, on the Gateway file.
            config.cache.add_store(
                "database",
                laravel::config::cache::DatabaseStore::new()
                    .connection("gateway")
                    .table("cache"),
            );
            config.cache.default = "database".into();
            // laravel-rust's TrustHosts answers 400 to any Host other than APP_URL's outside local/testing; trust
            // exactly the loopback address this server binds.
            config.app.url = format!("http://{http_host}:{http_port}");
            config.server.host = http_host;
            config.server.port = http_port;
        })
        .with_services(move |services| {
            if worker
                && let (Some(environment), Ok(address), Some(ca)) = (
                    std::env::var_os("ORBIT_RUST_SWAMP_ENVIRONMENT"),
                    std::env::var("ORBIT_SWAMP_ADDRESS"),
                    std::env::var_os("ORBIT_SWAMP_CA_PATH"),
                )
            {
                services.singleton(move |_| {
                    let transport = orbit_gateway::swamp_vault::VaultTransport::new(
                        address.clone(),
                        ca.clone().into(),
                        environment.clone().into(),
                    );
                    async move { Ok::<_, laravel::Error>(transport) }
                });
            }
            if let Some(socket) = extension_boot {
                services.singleton(move |_| {
                    let store = extension_store.clone();
                    let socket = socket.clone();
                    async move { extension_read::Reader::open(&store, &socket).await }
                });
            }
            if let Some(socket) = write_boot {
                services.singleton(move |_| {
                    let store = write_store.clone();
                    let socket = socket.clone();
                    async move { gateway_sqlite_write::Writer::open(&store, &socket).await }
                });
            }
        })
        .booted(move |app| async move {
            if worker {
                engine::check_worker_dependencies().await?;
                families::core_ops::schedule_cron::start();
            }
            if managed_gateway {
                activity_http::gateway_db()?
                    .query("select id from operations where 0")
                    .select()
                    .await?;
            }
            if private_extension {
                app.resolve::<extension_read::Reader>().await?;
            }
            if private_write {
                app.resolve::<gateway_sqlite_write::Writer>().await?;
            }
            if private_websocket {
                families::core_ops::trace_websocket_queries();
            }
            Ok::<(), laravel::Error>(())
        })
        .with_routing(move |routing, _| {
            if worker {
                routing.routes(|route| {
                    route.post("/engine/bus", worker_rpc::bus);
                    route.post("/engine/event", engine_worker::event);
                    route.post(credential_admission::PATH, credential_admission::admit);
                    route.post(
                        "/engine/metrics/packages",
                        families::core_ops::metrics_packages::qualify,
                    );
                    route.post("/engine/receipt", engine_worker::receipt);
                    route.get("/engine/local-plans", engine_worker::local_plans);
                    route.post(
                        "/engine/role-relocate/manifest",
                        families::node_tool::role_relocate::worker::describe,
                    );
                    route.post(
                        "/engine/instance-php-index/qualify",
                        families::instance_fleet::instance_php_index::qualify,
                    );
                    route.post(
                        "/engine/instance-restore-plan",
                        families::instance::restore::plan,
                    );
                    route.post(
                        "/engine/instance-clone-plan",
                        families::instance::clone::plan,
                    );
                    route.post(
                        "/engine/instance-create-plan",
                        families::instance::create::plan,
                    );
                    route.post(
                        "/engine/instance-transfer-preparation",
                        families::instance::transfer::preparation_plan,
                    );
                });
                families::core_ops::schedule_cron::register(routing);
                families::conn_tasks::executor::register_private_routes(routing);
                families::conn_tasks::register_conn_worker(routing);
                return;
            }
            if managed_gateway {
                routing.api(|route| {
                    route.get("/v1/activities", activity_list::from_gateway);
                    route.get("/v1/activities/{activity}", activity_http::from_gateway);
                });
                families::register(routing);
                families::core_ops::register_private_routes(routing);
                families::core_ops::register_vault(routing);
                families::node_tool::register(routing);
                return;
            }
            if private_executor_proof {
                families::conn_tasks::executor::register_private_routes(routing);
                return;
            }
            if private_node_roles {
                families::node_tool::register(routing);
                return;
            }
            if private_doctor {
                routing.api(|route| {
                    route.post("/v1/private/doctor/role", doctor_role::from_gateway);
                });
                return;
            }
            if private_ci {
                routing.api(|route| {
                    route.post("/v1/private/ci/runners", ci_runners::from_gateway);
                });
                return;
            }
            if private_extension {
                routing.api(|route| {
                    route.get("/v1/extensions", extension_read::from_gateway);
                });
                return;
            }
            if private_write {
                routing.api(|route| {
                    route.post(
                        "/v1/private/extensions/documents/enable",
                        extension_write::enable_from_gateway,
                    );
                    route.post(
                        "/v1/private/extensions/documents/disable",
                        extension_write::disable_from_gateway,
                    );
                });
                return;
            }
            if private_instance {
                families::instance_fleet::register(routing);
                return;
            }
            if private_vault {
                families::core_ops::register_vault(routing);
                return;
            }
            if private_websocket {
                families::core_ops::register(routing);
                return;
            }
            if private_conn {
                families::register_conn_provider(routing);
                return;
            }
            if private_route {
                families::core_ops::register_private_routes(routing);
                return;
            }
            if private_activity {
                routing.api(|route| {
                    route.get("/v1/activities", activity_list::from_gateway);
                    route.get("/v1/activities/{activity}", activity_http::from_gateway);
                });
                return;
            }
            routing.api(|route| {
                route.get("/v1/activities", activity_list::list);
                route.get("/v1/activities/{activity}", activity_http::show);
                route.get("/v1/operations/{operation}", operation_show::show);
            });
            families::register(routing);
            // No route group: the MCP endpoint has its own peer check, as routes/ai.php gives it.
            routing.routes(|route| {
                route.post("/mcp", mcp::handle);
            });
        })
        .with_commands(|commands, _| {
            commands.add::<DispatchAlert>();
            commands.add::<ServeAlerts>();
            commands.add::<EngineConsume>();
            commands.add::<BusTap>();
            commands.add::<BusPublish>();
            commands.add::<EngineReconcile>();
        });
    if private_task_cancel {
        let home = std::path::PathBuf::from(var("ORBIT_HOME", "/var/lib/orbit"));
        return task_cancel::serve(
            app.try_create().map_err(std::io::Error::other),
            std::path::Path::new(&task_cancel_socket.unwrap()),
            &task_cancel_store,
            home.join("locks/task-execution"),
        );
    }
    if worker {
        let Some(path) = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").filter(|p| !p.is_empty())
        else {
            eprintln!("engine:worker requires ORBIT_RUST_ENGINE_SOCKET");
            return ExitCode::FAILURE;
        };
        if std::env::var_os("SPIKE_NATS_SEED_FILE").is_none() {
            eprintln!("engine:worker requires the authenticated bus user seed file");
            return ExitCode::FAILURE;
        }
        return firewall_ingress::serve(
            app.try_create().map_err(std::io::Error::other),
            std::path::Path::new(&path),
            false,
        );
    }
    if serving
        && let Some(path) = gateway_socket
            .or(executor_proof_socket)
            .or(vault_socket)
            .or(activity_socket)
            .or(firewall_socket)
            .or(instance_socket)
            .or(route_socket)
            .or(conn_socket)
            .or(websocket_socket)
            .or(node_roles_socket)
            .or(doctor_socket)
            .or(ci_socket)
            .or(extension_socket.map(std::path::PathBuf::into_os_string))
            .or(write_socket.map(std::path::PathBuf::into_os_string))
    {
        return firewall_ingress::serve(
            app.try_create().map_err(std::io::Error::other),
            std::path::Path::new(&path),
            true,
        );
    }
    app.run()
}
