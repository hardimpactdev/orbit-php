use laravel::axum::{Json, body::to_bytes};
use serde_json::{Value, json};

use crate::{activity_http::gateway_db, credential_admission};

// Exercise the real credential admission used by the public routes against an isolated Gateway.
async fn refusal(operation: Value, status: u16, code: &str, message: &str) {
    refusal_with_details(operation, status, code, message, json!({})).await;
}

async fn refusal_with_details(
    operation: Value,
    status: u16,
    code: &str,
    message: &str,
    details: Value,
) {
    let file = tempfile::NamedTempFile::new().unwrap();
    let uri = format!("sqlite://{}", file.path().display());
    let app = laravel::Application::configure()
        .with_config(move |config, _| {
            config.database.add_connection(
                "gateway",
                laravel::config::database::ConnectionConfig::new(uri),
            );
        })
        .try_create()
        .unwrap();
    app.scope(async || {
        let db = gateway_db().unwrap();
        for sql in [
            "create table nodes (id integer primary key, name text, status text, user text, platform text,
                wireguard_ip text, lan_ip text, instance_bridge text)",
            "create table node_roles (node_id integer, role text, status text)",
            "create table database_servers (id integer primary key, slug text, driver text, node_id integer,
                process_id integer, status text, default_open integer, tag text, port integer, root_password text)",
            "create table database_connections (id integer primary key, slug text, driver text, database_server_id integer,
                node_id integer, database text, host text, port integer, path text, username text, password text,
                owner_instance_id integer, test_database text, test_processes integer, updated_at text)",
            "create table database_connection_targets (database_connection_id integer)",
            "create table processes (id integer primary key, name text, runtime text, runtime_config text)",
            "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                lock_key text, state text, status text, input text)",
            "insert into nodes (id, name, status, user, platform) values (1,'gateway','active','orbit','linux'),
                (2,'mac','active','orbit','macos')",
            "insert into node_roles values (1,'gateway','active')",
            "insert into database_servers values (3,'sql','mysql',1,null,'active',0,'8.4',3306,null)",
            "insert into database_connections (id,slug,driver,database_server_id,database,host,port,username)
                values (4,'shop','mysql',3,'shop','db.internal',3306,'owner'), (5,'local','sqlite',null,null,null,null,null)",
            "insert into database_connection_targets values (4)",
            "insert into operations (id,kind,target_type,target_id,status) values (1,'database.destroy','database_server',3,'waiting')",
        ] {
            db.query(sql).statement().await.unwrap();
        }
        let request = serde_json::from_value(json!({
            "request_id": uuid::Uuid::new_v4().to_string(), "caller": 1, "operation": operation
        })).unwrap();
        let response = credential_admission::admit(Default::default(), Ok(Json(request))).await;
        let actual_status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let expected = json!({"error": {"code": code, "message": message, "details": details}});
        assert_eq!(actual_status, status);
        // Map equality ignores insertion order. Compare the serialized error bag.
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), expected.to_string());
    }).await;
}

#[tokio::test]
async fn create_duplicate_connection() {
    refusal(json!({"kind":"database_create","fields":{"slug":"shop","driver":"redis","host":"db.internal"}}),
        409, "database.slug_conflict", "Database connection [shop] already exists.").await;
}

#[tokio::test]
async fn update_managed_credentials() {
    refusal(json!({"kind":"database_update","connection":4,"slug":"shop","fields":{"password":"fixture"}}),
        409, "database.server_connection_managed",
        "Create a new managed connection and move its consumers instead of changing its identity or credentials.").await;
}

#[tokio::test]
async fn destroy_attached_connection() {
    refusal(
        json!({"kind":"database_destroy","slug":"shop"}),
        409,
        "database.connection_attached",
        "Detach Database connection [shop] from every Instance before removing it.",
    )
    .await;
}

#[tokio::test]
async fn query_write_without_flag() {
    refusal(
        json!({"kind":"database_sql","slug":"shop","connection":4,
        "input":{"action":"read","sql":"UPDATE items SET quantity = 1"}}),
        422,
        "database.write_required",
        "Write SQL requires the write flag.",
    )
    .await;
}

#[tokio::test]
async fn import_into_sqlite() {
    refusal(
        json!({"kind":"database_sql","slug":"local","connection":5,
        "input":{"action":"import","file":"/tmp/fixture.sql"}}),
        422,
        "database.import_unsupported",
        "The connection is not a MySQL or PostgreSQL database on an active Database server.",
    )
    .await;
}

#[tokio::test]
async fn create_server_on_unsupported_platform() {
    refusal(
        json!({"kind":"database_server_create","input":{"slug":"new","node_id":2}}),
        422,
        "process.platform_unsupported",
        "Processes are not supported on [macos] nodes yet.",
    )
    .await;
}

#[tokio::test]
async fn update_sql_server_to_require_password() {
    refusal(
        json!({"kind":"database_server_close","server":3,"slug":"sql"}),
        422,
        "database.driver_unsupported",
        "Only a redis server can close its default user.",
    )
    .await;
}

#[tokio::test]
async fn destroy_server_with_connections() {
    refusal(
        json!({"kind":"database_server_destroy","slug":"sql"}),
        409,
        "database.server_in_use",
        "The server still holds databases. Destroy their connections first.",
    )
    .await;
}

#[tokio::test]
async fn create_user_during_unfinished_removal() {
    refusal(
        json!({"kind":"database_user_create","slug":"shop","connection":4,
        "input":{"username":"reader","password":"fixture","read_only":true}}),
        409,
        "database.server_in_use",
        "Database removal is unfinished on this server.",
    )
    .await;
}

#[tokio::test]
async fn registration_reports_missing_node_and_both_port_rules() {
    refusal_with_details(
        json!({"kind":"database_create","fields":{"slug":"BAD","driver":"redis","node_id":999,"port":-0.5}}),
        422, "validation.failed", "The request data is invalid.",
        json!({"slug":["The slug field format is invalid."], "node_id":["The selected node id is invalid."],
            "port":["The port field must be an integer.", "The port field must be at least 1."]})
    ).await;
}

#[tokio::test]
async fn server_create_accepts_blank_port_before_checking_platform() {
    refusal(
        json!({"kind":"database_server_create","input":{"slug":"new","node_id":2,"port":""}}),
        422,
        "process.platform_unsupported",
        "Processes are not supported on [macos] nodes yet.",
    )
    .await;
}

#[tokio::test]
async fn connection_update_lists_driver_before_port() {
    refusal_with_details(
        json!({"kind":"database_update","connection":4,"slug":"shop","fields":{"port":0,"driver":"bad"}}),
        422, "validation.failed", "The request data is invalid.",
        json!({"driver":["The selected driver is invalid."], "port":["The port field must be at least 1."]}),
    ).await;
}
