mod dns_readback;
mod publication;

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
    engine::{self, StepRow},
    public_http::{self, CommandAudit},
    route_engine, route_publication,
    worker_rpc::BusRequest,
};

pub(crate) const KIND: &str = "analytics.disable";
const COMMAND: &str = "instance:analytics:disable";
crate::families::engine_handler!(crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(engine::advance_core(id, deadline)),
    on_receipt: |node, line| Box::pin(engine::on_receipt_core(node, line)),
});
crate::firewall_notices::activity_command!("instance:analytics:disable");

pub(super) async fn disable(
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
            Err(engine::fail("analytics admission task failed")),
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
    let audit = match CommandAudit::start(COMMAND, &request, peer, &uri, &json!({})).await {
        Ok(audit) => audit,
        Err(failure) => return activity_http::gateway_response(COMMAND, &request, Err(failure)),
    };
    let (answer, node) = match admit(peer, instance, &headers, &bytes, &request).await {
        Ok(result) => result,
        Err(failure) => {
            tracing::warn!(instance, %failure, "Analytics disable admission failed");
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
    if audit.finish(node, status.as_u16(), &body).await.is_err() {
        tracing::error!(instance, "Analytics disable Activity completion failed");
    }
    activity_http::respond(status, &request, body)
}

fn conflict(code: &'static str, message: &'static str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!({}))
}

fn busy() -> Answer {
    conflict(
        "operation.target_busy",
        "Another Operation owns the Instance analytics or a publication Node.",
    )
}

fn unavailable() -> Answer {
    conflict(
        "analytics.executor_unavailable",
        "A publication Node cannot run this withdrawal. Converge the Node and try again.",
    )
}

fn missing_instance() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "The Instance does not exist.",
        json!({}),
    )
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

async fn occupied(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    fence: &str,
    nodes: &publication::Inventory,
) -> laravel::Result<bool> {
    let active = tx.query("select id from operations where status in ('queued','running','waiting')
        and (lock_key=? or (target_type='instance' and target_id=? and kind in ('analytics.enable','analytics.disable'))) limit 1")
        .bind(fence).bind(instance).scalar::<i64>().await?;
    if active.is_some() {
        return Ok(true);
    }
    for node in nodes.participants() {
        if route_publication::held(tx, node).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn executor_ready(node: i64, needs_leaf: bool, dns: bool, caddy: bool) -> bool {
    let probe = async {
        let report = engine::node_report(node).await?;
        let listed = |field: &str, value: &str| {
            report[field]
                .as_array()
                .is_some_and(|have| have.contains(&json!(value)))
        };
        let actions = ["file.read", "config.apply"];
        if !listed("features", "config.apply_native_reload")
            || !actions
                .iter()
                .all(|action| listed("actions", action) && listed("node_targets", action))
            || (caddy
                && (!listed("actions", "http.probe") || !listed("node_targets", "http.probe")))
            || (needs_leaf
                && (!listed("actions", "tls.leaf.retire")
                    || !listed("node_targets", "tls.leaf.retire")))
        {
            return Ok(false);
        }
        let result = BusRequest::AnalyticsPublicationProbe { node, dns }
            .execute()
            .await?;
        Ok::<_, laravel::Error>(result == true)
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), probe).await,
        Ok(Ok(true))
    )
}

async fn admit(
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
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some(node) = owning_node(&mut tx, instance).await? else {
        return Ok((missing_instance(), None));
    };
    let target = Some(node);
    if let Some(answer) = access(&caller, node).await? {
        return Ok((answer, target));
    }
    let key = match public_http::idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok((answer, target)),
    };
    let replay = key.map(|key| Replay {
        key: key.to_owned(),
        fingerprint: public_http::operation_fingerprint_preserving_fractions(
            None,
            &json!({"instance":instance}).to_string(),
            bytes,
        ),
    });
    tx.rollback().await?;
    let answer = if crate::worker_rpc::public_listener() {
        credential_admission::send(&credential_admission::Request {
            request_id: request.to_owned(),
            caller: caller.id,
            replay,
            operation: credential_admission::Operation::AnalyticsDisable { instance },
        })
        .await
        .ok_or_else(|| engine::fail("Analytics disable admission worker unavailable"))?
    } else {
        commit(request, caller.id, replay, instance).await?
    };
    Ok((answer, target))
}

/// Admission needs the worker's trusted CA and publication sources. The public listener has neither.
pub(crate) async fn commit(
    request: &str,
    caller: i64,
    replay: Option<Replay>,
    instance: i64,
) -> laravel::Result<Answer> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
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
        return Ok(missing_instance());
    };
    if let Some(answer) = access(&caller, node).await? {
        return Ok(answer);
    }
    let identity = replay
        .as_ref()
        .map(|request| (request.key.as_str(), request.fingerprint.as_str()));
    if let Some((key, digest)) = identity
        && let Some(answer) =
            public_http::replay_operation_answer(&mut tx, KIND, key, digest, request).await?
    {
        return Ok(answer);
    }
    let fence = format!("instance_analytics:{instance}");
    let Some(inventory) = publication::inventory(&mut tx, instance).await? else {
        return Ok(unavailable());
    };
    if occupied(&mut tx, instance, &fence, &inventory).await? {
        return Ok(busy());
    }
    tx.rollback().await?;

    let checks = inventory.participants().map(|participant| {
        executor_ready(
            participant,
            inventory.leaves.contains_key(&participant),
            inventory.vpn.contains(&participant),
            inventory.caddy.contains(&participant),
        )
    });
    if futures_util::future::join_all(checks)
        .await
        .contains(&false)
    {
        return Ok(unavailable());
    }
    let contributions = publication::contributions(&inventory).await?;
    let writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence=sequence where 0")
        .statement()
        .await?;
    if owning_node(&mut tx, instance).await? != Some(node) {
        return Ok(conflict(
            "analytics.tracking_changed",
            "The admitted tracking ownership or placement changed.",
        ));
    }
    if let Some(answer) = access(&caller, node).await? {
        return Ok(answer);
    }
    if let Some((key, digest)) = identity
        && let Some(answer) =
            public_http::replay_operation_answer(&mut tx, KIND, key, digest, request).await?
    {
        return Ok(answer);
    }
    if publication::inventory(&mut tx, instance).await?.as_ref() != Some(&inventory)
        || occupied(&mut tx, instance, &fence, &inventory).await?
    {
        return Ok(busy());
    }
    let binding = binding(&mut tx, instance).await?;
    let site = binding
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()?;
    let analytics = tx
        .query(
            "select r.node_id from node_roles r join nodes n on n.id=r.node_id
        where r.role='analytics' and r.status='active' and n.status='active' order by r.id limit 1",
        )
        .scalar::<i64>()
        .await?;
    let operation_node = analytics.unwrap_or(node);
    let plan = publication::capture(
        &mut tx,
        instance,
        node,
        inventory,
        binding,
        site,
        contributions,
    )
    .await?;
    let now = engine::now();
    let mut input = json!({"instance_id":instance,"instance_node_id":node,"enabled":false,
        "site":plan.site,"hosts":[],"tracking_snapshot":plan.inventory.routes,
        "participant_node_ids":std::iter::once(operation_node).chain(plan.inventory.participants().filter(|id| *id != operation_node)).collect::<Vec<_>>(),
        "analytics_disable": plan});
    // Insert the durable Operation before binding its steps, all under the same writer.
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
         request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
        values (1,?,'instance',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(instance).bind(operation_node).bind(input.to_string()).bind(request)
        .bind(identity.map(|(key, _)| key)).bind(identity.map(|(_, fingerprint)| fingerprint))
        .bind(&fence).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("analytics.operation_missing"))?;
    input["analytics_disable"]["operation"] = json!(id);
    tx.query("update operations set input=? where id=?")
        .bind(input.to_string())
        .bind(id)
        .statement()
        .await?;
    let empty = plan.inventory.routes.is_empty();
    if empty {
        let state = json!({"engine":{"owner":"rust","admitted_ms":engine::now_ms()}});
        tx.query("update operations set state=? where id=?")
            .bind(state.to_string())
            .bind(id)
            .statement()
            .await?;
        crate::firewall_notices::operation(&mut tx, id, true, true).await?;
        let result = publication::project(&mut tx, &plan)
            .await?
            .ok_or_else(|| engine::fail("analytics.tracking_changed"))?;
        engine::change(
            &mut tx,
            id,
            true,
            "status='succeeded', started_at=?, finished_at=?, lock_key=null, result=?",
            vec![json!(now), json!(now), result],
        )
        .await?;
    } else {
        for participant in plan.inventory.participants() {
            route_publication::acquire(&mut tx, id, participant, &now).await?;
        }
        route_engine::bind(&mut tx, id, &publication::graph(&plan)).await?;
        crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    }
    let answer = public_http::accepted_operation(&mut tx, id, false, request).await?;
    crate::credential_admission::commit(tx).await?;
    drop(writer);
    if !empty && engine::publish_start(id).await.is_err() {
        tracing::warn!(operation = id, "Analytics disable start remains pending");
    }
    Ok(answer)
}

async fn binding(tx: &mut AnyTransaction<'_>, instance: i64) -> laravel::Result<Option<String>> {
    tx.query("select value from settings where scope_type='gateway' and scope_id=0 and key=? and is_secret=0")
        .bind(format!("analytics.site.{instance}")).scalar().await
}

pub(crate) use dns_readback::{RESOLVER_UNAVAILABLE, ResolverUnavailable};
pub(crate) use publication::{
    confirm_write, current, failure, host_input, local_step, project_success,
};

pub(crate) fn mutating(step: &StepRow) -> bool {
    matches!(step.action.as_str(), "config.apply" | "tls.leaf.retire")
}

pub(crate) fn steps_safe_to_end(steps: &[StepRow]) -> bool {
    !steps
        .iter()
        .any(|step| step.status == "sent" && mutating(step))
}
