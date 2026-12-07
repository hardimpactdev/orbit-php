#![cfg_attr(not(test), deny(clippy::unwrap_used))]
use bollard::{container::ListContainersOptions, system::EventsOptions, Docker};
use futures_util::{SinkExt, StreamExt};
use orbit_agent::{
    checkouts::watch_checkouts,
    docker_container_name, docker_status, facts, gateway_client, iso_now, lock_single_instance,
    logs::{
        controller::{run_controller, spawn_stream, GatewayList, LogHub},
        limits::BATCH_INTERVAL,
    },
    next_attempt, process_unit_name, retry_delay, snapshot_frames, tls_config,
    workspace::{
        configure_libgit2, lock_workspaces, watch_workspaces, SharedWorkspaces, WatchFacts,
        WorkspaceUpdate,
    },
    workspace_frame, workspaces_frames, AgentSecret, ChangeBatch, Config, Envelope, HeartbeatData,
    Liveness, LivenessCheck, Sequencer, Unit, CHANGE_MERGE_WINDOW, LOCK_PATH, SECRET_PATH,
    SNAPSHOT_INTERVAL,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, Interval},
};
use tokio_tungstenite::tungstenite::Message;
use zbus::{
    message::Type as MessageType, zvariant::OwnedObjectPath, Connection, MatchRule, MessageStream,
    Proxy,
};

const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
#[cfg(test)]
const VERSION: &str = env!("CARGO_PKG_VERSION");
use orbit_agent::realtime::{
    channel_auth, discover, send_client, send_control, send_raw_frame, socket_write, Discovery,
    Dispatch, ExecutorOrder, ExecutorRelay, ExecutorReply, Socket, EXECUTOR_ORDER_EVENT,
    EXECUTOR_SOCKET,
};

#[derive(Debug)]
enum DockerUpdate {
    Connected(Vec<Unit>),
    Changed(Unit),
    Absent,
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        // Command mode needs no runtime, observer, secret, or Gateway connection (ADR 0225).
        Some("command") => std::process::exit(orbit_agent::command::main(&arguments[1..])),
        Some("service") => {
            let code = if let Some(code) = orbit_agent::command::registry::service(
                &arguments[1..],
                orbit_agent::command::identity::Platform::current(),
            ) {
                code
            } else if arguments.get(1).is_some_and(|name| {
                orbit_agent::command::registry::hooks()
                    .iter()
                    .any(|hook| hook.command == name)
            }) {
                orbit_agent::start_hook_service(&arguments[1..])
            } else {
                orbit_agent::schedule_service(&arguments[1..])
            };
            std::process::exit(code)
        }
        // The executor mode (ADR 0271 N7): the second process of the one agent binary.
        #[cfg(target_os = "linux")]
        Some("execute") => std::process::exit(orbit_executor::main(&arguments[1..])),
        // The SQLite read helper the executor starts as `<its own binary> sqlite-read`: the same argv for `orbit-agent` and the
        // legacy `orbit-executor`, so the executor needs not know which binary it runs as.
        #[cfg(target_os = "linux")]
        Some(orbit_executor::SQLITE_READ_SUBCOMMAND) => {
            std::process::exit(orbit_executor::main(&arguments))
        }
        Some("contract") if arguments.len() == 1 => {
            let contract = orbit_agent::command::registry::contract();
            println!(
                "{}",
                serde_json::to_string_pretty(&contract).expect("the contract serializes")
            );
            return;
        }
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the observer runtime starts");
    if let Err(error) = runtime.block_on(run()) {
        eprintln!("orbit-agent: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !arguments.is_empty() {
        return Err("unsupported agent arguments".into());
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if !orbit_agent::runs_in_service_unit(&cgroup) {
        return Err(format!(
            "refusing to start outside {}; the Gateway runs the agent only through that unit",
            orbit_agent::SERVICE_UNIT
        )
        .into());
    }
    let config = Config::load()?;
    let _single_instance = lock_single_instance(LOCK_PATH)?;
    let secret = AgentSecret::load(SECRET_PATH)?;
    let client = gateway_client(config.gateway_address, &secret)?;
    let tls = tls_config()?;
    // Units, facts and the executor's systemd reads all go over the system bus; a Node without dbus cannot run the agent.
    let connection = Connection::system()
        .await
        .map_err(|error| format!("systemd bus unreachable at /run/dbus/system_bus_socket: {error}"))?;
    let manager = Proxy::new(
        &connection,
        SYSTEMD_DEST,
        SYSTEMD_PATH,
        "org.freedesktop.systemd1.Manager",
    )
    .await?;
    // Subscribe is required by systemd before it emits manager/unit change signals.
    manager.call::<_, _, ()>("Subscribe", &()).await?;
    let (systemd_tx, mut systemd_rx) = mpsc::unbounded_channel::<()>();
    let signal_connection = connection.clone();
    tokio::spawn(async move {
        if let Err(error) = watch_systemd_events(signal_connection, systemd_tx.clone()).await {
            eprintln!("orbit-agent: systemd D-Bus signal watcher failed: {error}");
            std::process::exit(1);
        }
    });
    let (docker_tx, mut docker_rx) = mpsc::unbounded_channel();
    tokio::spawn(docker_watcher(docker_tx));
    configure_libgit2()?;
    let workspaces = SharedWorkspaces::default();
    let (workspace_tx, mut workspace_rx) = mpsc::unbounded_channel();
    let (watch_facts_tx, watch_facts_rx) = watch::channel(WatchFacts::default());
    // The tasks that hold the workspace and log locks: a panic in one ends the run (`supervise`).
    let mut supervised = tokio::task::JoinSet::new();
    supervised.spawn(watch_workspaces(
        client.clone(),
        config.gateway_url.clone(),
        workspaces.clone(),
        workspace_tx,
        watch_facts_tx,
    ));
    tokio::spawn(watch_checkouts(
        client.clone(),
        config.gateway_url.clone(),
        watch_facts_rx.clone(),
    ));
    tokio::spawn(report_facts(
        client.clone(),
        config.gateway_url.clone(),
        connection.clone(),
        watch_facts_rx,
    ));
    let (log_hub, log_prompts) = LogHub::new();
    supervised.spawn(run_controller(
        log_hub.clone(),
        log_prompts,
        GatewayList {
            client: client.clone(),
            gateway: config.gateway_url.clone(),
        },
        spawn_stream,
    ));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        wait_for_os_shutdown().await;
        let _ = shutdown_tx.send(true);
    });
    let mut sequence = Sequencer::default();
    let mut docker_units = HashMap::new();
    let mut docker_available = false;
    let mut systemd = systemd_snapshot(&manager).await?;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
    let mut systemd_poll = tokio::time::interval(Duration::from_secs(30));
    // Replies that arrive after a reconnect go out on the next session; orders that arrive while it reconnects are lost.
    let (executor, mut executor_rx) = ExecutorRelay::new(EXECUTOR_SOCKET);
    let session = reconnect_loop(&mut shutdown_rx, async |shutdown_rx, joined_at| loop {
        let discovery = tokio::select! {
            _ = shutdown_rx.changed() => return Ok(()),
            result = discover(&client, &config.gateway_url) => result?,
        };
        if discovery
            .member
            .strip_prefix("agent.")
            .is_none_or(|id| discovery.channel != format!("presence-node.{id}"))
        {
            return Err("Gateway returned an invalid agent channel identity".into());
        }
        let log_channel = accepted_log_channel(&discovery);
        let (Some(url), Some(address), Some(key)) =
            (discovery.url, discovery.address, discovery.key)
        else {
            tokio::select! {_=shutdown_rx.changed()=>return Ok(()),_=tokio::time::sleep(Duration::from_secs(60))=>{}}
            continue;
        };
        return connected_session(
            &client,
            &config.gateway_url,
            &url,
            &address,
            &key,
            &discovery.channel,
            log_channel.as_deref(),
            &log_hub,
            tls.clone(),
            &manager,
            &mut sequence,
            &mut systemd,
            &mut docker_units,
            &mut docker_available,
            &mut docker_rx,
            &mut systemd_rx,
            &workspaces,
            &mut workspace_rx,
            &mut heartbeat,
            &mut systemd_poll,
            &executor,
            &mut executor_rx,
            shutdown_rx,
            joined_at,
        )
        .await;
    });
    tokio::select! {
        result = session => result,
        error = orbit_agent::supervise(&mut supervised) => Err(error),
    }
}

/// Owns every retry, so a reset, close, failed join, or ping timeout takes the same path.
async fn reconnect_loop(
    shutdown: &mut watch::Receiver<bool>,
    mut session: impl AsyncFnMut(
        &mut watch::Receiver<bool>,
        &mut Option<Instant>,
    ) -> Result<(), Box<dyn Error + Send + Sync>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut attempt = 0;
    let started = Instant::now();
    let (mut ever_joined, mut early) = (false, 0);
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let mut joined_at = None;
        match session(shutdown, &mut joined_at).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                eprintln!("orbit-agent: realtime connection ended: {error}");
                ever_joined |= joined_at.is_some();
                let wait = match orbit_agent::early_retry(ever_joined, orbit_agent::refused_before_answer(error.as_ref()), started.elapsed(), early) {
                    Some(wait) => {
                        early += 1;
                        wait
                    }
                    None => {
                        attempt = next_attempt(attempt, joined_at.map(|joined| joined.elapsed()));
                        retry_delay(attempt)
                    }
                };
                tokio::select! {
                    _ = shutdown.changed() => return Ok(()),
                    _ = tokio::time::sleep(wait) => {},
                }
            }
        }
    }
}

async fn wait_for_os_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{}}
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
/// The log channel only when it is `presence-node-logs.{id}` for the same Node as the member ID.
fn accepted_log_channel(discovery: &Discovery) -> Option<String> {
    let id = discovery.member.strip_prefix("agent.")?;

    if discovery.log_channel == format!("presence-node-logs.{id}") {
        Some(discovery.log_channel.clone())
    } else {
        eprintln!("orbit-agent: Gateway returned an invalid log channel");
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn connected_session(
    client: &reqwest::Client,
    gateway: &str,
    ws_url: &str,
    ws_address: &str,
    key: &str,
    channel: &str,
    log_channel: Option<&str>,
    log_hub: &LogHub,
    tls: Arc<rustls::ClientConfig>,
    manager: &Proxy<'_>,
    sequence: &mut Sequencer,
    systemd: &mut HashMap<String, Unit>,
    docker_units: &mut HashMap<String, Unit>,
    docker_available: &mut bool,
    docker_rx: &mut mpsc::UnboundedReceiver<DockerUpdate>,
    systemd_rx: &mut mpsc::UnboundedReceiver<()>,
    workspaces: &SharedWorkspaces,
    workspace_rx: &mut mpsc::UnboundedReceiver<WorkspaceUpdate>,
    heartbeat: &mut Interval,
    systemd_poll: &mut Interval,
    executor: &ExecutorRelay,
    executor_rx: &mut mpsc::UnboundedReceiver<ExecutorReply>,
    shutdown: &mut watch::Receiver<bool>,
    joined_at: &mut Option<Instant>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let auth_url = format!(
        "{}/api/v1/agent/broadcasting/auth",
        gateway.trim_end_matches('/')
    );
    let (mut socket, socket_id) =
        orbit_agent::realtime::join(client, gateway, ws_url, ws_address, key, channel, tls).await?;
    // The caller starts the backoff again only when this session stays joined long enough.
    *joined_at = Some(Instant::now());
    // Re-read both runtimes for every successful join.
    *systemd = match systemd_snapshot(manager).await {
        Ok(units) => units,
        Err(error) => {
            eprintln!("orbit-agent: systemd D-Bus watcher failed: {error}");
            std::process::exit(1);
        }
    };
    // The snapshot below carries every current workspace, so queued notices are stale.
    while workspace_rx.try_recv().is_ok() {}
    let units = combined_units(systemd, docker_units);
    send_snapshots(
        &mut socket,
        channel,
        sequence,
        &units,
        if *docker_available {
            "available"
        } else {
            "absent"
        },
        workspaces,
    )
    .await?;
    let mut log_subscribed = false;
    // While the log channel subscription waits for an answer, a 4009 error refuses it, not the session.
    let mut log_pending = false;
    if let Some(log_channel) = log_channel {
        match channel_auth(client, &auth_url, &socket_id, log_channel, orbit_agent::reported_version()).await {
            Ok(auth) => {
                send_control(
                    &mut socket,
                    "pusher:subscribe",
                    auth.subscription(log_channel),
                )
                .await?;
                log_pending = true;
            }
            Err(error) => eprintln!(
                "orbit-agent: log channel authorization failed; live log tails are off for this connection: {error}"
            ),
        }
    }
    let mut log_flush = tokio::time::interval(BATCH_INTERVAL);
    log_flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pending = ChangeBatch::default();
    let debounce = tokio::time::sleep(Duration::from_secs(86400));
    tokio::pin!(debounce);
    // Every snapshot restarts this timer, so a complete snapshot goes out at least once a minute.
    let snapshot_due = tokio::time::sleep(SNAPSHOT_INTERVAL);
    tokio::pin!(snapshot_due);
    let mut liveness = Liveness::new(Instant::now());
    loop {
        tokio::select! {
            _=shutdown.changed()=>{socket_write(socket.close(None)).await?;return Ok(())},
            _=heartbeat.tick()=>{
                let payload=Envelope{sequence:sequence.advance(),at:iso_now(),data:HeartbeatData{}};send_client(&mut socket,channel,"client-heartbeat",serde_json::to_value(payload)?).await?;
            },
            _=&mut snapshot_due=>{
                let all=combined_units(systemd,docker_units);send_snapshots(&mut socket,channel,sequence,&all,if *docker_available{"available"}else{"absent"},workspaces).await?;
                snapshot_due.as_mut().reset(Instant::now()+SNAPSHOT_INTERVAL);
            },
            signal=systemd_rx.recv()=>match signal {
                Some(())=>{
                    let fresh=match systemd_snapshot(manager).await{Ok(units)=>units,Err(error)=>{eprintln!("orbit-agent: systemd D-Bus watcher failed: {error}");std::process::exit(1)}};
                    if let Some(deadline)=queue_changes(&mut pending,diff_units(systemd,&fresh)){debounce.as_mut().reset(deadline);} *systemd=fresh;
                },
                None=>{eprintln!("orbit-agent: systemd D-Bus signal watcher stopped");std::process::exit(1)},
            },
            _=systemd_poll.tick()=>{
                let fresh=match systemd_snapshot(manager).await{Ok(units)=>units,Err(error)=>{eprintln!("orbit-agent: systemd D-Bus safety poll failed: {error}");std::process::exit(1)}};
                if let Some(deadline)=queue_changes(&mut pending,diff_units(systemd,&fresh)){debounce.as_mut().reset(deadline);} *systemd=fresh;
            },
            update=docker_rx.recv()=>match update {
                Some(DockerUpdate::Connected(units))=>{docker_units.clear();docker_units.extend(units.into_iter().map(|unit|(unit.name.clone(),unit)));*docker_available=true;let all=combined_units(systemd,docker_units);send_snapshots(&mut socket,channel,sequence,&all,"available",workspaces).await?;snapshot_due.as_mut().reset(Instant::now()+SNAPSHOT_INTERVAL);},
                Some(DockerUpdate::Absent) if *docker_available=>{*docker_available=false;docker_units.clear();let all=combined_units(systemd,docker_units);send_snapshots(&mut socket,channel,sequence,&all,"absent",workspaces).await?;snapshot_due.as_mut().reset(Instant::now()+SNAPSHOT_INTERVAL);},
                Some(DockerUpdate::Absent)=>{},
                Some(DockerUpdate::Changed(unit)) if docker_units.get(&unit.name)!=Some(&unit)=>{docker_units.insert(unit.name.clone(),unit.clone());if let Some(deadline)=queue_changes(&mut pending,[unit]){debounce.as_mut().reset(deadline);}},
                Some(DockerUpdate::Changed(_))=>{},
                None=>{},
            },
            Some(update)=workspace_rx.recv()=>match update {
                WorkspaceUpdate::Changed(id)=>{let state=lock_workspaces(workspaces).get(&id).cloned();if let Some(state)=state{send_raw_frame(&mut socket,workspace_frame(channel,sequence.advance(),state)?).await?;}},
                WorkspaceUpdate::List=>send_workspaces(&mut socket,channel,sequence,workspaces).await?,
            },
            now=log_flush.tick(),if log_subscribed=>{
                if let Some(log_channel)=log_channel{for event in log_hub.flush(log_channel,now)?{send_raw_frame(&mut socket,event).await?;}}
            },
            Some(reply)=executor_rx.recv()=>match reply.frame(channel){
                Some(frame)=>send_raw_frame(&mut socket,frame).await?,
                None=>eprintln!("orbit-agent: executor reply for Operation {} does not fit one Pusher frame; dropped",reply.operation),
            },
            _=&mut debounce,if !pending.is_empty()=>{if pending.due(Instant::now()){for unit in pending.take(){let event=orbit_agent::process_frame(channel,sequence.advance(),unit)?;send_raw_frame(&mut socket,event).await?;}}},
            message=receive(&mut socket, &mut liveness)=>match message{
                Ok(Message::Text(text))=>{let value:Value=serde_json::from_str(&text)?;match route(&value,channel,log_channel,log_pending){
                    Route::Pong=>send_control(&mut socket,"pusher:pong",json!({})).await?,
                    Route::Fail=>return Err(format!("Pusher rejected subscription: {}",value["data"]).into()),
                    Route::Snapshot=>{let all=combined_units(systemd,docker_units);send_snapshots(&mut socket,channel,sequence,&all,if *docker_available{"available"}else{"absent"},workspaces).await?;snapshot_due.as_mut().reset(Instant::now()+SNAPSHOT_INTERVAL);},
                    Route::LogSubscribed=>{log_subscribed=true;log_pending=false;log_hub.prompt();},
                    Route::LogRefused=>{log_subscribed=false;log_pending=false;eprintln!("orbit-agent: log channel subscription refused; live log tails are off for this connection");},
                    Route::FetchLogStreams=>log_hub.prompt(),
                    Route::ExecutorOrder(order)=>{let operation=order.operation.clone();match executor.dispatch(order){
                        Dispatch::Forwarded=>{},
                        Dispatch::TooLarge=>eprintln!("orbit-agent: executor order of Operation {operation} is larger than 4 KB; dropped"),
                        Dispatch::Busy=>eprintln!("orbit-agent: executor order of Operation {operation} dropped: 64 orders in flight"),
                    }},
                    Route::ExecutorOrderMalformed=>eprintln!("orbit-agent: executor-order event without an operation and an order; dropped"),
                    Route::Ignore=>{}
                }},
                Ok(Message::Ping(data))=>{socket_write(socket.send(Message::Pong(data))).await?},
                Err(error)=>return Err(error),_=>{}
            }
        }
    }
}

/// Keep protocol liveness independent of event publishing and heartbeat timer ticks.
async fn receive(
    socket: &mut Socket,
    liveness: &mut Liveness,
) -> Result<Message, Box<dyn Error + Send + Sync>> {
    loop {
        tokio::select! {
            message = socket.next() => {
                let message = message.ok_or("Pusher closed connection")??;
                if matches!(message, Message::Close(_)) {
                    // Tungstenite queued the close reply; flush it before ending this session.
                    socket_write(socket.flush()).await?;
                    return Err("Pusher closed connection".into());
                }
                liveness.message(Instant::now());
                return Ok(message);
            }
            _ = tokio::time::sleep_until(liveness.deadline()) => {
                match liveness.check(Instant::now()) {
                    LivenessCheck::Alive => {},
                    LivenessCheck::Ping => send_control(socket, "pusher:ping", json!({})).await?,
                    LivenessCheck::Dead => return Err("Reverb did not answer the ping".into()),
                }
            }
        }
    }
}

/// What a Pusher message from Reverb asks for. The channel of every message is checked, so a message
/// on the log channel never acts on the Node channel, and the reverse.
#[derive(Debug, PartialEq, Eq)]
enum Route {
    Pong,
    Fail,
    Snapshot,
    LogSubscribed,
    LogRefused,
    FetchLogStreams,
    ExecutorOrder(ExecutorOrder),
    ExecutorOrderMalformed,
    Ignore,
}
/// Reverb's `pusher:error` code for a subscription whose signature it refuses.
const UNAUTHORIZED: i64 = 4009;

fn route(value: &Value, channel: &str, log_channel: Option<&str>, log_pending: bool) -> Route {
    let on = value["channel"].as_str();
    let on_node = on == Some(channel);
    let on_logs = on.is_some() && on == log_channel;
    match value["event"].as_str().unwrap_or("") {
        "pusher:ping" => Route::Pong,
        // The Node channel is already joined, so an unauthorized error answers the log channel's subscription.
        "pusher:error" if log_pending && error_code(value) == Some(UNAUTHORIZED) => {
            Route::LogRefused
        }
        "pusher:error" => Route::Fail,
        "pusher_internal:subscription_error" if on_logs => Route::LogRefused,
        "pusher_internal:subscription_error" => Route::Fail,
        "pusher_internal:subscription_succeeded" if on_logs => Route::LogSubscribed,
        "pusher_internal:member_added" if on_node => Route::Snapshot,
        "log-streams.changed" if on_logs => Route::FetchLogStreams,
        EXECUTOR_ORDER_EVENT if on_node => ExecutorOrder::from_event(value)
            .map_or(Route::ExecutorOrderMalformed, Route::ExecutorOrder),
        _ => Route::Ignore,
    }
}

/// The `code` of a `pusher:error`, whose `data` is an object or a JSON string.
fn error_code(value: &Value) -> Option<i64> {
    match &value["data"] {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?["code"].as_i64(),
        data => data["code"].as_i64(),
    }
}

async fn send_snapshots(
    socket: &mut Socket,
    channel: &str,
    sequence: &mut Sequencer,
    units: &[Unit],
    docker: &'static str,
    workspaces: &SharedWorkspaces,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for event in snapshot_frames(channel, sequence, units, docker)? {
        send_raw_frame(socket, event).await?;
    }
    // Every snapshot is followed by the complete workspace list, even when it is empty.
    send_workspaces(socket, channel, sequence, workspaces).await
}
async fn send_workspaces(
    socket: &mut Socket,
    channel: &str,
    sequence: &mut Sequencer,
    workspaces: &SharedWorkspaces,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let list = lock_workspaces(workspaces)
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for event in workspaces_frames(channel, sequence, &list)? {
        send_raw_frame(socket, event).await?;
    }
    Ok(())
}
fn queue_changes(
    batch: &mut ChangeBatch,
    changes: impl IntoIterator<Item = Unit>,
) -> Option<Instant> {
    let now = Instant::now();
    let mut started = false;
    for unit in changes {
        started |= batch.push(unit, now);
    }
    started.then_some(now + CHANGE_MERGE_WINDOW)
}

fn combined_units(systemd: &HashMap<String, Unit>, docker: &HashMap<String, Unit>) -> Vec<Unit> {
    let mut all = systemd
        .values()
        .chain(docker.values())
        .cloned()
        .collect::<Vec<_>>();
    all.sort();
    all
}
fn diff_units(old: &HashMap<String, Unit>, new: &HashMap<String, Unit>) -> Vec<Unit> {
    let mut changes = new
        .iter()
        .filter(|(name, unit)| old.get(*name) != Some(*unit))
        .map(|(_, unit)| unit.clone())
        .collect::<Vec<_>>();
    for (name, unit) in old {
        if !new.contains_key(name) {
            let mut inactive = unit.clone();
            inactive.runtime_status = if unit.runtime == "systemd" {
                "inactive"
            } else {
                "exited"
            }
            .into();
            changes.push(inactive);
        }
    }
    changes
}

async fn watch_systemd_events(
    connection: Connection,
    tx: mpsc::UnboundedSender<()>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let properties_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(SYSTEMD_DEST)?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .path_namespace("/org/freedesktop/systemd1/unit")?
        .add_arg("org.freedesktop.systemd1.Unit")?
        .build();
    let unit_new_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(SYSTEMD_DEST)?
        .interface("org.freedesktop.systemd1.Manager")?
        .member("UnitNew")?
        .path(SYSTEMD_PATH)?
        .build();
    let unit_removed_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(SYSTEMD_DEST)?
        .interface("org.freedesktop.systemd1.Manager")?
        .member("UnitRemoved")?
        .path(SYSTEMD_PATH)?
        .build();
    let mut properties =
        MessageStream::for_match_rule(properties_rule, &connection, Some(64)).await?;
    let mut unit_new = MessageStream::for_match_rule(unit_new_rule, &connection, Some(16)).await?;
    let mut unit_removed =
        MessageStream::for_match_rule(unit_removed_rule, &connection, Some(16)).await?;
    loop {
        let message = tokio::select! {
            message = properties.next() => message,
            message = unit_new.next() => message,
            message = unit_removed.next() => message,
        };
        match message {
            Some(Ok(_)) => {
                if tx.send(()).is_err() {
                    return Ok(());
                }
            }
            Some(Err(error)) => return Err(error.into()),
            None => return Err("systemd D-Bus signal stream ended".into()),
        }
    }
}

async fn systemd_snapshot(
    manager: &Proxy<'_>,
) -> Result<HashMap<String, Unit>, Box<dyn Error + Send + Sync>> {
    type Row = (
        String,
        String,
        String,
        String,
        String,
        String,
        OwnedObjectPath,
        u32,
        String,
        OwnedObjectPath,
    );
    let rows: Vec<Row> = manager.call("ListUnits", &()).await?;
    Ok(rows
        .into_iter()
        .filter_map(|(unit_name, _, _, active, _, _, _, _, _, _)| {
            process_unit_name(&unit_name).map(|name| {
                let unit = Unit {
                    name: name.clone(),
                    runtime: "systemd".into(),
                    runtime_status: active,
                };
                (name, unit)
            })
        })
        .collect())
}
/// Every `orbit-process-*` container with its state.
async fn docker_process_units(docker: &Docker) -> Result<Vec<Unit>, bollard::errors::Error> {
    let options = Some(ListContainersOptions::<String> {
        all: true,
        ..Default::default()
    });
    Ok(docker
        .list_containers(options)
        .await?
        .into_iter()
        .filter_map(|container| {
            let name = docker_container_name(container.names.as_deref().unwrap_or_default())?;
            Some(Unit {
                name,
                runtime: "docker".into(),
                runtime_status: docker_status(container.state.as_deref().unwrap_or("exited"))
                    .into(),
            })
        })
        .collect())
}

/// Reads and reports the `host` and `units` facts over HTTP, independent of realtime (Node agent observer pass).
/// A report the Gateway does not accept is sent again within seconds, so a Node that boots first is not late.
async fn report_facts(
    client: reqwest::Client,
    gateway: String,
    connection: Connection,
    mut listed: watch::Receiver<WatchFacts>,
) {
    let manager = match Proxy::new(
        &connection,
        SYSTEMD_DEST,
        SYSTEMD_PATH,
        "org.freedesktop.systemd1.Manager",
    )
    .await
    {
        Ok(manager) => manager,
        Err(error) => {
            eprintln!("orbit-agent: facts cannot reach systemd: {error}");
            std::process::exit(1);
        }
    };
    enum Due {
        Units,
        Host,
        Retry,
    }
    let mut reporter = facts::Reporter::new(client, &gateway);
    let mut metrics = orbit_agent::metrics::Sampler::new();
    let disks = orbit_agent::metrics::watch_disks();
    let mut retry = facts::RetryTimer::default();
    let mut units_tick = tokio::time::interval(facts::UNITS_INTERVAL);
    let mut host_tick = tokio::time::interval(facts::HOST_INTERVAL);
    units_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    host_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let due = tokio::select! {
            _ = units_tick.tick() => Due::Units,
            // A new watch list changes which units are read, so the units fact follows it at once.
            Ok(()) = listed.changed() => Due::Units,
            _ = host_tick.tick() => Due::Host,
            () = retry.due() => Due::Retry,
        };
        match due {
            Due::Retry => reporter.retry().await,
            Due::Units => {
                let (names, markers) = {
                    let listed = listed.borrow();
                    (listed.services.clone(), listed.awake_markers.clone())
                };
                // A marker that cannot be stat'ed reads as absent; Doctor then reports the Process as stopped.
                let awake: Vec<String> = markers
                    .into_iter()
                    .filter(|path| std::path::Path::new(path).exists())
                    .collect();
                match observed_units(&manager, &names).await {
                    Ok((units, docker)) => {
                        reporter
                            .report("units", None, &facts::units_data(&units, docker, &awake))
                            .await
                    }
                    Err(error) => {
                        eprintln!("orbit-agent: systemd D-Bus read for facts failed: {error}");
                        std::process::exit(1);
                    }
                }
            }
            Due::Host => {
                let snapshot = metrics.observe(&disks.borrow());
                if let Some(snapshot) = snapshot {
                    reporter.report("metrics", None, &snapshot).await;
                }
                // Package facts ride the host tick; each is sent only when it changed or at the resync.
                let tools = listed.borrow().tools.clone();
                let read = tokio::task::spawn_blocking(move || {
                    tools
                        .iter()
                        .filter_map(|(manager, paths)| {
                            Some((
                                manager.clone(),
                                orbit_agent::packages::observe(manager, paths)?,
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                for (manager, data) in read {
                    reporter.report("packages", Some(&manager), &data).await;
                }
                // Instance .env key names ride the host tick too; each is sent only when it changed or at the resync.
                let environments = listed.borrow().environments.clone();
                let read = tokio::task::spawn_blocking(move || {
                    environments
                        .into_iter()
                        .map(|path| {
                            let data =
                                orbit_agent::environment::observe(std::path::Path::new(&path));
                            (path, data)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                for (path, data) in read {
                    reporter.report("env_keys", Some(&path), &data).await;
                }
                // UFW rides the host tick too: the agent reads its files and starts no program.
                let ufw = tokio::task::spawn_blocking(|| {
                    let read = |path: &str| std::fs::read_to_string(path).ok();
                    let rules: Vec<(Option<String>, &str)> = facts::UFW_RULES
                        .iter()
                        .map(|(path, family)| (read(path), *family))
                        .collect();
                    facts::ufw_data(read(facts::UFW_CONF).as_deref(), &rules)
                })
                .await
                .unwrap_or_else(|_| facts::ufw_data(None, &[]));
                reporter.report("ufw", None, &ufw).await;
                // Orbit's nftables table rides the host tick too, from the status file the executor keeps.
                let firewall = tokio::task::spawn_blocking(|| {
                    let read = |path: &str| std::fs::read_to_string(path).ok();
                    facts::firewall_data(read(facts::FIREWALL_STATUS).as_deref(), read(facts::FIREWALL_BACKEND).as_deref())
                })
                .await
                .unwrap_or_else(|_| facts::firewall_data(None, None));
                reporter.report("firewall", None, &firewall).await;
                // The local accounts ride the host tick too; the agent reads two files and starts no program.
                // A file that cannot be read reports nothing, so a good fact is never replaced by an empty one.
                let accounts = tokio::task::spawn_blocking(|| {
                    let read = |path: &str| {
                        std::fs::read(path)
                            .ok()
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    };
                    let accounts =
                        facts::accounts_data(&read(facts::PASSWD)?, &read(facts::GROUP)?);
                    (!accounts["accounts"].as_array()?.is_empty()).then_some(accounts)
                })
                .await
                .ok()
                .flatten();
                if let Some(accounts) = accounts {
                    reporter.report("accounts", None, &accounts).await;
                }
                let filesystems: Vec<_> = disks
                    .borrow()
                    .iter()
                    .filter_map(|disk| disk.filesystem())
                    .collect();
                reporter
                    .report(
                        "host",
                        None,
                        &facts::host_data(
                            std::env::consts::OS,
                            std::env::consts::ARCH,
                            &filesystems,
                            facts::instance_bridge_health(std::path::Path::new(
                                facts::INSTANCE_BRIDGE_HEALTH,
                            )),
                        ),
                    )
                    .await;
            }
        }
        retry.update(reporter.has_failed());
    }
}

/// The `orbit-process-*` units, the listed role services and Process units, and the Process containers, by
/// (runtime, name). A Process unit is named without `.service`, as the realtime snapshot names it.
async fn observed_units(
    manager: &Proxy<'_>,
    services: &[String],
) -> Result<(BTreeMap<(String, String), facts::UnitState>, bool), Box<dyn Error + Send + Sync>> {
    type Row = (
        String,
        String,
        String,
        String,
        String,
        String,
        OwnedObjectPath,
        u32,
        String,
        OwnedObjectPath,
    );
    let mut units = BTreeMap::new();
    let mut put = |name: String, load: String, active: String, sub: String| {
        let name = process_unit_name(&name).unwrap_or(name);
        units.insert(
            ("systemd".to_owned(), name),
            facts::UnitState::systemd(load, active, sub),
        );
    };
    let loaded: Vec<Row> = manager.call("ListUnits", &()).await?;
    for (name, _, load, active, sub, _, _, _, _, _) in loaded {
        if process_unit_name(&name).is_some() {
            put(name, load, active, sub);
        }
    }
    // Named units are read even when systemd has unloaded them; one that is not installed reads as not-found.
    if !services.is_empty() {
        let rows: Vec<Row> = manager.call("ListUnitsByNames", &(services,)).await?;
        for (name, _, load, active, sub, _, _, _, _, _) in rows {
            put(name, load, active, sub);
        }
    }
    let docker = if std::path::Path::new("/run/docker.sock").exists() {
        match Docker::connect_with_unix_defaults() {
            Ok(docker) => docker_process_units(&docker).await.ok(),
            Err(_) => None,
        }
    } else {
        None
    };
    let available = docker.is_some();
    for unit in docker.unwrap_or_default() {
        units.insert(
            (unit.runtime, unit.name),
            facts::UnitState::container(unit.runtime_status),
        );
    }
    Ok((units, available))
}

async fn docker_watcher(tx: mpsc::UnboundedSender<DockerUpdate>) {
    let mut available = false;
    loop {
        if !std::path::Path::new("/run/docker.sock").exists() {
            if available {
                let _ = tx.send(DockerUpdate::Absent);
                available = false;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        let Ok(docker) = Docker::connect_with_unix_defaults() else {
            if available {
                let _ = tx.send(DockerUpdate::Absent);
                available = false;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        let Ok(snapshot) = docker_process_units(&docker).await else {
            if available {
                let _ = tx.send(DockerUpdate::Absent);
                available = false;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        let _ = tx.send(DockerUpdate::Connected(snapshot));
        available = true;
        let filters = HashMap::from([("type".to_string(), vec!["container".to_string()])]);
        let mut stream = docker.events(Some(EventsOptions::<String> {
            filters,
            ..Default::default()
        }));
        while let Some(message) = stream.next().await {
            let Ok(event) = message else {
                break;
            };
            if event.typ != Some(bollard::models::EventMessageTypeEnum::CONTAINER) {
                continue;
            }
            let Some(actor) = event.actor else {
                continue;
            };
            let Some(attrs) = actor.attributes else {
                continue;
            };
            let Some(name) = attrs.get("name").and_then(|name| process_unit_name(name)) else {
                continue;
            };
            let id = actor.id.unwrap_or_else(|| name.clone());
            let status = match docker.inspect_container(&id, None).await {
                Ok(container) => container
                    .state
                    .and_then(|state| state.status)
                    .map(|state| docker_status(state.as_ref()).to_owned())
                    .unwrap_or_else(|| "exited".into()),
                Err(_) => "exited".into(),
            };
            let _ = tx.send(DockerUpdate::Changed(Unit {
                name,
                runtime: "docker".into(),
                runtime_status: status,
            }));
        }
        if available {
            let _ = tx.send(DockerUpdate::Absent);
            available = false;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use axum::{
        extract::{
            ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
            State,
        },
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use orbit_agent::frame;
    use orbit_agent::realtime::{connect_by_address, protocol_handshake};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::WebSocketStream;
    const TEST_SECRET: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    #[derive(Clone)]
    struct FakeState {
        discoveries: Arc<AtomicUsize>,
        auths: Arc<AtomicUsize>,
        subscriptions: Arc<AtomicUsize>,
        forms: Arc<std::sync::Mutex<Vec<HashMap<String, String>>>>,
    }
    async fn auth(
        State(state): State<FakeState>,
        headers: axum::http::HeaderMap,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> Result<Json<Value>, axum::http::StatusCode> {
        // The Gateway signs the membership only for the agent's secret (ADR 0155).
        if headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            != Some(format!("Bearer {TEST_SECRET}").as_str())
        {
            return Err(axum::http::StatusCode::UNAUTHORIZED);
        }
        state.auths.fetch_add(1, Ordering::SeqCst);
        state.forms.lock().unwrap().push(form);
        Ok(Json(
            json!({"auth":"signed","channel_data":"{\"user_id\":\"agent.12\"}"}),
        ))
    }
    async fn ws_route(
        State(state): State<FakeState>,
        upgrade: WebSocketUpgrade,
    ) -> impl IntoResponse {
        upgrade.on_upgrade(move |socket| fake_pusher(socket, state))
    }
    async fn fake_pusher(mut socket: WebSocket, state: FakeState) {
        let established = json!({"event":"pusher:connection_established","data":json!({"socket_id":"1.2"}).to_string()}).to_string();
        let _ = socket.send(WsMessage::Text(established.into())).await;
        if let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
            let sub: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(sub["event"], "pusher:subscribe");
            let data: Value = match &sub["data"] {
                Value::String(value) => serde_json::from_str(value).unwrap(),
                value => value.clone(),
            };
            assert_eq!(data["channel"], "presence-node.12");
            assert_eq!(data["channel_data"], "{\"user_id\":\"agent.12\"}");
            state.subscriptions.fetch_add(1, Ordering::SeqCst);
        }
        let subscribed = json!({"event":"pusher_internal:subscription_succeeded","channel":"presence-node.12","data":{}}).to_string();
        let _ = socket.send(WsMessage::Text(subscribed.into())).await;
        if let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(frame["event"], "client-snapshot");
            assert_eq!(frame["channel"], "presence-node.12");
            assert!(frame["data"].is_object());
            let _ = socket.send(WsMessage::Text(text)).await;
        }
        let _ = socket
            .send(WsMessage::Text(
                json!({"event":"pusher:ping","data":{}}).to_string().into(),
            ))
            .await;
        if let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["event"] == "pusher:pong" {
                let _ = socket.send(WsMessage::Close(None)).await;
            }
        }
    }
    async fn fake_server() -> (String, FakeState) {
        let state = FakeState {
            discoveries: Arc::default(),
            auths: Arc::new(AtomicUsize::new(0)),
            subscriptions: Arc::new(AtomicUsize::new(0)),
            forms: Arc::default(),
        };
        let app = Router::new()
            .route("/api/v1/agent/realtime", get(async |State(state): State<FakeState>| {
                state.discoveries.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data": {"url": "wss://reverb.orbit", "address": "127.0.0.1", "key": "test", "channel": "presence-node.12", "log_channel": "presence-node-logs.12", "member": "agent.12"}}))
            }))
            .route("/socket", get(ws_route))
            .route("/auth", post(auth))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }
    #[derive(Clone, Copy)]
    enum Failure {
        Reset,
        Close,
        Silent,
    }

    // Keep the paused runtime runnable during real loopback HTTP/TCP IO. Time moves only when
    // the test advances it, never because an HTTP request temporarily leaves the runtime idle.
    async fn assert_recovers(failure: Failure) {
        let runnable = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        let (base, state) = fake_server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (commands, mut command_rx) = mpsc::unbounded_channel();
        let (ping_tx, mut pings) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            for id in 1..=2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let (command_tx, command) = tokio::sync::oneshot::channel::<Failure>();
                let ping_tx = ping_tx.clone();
                commands.send(command_tx).unwrap();
                tokio::spawn(async move {
                    let established = json!({"event":"pusher:connection_established","data":json!({"socket_id":format!("{id}.2")}).to_string()});
                    socket
                        .send(Message::Text(established.to_string().into()))
                        .await
                        .unwrap();
                    let sub = socket.next().await.unwrap().unwrap().into_text().unwrap();
                    let sub: Value = serde_json::from_str(&sub).unwrap();
                    assert_eq!(sub["event"], "pusher:subscribe");
                    assert_eq!(sub["data"]["channel"], "presence-node.12");
                    assert_eq!(sub["data"]["auth"], "signed");
                    let ack = json!({"event":"pusher_internal:subscription_succeeded","channel":"presence-node.12","data":{}});
                    socket
                        .send(Message::Text(ack.to_string().into()))
                        .await
                        .unwrap();
                    match command.await {
                        Ok(Failure::Reset) => {} // Drop TCP without a WebSocket close handshake.
                        Ok(Failure::Close) => {
                            let _ = socket.close(None).await;
                        }
                        Ok(Failure::Silent) => {
                            while let Some(Ok(Message::Text(text))) = socket.next().await {
                                let value: Value = serde_json::from_str(&text).unwrap();
                                if value["event"] == "pusher:ping" {
                                    ping_tx.send(()).unwrap();
                                }
                                // Deliberately never answer the ping.
                            }
                        }
                        Err(_) => {}
                    }
                });
            }
        });
        let http = reqwest::Client::builder()
            .default_headers(AgentSecret::parse(TEST_SECRET).unwrap().headers())
            .build()
            .unwrap();
        let (shutdown_tx, mut shutdown) = watch::channel(false);
        let (joined_tx, mut joins) = mpsc::unbounded_channel();
        let (failed_tx, mut failures) = mpsc::unbounded_channel();
        let client = async move {
            reconnect_loop(&mut shutdown, async |shutdown, joined_at| {
                // The same discovery, auth, join, read, and retry functions as the running agent.
                let discovery = discover(&http, &base).await?;
                let (socket, _) = connect_async(format!("ws://{address}")).await?;
                let (mut socket, socket_id) = protocol_handshake(
                    socket,
                    &http,
                    &format!("{base}/auth"),
                    &discovery.channel,
                    VERSION,
                )
                .await?;
                *joined_at = Some(Instant::now());
                joined_tx.send(socket_id).unwrap();
                let mut liveness = Liveness::new(Instant::now());
                let error = tokio::select! {
                    _ = shutdown.changed() => return Ok(()),
                    result = receive(&mut socket, &mut liveness) => result.unwrap_err(),
                };
                failed_tx.send(error.to_string()).unwrap();
                Err(error)
            })
            .await
            .unwrap();
        };
        let verify = async {
            let command = command_rx.recv().await.unwrap();
            assert_eq!(joins.recv().await.unwrap(), "1.2");
            command.send(failure).ok().unwrap();
            if matches!(failure, Failure::Silent) {
                tokio::time::advance(orbit_agent::PING_AFTER).await;
                pings.recv().await.unwrap();
                tokio::time::advance(orbit_agent::PONG_TIMEOUT).await;
            }
            let error = failures.recv().await.unwrap();
            match failure {
                Failure::Reset => assert!(error.contains("without closing handshake"), "{error}"),
                Failure::Close => assert_eq!(error, "Pusher closed connection"),
                Failure::Silent => assert_eq!(error, "Reverb did not answer the ping"),
            }
            tokio::time::advance(Duration::from_millis(999)).await;
            assert_eq!(
                state.discoveries.load(Ordering::SeqCst),
                1,
                "must back off before retry"
            );
            tokio::time::advance(Duration::from_millis(1001)).await;
            let second_command = command_rx.recv().await.unwrap();
            assert_eq!(joins.recv().await.unwrap(), "2.2");
            assert_eq!(state.discoveries.load(Ordering::SeqCst), 2);
            let forms = state.forms.lock().unwrap().clone();
            assert_eq!(forms.len(), 2);
            assert_eq!(forms[0]["socket_id"], "1.2");
            assert_eq!(forms[1]["socket_id"], "2.2");
            assert!(forms
                .iter()
                .all(|form| form["channel_name"] == "presence-node.12"));
            shutdown_tx.send(true).unwrap();
            drop(second_command);
        };
        tokio::join!(client, verify);
        server.await.unwrap();
        runnable.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_asks_again_every_half_second_until_the_first_join_and_then_backs_off() {
        let (_keep, mut shutdown) = watch::channel(false);
        let refused = || -> Box<dyn Error + Send + Sync> { Box::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)) };
        let mut at: Vec<Instant> = Vec::new();
        reconnect_loop(&mut shutdown, async |_shutdown, joined_at| {
            at.push(Instant::now());
            match at.len() {
                // Nothing answers yet: the early retries.
                1..=3 => Err(refused()),
                // Joined, then lost: from now on the backoff, though nothing answers again.
                4 => {
                    *joined_at = Some(Instant::now());
                    Err(refused())
                }
                5 => Err(refused()),
                _ => Ok(()),
            }
        })
        .await
        .unwrap();
        let gaps: Vec<u128> = at.windows(2).map(|pair| pair[1].duration_since(pair[0]).as_millis()).collect();
        assert!(gaps[..3].iter().all(|gap| (400..=600).contains(gap)), "{gaps:?}");
        // The early retries did not count as attempts: the first backoff waits 1 to 2 s, the next 2 to 4 s.
        assert!((1000..=2000).contains(&gaps[3]), "{gaps:?}");
        assert!((2000..=4000).contains(&gaps[4]), "{gaps:?}");
    }
    #[tokio::test(start_paused = true)]
    async fn reset_reconnects_reauthenticates_and_resubscribes() {
        assert_recovers(Failure::Reset).await;
    }

    #[tokio::test(start_paused = true)]
    async fn server_close_reconnects_reauthenticates_and_resubscribes() {
        assert_recovers(Failure::Close).await;
    }

    #[tokio::test(start_paused = true)]
    async fn missing_pong_reconnects_reauthenticates_and_resubscribes() {
        assert_recovers(Failure::Silent).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_websocket_write_times_out() {
        let (client, _unread_server) = tokio::io::duplex(1);
        let mut socket = WebSocketStream::from_raw_socket(
            client,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let write = socket_write(socket.send(Message::Text("heartbeat".into())));
        tokio::pin!(write);
        assert!(futures_util::poll!(&mut write).is_pending());
        tokio::time::advance(orbit_agent::PONG_TIMEOUT).await;
        let std::task::Poll::Ready(result) = futures_util::poll!(&mut write) else {
            panic!("a blocked write must finish at its deadline");
        };
        assert_eq!(
            result.unwrap_err().to_string(),
            "Reverb WebSocket write timed out"
        );
    }

    #[test]
    fn an_executor_order_routes_only_on_the_node_channel() {
        let data = json!({"operation": "42", "order": "e30=.c2ln"}).to_string();
        let on = |channel: &str| {
            route(
                &json!({"event": "executor-order", "channel": channel, "data": data}),
                "presence-node.12",
                Some("presence-node-logs.12"),
                false,
            )
        };
        assert_eq!(
            on("presence-node.12"),
            Route::ExecutorOrder(ExecutorOrder {
                operation: "42".into(),
                wire: "e30=.c2ln".into()
            })
        );
        assert_eq!(on("presence-node-logs.12"), Route::Ignore);
        assert_eq!(on("presence-node.13"), Route::Ignore);
        let malformed =
            json!({"event": "executor-order", "channel": "presence-node.12", "data": "{}"});
        assert_eq!(
            route(&malformed, "presence-node.12", None, false),
            Route::ExecutorOrderMalformed
        );
    }

    #[test]
    fn messages_act_only_on_their_own_channel() {
        let node = "presence-node.12";
        let logs = "presence-node-logs.12";
        let message = |event: &str, channel: Option<&str>, log_channel: Option<&str>| {
            let mut value = json!({"event": event, "data": {}});
            if let Some(channel) = channel {
                value["channel"] = json!(channel);
            }
            route(&value, node, log_channel, false)
        };
        let with_logs = |event: &str, channel: Option<&str>| message(event, channel, Some(logs));
        assert_eq!(with_logs("pusher:ping", None), Route::Pong);
        assert_eq!(with_logs("pusher:error", None), Route::Fail);
        assert_eq!(
            with_logs("pusher_internal:member_added", Some(node)),
            Route::Snapshot
        );
        assert_eq!(
            with_logs("pusher_internal:member_added", Some(logs)),
            Route::Ignore
        );
        assert_eq!(
            with_logs("pusher_internal:member_added", None),
            Route::Ignore
        );
        assert_eq!(
            with_logs("pusher_internal:subscription_succeeded", Some(logs)),
            Route::LogSubscribed
        );
        assert_eq!(
            with_logs("pusher_internal:subscription_succeeded", Some(node)),
            Route::Ignore
        );
        assert_eq!(
            with_logs("pusher_internal:subscription_error", Some(logs)),
            Route::LogRefused
        );
        assert_eq!(
            with_logs("pusher_internal:subscription_error", Some(node)),
            Route::Fail
        );
        assert_eq!(
            with_logs("log-streams.changed", Some(logs)),
            Route::FetchLogStreams
        );
        assert_eq!(with_logs("log-streams.changed", Some(node)), Route::Ignore);
        assert_eq!(with_logs("log-streams.changed", None), Route::Ignore);
        assert_eq!(
            with_logs("client-log-streams.changed", Some(logs)),
            Route::Ignore
        );
        assert_eq!(with_logs("client-log", Some(logs)), Route::Ignore);
        assert_eq!(
            message("log-streams.changed", Some(logs), None),
            Route::Ignore,
            "without a log channel nothing prompts a fetch"
        );
        assert_eq!(
            message("pusher_internal:subscription_succeeded", None, None),
            Route::Ignore
        );
    }

    #[test]
    fn an_unauthorized_error_refuses_only_a_pending_log_subscription() {
        let unauthorized = json!({"event": "pusher:error", "data": {"code": 4009, "message": "Connection is unauthorized"}});
        let as_text = json!({"event": "pusher:error", "data": "{\"code\":4009,\"message\":\"Connection is unauthorized\"}"});
        let other = json!({"event": "pusher:error", "data": {"code": 4201, "message": "Pong reply not received"}});
        let logs = Some("presence-node-logs.12");
        assert_eq!(
            route(&unauthorized, "presence-node.12", logs, true),
            Route::LogRefused
        );
        assert_eq!(
            route(&as_text, "presence-node.12", logs, true),
            Route::LogRefused
        );
        assert_eq!(
            route(&unauthorized, "presence-node.12", logs, false),
            Route::Fail
        );
        assert_eq!(route(&other, "presence-node.12", logs, true), Route::Fail);
    }

    #[test]
    fn log_channel_is_accepted_only_for_the_same_node() {
        let discovery = |log_channel: Value| -> Discovery {
            serde_json::from_value(json!({
                "url": null, "address": null, "key": null,
                "channel": "presence-node.12", "member": "agent.12", "log_channel": log_channel
            }))
            .unwrap()
        };
        assert_eq!(
            accepted_log_channel(&discovery(json!("presence-node-logs.12"))).as_deref(),
            Some("presence-node-logs.12")
        );
        assert_eq!(
            accepted_log_channel(&discovery(json!("presence-node-logs.13"))),
            None
        );
        assert_eq!(
            accepted_log_channel(&discovery(json!("presence-node.12"))),
            None
        );
        assert!(serde_json::from_value::<Discovery>(json!({
            "url": null, "address": null, "key": null,
            "channel": "presence-node.12", "member": "agent.12", "log_channel": null
        }))
        .is_err());
        assert!(serde_json::from_value::<Discovery>(json!({
            "url": null, "address": null, "key": null,
            "channel": "presence-node.12", "member": "agent.12"
        }))
        .is_err());
    }

    #[tokio::test]
    async fn log_channel_auth_names_the_socket_channel_and_version() {
        let (base, state) = fake_server().await;
        let http = reqwest::Client::builder()
            .default_headers(AgentSecret::parse(TEST_SECRET).unwrap().headers())
            .build()
            .unwrap();
        let auth = channel_auth(
            &http,
            &format!("{base}/auth"),
            "1.2",
            "presence-node-logs.12",
            VERSION,
        )
        .await
        .unwrap();
        assert_eq!(auth.auth, "signed");
        let forms = state.forms.lock().unwrap();
        assert_eq!(forms[0]["socket_id"], "1.2");
        assert_eq!(forms[0]["channel_name"], "presence-node-logs.12");
        assert_eq!(forms[0]["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn opens_tcp_connections_to_literal_addresses_without_dns() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });

        let stream = connect_by_address(address.ip(), address.port())
            .await
            .unwrap();

        assert!(stream.peer_addr().unwrap().ip().is_loopback());
        drop(stream);
        drop(accept.await.unwrap());
    }

    #[tokio::test]
    async fn fake_pusher_auth_subscribe_events_and_pong() {
        let (base, state) = fake_server().await;
        let unauthenticated = reqwest::Client::new();
        let (socket, _) = connect_async(format!("{}/socket", base.replacen("http://", "ws://", 1)))
            .await
            .unwrap();
        assert!(protocol_handshake(
            socket,
            &unauthenticated,
            &format!("{base}/auth"),
            "presence-node.12",
            VERSION,
        )
        .await
        .is_err());
        let http = reqwest::Client::builder()
            .default_headers(AgentSecret::parse(TEST_SECRET).unwrap().headers())
            .build()
            .unwrap();
        for _ in 0..2 {
            let (socket, _) =
                connect_async(format!("{}/socket", base.replacen("http://", "ws://", 1)))
                    .await
                    .unwrap();
            let (mut socket, socket_id) = protocol_handshake(
                socket,
                &http,
                &format!("{base}/auth"),
                "presence-node.12",
                VERSION,
            )
            .await
            .unwrap();
            assert_eq!(socket_id, "1.2");
            let frame = frame(
                "presence-node.12",
                "client-snapshot",
                json!({"sequence":1,"at":"now","docker":"absent","part":1,"parts":1,"units":[]}),
            );
            send_raw_frame(&mut socket, frame).await.unwrap();
            let event = socket.next().await.unwrap().unwrap();
            let Message::Text(text) = event else {
                panic!("expected frame")
            };
            let parsed: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed["channel"], "presence-node.12");
            assert!(parsed["data"].is_object());
            let ping = socket.next().await.unwrap().unwrap();
            assert!(matches!(ping, Message::Text(_)));
            let p: Value = serde_json::from_str(ping.into_text().unwrap().as_str()).unwrap();
            assert_eq!(p["event"], "pusher:ping");
            send_control(&mut socket, "pusher:pong", json!({}))
                .await
                .unwrap();
        }
        assert_eq!(state.auths.load(Ordering::SeqCst), 2);
        assert_eq!(state.subscriptions.load(Ordering::SeqCst), 2);
    }
}
