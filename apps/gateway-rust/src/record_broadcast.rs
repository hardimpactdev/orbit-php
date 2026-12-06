//! Delivers snapshots claimed from committed transactions. Transport failures are best effort.
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use laravel::config::broadcasting::Reverb;
use laravel_events::broadcast::reverb::{Event, signed_query};
use serde::{Deserialize, Serialize};

static FAILURES: AtomicU64 = AtomicU64::new(0);

fn failed(reason: &str, count: u64) {
    let total = FAILURES.fetch_add(count, Ordering::Relaxed) + count;
    eprintln!("{reason} broadcast_failures={count} broadcast_failures_total={total}");
}

#[derive(Deserialize, Serialize)]
struct Operation {
    id: i64,
    kind: String,
    target_type: String,
    target_id: i64,
    status: String,
    sequence: i64,
    current_step: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Activity {
    id: i64,
    request_id: String,
    command: String,
    status: String,
    caller_node_id: Option<i64>,
    target_node_id: Option<i64>,
    error_code: Option<String>,
    duration_ms: Option<i64>,
    occurred_at: String,
}

#[derive(Deserialize, Serialize)]
struct FirewallCreated {
    id: i64,
    node_id: i64,
    node: String,
    label: Option<String>,
    action: String,
    source: String,
    protocol: String,
    port: String,
    status: String,
    backend_status: Option<String>,
    failed_step: Option<String>,
    error_code: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct FirewallDeleted {
    id: i64,
    port: String,
    protocol: String,
    source: String,
}

#[derive(Deserialize, Serialize)]
struct DatabaseConnection {
    id: i64,
    slug: String,
    driver: String,
    node_id: Option<i64>,
    host: Option<String>,
    port: Option<i64>,
    database: Option<String>,
    path: Option<String>,
    username: Option<String>,
    has_password: bool,
    server: Option<String>,
    owner_instance_id: Option<i64>,
    test_database: Option<String>,
    lan_host: Option<String>,
    locale: Option<String>,
    test_processes: Option<i64>,
    #[serde(skip_serializing)]
    server_port: Option<u16>,
    #[serde(skip_serializing)]
    published_ports: Option<serde_json::Value>,
}

impl DatabaseConnection {
    fn has_lan_publication(&self) -> bool {
        let (Some(address), Some(port)) = (&self.lan_host, self.server_port) else {
            return false;
        };
        if address.parse::<std::net::Ipv4Addr>().is_err() {
            return false;
        }
        let Some(ports) = self.published_ports.as_ref() else {
            return false;
        };
        let matches = |value: &serde_json::Value| {
            let Some(spec) = value.as_str() else {
                return false;
            };
            let mapping = spec.split('/').next().unwrap_or_default();
            let mut fields = mapping.rsplitn(3, ':');
            let container = fields.next().and_then(port_number);
            let published = fields.next().and_then(port_number);
            container.is_some()
                && published == Some(port)
                && fields.next() == Some(address.as_str())
        };
        match ports {
            serde_json::Value::Array(values) => values.iter().any(matches),
            serde_json::Value::Object(values) => values.values().any(matches),
            _ => false,
        }
    }
}

fn port_number(port: &str) -> Option<u16> {
    let port = port.trim().strip_prefix('+').unwrap_or(port.trim());
    if port.starts_with('0') {
        return None;
    }
    port.parse::<u16>().ok().filter(|value| *value != 0)
}

#[derive(Deserialize, Serialize)]
struct DatabaseDeleted {
    id: i64,
    slug: String,
}

/// `TaskBroadcasts`: a new group carries only its id and status.
#[derive(Deserialize, Serialize)]
struct TaskGroupCreated {
    id: i64,
    status: String,
}

#[derive(Deserialize, Serialize)]
struct TaskGroupUpdated {
    id: i64,
    status: String,
    lines_added: Option<i64>,
    lines_deleted: Option<i64>,
    line_diff: Option<i64>,
}

#[derive(Deserialize, Serialize)]
struct RouteTarget {
    id: i64,
    instance_id: i64,
    position: i64,
}

#[derive(Deserialize, Serialize)]
struct Route {
    id: i64,
    kind: String,
    project_id: Option<i64>,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    generation_basis_node_id: Option<i64>,
    domain: String,
    provenance: String,
    publication: String,
    status: String,
    failed_step: Option<String>,
    error_code: Option<String>,
    replaces_route_id: Option<i64>,
    replaced_by_route_id: Option<i64>,
    replacement_step: Option<String>,
    target_set_step: Option<String>,
    target: Option<RouteTarget>,
    targets: Vec<RouteTarget>,
    process_id: Option<i64>,
    upstream: Option<String>,
    analytics_instance_id: Option<i64>,
    web_root: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct RouteDeleted {
    id: i64,
    domain: String,
}

#[derive(Deserialize, Serialize)]
struct Schedule {
    id: String,
    target_type: String,
    target_id: i64,
    name: String,
    calendar: String,
    command: String,
    timeout_seconds: i64,
    desired_timer_state: String,
    status: String,
    failed_step: Option<String>,
    error_code: Option<String>,
    last_run_at: Option<String>,
    last_run_status: Option<String>,
}

#[derive(Serialize)]
struct Record<'a, I, T> {
    r#type: &'a str,
    id: I,
    at: &'a str,
    data: T,
}

#[derive(laravel::db::FromRow)]
struct Row {
    id: i64,
    event: String,
    channel: String,
    snapshot: String,
    at: String,
}

impl Row {
    fn payload(&self) -> Result<Option<String>, serde_json::Error> {
        fn encode<I: Serialize, T: Serialize>(
            row: &Row,
            id: I,
            data: T,
        ) -> Result<String, serde_json::Error> {
            crate::php_json::encode_ordered(&Record {
                r#type: &row.event,
                id,
                at: &row.at,
                data,
            })
        }

        macro_rules! payload {
            ($kind:ty) => {{
                let data: $kind = serde_json::from_str(&self.snapshot)?;
                encode(self, data.id, data).map(Some)
            }};
        }

        match self.event.as_str() {
            "operation.created" | "operation.updated" => payload!(Operation),
            "activity.created" | "activity.updated" => payload!(Activity),
            "instance.updated" | "instance.deleted" => {
                #[derive(Deserialize)]
                struct Identity {
                    id: i64,
                }

                // PHP captures the snapshot in the same transaction as the Instance change.
                // Keep its nested field order and escaping while adding the commit-time envelope.
                let data: &serde_json::value::RawValue = serde_json::from_str(&self.snapshot)?;
                let identity: Identity = serde_json::from_str(data.get())?;
                serde_json::to_string(&Record {
                    r#type: &self.event,
                    id: identity.id,
                    at: &self.at,
                    data,
                })
                .map(Some)
            }
            "firewall.created" => payload!(FirewallCreated),
            "firewall.deleted" => payload!(FirewallDeleted),
            "task_group.created" => payload!(TaskGroupCreated),
            "task_group.updated" => payload!(TaskGroupUpdated),
            "route.created" | "route.updated" => payload!(Route),
            "route.deleted" => payload!(RouteDeleted),
            "schedule.updated" => {
                let data: Schedule = serde_json::from_str(&self.snapshot)?;
                encode(self, &data.id, &data).map(Some)
            }
            "database.created" | "database.updated" => {
                let mut data: DatabaseConnection = serde_json::from_str(&self.snapshot)?;
                if !data.has_lan_publication() {
                    data.lan_host = None;
                }
                encode(self, data.id, data).map(Some)
            }
            "database.deleted" => payload!(DatabaseDeleted),
            _ => Ok(None),
        }
    }
}

#[derive(Deserialize)]
struct Projection {
    destinations: Vec<Destination>,
    nats_seed: Option<String>,
    reverb_error: bool,
}

#[derive(Deserialize)]
struct Destination {
    #[serde(rename = "REVERB_APP_ID")]
    app_id: String,
    #[serde(rename = "REVERB_APP_KEY")]
    key: String,
    #[serde(rename = "REVERB_APP_SECRET")]
    secret: String,
    #[serde(rename = "REVERB_SCHEME")]
    scheme: String,
    #[serde(rename = "REVERB_HOST")]
    host: String,
    #[serde(rename = "REVERB_PORT")]
    port: u16,
    ca: String,
    address: Option<IpAddr>,
}

struct Publisher {
    client: reqwest::Client,
    settings: Reverb,
}

impl Destination {
    async fn publisher(&self, old: bool) -> Option<Publisher> {
        let mut settings = Reverb::new(&self.app_id, &self.key, &self.secret);
        if !self
            .app_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            return None;
        }
        settings.endpoint = format!("{}://{}:{}", self.scheme, self.host, self.port);
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(if old {
                Duration::from_millis(300)
            } else {
                Duration::from_secs(2)
            })
            .timeout(if old {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(5)
            });
        if self.scheme == "https" {
            let pem = tokio::fs::read(&self.ca).await.ok()?;
            builder = builder.tls_certs_only(reqwest::Certificate::from_pem_bundle(&pem).ok()?);
        }
        if let Some(address) = self.address {
            builder = builder.resolve(&self.host, SocketAddr::new(address, self.port));
        }
        Some(Publisher {
            client: builder.build().ok()?,
            settings,
        })
    }
}

impl Publisher {
    async fn send(&self, row: &Row, payload: &str) -> bool {
        let channels = [format!("private-{}", row.channel)];
        let Ok(body) = serde_json::to_vec(&Event {
            name: &row.event,
            channels: &channels,
            data: payload,
            socket_id: None,
        }) else {
            return false;
        };
        let path = format!("/apps/{}/events", self.settings.app_id);
        let query = signed_query(
            &self.settings,
            &path,
            &body,
            laravel::now().timestamp().as_second(),
        );
        self.client
            .post(format!("{}{path}", self.settings.endpoint))
            .query(&query)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }
}

async fn project() -> Option<Projection> {
    let path = std::env::var_os("ORBIT_RUST_BROADCAST_PROJECTOR")?;
    let php = std::env::var_os("ORBIT_RUST_BROADCAST_PHP")?;
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new(php)
            .arg(path)
            .arg("broadcast-config")
            .env_remove("APP_KEY")
            .env_remove("APP_PREVIOUS_KEYS")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

async fn claim() -> laravel::Result<Vec<Row>> {
    let gateway = crate::activity_http::gateway_db()?;
    if gateway
        .query("SELECT id FROM rust_broadcast_outbox LIMIT 1")
        .scalar::<i64>()
        .await?
        .is_none()
    {
        return Ok(Vec::new());
    }
    let mut rows = gateway.query(
        "DELETE FROM rust_broadcast_outbox WHERE id IN (SELECT id FROM rust_broadcast_outbox ORDER BY id LIMIT 16)
         RETURNING id,event,channel,snapshot,strftime('%Y-%m-%dT%H:%M:%S',created_at)||'+00:00' AS at",
    ).select_as::<Row>().await?;
    rows.sort_unstable_by_key(|row| row.id);
    Ok(rows)
}

async fn realtime(seed: Option<String>) -> Option<async_nats::jetstream::Context> {
    let url = std::env::var("SPIKE_NATS_URL").ok()?;
    let options = async_nats::ConnectOptions::with_nkey(seed?);
    let client = tokio::time::timeout(Duration::from_secs(2), options.connect(url))
        .await
        .ok()?
        .ok()?;
    Some(async_nats::jetstream::new(client))
}

pub(crate) async fn drain() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut cooldown = HashMap::new();
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let home = std::env::var_os("ORBIT_HOME").map(std::path::PathBuf::from);
        let Some(home) = home else { continue };
        let Ok(lock) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(home.join("rust-broadcast.lock"))
        else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        let Ok(response_lock) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(home.join("rust-broadcast-response.lock"))
        else {
            failed("Could not open Rust broadcast response lock", 1);
            continue;
        };
        if response_lock.try_lock().is_err() {
            continue;
        }
        let rows = claim().await;
        drop(response_lock);
        match rows {
            Ok(rows) if !rows.is_empty() => deliver(rows, &mut cooldown).await,
            Ok(_) => (),
            Err(_) => failed("Could not claim Rust broadcast snapshots", 1),
        }
    }
}

async fn deliver(rows: Vec<Row>, cooldown: &mut HashMap<Option<IpAddr>, Instant>) {
    let Some(projection) = project().await else {
        failed(
            "Could not resolve Rust broadcast configuration",
            rows.len() as u64,
        );
        return;
    };
    if projection.reverb_error {
        failed("Could not resolve Rust Reverb destinations", 1);
    }
    cooldown.retain(|_, until| *until > Instant::now());
    let mut publishers = Vec::new();
    for (index, destination) in projection.destinations.iter().enumerate() {
        let old = index != 0;
        if old && cooldown.contains_key(&destination.address) {
            continue;
        }
        if let Some(publisher) = destination.publisher(old).await {
            publishers.push((old, destination.address, publisher));
        } else {
            failed("Could not configure Rust Reverb publisher", 1);
        }
    }
    let bus = realtime(projection.nats_seed).await;
    for row in rows {
        let Ok(Some(payload)) = row.payload() else {
            failed("Could not encode Rust broadcast snapshot", 1);
            continue;
        };
        for (old, address, publisher) in &publishers {
            if *old && cooldown.contains_key(address) {
                continue;
            }
            if publisher.send(&row, &payload).await {
                if !old
                    && std::env::var("ORBIT_TRACE_RECORD_BROADCAST").as_deref() == Ok("1")
                    && let Ok(event) = serde_json::from_str::<serde_json::Value>(&payload)
                {
                    eprintln!(
                        "record-broadcast rust {}",
                        serde_json::json!([
                            row.channel,
                            row.event,
                            event["id"],
                            event["data"]["sequence"]
                        ])
                    );
                }
            } else {
                failed("Rust Reverb send failed", 1);
                if *old {
                    cooldown.insert(*address, Instant::now() + Duration::from_secs(30));
                }
            }
        }
        if row.channel == "orbit"
            && let Some(bus) = &bus
        {
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                bus.publish(format!("orbit.events.{}", row.event), payload.into())
                    .await?
                    .await
            })
            .await;
            if !matches!(result, Ok(Ok(_))) {
                failed("Rust NATS mirror failed", 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn database_connection_events_match_the_public_record() {
        let mut row = super::Row {
            id: 1,
            event: "database.created".into(),
            channel: "orbit".into(),
            snapshot: r#"[7,"shop","pgsql",2,"10.45.0.2",5432,"shop",null,"shop_owner",true,"pg",null,null,"192.168.10.2",null,null,5432,["192.168.10.2:5432:5432/tcp"]]"#.into(),
            at: "2026-01-01T12:00:00+00:00".into(),
        };
        let expected = r#"{"type":"database.created","id":7,"at":"2026-01-01T12:00:00+00:00","data":{"id":7,"slug":"shop","driver":"pgsql","node_id":2,"host":"10.45.0.2","port":5432,"database":"shop","path":null,"username":"shop_owner","has_password":true,"server":"pg","owner_instance_id":null,"test_database":null,"lan_host":"192.168.10.2","locale":null,"test_processes":null}}"#;
        assert_eq!(row.payload().unwrap().as_deref(), Some(expected));
        row.event = "database.updated".into();
        row.snapshot = row
            .snapshot
            .replace("192.168.10.2:5432:5432/tcp", "192.168.10.2:5433:5432");
        let updated = expected
            .replace("database.created", "database.updated")
            .replace(r#""lan_host":"192.168.10.2""#, r#""lan_host":null"#);
        assert_eq!(row.payload().unwrap().as_deref(), Some(updated.as_str()));
        row.event = "database.deleted".into();
        row.snapshot = r#"[7,"shop"]"#.into();
        assert_eq!(
            row.payload().unwrap().as_deref(),
            Some(
                r#"{"type":"database.deleted","id":7,"at":"2026-01-01T12:00:00+00:00","data":{"id":7,"slug":"shop"}}"#
            )
        );
    }

    #[test]
    fn instance_envelope_preserves_the_ordered_php_snapshot() {
        let row = super::Row {
            id: 1,
            event: "instance.updated".into(),
            channel: "orbit".into(),
            snapshot: r#"{"id":7,"project_id":2,"node_id":3,"project":{"name":"é","id":2},"checkout_path":"\/srv\/work"}"#.into(),
            at: "2026-01-01T12:00:00+00:00".into(),
        };
        let expected = r#"{"type":"instance.updated","id":7,"at":"2026-01-01T12:00:00+00:00","data":{"id":7,"project_id":2,"node_id":3,"project":{"name":"é","id":2},"checkout_path":"\/srv\/work"}}"#;
        assert_eq!(row.payload().unwrap().as_deref(), Some(expected));
    }

    #[test]
    fn firewall_envelope_matches_php_field_order_and_wire_escapes() {
        let row = super::Row {
            id: 1,
            event: "firewall.created".into(),
            channel: "orbit".into(),
            snapshot: r#"[7,2,"Node","é / 😀","allow","10.44.0.1/32","tcp","443","active","active",null,null]"#.into(),
            at: "2026-01-01T12:00:00+00:00".into(),
        };
        // PHP RecordBroadcast::broadcastWith() and FirewallRuleData::toArray(), encoded with default flags.
        let expected = r#"{"type":"firewall.created","id":7,"at":"2026-01-01T12:00:00+00:00","data":{"id":7,"node_id":2,"node":"Node","label":"\u00e9 \/ \ud83d\ude00","action":"allow","source":"10.44.0.1\/32","protocol":"tcp","port":"443","status":"active","backend_status":"active","failed_step":null,"error_code":null}}"#;
        assert_eq!(row.payload().unwrap().as_deref(), Some(expected));
    }
    #[test]
    fn schedule_envelope_matches_php_string_id_and_optional_fields() {
        let row = super::Row {
            id: 1,
            event: "schedule.updated".into(),
            channel: "orbit".into(),
            snapshot: r#"["schedule-1","node",2,"test","daily","/bin/true",30,"disabled","active",null,null,null,null]"#.into(),
            at: "2026-01-01T12:00:00+00:00".into(),
        };
        let expected = r#"{"type":"schedule.updated","id":"schedule-1","at":"2026-01-01T12:00:00+00:00","data":{"id":"schedule-1","target_type":"node","target_id":2,"name":"test","calendar":"daily","command":"\/bin\/true","timeout_seconds":30,"desired_timer_state":"disabled","status":"active","failed_step":null,"error_code":null,"last_run_at":null,"last_run_status":null}}"#;
        assert_eq!(row.payload().unwrap().as_deref(), Some(expected));
    }
    #[test]
    fn task_group_update_matches_php_payload() {
        let row = super::Row {
            id: 1,
            event: "task_group.updated".into(),
            channel: "orbit".into(),
            snapshot: r#"[7,"reserved",null,2,-2]"#.into(),
            at: "2026-01-01T12:00:00+00:00".into(),
        };
        let expected = r#"{"type":"task_group.updated","id":7,"at":"2026-01-01T12:00:00+00:00","data":{"id":7,"status":"reserved","lines_added":null,"lines_deleted":2,"line_diff":-2}}"#;
        assert_eq!(row.payload().unwrap().as_deref(), Some(expected));
    }
    #[test]
    fn task_group_creation_matches_php_payload() {
        let row = super::Row {
            id: 1,
            event: "task_group.created".into(),
            channel: "orbit".into(),
            snapshot: r#"[9,"todo"]"#.into(),
            at: "2026-01-01T12:00:00+00:00".into(),
        };
        let expected = r#"{"type":"task_group.created","id":9,"at":"2026-01-01T12:00:00+00:00","data":{"id":9,"status":"todo"}}"#;
        assert_eq!(row.payload().unwrap().as_deref(), Some(expected));
    }
}
