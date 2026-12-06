//! Conn launch admission. PHP continues to coordinate the admitted launch and its children.
pub(super) mod control;
use super::readiness;
mod input;
mod settlement;
mod snapshot;

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde_json::json;

use crate::activity_http::{
    Answer, NodeRow, active_peer, allows_serving, error, gateway_db, request_id, respond,
};
use crate::credential_admission::{self, conn};
use input::{Input, Target};

const KIND: &str = "conn.launch";
const CHILDREN: &str = r#"{"conn.launch_inspect":1,"conn.launch_dispatch":1,"instance.create":1,"instance.wake":1,"instance.start":1,"instance.complete":1,"instance.sleep":1,"instance.destroy":1}"#;

/// The Instance family owns the checks for admitting a new clone from a Project default.
trait InstanceAdmission {
    fn ready_default(
        &self,
        tx: &mut AnyTransaction<'_>,
        caller: &NodeRow,
        project: i64,
    ) -> impl Future<Output = laravel::Result<Result<Instance, Answer>>> + Send;

    /// Render the effective development unit for a retry of the failed completion.
    fn development_retry_unit(
        &self,
        tx: &mut AnyTransaction<'_>,
        instance: i64,
        process: i64,
        definition: &str,
    ) -> impl Future<Output = laravel::Result<Option<serde_json::Value>>> + Send;
}

struct SharedInstanceAdmission<'a> {
    caller: i64,
    request_id: &'a str,
}

impl InstanceAdmission for SharedInstanceAdmission<'_> {
    async fn ready_default(
        &self,
        tx: &mut AnyTransaction<'_>,
        caller: &NodeRow,
        project: i64,
    ) -> laravel::Result<Result<Instance, Answer>> {
        #[derive(laravel::db::FromRow)]
        struct Reachable {
            id: i64,
        }
        let unrestricted =
            super::gateway_authority(caller.id, super::active_gateway().await?).await?;
        let reachable = tx
            .query(
                "select id from nodes where ? or id in (
                select serving_node_id from node_access where consumer_node_id = ?
            )",
            )
            .bind(unrestricted)
            .bind(caller.id)
            .select_as::<Reachable>()
            .await?
            .into_iter()
            .map(|node| node.id)
            .collect::<Vec<_>>();
        let ready =
            crate::families::instance::admission::default_for_conn(tx, project, &reachable).await?;
        let ready = match ready {
            Ok(ready) => ready,
            Err(answer) => return Ok(Err(answer)),
        };
        if let Some(refusal) = readiness::qualify(tx, project, ready.node_id).await? {
            return Ok(Err(refusal));
        }
        Ok(Ok(Instance {
            id: ready.instance_id,
            node_id: ready.node_id,
        }))
    }

    async fn development_retry_unit(
        &self,
        _tx: &mut AnyTransaction<'_>,
        instance: i64,
        process: i64,
        definition: &str,
    ) -> laravel::Result<Option<serde_json::Value>> {
        let answer = credential_admission::send(&credential_admission::Request {
            request_id: self.request_id.to_owned(),
            caller: self.caller,
            replay: None,
            operation: credential_admission::Operation::Conn {
                input: conn::Request::DevelopmentRetryUnit {
                    instance,
                    process,
                    definition: definition.to_owned(),
                },
            },
        })
        .await;
        match answer {
            Some((StatusCode::OK, body, _)) => {
                Ok(body.get("unit").filter(|unit| unit.is_object()).cloned())
            }
            _ => Err(laravel::abort_with(503, "conn.gateway_unavailable")),
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Instance {
    id: i64,
    node_id: i64,
}

struct Sealed {
    request: String,
    fingerprint: String,
}

pub(super) async fn create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    if let Err((status, body, _)) = crate::public_http::parse_body(&headers, &bytes) {
        return respond(status, &request_id, body);
    }
    // Launch submission deliberately excludes command Activity, including refusals.
    let answer = match prepare(peer, &headers, &bytes, &request_id).await {
        Ok(answer) => answer,
        Err(_) => {
            tracing::error!(%request_id, "Conn launch admission failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    };
    respond(answer.0, &request_id, answer.1)
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    bytes: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if !super::enabled().await? {
        return Ok(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The conn extension is disabled.",
            json!({}),
        ));
    }
    let input = match input::parse(headers, bytes) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let profile = gateway_db()?
        .query("select conn_profile_id from conn_profile_bindings where node_id = ?")
        .bind(caller.id)
        .scalar::<i64>()
        .await?;
    if caller.id != input.caller || profile != Some(input.profile) {
        return Ok(scope_changed());
    }
    if !super::collection_access(caller.id, super::active_gateway().await?).await? {
        return Ok(access());
    }
    let Some(answer) = credential_admission::send(&credential_admission::Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay: None,
        operation: credential_admission::Operation::Conn {
            input: conn::Request::SealLaunch {
                private_request: input.private_request.clone(),
            },
        },
    })
    .await
    else {
        return Ok(unavailable());
    };
    let Some((request, fingerprint)) = answer.1["request"]
        .as_str()
        .zip(answer.1["fingerprint"].as_str())
        .filter(|_| answer.0 == StatusCode::OK)
    else {
        return Ok(unavailable());
    };
    let mut created = None;
    let answer = record(
        peer,
        &caller,
        input,
        Sealed {
            request: request.to_owned(),
            fingerprint: fingerprint.to_owned(),
        },
        request_id,
        &SharedInstanceAdmission {
            caller: caller.id,
            request_id,
        },
        &mut created,
    )
    .await?;
    if let Some(id) = created
        && !tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::engine::publish_start(id),
        )
        .await
        .is_ok_and(|result| result.is_ok())
    {
        tracing::warn!(operation = id, "Conn launch reconciliation wake failed");
    }
    Ok(answer)
}

async fn record(
    peer: SocketAddr,
    caller: &NodeRow,
    input: Input,
    sealed: Sealed,
    request_id: &str,
    readiness: &impl InstanceAdmission,
    created: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let key = format!("node:{}:{}", caller.id, input.launch);
    let mut tx = gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    let active = tx
        .query("select id from nodes where id = ? and wireguard_ip = ? and status = 'active'")
        .bind(caller.id)
        .bind(peer.ip().to_canonical().to_string())
        .scalar::<i64>()
        .await?;
    if active.is_none() {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
            json!({}),
        ));
    }
    let profile = tx
        .query("select conn_profile_id from conn_profile_bindings where node_id = ?")
        .bind(caller.id)
        .scalar::<i64>()
        .await?;
    if profile != Some(input.profile) {
        return Ok(scope_changed());
    }

    #[derive(laravel::db::FromRow)]
    struct Saved {
        id: i64,
        target_id: i64,
        node_id: Option<i64>,
        idempotency_fingerprint: Option<String>,
    }
    if let Some(saved) = tx
        .query(
            "select id, target_id, node_id, idempotency_fingerprint from operations
        where kind = ? and idempotency_key = ?",
        )
        .bind(KIND)
        .bind(&key)
        .select_one_as::<Saved>()
        .await?
    {
        if saved.target_id != input.profile {
            return Ok(scope_changed());
        }
        let Some(node) = saved.node_id else {
            return Ok(access());
        };
        if !allows_serving(caller.id, node).await? {
            return Ok(access());
        }
        if saved.idempotency_fingerprint.as_deref() != Some(&sealed.fingerprint) {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.",
                json!({}),
            ));
        }
        let answer = snapshot::response(&mut tx, saved.id, request_id, readiness).await?;
        tx.commit().await?;
        return Ok(answer);
    }

    if input.model_selection_bytes > 16_384 {
        return Ok(input::validation(
            json!({"model_selection": ["The encoded model selection is too large."]}),
        ));
    }
    if let Some(workspace) = &input.workspace {
        let known = tx.query("select 1 from conn_profiles, json_each(settings,'$.workspaces') workspace
            where conn_profiles.id = ? and json_type(workspace.value,'$.id') = 'text' and json_extract(workspace.value,'$.id') = ? limit 1")
            .bind(input.profile).bind(workspace).scalar::<i64>().await?;
        if known.is_none() {
            return Ok(input::validation(
                json!({"workspace_id": ["The workspace does not belong to the current Conn profile."]}),
            ));
        }
    }
    #[derive(laravel::db::FromRow)]
    struct Project {
        default_branch: Option<String>,
    }
    let Some(project) = tx
        .query("select default_branch from projects where id = ?")
        .bind(input.project)
        .select_one_as::<Project>()
        .await?
    else {
        return Ok(super::missing());
    };
    let mut operation_input = json!({
        "launch_id": input.launch, "project_id": input.project, "workspace_id": input.workspace,
        "caller_node_id": caller.id, "source": input.source,
    });
    let mut state = json!({"launch_phase": "preparing"});
    let instance = match input.target {
        Target::Existing(id) => {
            let Some(instance) = tx
                .query(
                    "select i.id, n.id as node_id from instances i join nodes n on i.node_id = n.id
                where i.project_id = ? and i.id = ?",
                )
                .bind(input.project)
                .bind(id)
                .select_one_as::<Instance>()
                .await?
            else {
                return Ok(super::missing());
            };
            if !allows_serving(caller.id, instance.node_id).await? {
                return Ok(access());
            }
            let registered = tx.query("select i.id from instances i join conn_environments e on e.instance_id = i.id and e.node_id = i.node_id
                where i.id = ? and i.status <> 'removing' limit 1").bind(id).scalar::<i64>().await?;
            if registered.is_none() {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "conn.launch_target_unavailable",
                    "The Instance has no available registered Conn environment.",
                    json!({}),
                ));
            }
            let server = tx
                .query("select container_server from instance_runtimes where instance_id = ? and node_id = ?")
                .bind(instance.id)
                .bind(instance.node_id)
                .scalar::<String>()
                .await?;
            if server.as_deref() == Some("conn")
                && let Some(socket) =
                    settlement::socket(instance.node_id, &input.private_request).await
            {
                state["launch_settlement_socket"] = json!(socket);
            }
            operation_input["target_kind"] = json!("existing");
            operation_input["instance_id"] = json!(instance.id);
            instance
        }
        Target::New(name) => {
            let instance = match readiness
                .ready_default(&mut tx, caller, input.project)
                .await?
            {
                Ok(instance) => instance,
                Err(answer) => return Ok(answer),
            };
            if name == "default" || project.default_branch.as_deref() == Some(&name) {
                return Ok(input::validation(json!({
                    "target.name": ["A launch needs a clone name, not the default Instance."]
                })));
            }
            let taken = tx
                .query("select id from instances where project_id = ? and name = ?")
                .bind(input.project)
                .bind(&name)
                .scalar::<i64>()
                .await?;
            if taken.is_some() {
                return Ok(error(
                    StatusCode::CONFLICT,
                    "instance.name_taken",
                    "That Instance name is already in use in this Project.",
                    json!({}),
                ));
            }
            operation_input["target_kind"] = json!("new");
            operation_input["default_instance_id"] = json!(instance.id);
            operation_input["target_name"] = json!(name);
            instance
        }
    };

    let now = crate::engine::now();
    let inserted = tx.query("insert into operations (operation_version, child_versions, kind, target_type, target_id, node_id,
        input, state, status, sequence, attempts, triggered_by, request_id, idempotency_key,
        idempotency_fingerprint, created_at, updated_at)
        values (1, ?, ?, 'conn_profile', ?, ?, ?, ?, 'queued', 2, 0, ?, ?, ?, ?, ?, ?) returning id")
        .bind(CHILDREN).bind(KIND).bind(input.profile).bind(instance.node_id).bind(operation_input.to_string()).bind(state.to_string())
        .bind(format!("node:{}", caller.id)).bind(request_id.to_owned()).bind(key).bind(sealed.fingerprint)
        .bind(&now).bind(&now).insert_returning_id().await;
    let id = match inserted {
        Ok(Some(id)) => id,
        Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
            return Ok(error(
                StatusCode::CONFLICT,
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
                json!({}),
            ));
        }
        Err(reason) => return Err(reason),
        Ok(None) => return Err(std::io::Error::other("Conn launch insert returned no ID").into()),
    };
    tx.query("insert into conn_launch_intents (operation_id, request) values (?, ?)")
        .bind(id)
        .bind(sealed.request)
        .statement()
        .await?;
    let answer = snapshot::response(&mut tx, id, request_id, readiness).await?;
    tx.commit().await?;
    *created = Some(id);
    Ok(answer)
}

fn scope_changed() -> Answer {
    error(
        StatusCode::CONFLICT,
        "conn.launch_scope_changed",
        "The device or its Conn profile has changed.",
        json!({}),
    )
}

fn access() -> Answer {
    error(
        StatusCode::FORBIDDEN,
        "node_access.required",
        "Node access is required.",
        json!({}),
    )
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "conn.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ReadyDefault {
        calls: AtomicUsize,
    }

    impl InstanceAdmission for ReadyDefault {
        async fn ready_default(
            &self,
            _: &mut AnyTransaction<'_>,
            caller: &NodeRow,
            project: i64,
        ) -> laravel::Result<Result<Instance, Answer>> {
            assert_eq!(caller.id, 17);
            assert_eq!(project, 2);
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(Ok(Instance { id: 3, node_id: 17 }))
        }

        async fn development_retry_unit(
            &self,
            _tx: &mut AnyTransaction<'_>,
            _instance: i64,
            _process: i64,
            _definition: &str,
        ) -> laravel::Result<Option<serde_json::Value>> {
            Ok(Some(
                json!({"id": 8, "name": "orbit-web.service", "content": "updated unit"}),
            ))
        }
    }

    #[tokio::test]
    async fn new_launch_uses_instance_readiness_and_replays_without_activity() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "insert into nodes values (17,'device','10.44.0.17','active')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (17,'gateway','active')",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table projects (id integer primary key, default_branch text)",
                "insert into projects values (2, 'main')",
                "create table instances (id integer primary key, project_id integer, name text, node_id integer, status text)",
                "insert into instances values (4,2,'owned-clone',17,'source_resolved')",
                "create table conn_environments (id integer primary key, instance_id integer, node_id integer, environment_id text)",
                "insert into conn_environments values (3,4,17,'owned-environment')",
                "create table processes (id integer primary key, owner_type text, owner_id integer, status text, source_definition_id text)",
                "insert into processes values (8,'instance',4,'failed','875bda62-dc3d-4706-89f2-4a855d35bd43')",
                "create table process_definitions (id text primary key, project_id integer, environments text)",
                "insert into process_definitions values ('875bda62-dc3d-4706-89f2-4a855d35bd43',2,'[\"development\"]')",
                "create table conn_profile_bindings (node_id integer, conn_profile_id integer)",
                "insert into conn_profile_bindings values (17,6)",
                "create table operations (id integer primary key, operation_version integer, child_versions text, kind text,
                    target_type text, target_id integer, node_id integer, input text, state text, status text, sequence integer,
                    attempts integer, triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text,
                    created_at text, updated_at text, started_at text, finished_at text, current_step text, failed_step text,
                    error_code text, result text, cancel_requested_at text)",
                "create table conn_launch_intents (operation_id integer primary key, request text)",
                "create table activity_log (id integer primary key)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut headers = HeaderMap::new();
            headers.insert("idempotency-key", "1afb1368-dd62-4824-9408-c60df1216451".parse().unwrap());
            let bytes = br#"{"expected_profile_id":6,"expected_node_id":17,"project_id":2,"prompt":"first message",
                "target":{"kind":"new","name":"new-thread"},"source":"mobile",
                "command_id":"1afb1368-dd62-4824-9408-c60df1216452","thread_id":"1afb1368-dd62-4824-9408-c60df1216453",
                "message_id":"1afb1368-dd62-4824-9408-c60df1216454"}"#;
            let readiness = ReadyDefault {calls: AtomicUsize::new(0)};
            let caller = NodeRow {id: 17, name: "device".into()};
            let peer = "10.44.0.17:0".parse().unwrap();
            let admit = |fingerprint: &str| {
                let mut created = None;
                let fingerprint = fingerprint.to_owned();
                let readiness = &readiness;
                let caller = &caller;
                let headers = &headers;
                async move {
                let answer = record(peer, caller, input::parse(headers, bytes).unwrap(),
                    Sealed {request: "test ciphertext".into(), fingerprint},
                    "11111111-2222-4333-8444-555555555555", readiness, &mut created).await?;
                    Ok::<_, laravel::Error>((answer, created))
                }
            };
            let ((status, first, _), created) = admit("fingerprint").await?;
            assert_eq!(created, first["data"]["id"].as_i64());
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(first["data"]["phase"], "preparing");
            assert_eq!(first["data"]["instance_id"], serde_json::Value::Null);
            assert_eq!(first["data"]["profile_id"], 6);
            assert_eq!(first["data"]["target_node_id"], 17);
            assert_eq!(first["data"]["stages"]["first_message"]["status"], "pending");
            assert_eq!(first["data"]["actions"]["cancel"]["available"], true);
            let ((_, replay, _), created) = admit("fingerprint").await?;
            assert_eq!(replay, first);
            assert_eq!(created, None);
            assert_eq!(admit("different").await?.0.0, StatusCode::CONFLICT);
            assert_eq!(readiness.calls.load(Ordering::Relaxed), 1);
            let mut default_name = input::parse(&headers, bytes).unwrap();
            default_name.launch = "1afb1368-dd62-4824-9408-c60df1216455".into();
            default_name.target = Target::New("main".into());
            let (status, refusal, _) = record(peer, &caller, default_name,
                Sealed {request: "test ciphertext".into(), fingerprint: "other".into()},
                "11111111-2222-4333-8444-555555555555", &readiness, &mut None).await?;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(refusal.to_string().contains("A launch needs a clone name"));
            assert_eq!(readiness.calls.load(Ordering::Relaxed), 2);
            assert_eq!(db.query("select count(*) from operations").scalar::<i64>().await?, Some(1));
            assert_eq!(db.query("select count(*) from conn_launch_intents").scalar::<i64>().await?, Some(1));
            assert_eq!(db.query("select count(*) from activity_log").scalar::<i64>().await?, Some(0));
            let stored: String = db.query("select input from operations").scalar().await?.unwrap();
            assert!(!stored.contains("first message"));
            db.query(r#"insert into operations (id, kind, target_type, target_id, node_id, input, status, sequence, attempts, result)
                values (8,'instance.create','instance',4,17,'{}','succeeded',2,1,'{"t3":{"environment_id":"owned-environment"}}'),
                (9,'instance.wake','instance',4,24,'{}','failed',2,1,null),
                (10,'instance.complete','instance',4,17,
                '{"direct_provisioning":{"container":{"processes":[{"id":8,"name":"orbit-web.service","content":"failed unit"}]}}}',
                'failed',2,1,'{"process_failure":{"process_id":8},"recovery":{"retry":{"requires":"project_process_definition"}}}')"#)
                .statement().await?;
            db.query(r#"update operations set status = 'succeeded', state =
                '{"launch_phase":"ready","launch_instance_id":4,"launch_children":{"create_operation_id":{"id":8},
                "wake_operation_id":{"id":9},"completion_operation_id":{"id":10}}}' where id = 1"#).statement().await?;
            let ((_, updated, _), created) = admit("fingerprint").await?;
            assert_eq!(created, None);
            assert_eq!(updated["data"]["stages"]["workspace_server"]["status"], "succeeded");
            assert_eq!(updated["data"]["stages"]["application_preview"]["status"], "failed");
            assert_eq!(updated["data"]["actions"]["retry_application"]["available"], true);
            db.query("update operations set input = json_set(input, '$.direct_provisioning.container.processes[0].content', 'updated unit') where id = 10")
                .statement().await?;
            let ((_, unchanged, _), _) = admit("fingerprint").await?;
            assert_eq!(unchanged["data"]["actions"]["retry_application"]["requires"], "project_process_definition");
            db.query("update processes set status = 'removing' where id = 8").statement().await?;
            let ((_, removed, _), _) = admit("fingerprint").await?;
            assert_eq!(removed["data"]["actions"]["retry_application"]["available"], true);

            Ok(())
        }).await
    }
}
