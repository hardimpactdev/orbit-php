use std::fs::{File, Permissions, read_to_string, set_permissions};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use laravel::db::sqlx::{self, Connection as _};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixDatagram, UnixListener, UnixStream};

const REQUEST_ID: &str = "11111111-2222-4333-8444-555555555555";
const ALLOW: &str = "/api/v1/nodes/1/firewall-rules/allow";
const REMOVE: &str = "/api/v1/nodes/1/firewall-rules/remove";
const QUERY: &str = "/api/v1/database-connections/sample/query";
const IMPORT: &str = "/api/v1/database-connections/sample/import";
/// How long a child Gateway may take to boot and bind its listener. Loaded CI runners need
/// well over a second; a healthy child reports ready in milliseconds.
const STARTUP_BUDGET: Duration = Duration::from_secs(60);

struct Gateway {
    child: Child,
    dir: tempfile::TempDir,
    db: sqlx::SqliteConnection,
}

impl Gateway {
    async fn start() -> Self {
        Self::start_with_projector(true).await
    }

    async fn start_with_projector(projector: bool) -> Self {
        Self::start_configured(projector, "").await
    }

    async fn start_configured(projector: bool, engine_kinds: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let database = dir.path().join("gateway.sqlite");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&database)
            .create_if_missing(true);
        let mut db = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE operations (id INTEGER PRIMARY KEY, kind TEXT, target_type TEXT, target_id INTEGER,
                status TEXT, sequence INTEGER, current_step TEXT, cancel_requested_at TEXT);
             CREATE TABLE firewall_rules (id INTEGER PRIMARY KEY);
             CREATE TABLE nodes (id INTEGER PRIMARY KEY, name TEXT, wireguard_ip TEXT, status TEXT,
                platform TEXT, public_ssh_port INTEGER);
             INSERT INTO nodes VALUES (1,'caller','127.0.0.1','active','linux',22);
             CREATE TABLE activity_log (id INTEGER PRIMARY KEY, log_name TEXT, description TEXT, event TEXT,
                properties TEXT, request_id TEXT, command TEXT, caller_node_id INTEGER, caller_ip TEXT, status TEXT,
                created_at TEXT, updated_at TEXT, duration_ms INTEGER, error_code TEXT, subject_type TEXT,
                subject_id INTEGER, target_node_id INTEGER);
             CREATE TABLE rust_firewall_notices (id INTEGER PRIMARY KEY, type TEXT, fleet INTEGER, notice TEXT,
                created_at TEXT DEFAULT CURRENT_TIMESTAMP);
             CREATE TABLE rust_broadcast_outbox (id INTEGER PRIMARY KEY, event TEXT, channel TEXT, snapshot TEXT);",
        )
        .execute(&mut db)
        .await
        .unwrap();
        let executable = std::env::var_os("NEXTEST_BIN_EXE_orbit-gateway")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_orbit-gateway").into());
        // The listener sends READY=1 here once its socket is bound (firewall_ingress::notify_ready).
        let notify_path = dir.path().join("notify.sock");
        let notify = UnixDatagram::bind(&notify_path).unwrap();
        let mut command = Command::new(executable);
        command
            .arg("serve")
            .env_clear()
            .env("NOTIFY_SOCKET", &notify_path)
            .env("DB_DATABASE", database)
            .env("SPIKE_NATIVE_DB", dir.path().join("native.sqlite"))
            .env("ORBIT_RUST_LISTEN_SOCKET", dir.path().join("gateway.sock"))
            .env("ORBIT_RUST_ENGINE_SOCKET", dir.path().join("evidence.sock"))
            .env("ORBIT_ENGINE_KINDS", engine_kinds)
            .env(
                "ORBIT_SWAMP_SSH_PUBLIC_KEY",
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFh",
            )
            .stdout(Stdio::null())
            .stderr(File::create(dir.path().join("gateway.stderr")).unwrap());
        if projector {
            command.env("ORBIT_RUST_BROADCAST_PROJECTOR", "1");
        }
        let child = command.spawn().unwrap();
        let mut gateway = Self { child, dir, db };
        gateway.wait_until_ready(notify).await;
        gateway
    }

    /// Waits for the child's readiness notice. Fails fast if the child exits, and reports
    /// the child's stderr either way.
    async fn wait_until_ready(&mut self, notify: UnixDatagram) {
        let started = Instant::now();
        let child = &mut self.child;
        let outcome = tokio::time::timeout(STARTUP_BUDGET, async {
            let mut message = [0; 64];
            loop {
                tokio::select! {
                    received = notify.recv(&mut message) => {
                        if message[..received.unwrap()] == *b"READY=1" {
                            return Ok(());
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(50)) => {
                        if let Some(status) = child.try_wait().unwrap() {
                            return Err(format!("exited with {status}"));
                        }
                    }
                }
            }
        })
        .await;
        let failure = match outcome {
            Ok(Ok(())) => return,
            Ok(Err(exit)) => exit,
            Err(_) => format!("did not report READY=1 within {STARTUP_BUDGET:?}"),
        };
        let stderr = read_to_string(self.dir.path().join("gateway.stderr")).unwrap_or_default();
        panic!(
            "test Gateway {failure} after {:?}; stderr:\n{stderr}",
            started.elapsed()
        );
    }

    async fn connect(&self) -> UnixStream {
        UnixStream::connect(self.dir.path().join("gateway.sock"))
            .await
            .expect("a ready Gateway accepts connections")
    }

    async fn request(&self, path: &str, peer: &str, content_length: usize) -> UnixStream {
        self.request_method("POST", path, peer, content_length)
            .await
    }

    async fn request_method(
        &self,
        method: &str,
        path: &str,
        peer: &str,
        content_length: usize,
    ) -> UnixStream {
        let mut stream = self.connect().await;
        stream
            .write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\nX-Orbit-Ingress-Peer: {peer}\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        stream
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    async fn notices(&mut self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT event, json_extract(snapshot, '$[3]') FROM rust_broadcast_outbox ORDER BY id",
        )
        .fetch_all(&mut self.db)
        .await
        .unwrap()
    }
}

async fn database_validation(method: &str, path: &str, body: &[u8], details: serde_json::Value) {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');
         CREATE TABLE database_servers (id INTEGER PRIMARY KEY, slug TEXT);",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let mut stream = gateway
        .request_method(method, path, "127.0.0.1", body.len())
        .await;
    stream.write_all(body).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 422 "), "{response}");
    let response: serde_json::Value = serde_json::from_str(body).unwrap();
    let names = |fields: &serde_json::Value| {
        fields
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&response["error"]["details"]), names(&details));
    assert_eq!(
        response,
        serde_json::json!({"error":{
            "code":"validation.failed", "message":"The request data is invalid.", "details":details
        }})
    );
}

#[tokio::test]
async fn empty_database_registration_reports_slug_and_driver() {
    database_validation(
        "POST",
        "/api/v1/database-connections",
        b"{}",
        serde_json::json!({
            "slug":["The slug field is required."], "driver":["The driver field is required."]
        }),
    )
    .await;
}

#[tokio::test]
async fn database_registration_collects_malformed_fields() {
    database_validation(
        "POST",
        "/api/v1/database-connections",
        br#"{"port":0,"driver":"bad","slug":"INVALID"}"#,
        serde_json::json!({
            "slug":["The slug field format is invalid."],
            "driver":["The selected driver is invalid."],
            "port":["The port field must be at least 1."]
        }),
    )
    .await;
}

#[tokio::test]
async fn empty_database_server_create_reports_slug_and_node() {
    database_validation(
        "POST",
        "/api/v1/database-servers",
        b"{}",
        serde_json::json!({
            "slug":["The slug field is required."], "node_id":["The node id field is required."]
        }),
    )
    .await;
}

#[tokio::test]
async fn database_server_create_reports_invalid_slug_before_missing_node() {
    database_validation("POST", "/api/v1/database-servers", br#"{"slug":"BAD"}"#, serde_json::json!({
        "slug":["The slug field format is invalid."], "node_id":["The node id field is required."]
    })).await;
}

#[tokio::test]
async fn invalid_database_server_update_precedes_missing_server() {
    database_validation(
        "PATCH",
        "/api/v1/database-servers/missing",
        br#"{"require_password":false}"#,
        serde_json::json!({
            "require_password":["The require_password field must be true."]
        }),
    )
    .await;
}

#[tokio::test]
async fn late_project_merge_evidence_cannot_admit_an_operation() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');
         CREATE TABLE projects (id INTEGER, repository_url TEXT, default_branch TEXT,
            merge_check TEXT, review_and_merge INTEGER, source_access TEXT);
         INSERT INTO projects VALUES (7,'https://github.com/acme/demo','main','CI',1,'github_app');
         CREATE TABLE tasks (id INTEGER, parent_id INTEGER, project_id INTEGER, watched_pr_number INTEGER,
            watched_pr_completion TEXT, status TEXT);
         ALTER TABLE operations ADD COLUMN input TEXT;
         ALTER TABLE operations ADD COLUMN result TEXT;
         ALTER TABLE operations ADD COLUMN idempotency_key TEXT;
         ALTER TABLE operations ADD COLUMN idempotency_fingerprint TEXT;
         CREATE TABLE operation_idempotency_aliases (operation_id INTEGER, kind TEXT, key TEXT, fingerprint TEXT);",
    ).execute(&mut gateway.db).await.unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let mut client = gateway.connect().await;
    let cutoff = (std::time::SystemTime::now() + Duration::from_secs(1))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let body = serde_json::json!({"pull_request": 42, "head_sha": "b".repeat(40)}).to_string();
    client.write_all(format!(
        "POST /api/v1/projects/7/pr-merge HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/json\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\n\
        X-Orbit-Merge-Deadline-Ms: {cutoff}\r\nIdempotency-Key: slow-evidence\r\nContent-Type: application/json\r\n\
        Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
    ).as_bytes()).await.unwrap();
    let (mut evidence, _) = tokio::time::timeout(Duration::from_secs(3), worker.accept())
        .await
        .expect("handler requested GitHub evidence")
        .unwrap();

    // Hold back success until the caller has actually received its refusal.
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut response))
        .await
        .expect("admission returned while evidence was pending")
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 503"));
    assert!(response.contains("project.gateway_unavailable"));
    let body = r#"{"repository":"acme/demo","base_ref":"main","head_ref":"feature","check":"CI"}"#;
    let _ = evidence
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn firewall_mutations_refuse_an_empty_cidr_prefix() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let input = br#"{"port":"8443","source":"10.0.0.1/"}"#;
    for action in ["allow", "deny", "remove"] {
        let path = format!("/api/v1/nodes/1/firewall-rules/{action}");
        let mut stream = gateway.request(&path, "127.0.0.1", input.len()).await;
        stream.write_all(input).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();

        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 422 "), "{action}: {response}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            serde_json::json!({"error": {
                "code": "validation.failed",
                "message": "The request data is invalid.",
                "details": {"source": ["The source must be any or a valid IPv4 or IPv6 CIDR."]}
            }}),
            "{action}"
        );
    }
}

#[tokio::test]
async fn listener_reports_one_redacted_internal_error_without_changing_the_response() {
    assert_internal_failure(
        ALLOW,
        "/api/v1/nodes/{node}/firewall-rules/allow",
        r#"{"password":"[REDACTED]"}"#,
    )
    .await;
}

#[tokio::test]
async fn database_query_and_import_report_one_redacted_internal_error() {
    assert_internal_failure(
        QUERY,
        "/api/v1/database-connections/{database_connection}/query",
        "[]",
    )
    .await;
    assert_internal_failure(
        IMPORT,
        "/api/v1/database-connections/{database_connection}/import",
        r#"{"password":"[REDACTED]"}"#,
    )
    .await;
}

async fn assert_internal_failure(path: &str, route: &str, expected_input: &str) {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        r#"CREATE VIEW node_roles AS
            SELECT node_id, role, status FROM "fixture private database identifier";
           CREATE VIEW database_connections AS
            SELECT id, slug FROM "fixture private database identifier";"#,
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let input: &[u8] = if path == QUERY {
        br#"{"sql":"fixture private request body"}"#
    } else {
        br#"{"password":"fixture private request body"}"#
    };
    let mut stream = gateway.request(path, "127.0.0.1", input.len()).await;
    stream.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();

    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 500 "));
    assert!(headers.contains(&format!("x-orbit-request-id: {REQUEST_ID}\r\n")));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        serde_json::json!({"error": {
            "code": "gateway.unhandled",
            "message": "The gateway could not complete the request.",
            "details": {}
        }})
    );
    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT request_id, status, error_code, properties FROM activity_log")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    let [(request_id, status, code, properties)] = rows.as_slice() else {
        panic!("expected one Activity, got {}", rows.len());
    };
    assert_eq!(request_id, REQUEST_ID);
    assert_eq!(status, "failed");
    assert_eq!(code, "gateway.unhandled");
    let properties: serde_json::Value = serde_json::from_str(properties).unwrap();
    assert_eq!(
        properties["input"],
        serde_json::from_str::<serde_json::Value>(expected_input).unwrap()
    );

    let journal = read_to_string(gateway.dir.path().join("gateway.stderr")).unwrap();
    for private in [
        "fixture private",
        "select null as value from node_roles",
        "select id from database_connections",
    ] {
        assert!(!journal.contains(private));
    }
    let [line]: [&str; 1] = journal.lines().collect::<Vec<_>>().try_into().unwrap();
    let record: serde_json::Value =
        serde_json::from_str(line.strip_prefix("<3>").unwrap()).unwrap();
    assert_eq!(record["level"], "error");
    assert_eq!(record["runtime"], "rust");
    assert_eq!(record["request_id"], REQUEST_ID);
    assert_eq!(record["route"], route);
    assert_eq!(record["status"], 500);
    assert_eq!(record["code"], "gateway.unhandled");
    let chain = record["error_chain"].as_array().unwrap();
    assert!(
        chain.iter().any(|cause| cause["type"] == "database"
            && cause["code"] == 1
            && cause["reason"] == "no such table"),
        "{record}"
    );
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tokio::test]
async fn firewall_activity_stages_both_snapshots_for_php_without_direct_broadcast() {
    let mut gateway = Gateway::start_with_projector(false).await;
    let input = br#"{"port":"22","port":"443"}"#;
    let mut request = gateway.request(ALLOW, "127.0.0.1", input.len()).await;
    request.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        Duration::from_secs(3),
        request.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 422 "), "{response}");

    let rows: Vec<(String, bool, String)> =
        sqlx::query_as("SELECT type, fleet, notice FROM rust_firewall_notices ORDER BY id")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    let snapshots: Vec<_> = rows
        .iter()
        .map(|(event, fleet, snapshot)| {
            assert!(fleet);
            let snapshot: serde_json::Value = serde_json::from_str(snapshot).unwrap();
            assert_eq!(snapshot["id"], 1);
            assert_eq!(snapshot["request_id"], REQUEST_ID);
            assert_eq!(snapshot["command"], "firewall:allow");
            assert_eq!(snapshot["caller_node_id"], 1);
            assert_eq!(snapshot.as_object().unwrap().len(), 9);
            assert!(
                snapshot["occurred_at"]
                    .as_str()
                    .unwrap()
                    .ends_with("+00:00")
            );
            (
                event.as_str(),
                snapshot["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        snapshots,
        [
            ("activity.created", "running".into()),
            ("activity.updated", "failed".into())
        ]
    );
    assert!(gateway.notices().await.is_empty());
}

#[tokio::test]
async fn firewall_capability_lookup_timeout_refuses_without_recording() {
    assert_firewall_capability_failure_refuses(true).await;
}

#[tokio::test]
async fn firewall_capability_lookup_disconnect_refuses_without_recording() {
    assert_firewall_capability_failure_refuses(false).await;
}

async fn prepare_firewall_admission(gateway: &mut Gateway) {
    sqlx::raw_sql(
        "DROP TABLE operations;
         CREATE TABLE operations (id INTEGER PRIMARY KEY, operation_version INTEGER, kind TEXT, target_type TEXT,
             target_id INTEGER, node_id INTEGER, lock_key TEXT, input TEXT, state TEXT, result TEXT, status TEXT,
             sequence INTEGER, attempts INTEGER, triggered_by TEXT, request_id TEXT, idempotency_key TEXT,
             idempotency_fingerprint TEXT, created_at TEXT, updated_at TEXT, cancel_requested_at TEXT,
             started_at TEXT, finished_at TEXT, current_step TEXT, failed_step TEXT, error_code TEXT);
         DROP TABLE firewall_rules;
         CREATE TABLE firewall_rules (id INTEGER PRIMARY KEY, node_id INTEGER, action TEXT, source TEXT,
             protocol TEXT, port TEXT, status TEXT, label TEXT, failed_step TEXT, error_code TEXT, created_at TEXT, updated_at TEXT);
         ALTER TABLE nodes ADD COLUMN public_ssh_host TEXT;
         ALTER TABLE nodes ADD COLUMN wireguard_public_key TEXT;
         ALTER TABLE nodes ADD COLUMN lan_ip TEXT;
         ALTER TABLE nodes ADD COLUMN cluster_id INTEGER;
         ALTER TABLE nodes ADD COLUMN instance_bridge TEXT;
         ALTER TABLE nodes ADD COLUMN settings TEXT;
         ALTER TABLE nodes ADD COLUMN ssh_host_fingerprint TEXT;
         ALTER TABLE nodes ADD COLUMN user TEXT NOT NULL DEFAULT 'orbit';
         ALTER TABLE nodes ADD COLUMN ssh_host_key_type TEXT NOT NULL DEFAULT 'ssh-ed25519';
         ALTER TABLE nodes ADD COLUMN ssh_host_key TEXT NOT NULL DEFAULT 'fixture';
         CREATE TABLE node_roles (id INTEGER PRIMARY KEY, node_id INTEGER, role TEXT, status TEXT, cluster_id INTEGER, failed_step TEXT);
         INSERT INTO node_roles (node_id, role, status) VALUES (1, 'gateway', 'active'), (1, 'swamp', 'active');
         CREATE TABLE settings (scope_type TEXT, scope_id INTEGER, key TEXT, value TEXT, is_secret INTEGER);
         CREATE TABLE instance_runtimes (instance_id INTEGER, node_id INTEGER, incus_project TEXT);
         CREATE TABLE node_facts (node_id INTEGER, kind TEXT, data TEXT);
         CREATE TABLE instances (id INTEGER PRIMARY KEY, project_id INTEGER, node_id INTEGER, name TEXT, status TEXT,
             production_user TEXT, production_home TEXT, selected_php_version TEXT, production_php_service TEXT,
             production_php_pool TEXT, production_php_socket TEXT, root TEXT);
         CREATE TABLE projects (id INTEGER PRIMARY KEY, root TEXT);
         CREATE TABLE routes (id INTEGER PRIMARY KEY, kind TEXT, publication TEXT, status TEXT,
             domain TEXT, cluster_id INTEGER, node_id INTEGER, replacement_step TEXT);
         CREATE TABLE clusters (id INTEGER PRIMARY KEY, state TEXT);
         CREATE TABLE operation_engine_steps (operation_id INTEGER, name TEXT, node_id INTEGER, action TEXT,
             target TEXT, after TEXT, status TEXT, sends INTEGER, budget_ms INTEGER, resend_ms INTEGER,
             on_failure INTEGER, optional INTEGER, created_at TEXT, updated_at TEXT);
         CREATE TABLE rust_firewall_starts (operation_id INTEGER);",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
}

/// A capability lookup that times out or fails authorizes nothing: 409 `firewall.executor_unavailable` with reason `no_report`,
/// no rule, no Operation, no start, and one failed Activity row.
async fn assert_firewall_capability_failure_refuses(timeout: bool) {
    let mut gateway = Gateway::start_configured(false, "").await;
    prepare_firewall_admission(&mut gateway).await;

    // The public listener looks up NATS capabilities through its private worker.
    // Accept the real RPC, then close it or leave it pending through the client deadline.
    let worker = UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let (observed, report) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(async move {
        let (mut stream, _) = worker.accept().await.unwrap();
        let mut bytes = vec![];
        while !bytes.ends_with(br#"{"kind":"node_report","node":1}"#) {
            assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
        }
        assert!(bytes.starts_with(b"POST /engine/bus HTTP/1.1\r\n"));
        observed.send(()).unwrap();
        if timeout {
            std::future::pending::<()>().await;
        }
    });
    let input = br#"{"port":"8443","protocol":"tcp","source":"192.0.2.1"}"#;
    let mut request = gateway.request(ALLOW, "127.0.0.1", input.len()).await;
    request.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        Duration::from_secs(12),
        request.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    report.await.unwrap();
    worker.abort();
    assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
    let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "firewall.executor_unavailable");
    assert_eq!(body["error"]["details"], json!({"reason": "no_report"}));

    let recorded: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM operations), (SELECT count(*) FROM firewall_rules),
                (SELECT count(*) FROM rust_firewall_starts), (SELECT count(*) FROM operation_engine_steps)",
    )
    .fetch_one(&mut gateway.db)
    .await
    .unwrap();
    assert_eq!(recorded, (0, 0, 0, 0));
    let activity: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT type, json_extract(notice, '$.status'), json_extract(notice, '$.error_code')
         FROM rust_firewall_notices WHERE type LIKE 'activity.%' ORDER BY id",
    )
    .fetch_all(&mut gateway.db)
    .await
    .unwrap();
    assert_eq!(
        activity,
        [
            ("activity.created".into(), "running".into(), None),
            (
                "activity.updated".into(),
                "failed".into(),
                Some("firewall.executor_unavailable".into())
            )
        ],
    );
}

#[tokio::test]
async fn firewall_remove_targets_unowned_udp_when_executor_reports_capability() {
    assert_firewall_remove_admission(Report::Capable, "tcp").await;
}

#[tokio::test]
async fn firewall_remove_targets_both_unowned_protocols() {
    assert_firewall_remove_admission(Report::Capable, "neither").await;
}

#[tokio::test]
async fn firewall_remove_refuses_after_capability_timeout_and_keeps_the_rule() {
    assert_firewall_remove_admission(Report::Silent, "tcp").await;
}

#[tokio::test]
async fn firewall_remove_refuses_a_report_without_the_primitive_and_keeps_the_rule() {
    assert_firewall_remove_admission(Report::Unsupported, "neither").await;
}

/// What the Node's executor answers to the capability lookup.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Report {
    Capable,
    Unsupported,
    Silent,
}

async fn assert_firewall_remove_admission(report: Report, ownership: &str) {
    let mut gateway = Gateway::start_configured(false, "").await;
    prepare_firewall_admission(&mut gateway).await;
    sqlx::raw_sql(
        "INSERT INTO firewall_rules (id, node_id, action, source, protocol, port, status)
             VALUES (9, 1, 'allow', 'any', 'any', '443', 'active');",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    if ownership == "tcp" {
        sqlx::raw_sql(
            "INSERT INTO clusters VALUES (7, 'active');
             INSERT INTO node_roles (node_id, role, status, cluster_id) VALUES (1, 'ingress', 'active', 7);
             INSERT INTO routes (kind, publication, status, domain, cluster_id, replacement_step)
                 VALUES ('custom_proxy', 'public', 'active', 'fixture.example', 7, 'public-activated');",
        )
        .execute(&mut gateway.db)
        .await
        .unwrap();
    }

    let worker = UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let (observed, reported) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(async move {
        let (mut stream, _) = worker.accept().await.unwrap();
        let mut bytes = vec![];
        while !bytes.ends_with(br#"{"kind":"node_report","node":1}"#) {
            assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
        }
        observed.send(()).unwrap();
        match report {
            Report::Silent => std::future::pending::<()>().await,
            Report::Unsupported => {
                respond_to_firewall_engine(&mut stream, br#"{"actions":["proof.noop"]}"#).await;
                return;
            }
            Report::Capable => {}
        }
        respond_to_firewall_engine(&mut stream, br#"{"actions":["ufw.ensure_rule"]}"#).await;
        let (mut stream, _) = worker.accept().await.unwrap();
        bytes.clear();
        while !bytes.ends_with(br#"{"kind":"start","operation":1}"#) {
            assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
        }
        respond_to_firewall_engine(&mut stream, b"null").await;
    });
    let input = br#"{"port":"443","protocol":"any","source":"any"}"#;
    let mut request = gateway.request(REMOVE, "127.0.0.1", input.len()).await;
    request.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        Duration::from_secs(12),
        request.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    reported.await.unwrap();
    if report == Report::Silent {
        worker.abort();
    } else {
        tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }

    if report != Report::Capable {
        assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "firewall.executor_unavailable");
        let reason = if report == Report::Silent {
            "no_report"
        } else {
            "unsupported"
        };
        assert_eq!(body["error"]["details"], json!({"reason": reason}));
        let (operations, status): (i64, String) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM operations), (SELECT status FROM firewall_rules WHERE id = 9)",
        )
        .fetch_one(&mut gateway.db)
        .await
        .unwrap();
        assert_eq!((operations, status.as_str()), (0, "active"));
        return;
    }
    assert!(response.starts_with("HTTP/1.1 202 "), "{response}");

    let (input, state, status, rule_protocol): (String, String, String, String) = sqlx::query_as(
        "SELECT input, state, firewall_rules.status, firewall_rules.protocol
         FROM operations JOIN firewall_rules ON firewall_rules.id = json_extract(input, '$.rule_id')
         WHERE operations.kind = 'firewall.remove'",
    )
    .fetch_one(&mut gateway.db)
    .await
    .unwrap();
    let input: Value = serde_json::from_str(&input).unwrap();
    let state: Value = serde_json::from_str(&state).unwrap();
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/firewall-remove-rollback.json")).unwrap();
    let mut expected = fixture[ownership]["intent"].clone();
    expected["rule"]["node_id"] = json!(1);
    assert_eq!(input["firewall"], expected);
    assert_eq!(input["protocol"], "any");
    assert_eq!(status, "removing");
    assert_eq!(rule_protocol, "any");
    assert_eq!(state["engine"]["owner"], "rust");
    let (action, status): (String, String) = sqlx::query_as(
        "SELECT action, status FROM operation_engine_steps WHERE operation_id = 1 AND name = 'ensure-0'",
    )
    .fetch_one(&mut gateway.db)
    .await
    .unwrap();
    assert_eq!(action, "ufw.ensure_rule");
    assert_eq!(status, "pending");
    let starts: i64 = sqlx::query_scalar("SELECT count(*) FROM rust_firewall_starts")
        .fetch_one(&mut gateway.db)
        .await
        .unwrap();
    assert_eq!(starts, 0);
}

async fn respond_to_firewall_engine(stream: &mut UnixStream, body: &[u8]) {
    stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream.write_all(body).await.unwrap();
}

#[tokio::test]
async fn listener_killed_while_reading_the_body_leaves_one_running_activity_and_no_admission() {
    assert_activity_after_kill(ALLOW, "firewall:allow").await;
}

#[tokio::test]
async fn database_query_and_import_start_audit_before_reading_the_body() {
    assert_activity_after_kill(QUERY, "database:query").await;
    assert_activity_after_kill(IMPORT, "database:import").await;
}

async fn assert_activity_after_kill(path: &str, command: &str) {
    let mut gateway = Gateway::start().await;
    let _stream = gateway.request(path, "127.0.0.1", 20).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM activity_log")
                .fetch_one(&mut gateway.db)
                .await
                .unwrap();
            if count > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    gateway.stop();

    let rows: Vec<(String, String, i64, String, String)> =
        sqlx::query_as("SELECT request_id, status, caller_node_id, command, json_extract(properties, '$.input') FROM activity_log")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [(
            REQUEST_ID.into(),
            "running".into(),
            1,
            command.into(),
            "[]".into()
        )]
    );
    assert_eq!(
        gateway.notices().await,
        [("activity.created".into(), "running".into())]
    );
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM operations), (SELECT count(*) FROM firewall_rules)",
    )
    .fetch_one(&mut gateway.db)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
}

#[tokio::test]
async fn listener_finishes_the_same_activity_with_sanitized_input_and_an_ordered_update() {
    let mut gateway = Gateway::start().await;
    let input = br#"{"port":"9001","password":"sensitive fixture value"}"#;
    let mut stream = gateway.request(ALLOW, "127.0.0.2", input.len()).await;
    stream.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 403"));
    assert!(response.contains(REQUEST_ID));

    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT request_id, status, error_code, properties FROM activity_log")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    let [(request_id, status, code, properties)] = rows.as_slice() else {
        panic!("expected one Activity, got {}", rows.len());
    };
    assert_eq!(request_id, REQUEST_ID);
    assert_eq!(status, "failed");
    assert_eq!(code, "peer.identity_unknown");
    let properties: serde_json::Value = serde_json::from_str(properties).unwrap();
    assert_eq!(properties["input"]["port"], "9001");
    assert_eq!(properties["input"]["password"], "[REDACTED]");
    assert_eq!(
        gateway.notices().await,
        [
            ("activity.created".into(), "running".into()),
            ("activity.updated".into(), "failed".into()),
        ]
    );
}

async fn assert_refused_input(method: &str, path: &str, media: &str, input: &[u8]) {
    let mut gateway = Gateway::start().await;
    let mut stream = gateway.connect().await;
    stream.write_all(format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        input.len()).as_bytes()).await.unwrap();
    stream.write_all(input).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 422"), "{path}: {response}");
    assert!(response.contains("validation.failed"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM activity_log WHERE error_code='validation.failed'"
        )
        .fetch_one(&mut gateway.db)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn public_listener_refuses_unparseable_input_before_admission() {
    for (media, body) in [
        ("multipart/form-data; boundary=example", &b""[..]),
        ("application/octet-stream", b"x"),
        ("application/json", br#"{"port":"#),
        ("application/json", b"42"),
        ("application/x-www-form-urlencoded", &[0xff]),
        ("application/x-www-form-urlencoded", b"port=%ff"),
    ] {
        assert_refused_input("POST", ALLOW, media, body).await;
    }
}

#[tokio::test]
async fn analytics_disable_refuses_an_unknown_instance_at_the_public_listener() {
    let mut gateway = Gateway::start().await;
    sqlx::query("create table instances (id integer primary key, node_id integer not null)")
        .execute(&mut gateway.db)
        .await
        .unwrap();
    let mut client = gateway
        .request_method("DELETE", "/api/v1/instances/99/analytics", "127.0.0.1", 0)
        .await;
    let mut response = String::new();
    client.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(response.contains("http.404"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn php_body_limit_controls_extraction_and_records_one_failure_per_refusal() {
    const LIMIT: usize = 3 * 1024 * 1024;
    let mut gateway = Gateway::start().await;
    for (length, chunked, status) in [
        (2 * 1024 * 1024 + 1, false, 422),
        (LIMIT + 1, false, 413),
        (LIMIT + 1, true, 413),
    ] {
        let mut client = gateway.connect().await;
        let framing = if chunked {
            "Transfer-Encoding: chunked".into()
        } else {
            format!("Content-Length: {length}")
        };
        client.write_all(format!(
            "POST /api/v1/analytics/update HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Ingress-Command: analytics:update\r\nX-Orbit-Ingress-Body-Limit: {LIMIT}\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nContent-Type: application/json\r\n{framing}\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        if chunked {
            client
                .write_all(format!("{length:x}\r\n").as_bytes())
                .await
                .unwrap();
        }
        // A declared oversized message can be refused from its headers alone.
        if length <= LIMIT || chunked {
            let _ = client.write_all(&vec![b'x'; length]).await;
            if chunked {
                let _ = client.write_all(b"\r\n0\r\n\r\n").await;
            }
        }
        let mut reader = tokio::io::BufReader::new(client);
        let mut line = String::new();
        use tokio::io::AsyncBufReadExt as _;
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(
            line.starts_with(&format!("HTTP/1.1 {status} ")),
            "{framing}: {line}"
        );
        let mut body_length = None;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("content-length: ") {
                body_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; body_length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        let code = if status == 413 {
            "gateway.unhandled"
        } else {
            "validation.failed"
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"]["code"],
            code
        );
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as("SELECT request_id, command, status, error_code FROM activity_log")
                .fetch_all(&mut gateway.db)
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![(
                REQUEST_ID.into(),
                "analytics:update".into(),
                "failed".into(),
                code.into()
            )]
        );
        sqlx::query("DELETE FROM activity_log")
            .execute(&mut gateway.db)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn held_session_refuses_unreadable_body_and_records_one_failure() {
    assert_refused_input(
        "GET",
        "/api/v1/conn/environments/sample/session",
        "text/plain",
        b"x",
    )
    .await;
}

#[tokio::test]
async fn conn_instance_aliases_and_renew_refuse_unreadable_bodies() {
    for path in [
        "/api/v1/conn/projects/1/instances",
        "/api/v1/conn/instances/1/destroy",
        "/api/v1/conn/environments/sample/renew",
    ] {
        assert_refused_input("POST", path, "text/plain", b"x").await;
    }
}

/// Global middleware runs before routing. The default SpoofMethods waited there for a form or multipart body, so a
/// stalled body also held the route's running Activity, which the handler saves when the headers arrive.
#[tokio::test]
async fn stalled_form_bodies_reach_the_route_before_any_body_read() {
    for framing in [
        "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: 20",
        "Content-Type: multipart/form-data; boundary=example\r\nTransfer-Encoding: chunked",
    ] {
        let mut gateway = Gateway::start().await;
        let mut stream = gateway.connect().await;
        stream.write_all(format!(
            "POST {ALLOW} HTTP/1.1\r\nHost: 127.0.0.1\r\n{framing}\r\nX-Orbit-Ingress-Peer: 127.0.0.2\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        let started = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let rows: Vec<(String, String, String)> =
                    sqlx::query_as("SELECT request_id, command, status FROM activity_log")
                        .fetch_all(&mut gateway.db)
                        .await
                        .unwrap();
                if !rows.is_empty() {
                    return rows;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{framing}: no running Activity while the body stalls"));
        assert_eq!(
            started,
            [(REQUEST_ID.into(), "firewall:allow".into(), "running".into())],
            "{framing}"
        );
        drop(stream);
    }
}

/// The PHP relay sends the method it resolved, and the public listener classifies a request by its real method, so
/// `_method` never reroutes a request inside the Gateway.
#[tokio::test]
async fn method_spoofing_does_not_reroute_a_public_request() {
    let gateway = Gateway::start().await;
    for (framing, path, body) in [
        (
            "application/json",
            "/api/v1/database-servers/missing?_method=PATCH",
            &br#"{"require_password":false}"#[..],
        ),
        (
            "application/x-www-form-urlencoded",
            "/api/v1/database-servers/missing",
            b"_method=PATCH&require_password=0",
        ),
    ] {
        let mut stream = gateway.connect().await;
        stream.write_all(format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {framing}\r\nContent-Length: {}\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nConnection: close\r\n\r\n",
            body.len()
        ).as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.starts_with("HTTP/1.1 405 "),
            "{framing}: {response}"
        );
    }
}
