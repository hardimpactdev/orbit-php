use std::{net::SocketAddr, time::Duration};

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Replay},
    engine,
    public_http::{self, CommandAudit},
};

use super::super::alias_intents::container;

const KIND: &str = "instance.mail_update";
const COMMAND: &str = "instance:mail:update";
const BUDGET_SECONDS: i64 = 120;

pub(crate) async fn from_gateway(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(instance): Path<i64>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request = activity_http::request_id(&headers);
    let response =
        laravel::task::spawn(run(peer, instance, uri, headers, bytes, request.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            COMMAND,
            &request,
            Err(engine::fail("mail admission task failed")),
        )
    })
}

async fn run(
    peer: SocketAddr,
    instance: i64,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    request: String,
) -> Response {
    let (answer, node) = match relay(peer, instance, &headers, &bytes, &request).await {
        Ok(result) => result,
        Err(failure) => {
            public_http::report_failure(
                &request,
                COMMAND,
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                Some(&failure),
            );
            (
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                ),
                None,
            )
        }
    };
    let (status, body, _) = answer;
    if status.is_success() {
        match CommandAudit::start(COMMAND, &request, peer, &uri, &json!({})).await {
            Ok(audit) => {
                if let Err(error) = audit.finish(node, status.as_u16(), &body).await {
                    tracing::error!(instance, %error, "Mail update Activity completion failed");
                }
            }
            Err(error) => tracing::error!(instance, %error, "Mail update Activity insert failed"),
        }
    }
    activity_http::respond(status, &request, body)
}

async fn relay(
    peer: SocketAddr,
    instance: i64,
    headers: &HeaderMap,
    bytes: &[u8],
    request: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok((answer, None)),
    };
    let mut tx = gateway_db()?.begin().await?;
    let Some(node) = owning_node(&mut tx, instance).await? else {
        return Ok((missing(), None));
    };
    if let Some(answer) = access(&caller, node).await? {
        return Ok((answer, Some(node)));
    }
    tx.rollback().await?;
    let key = match public_http::idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok((answer, Some(node))),
    };
    let replay = key.map(|key| Replay {
        key: key.to_owned(),
        fingerprint: public_http::operation_fingerprint_preserving_fractions(
            None,
            &json!({"instance": instance}).to_string(),
            bytes,
        ),
    });
    let answer = if crate::worker_rpc::public_listener() {
        credential_admission::send(&credential_admission::Request {
            request_id: request.to_owned(),
            caller: caller.id,
            replay,
            operation: credential_admission::Operation::InstanceMailUpdate { instance },
        })
        .await
        .unwrap_or_else(unavailable)
    } else {
        commit(request, caller.id, replay, instance).await?
    };
    Ok((answer, Some(node)))
}

async fn owning_node(tx: &mut AnyTransaction<'_>, instance: i64) -> laravel::Result<Option<i64>> {
    tx.query("select node_id from instances where id=?")
        .bind(instance)
        .scalar()
        .await
}

async fn access(caller: &activity_http::NodeRow, node: i64) -> laravel::Result<Option<Answer>> {
    if activity_http::allows_serving(caller.id, node).await? {
        return Ok(None);
    }
    let serving = gateway_db()?
        .query("select name from nodes where id=?")
        .bind(node)
        .scalar::<String>()
        .await?;
    Ok(Some(error(
        StatusCode::FORBIDDEN,
        "node_access.required",
        "Node access is required.",
        json!({"consumer_node":{"id":caller.id,"name":caller.name}, "serving_node":{"id":node,"name":serving}}),
    )))
}

fn conflict(code: &'static str, message: &'static str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!({}))
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "The Instance does not exist.",
        json!({}),
    )
}

fn unavailable() -> Answer {
    conflict(
        "instance.executor_unavailable",
        "The Node cannot run mail update on its executor.",
    )
}

fn inactive() -> Answer {
    conflict(
        "process.target_inactive",
        "The container is stopped; mail update does not start it.",
    )
}

#[derive(laravel::db::FromRow)]
struct Placement {
    name: Option<String>,
    project: Option<String>,
    power: Option<String>,
    bridge: Option<String>,
    status: String,
    development: i64,
    php_version: Option<String>,
    project_type: String,
    root: Option<String>,
}

async fn placement(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
) -> laravel::Result<Option<Placement>> {
    tx.query("select r.container_name as name,r.incus_project as project,r.power_state as power,
            n.instance_bridge as bridge,i.status,
            case when exists(select 1 from node_roles where node_id=n.id and role='app-prod') then 0
                 when exists(select 1 from node_roles where node_id=n.id and role='app-dev') then 1
                 when coalesce(json_extract(n.settings,'$.ci.places'),0)>0 and exists(
                    select 1 from node_roles where node_id=n.id and role='ci-runner' and status<>'removing') then 1
                 else 0 end as development,
            p.php_version,p.type as project_type,coalesce(i.root,p.root) as root
        from instances i join nodes n on i.node_id=n.id join projects p on i.project_id=p.id
        left join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
        where i.id=? and i.node_id=?")
        .bind(instance).bind(node).select_one_as().await
}

async fn executor_guest(node: i64, project: &str, name: &str) -> Result<Value, Answer> {
    const ACTIONS: &[&str] = &[
        "account.read",
        "dotenv.ensure",
        "file.ensure",
        "file.read",
        "incus.acl.ensure",
        "incus.acl.read",
        "incus.bridge_endpoint.ensure",
        "incus.instance.read",
        "laravel.config.clear",
        "systemd.manager.ensure",
        "systemd.unit.ensure",
        "systemd.unit.read",
        "tcp.listen.read",
    ];
    const FEATURES: &[&str] = &[
        "account.read_guest_memberships",
        "dotenv.ensure_guest_revision",
        "file.read_guest_prefix",
        "file.read_content",
        "file.ensure.guest_path_guard",
        "file.ensure.path_guard",
        "incus.acl.ensure_etag",
        "incus.instance.read_expanded",
        "incus.instance.read_last_used_at",
        "systemd.manager.ensure_force_at",
        "systemd.unit.ensure_at",
        "systemd.unit.ensure_try_restart_at",
        "systemd.unit.ensure_preserve_enabled",
        "systemd.unit.ensure_expected_identity",
        "systemd.unit.ensure_reset_failed",
        "systemd.unit.read_effective",
        "systemd.unit.read_unit_drop_ins",
        "tcp.listen.read_guest_init",
    ];
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let report = engine::node_report(node).await?;
        let listed = |field: &str, value: &str| report[field].as_array().is_some_and(|have| have.contains(&json!(value)));
        if !ACTIONS.iter().all(|action| listed("actions", action) && listed("node_targets", action))
            || !FEATURES.iter().all(|feature| listed("features", feature))
        {
            return Ok(None);
        }
        let line = engine::request_read(node, node, "mail-guest", "incus.instance.read",
            json!({"project":project,"name":name,"expanded":true,"last_used_at":true,"timeout_seconds":3})).await?;
        Ok::<_, laravel::Error>(line.filter(|line| line["status"] == "output")
            .and_then(|line| serde_json::from_str::<Value>(line["stdout"].as_str()?).ok()))
    }).await;
    let Ok(Ok(Some(guest))) = result else {
        return Err(unavailable());
    };
    if guest["state"] != "present" || guest["type"] != "container" || guest["status"] != "Running" {
        return Err(inactive());
    }
    let uuid = guest["config"]["volatile.uuid"]
        .as_str()
        .filter(|uuid| uuid::Uuid::parse_str(uuid).is_ok());
    let last = guest["last_used_at"].as_str();
    let (Some(uuid), Some(last)) = (uuid, last) else {
        return Err(unavailable());
    };
    Ok(json!({"uuid": uuid, "last_used_at": last}))
}

pub(crate) async fn commit(
    request: &str,
    caller: i64,
    replay: Option<Replay>,
    instance: i64,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence=sequence where 0")
        .statement()
        .await?;
    let Some(caller) = tx
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<activity_http::NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
            json!({}),
        ));
    };
    let Some(node) = owning_node(&mut tx, instance).await? else {
        return Ok(missing());
    };
    if let Some(answer) = access(&caller, node).await? {
        return Ok(answer);
    }
    if let Some(replay) = &replay
        && let Some(answer) = public_http::replay_operation_answer(
            &mut tx,
            KIND,
            &replay.key,
            &replay.fingerprint,
            request,
        )
        .await?
    {
        return Ok(answer);
    }
    let Some(row) = placement(&mut tx, instance, node).await? else {
        return Ok(missing());
    };
    let (Some(name), Some(project)) = (&row.name, &row.project) else {
        return Ok(conflict(
            "operation.kind_unavailable",
            "Mail update requires a container Instance.",
        ));
    };
    let endpoint = if row.development == 1 {
        match container::development_mail_endpoint(&mut tx, node, row.bridge.as_deref()).await? {
            Ok(endpoint) => endpoint,
            Err(answer) => return Ok(answer),
        }
    } else {
        None
    };
    let (Some(endpoint), Some(bridge)) = (endpoint, row.bridge.as_deref()) else {
        return Ok(conflict(
            "instance.host_unavailable",
            "This placement has no development Mailpit endpoint.",
        ));
    };
    let process_busy = tx.query("select 1 from operations where target_type='process'
            and target_id in (select id from processes where owner_id=? and owner_type in ('instance','App\\Models\\Instance'))
            and status not in ('succeeded','failed','cancelled','interrupted') limit 1")
        .bind(instance).scalar::<i64>().await?.is_some();
    if row.status != "active" || process_busy {
        return Ok(conflict(
            "instance.lifecycle_busy",
            "The Instance has unfinished lifecycle work.",
        ));
    }
    if row.power.as_deref() != Some("running") {
        return Ok(inactive());
    }
    let fence = format!("instance:{instance}");
    if tx
        .query("select 1 from operations where lock_key=? limit 1")
        .bind(&fence)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(conflict(
            "operation.target_busy",
            "Another Operation owns this Instance.",
        ));
    }
    let identity = match executor_guest(node, project, name).await {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    let units = refresh_units_for(&mut tx, instance, &row).await?;
    let mut input = container::mail_intent(
        name,
        project,
        bridge,
        &endpoint,
        row.root.as_deref(),
        row.php_version.as_deref(),
        units,
    )?;
    input["instance_id"] = json!(instance);
    input["container"]["identity"] = identity;

    let now = engine::now();
    let at = engine::now_ms();
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
         request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'instance',?,?,?,'[]','queued',1,0,?,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(instance).bind(node).bind(input.to_string()).bind(format!("node:{}", caller.id)).bind(request)
        .bind(replay.as_ref().map(|value| &value.key)).bind(replay.as_ref().map(|value| &value.fingerprint))
        .bind(&fence).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| engine::fail("instance.mail_operation_missing"))?;
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":at,"budget_seconds":BUDGET_SECONDS,
        "deadline_ms":at+BUDGET_SECONDS*1000,"receipt_plan":{"kind":KIND,"fence":fence,"dynamic":true,"steps":{}},
    }});
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = public_http::accepted_operation(&mut tx, id, false, request).await?;
    crate::credential_admission::commit(tx).await?;
    drop(writer);
    if engine::publish_start(id).await.is_err() {
        tracing::warn!(operation = id, "Mail update start remains pending");
    }
    Ok(answer)
}

#[derive(laravel::db::FromRow)]
struct Process {
    id: i64,
    name: String,
    runtime_config: String,
}

async fn refresh_units_for(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    row: &Placement,
) -> laravel::Result<Vec<String>> {
    let mut units = Vec::new();
    if matches!(row.project_type.as_str(), "laravel-app" | "symfony-app")
        && row.php_version.is_some()
    {
        units.push("orbit-frankenphp.service".into());
    }
    let rows = tx
        .query(
            "select id,name,runtime_config from processes
            where owner_id=? and owner_type in ('instance','App\\Models\\Instance')
              and runtime='systemd' and status='active' and desired_state='running' order by id",
        )
        .bind(instance)
        .select_as::<Process>()
        .await?;
    for process in rows {
        let configuration: Value = serde_json::from_str(&process.runtime_config)?;
        if let Some(command) = configuration["command"]
            .as_array()
            .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
            && php_worker(&command)
        {
            units.push(format!(
                "orbit-process-{}-{}.service",
                process.id, process.name
            ));
        }
    }
    Ok(units)
}

fn php_worker(argv: &[&str]) -> bool {
    let mut command = argv.iter().copied();
    if argv.first() == Some(&"/usr/bin/env") {
        command.next();
        let mut options = true;
        while let Some(argument) = command.next() {
            if let Some((name, _)) = argument.split_once('=')
                && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                continue;
            }
            if options && argument == "--" {
                options = false;
                continue;
            }
            if options && (argument == "-i" || argument.starts_with("--unset=")) {
                continue;
            }
            if options && argument == "-u" && command.next().is_some() {
                continue;
            }
            if options && argument.starts_with('-') {
                return false;
            }
            return artisan_worker(argument, command.next(), command.next());
        }
        false
    } else {
        command
            .next()
            .is_some_and(|php| artisan_worker(php, command.next(), command.next()))
    }
}

fn artisan_worker(php: &str, script: Option<&str>, subcommand: Option<&str>) -> bool {
    let php = basename(php).strip_prefix("php").is_some_and(|rest| {
        rest.is_empty()
            || rest.split_once('.').is_some_and(|(major, minor)| {
                [major, minor]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            })
    });
    php && script.map(basename) == Some("artisan")
        && matches!(subcommand, Some("queue:work" | "queue:listen" | "horizon"))
}

fn basename(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::php_worker;

    #[test]
    fn refreshes_only_php_artisan_workers_and_understood_env_wrappers() {
        for command in [
            vec!["php", "artisan", "queue:work"],
            vec!["/opt/php8.5", "/srv/workspace/artisan", "horizon"],
            vec![
                "/usr/bin/env",
                "-i",
                "-u",
                "OLD",
                "--unset=OTHER",
                "X=y",
                "--",
                "php8.4",
                "artisan",
                "queue:listen",
            ],
        ] {
            assert!(php_worker(&command), "{command:?}");
        }
        for command in [
            vec![],
            vec!["php", "artisan", "schedule:work"],
            vec!["node", "artisan", "queue:work"],
            vec!["/usr/bin/env", "-S", "php", "artisan", "queue:work"],
            vec!["/usr/bin/env", "-u", "php", "artisan", "queue:work"],
            vec!["php8", "artisan", "queue:work"],
        ] {
            assert!(!php_worker(&command), "{command:?}");
        }
    }
}
