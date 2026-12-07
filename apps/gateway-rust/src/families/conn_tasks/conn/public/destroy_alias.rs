use std::path::Path as FsPath;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, NodeRow, active_peer, allows_serving, error, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    families::{
        database::public_destroy,
        instance::{
            alias_intents::{destruction, route},
            native_destroy,
        },
    },
    public_http::{
        accepted_operation, operation_fingerprint_preserving_fractions, replay_operation_answer,
        required_idempotency_key,
    },
    swamp_start,
};

const KIND: &str = "instance.destroy";
pub(super) const COMMAND: &str = "conn:instance:destroy";

pub(super) async fn admit_http(
    request: &super::relay::Request<'_>,
    subject: &mut Option<super::relay::Subject>,
) -> laravel::Result<Answer> {
    let peer = request.peer;
    let selector = request.selector;
    let headers = request.headers;
    let request_id = request.id;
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
    if selector.is_empty() || !selector.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(super::missing());
    }
    let Some(instance_id) = selector.parse::<i64>().ok().filter(|id| *id > 0) else {
        return Ok(super::missing());
    };
    let db = gateway_db()?;
    let Some(serving) = serving_node(
        &db,
        instance_id,
        headers.get("idempotency-key").and_then(|v| v.to_str().ok()),
    )
    .await?
    else {
        return Ok(super::missing());
    };
    *subject = Some(("instance", instance_id, Some(serving.id)));
    if !allows_serving(caller.id, serving.id).await? {
        return Ok(super::denied(&caller, Some(&serving)));
    }
    let body = &request.body[..];
    let key = match required_idempotency_key(headers) {
        Ok(key) => key.to_owned(),
        Err(answer) => return Ok(answer),
    };
    let fingerprint = operation_fingerprint_preserving_fractions(
        Some((caller.id, COMMAND)),
        &format!(
            r#"{{"instance_id":{}}}"#,
            crate::php_json::encode(&json!(selector))
        ),
        body,
    );
    {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &key, &fingerprint, request_id).await?
        {
            return Ok(answer);
        }
    }
    let acknowledge_unsaved = match destruction::acknowledge_unsaved(body) {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay: Some(Replay { key, fingerprint }),
        operation: Operation::ConnAliasDestroy {
            deadline: request.deadline,
            instance_id,
            acknowledge_unsaved,
        },
    })
    .await
    .unwrap_or_else(gateway_unavailable))
}

#[derive(laravel::db::FromRow)]
struct DestroyRow {
    id: i64,
    project_id: i64,
    node_id: i64,
    name: String,
    status: String,
    source_layout: String,
    checkout_path: String,
    root: Option<String>,
    branch: Option<String>,
    starting_commit: Option<String>,
    seed_repository: Option<String>,
    seed_commit: Option<String>,
    source_prepare_id: Option<String>,
    registration_request_id: Option<String>,
    failed_step: Option<String>,
    error_code: Option<String>,
    task_workspace_routed: Option<bool>,
    retained_git_path: Option<String>,
    retained_git_at: Option<String>,
    has_production_release: bool,
    project_root: Option<String>,
    project_repository_url: Option<String>,
    project_repository_identity: Option<String>,
    node_name: String,
    node_status: String,
    node_user: String,
    node_cluster_id: Option<i64>,
    has_runtime: bool,
    placed_on_app_dev: bool,
}

impl DestroyRow {
    fn failed_creation(&self) -> bool {
        let pre_state = matches!(
            self.status.as_str(),
            "reserved" | "checkout_prepared" | "source_resolved"
        );
        if !self.placed_on_app_dev || !pre_state {
            return false;
        }
        if self.failed_step.is_some() && self.error_code.is_some() {
            return true;
        }
        let prepared_worktree = self.source_layout == "worktree"
            && self.source_prepare_id.is_some()
            && self.seed_repository.is_some()
            && self.seed_commit.is_some()
            && self.starting_commit.is_none()
            && matches!(self.status.as_str(), "reserved" | "checkout_prepared");
        let interrupted_layout = (self.source_layout == "checkout"
            && self.source_prepare_id.is_some())
            || prepared_worktree
            || (self.source_layout == "worktree"
                && self.status == "reserved"
                && self.starting_commit.is_none()
                && self.task_workspace_routed.is_some());
        interrupted_layout
            && self.registration_request_id.is_none()
            && (self.task_workspace_routed != Some(false) || self.starting_commit.is_none())
    }
}

pub(crate) async fn commit(
    request_id: &str,
    caller_id: i64,
    replay: Option<Replay>,
    instance_id: i64,
    acknowledge_unsaved: bool,
) -> laravel::Result<Answer> {
    let Some(replay) = replay else {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "gateway.invalid_request",
            "The credential admission request is invalid.",
            json!([]),
        ));
    };
    let db = gateway_db()?;
    let Some(actor) = db
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(caller_id)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
            json!([]),
        ));
    };
    if !super::enabled().await? {
        return Ok(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The conn extension is disabled.",
            json!({}),
        ));
    }

    let Some(serving) = serving_node(&db, instance_id, Some(&replay.key)).await? else {
        return Ok(super::missing());
    };
    if !allows_serving(actor.id, serving.id).await? {
        return Ok(super::denied(&actor, Some(&serving)));
    }

    // Fast-path replay check before live workspace / replication-slot / contribution RPCs.
    {
        let mut rtx = db.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut rtx, KIND, &replay.key, &replay.fingerprint, request_id)
                .await?
        {
            rtx.rollback().await?;
            return Ok(answer);
        }
        rtx.rollback().await?;
    }

    let Some(pre_row) = load_destroy_row_conn(&db, instance_id).await? else {
        return Ok(super::missing());
    };

    if pre_row.name == "default" {
        return Ok(error(
            StatusCode::CONFLICT,
            "instance.default_protected",
            "The default Instance cannot be removed from Conn.",
            json!([]),
        ));
    }
    if !pre_row.has_runtime {
        return Ok(error(
            StatusCode::CONFLICT,
            "instance.not_container",
            "Conn removes only container Instances.",
            json!([]),
        ));
    }

    // Live workspace read when caller did not acknowledge unsaved work.
    if !acknowledge_unsaved {
        let work = super::worker_php_json("conn-work-state", &[instance_id.to_string()]).await?;
        if work["state"].as_str() != Some("clean") {
            return Ok(error(
                StatusCode::CONFLICT,
                "instance.unsaved_work",
                "The Instance may hold unsaved work. Acknowledge its removal to continue.",
                work,
            ));
        }
    }

    // Pre-transaction read-only checks: PgSQL replication slots and Caddy/DNS contributions.
    let has_pgsql_owned = db
        .query(
            "select 1 from database_connections c
             join database_servers s on s.id=c.database_server_id
             where c.owner_instance_id=? and s.driver='pgsql' limit 1",
        )
        .bind(instance_id)
        .scalar::<i64>()
        .await?
        .is_some();
    if has_pgsql_owned {
        let mut rtx = db.begin().await?;
        let snap = public_destroy::snapshot_owned(
            &mut rtx,
            pre_row.id,
            pre_row.node_id,
            &pre_row.checkout_path,
        )
        .await?;
        rtx.rollback().await?;
        let snap = match snap {
            Ok(v) => v,
            Err(answer) => return Ok(answer),
        };
        let has_pgsql_dbs = snap["servers"].as_array().is_some_and(|servers| {
            servers.iter().any(|row| {
                row["intent"]["driver"] == "pgsql"
                    && row["intent"]["databases"]
                        .as_array()
                        .is_some_and(|dbs| !dbs.is_empty())
            })
        });
        if has_pgsql_dbs {
            let check = super::worker_php_json(
                "check-replication-slots",
                &[json!({"direct_destroy": {"database": snap}}).to_string()],
            )
            .await?;
            if check["ok"] != true {
                let status = StatusCode::from_u16(check["status"].as_u64().unwrap_or(503) as u16)
                    .unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
                let code = match check["error_code"].as_str() {
                    Some("instance.database_replication_slot") => {
                        "instance.database_replication_slot"
                    }
                    _ => "instance.database_slots_unreadable",
                };
                return Ok(error(
                    status,
                    code,
                    check["message"].as_str().unwrap_or(
                        "Orbit could not read the replication slots on Database server.",
                    ),
                    check["details"].clone(),
                ));
            }
        }
    }

    let prepared = route::prepare_contributions(&db, pre_row.node_id).await?;

    // Transactional admission
    let _writer = crate::engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update instances set id = id where 0")
        .statement()
        .await?;

    if let Some(answer) =
        replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, request_id).await?
    {
        tx.rollback().await?;
        return Ok(answer);
    }

    let Some(row) = load_destroy_row_tx(&mut tx, instance_id).await? else {
        tx.rollback().await?;
        return Ok(super::missing());
    };
    let serving = NodeRow {
        id: row.node_id,
        name: row.node_name.clone(),
    };
    if !allows_serving(actor.id, serving.id).await? {
        tx.rollback().await?;
        return Ok(super::denied(&actor, Some(&serving)));
    }
    if row.name == "default" {
        tx.rollback().await?;
        return Ok(error(
            StatusCode::CONFLICT,
            "instance.default_protected",
            "The default Instance cannot be removed from Conn.",
            json!([]),
        ));
    }
    if !row.has_runtime {
        tx.rollback().await?;
        return Ok(error(
            StatusCode::CONFLICT,
            "instance.not_container",
            "Conn removes only container Instances.",
            json!([]),
        ));
    }
    if let Some(answer) = check_fences_and_availability(&mut tx, &row).await? {
        tx.rollback().await?;
        return Ok(answer);
    }

    let after_op = destruction::predecessor(&mut tx, row.id).await?;

    let intent = if row.status == "removing" {
        match load_retained_intent(&mut tx, &row, after_op).await? {
            Ok(intent) => intent,
            Err(answer) => return Ok(answer),
        }
    } else {
        match build_fresh_destroy(&mut tx, &row, after_op, &prepared).await? {
            Ok((envelope, capture)) => native_destroy::intent(envelope, capture)?,
            Err(answer) => return Ok(answer),
        }
    };
    if let Some(answer) =
        crate::families::instance::alias_intents::refuse_beside_engine_route_write(&mut tx, &intent)
            .await?
    {
        return Ok(answer);
    }
    let wake = if let Some(pred) = after_op {
        match super::cancel::predecessor(&mut tx, pred, request_id).await? {
            Ok(wake) => wake.map(|wake| (pred, wake)),
            Err(answer) => return Ok(answer),
        }
    } else {
        None
    };
    let op_id = destruction::record_prepared(
        &mut tx,
        &intent,
        actor.id,
        request_id,
        &replay.key,
        &replay.fingerprint,
    )
    .await?;
    let answer = accepted_operation(&mut tx, op_id, false, request_id).await?;
    crate::credential_admission::commit(tx).await?;

    if let Some((id, wake)) = wake {
        super::cancel::publish_wake(id, wake).await;
    }
    Ok(answer)
}

async fn serving_node(
    db: &laravel::db::AnyConnection,
    instance: i64,
    key: Option<&str>,
) -> laravel::Result<Option<NodeRow>> {
    db.query("select id, name from nodes where id = coalesce(
        (select node_id from instances where id = ?),
        (select node_id from operations where kind = 'instance.destroy' and idempotency_key = ?
         and target_type = 'instance' and target_id = ? and json_extract(input,'$.instance_id') = ?))")
        .bind(instance).bind(key).bind(instance).bind(instance).select_one_as().await
}

async fn check_fences_and_availability(
    tx: &mut AnyTransaction<'_>,
    row: &DestroyRow,
) -> laravel::Result<Option<Answer>> {
    let lock_key = format!("instance:{}", row.id);
    // Sync hold
    if tx
        .query(
            "select id from operations where kind='tasks.sync'
             and status not in ('succeeded','failed','cancelled','interrupted')
             and lock_key=? limit 1",
        )
        .bind(&lock_key)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "A sync of the task copy holds the Instance.",
            json!([]),
        )));
    }
    // Process fence
    if tx
        .query(
            "select o.id from operations o
             join processes p on o.lock_key = ('process:' || p.id)
             where p.owner_type in ('instance','App\\Models\\Instance')
               and p.owner_id = ? limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns a Process of this Instance.",
            json!([]),
        )));
    }
    // Production release check
    if row.has_production_release {
        return Ok(Some(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operation.kind_unavailable",
            &format!(
                "Instance [{}] owns production release containers or storage. Keep its registration until production release teardown is available.",
                row.name
            ),
            json!([]),
        )));
    }
    // Migration settled check (`InstanceMigration::assertSettled`)
    if tx
        .query(
            "select id from operations where kind='instance.migrate' and target_type='instance'
             and target_id=? and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "instance.lifecycle_busy",
            &format!("Instance [{}] is moving into a container.", row.name),
            json!([]),
        )));
    }
    if let Some((mig_status, mig_moved)) = tx
        .query(
            "select status, coalesce(json_extract(result,'$.moved') = 1, 0) from operations
             where kind='instance.migrate' and target_type='instance' and target_id=?
             order by id desc limit 1",
        )
        .bind(row.id)
        .select_one_as::<(String, bool)>()
        .await?
        && mig_status != "succeeded"
        && !mig_moved
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "instance.lifecycle_busy",
            &format!(
                "The move of Instance [{}] into a container did not finish. Run `orbit instance:migrate {}` again.",
                row.name, row.id
            ),
            json!([]),
        )));
    }
    // Existing removal root
    if tx
        .query(
            "select id from operations where kind in ('instance.destroy','instance.unregister')
             and target_type='instance' and target_id=?
             and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "A removal root already owns this Instance.",
            json!([]),
        )));
    }
    // Active restore
    if tx
        .query("select id from operations where kind='instance.restore' and lock_key=? limit 1")
        .bind(&lock_key)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "A restore owns this Instance.",
            json!([]),
        )));
    }
    Ok(None)
}

async fn load_retained_intent(
    tx: &mut AnyTransaction<'_>,
    row: &DestroyRow,
    after_op: Option<i64>,
) -> laravel::Result<Result<Value, Answer>> {
    #[derive(laravel::db::FromRow)]
    struct RetainedRow {
        requested_instance_id: i64,
        kind: String,
        force: bool,
        status: String,
        inventory_digest: String,
        native_intent: Option<String>,
        route_withdrawn_at: Option<String>,
    }
    let retained = tx
        .query(
            "select r.requested_instance_id,r.kind,r.force,r.status,r.inventory_digest,
                    r.native_intent,r.route_withdrawn_at
             from instance_removal_members m
             join instance_removals r on r.id=m.instance_removal_id
             where m.instance_id=? and r.status in ('removing','failed')
             order by r.created_at desc limit 1",
        )
        .bind(row.id)
        .select_one_as::<RetainedRow>()
        .await?;
    let conflict = || {
        error(
            StatusCode::CONFLICT,
            "instance.removal_conflict",
            &format!(
                "Instance [{}] belongs to a different removal request.",
                row.name
            ),
            json!([]),
        )
    };
    let Some(retained) = retained else {
        return Ok(Err(conflict()));
    };
    if retained.requested_instance_id != row.id
        || retained.kind != "destroy"
        || (!retained.force && retained.status != "failed")
    {
        return Ok(Err(conflict()));
    }
    let Some(raw) = retained.native_intent else {
        return Ok(Err(conflict()));
    };
    let mut saved: Value = serde_json::from_str(&raw)
        .map_err(|_| crate::engine::fail("engine.instance_plan_mismatch"))?;
    if saved["node_id"].as_i64() != Some(row.node_id)
        || saved["project_id"].as_i64() != Some(row.project_id)
        || saved["inventory_digest"].as_str() != Some(retained.inventory_digest.as_str())
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.removal_conflict",
            "The saved native removal admission changed.",
            json!([]),
        )));
    }
    if let Some(obj) = saved.as_object_mut() {
        obj.remove("after_operation_id");
        obj.insert("force".into(), json!(true));
        if let Some(pred) = after_op {
            obj.insert("after_operation_id".into(), json!(pred));
        }
        if retained.route_withdrawn_at.is_some() {
            obj.insert("route_withdrawn".into(), json!(true));
        }
    }
    Ok(Ok(saved))
}

async fn build_fresh_destroy(
    tx: &mut AnyTransaction<'_>,
    row: &DestroyRow,
    after_op: Option<i64>,
    prepared: &route::PreparedRouteContributions,
) -> laravel::Result<Result<(Value, native_destroy::Captured), Answer>> {
    if !row.placed_on_app_dev {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operation.kind_unavailable",
            "This removal placement has no native destroy DAG.",
            json!([]),
        )));
    }
    if let Some(answer) = assert_supported(tx, row).await? {
        return Ok(Err(answer));
    }
    if row.node_status != "active" {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.withdrawal_node_unavailable",
            "Withdrawal requires its active admitted Node.",
            json!([]),
        )));
    }
    if row.node_user == "root" || !valid_linux_user(&row.node_user) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.destroy_unsupported",
            "Development removal requires its configured non-root Node account.",
            json!([]),
        )));
    }

    let (primary_route, additional_route_ids, additional_routes, all_route_ids) =
        match collect_routes(tx, row).await? {
            Ok(v) => v,
            Err(answer) => return Ok(Err(answer)),
        };

    let effective_root = row.root.as_deref().or(row.project_root.as_deref());
    let common_repo_path = FsPath::new(&row.checkout_path)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("/")
        .to_owned();
    let teardown_digest = teardown_digest_for(tx, row.project_id).await?;
    let member = json!({
        "position": 0,
        "instance_id": row.id,
        "project_id": row.project_id,
        "node_id": row.node_id,
        "route_id": primary_route.as_ref().map(|(id, _)| *id),
        "route_node_id": primary_route.as_ref().and_then(|(_, nid)| *nid),
        "name": row.name,
        "environment": "development",
        "source_layout": row.source_layout,
        "repository_identity": row.project_repository_identity,
        "checkout_path": row.checkout_path,
        "root": effective_root,
        "branch": row.branch,
        "starting_commit": row.starting_commit,
        "source_commit": row.starting_commit.as_deref().unwrap_or(""),
        "common_repository_path": common_repo_path,
        "source_identity": "pending",
        "linked_worktree_paths": [],
        "source_digest": "0".repeat(64),
        "runtime_published": row.status == "active",
        "source_root": Value::Null,
        "user": row.node_user,
        "group": Value::Null,
        "run_teardown": false,
        "teardown_digest": teardown_digest,
        "worktree_inventory": Value::Null,
        "origin": Value::Null,
        "source_prepare_id": row.source_prepare_id,
        "registration_request_id": row.registration_request_id,
        "stored_status": row.status,
        "failed_creation": row.failed_creation(),
        "row_deleted_at": Value::Null,
    });
    let members = Value::Array(vec![member]);
    let inventory_digest =
        hex::encode(Sha256::digest(crate::php_json::encode(&members).as_bytes()));
    let container_destroy = destruction::container(tx, row.id).await?;
    let mut envelope = Map::new();
    envelope.insert(
        "container_destroy".into(),
        container_destroy.unwrap_or(Value::Null),
    );
    if let Some(git_path) = &row.retained_git_path {
        envelope.insert("retained_git_path".into(), json!(git_path));
        envelope.insert("retained_git_at".into(), json!(row.retained_git_at));
    }
    envelope.insert("instance_id".into(), json!(row.id));
    envelope.insert("node_id".into(), json!(row.node_id));
    envelope.insert("project_id".into(), json!(row.project_id));
    envelope.insert("name".into(), json!(row.name));
    envelope.insert("force".into(), json!(true));
    envelope.insert("removal_id".into(), json!(uuid::Uuid::new_v4().to_string()));
    envelope.insert("inventory_digest".into(), json!(inventory_digest));
    envelope.insert("source_pending".into(), json!(true));
    envelope.insert(
        "protected_source_roots".into(),
        json!(protected_source_roots(&prepared.gateway_checkout)),
    );
    envelope.insert("repository".into(), json!(row.project_repository_url));
    envelope.insert(
        "repository_identity".into(),
        json!(row.project_repository_identity),
    );
    envelope.insert("members".into(), members);
    envelope.insert("additional_route_ids".into(), json!(additional_route_ids));
    envelope.insert("additional_routes".into(), json!(additional_routes));
    envelope.insert("checkout_instances".into(), json!([]));
    envelope.insert("checkout_warnings".into(), json!([]));
    if let Some(pred) = after_op {
        envelope.insert("after_operation_id".into(), json!(pred));
    }

    // Owned databases snapshot + encrypted intent row
    let db_snap =
        match public_destroy::snapshot_owned(tx, row.id, row.node_id, &row.checkout_path).await? {
            Ok(snap) => snap,
            Err(answer) => return Ok(Err(answer)),
        };
    let database = public_destroy::seal_owned_destroy(tx, row.id, row.node_id, &db_snap).await?;

    // Runtime processes & schedules + teardown
    let proc_rows = tx
        .query(
            "select id,name from processes
             where owner_type='instance' and owner_id=?
             order by id",
        )
        .bind(row.id)
        .select_as::<(i64, String)>()
        .await?;
    let mut native_processes = Vec::with_capacity(proc_rows.len());
    let mut runtime_processes = Vec::with_capacity(proc_rows.len());
    for (pid, pname) in proc_rows {
        let entry = json!({
            "process_id": pid,
            "runtime": "container",
            "name": pname,
        });
        native_processes.push(entry.clone());
        runtime_processes.push(entry);
    }
    let sched_rows = tx
        .query(
            "select id, trigger from schedules
             where target_type in ('instance','App\\Models\\Instance') and target_id=?
             order by id",
        )
        .bind(row.id)
        .select_as::<(String, String)>()
        .await?;
    let runtime_schedules: Vec<Value> = sched_rows
        .into_iter()
        .map(|(id, trigger)| {
            let group = if trigger == "container" {
                "www-data"
            } else {
                &row.node_user
            };
            json!({
                "id": id,
                "group": group,
                "cascade": true,
            })
        })
        .collect();
    let runtime = json!({
        "processes": runtime_processes,
        "schedules": runtime_schedules,
    });
    let teardown = json!([{
        "instance_id": row.id,
        "checkout": row.checkout_path,
        "user": row.node_user,
        "steps": [],
    }]);

    let withdrawal = route::capture_withdrawal(tx, &all_route_ids, prepared).await?;
    let ssh_execution = match swamp_start::ssh_input(tx, row.node_id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(Err(answer)),
    };

    Ok(Ok((
        Value::Object(envelope),
        native_destroy::Captured {
            ssh_execution,
            runtime,
            native_processes,
            teardown,
            route_mutations: withdrawal.route_mutations,
            execution_secrets: json!([]),
            publication_nodes: withdrawal.publication_nodes,
            database,
        },
    )))
}

async fn assert_supported(
    tx: &mut AnyTransaction<'_>,
    row: &DestroyRow,
) -> laravel::Result<Option<Answer>> {
    if tx
        .query(
            "select 1 from instance_transfers where instance_id=?
             and status not in ('completed','failed','cancelled') limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "instance.transfer_incomplete",
            &format!(
                "Instance [{}] has an incomplete or failed transfer that must be recovered before removal.",
                row.name
            ),
            json!([]),
        )));
    }
    if tx
        .query(
            "select id from instances where clone_candidate_id=? and clone_completed_at is null limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "instance.clone_in_progress",
            &format!(
                "Instance [{}] is the candidate for an incomplete clone.",
                row.name
            ),
            json!([]),
        )));
    }
    if tx
        .query(
            "select id from websocket_app_targets where instance_id=? and route_id is not null limit 1",
        )
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "websocket.route_in_use",
            "Remove the public Reverb attachment before removing this Instance.",
            json!([]),
        )));
    }
    if tx
        .query("select 1 from route_analytics_trackings where instance_id=? limit 1")
        .bind(row.id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "analytics.tracking_hosts_exist",
            &format!(
                "Instance [{}] still publishes a tracking host. Disable its analytics first.",
                row.name
            ),
            json!([]),
        )));
    }
    if !matches!(row.source_layout.as_str(), "checkout" | "worktree") {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "instance.remove_refused",
            "Instance source layout is not removable.",
            json!([]),
        )));
    }
    if row.status != "active" && !row.failed_creation() {
        if row.status != "source_resolved" {
            return Ok(Some(error(
                StatusCode::CONFLICT,
                "instance.remove_refused",
                &format!("Instance [{}] is not active.", row.name),
                json!([]),
            )));
        }
        // source_resolved without failed_creation: allow 0 routes or 1 removable pending/failed route
        let count = tx
            .query("select count(*) from route_targets where instance_id=?")
            .bind(row.id)
            .scalar::<i64>()
            .await?
            .unwrap_or(0);
        if count > 1 {
            return Ok(Some(error(
                StatusCode::CONFLICT,
                "instance.remove_refused",
                &format!("Instance [{}] is not active.", row.name),
                json!([]),
            )));
        }
    }
    Ok(None)
}

async fn collect_routes(
    tx: &mut AnyTransaction<'_>,
    row: &DestroyRow,
) -> laravel::Result<Result<(Option<(i64, Option<i64>)>, Vec<i64>, Vec<Value>, Vec<i64>), Answer>> {
    #[derive(laravel::db::FromRow)]
    struct AttachedRoute {
        id: i64,
        project_id: Option<i64>,
        node_id: Option<i64>,
        cluster_id: Option<i64>,
        status: String,
        web_root: Option<String>,
        replaces_route_id: Option<i64>,
        sites_published: bool,
        target_count: i64,
        router_node_id: Option<i64>,
    }
    let attached = tx
        .query(
            "select r.id,r.project_id,r.node_id,r.cluster_id,r.status,r.web_root,
                    r.replaces_route_id,r.sites_published,
                    (select count(*) from route_targets rt where rt.route_id=r.id) as target_count,
                    (select nr.node_id from node_roles nr where nr.cluster_id=r.cluster_id
                     and nr.role='router' and nr.status='active' order by nr.id limit 1) as router_node_id
             from routes r
             join route_targets t on t.route_id=r.id
             where t.instance_id=?
             order by r.id",
        )
        .bind(row.id)
        .select_as::<AttachedRoute>()
        .await?;

    let is_own_unactivated_replacement = |r: &AttachedRoute| {
        r.web_root.is_none()
            && r.replaces_route_id.is_some()
            && !r.sites_published
            && r.target_count == 1
    };
    let own: Vec<&AttachedRoute> = attached
        .iter()
        .filter(|r| r.web_root.is_none() && !is_own_unactivated_replacement(r))
        .collect();

    let primary = if own.is_empty() {
        None
    } else if own.len() == 1 {
        let r = own[0];
        let placed_on_instance = r.node_id == Some(row.node_id)
            || (r.node_id.is_none()
                && r.cluster_id.is_some()
                && r.cluster_id == row.node_cluster_id);
        let state_ok = if row.status == "source_resolved" && !row.failed_creation() {
            matches!(r.status.as_str(), "pending" | "failed")
                && r.project_id == Some(row.project_id)
                && placed_on_instance
        } else {
            r.status == "active"
                || (matches!(r.status.as_str(), "pending" | "failed")
                    && placed_on_instance
                    && r.project_id == Some(row.project_id))
        };
        if !state_ok || r.project_id != Some(row.project_id) || r.target_count != 1 {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "instance.remove_refused",
                &format!("Instance [{}] Route is not safe to remove.", row.name),
                json!([]),
            )));
        }
        Some((r.id, r.node_id.or(r.router_node_id)))
    } else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.remove_refused",
            &format!("Instance [{}] does not have one removable Route.", row.name),
            json!([]),
        )));
    };

    let primary_id = primary.map(|(id, _)| id);
    let mut additional_ids = Vec::new();
    let mut additional_routes = Vec::new();
    let mut all_ids = Vec::with_capacity(attached.len());
    for r in &attached {
        all_ids.push(r.id);
        if Some(r.id) != primary_id {
            additional_ids.push(r.id);
            additional_routes.push(json!({
                "route_id": r.id,
                "node_id": r.node_id.or(r.router_node_id),
            }));
        }
    }
    all_ids.sort_unstable();
    all_ids.dedup();
    Ok(Ok((primary, additional_ids, additional_routes, all_ids)))
}

async fn teardown_digest_for(
    tx: &mut AnyTransaction<'_>,
    project_id: i64,
) -> laravel::Result<String> {
    #[derive(laravel::db::FromRow)]
    struct StepRow {
        name: String,
        command: String,
        timeout_seconds: i64,
        phase: String,
    }
    let rows = tx
        .query(
            "select name,command,timeout_seconds,phase from project_lifecycle_steps
             where project_id=? and phase='teardown' order by position,id",
        )
        .bind(project_id)
        .select_as::<StepRow>()
        .await?;
    let serialized: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "phase": row.phase,
                "name": row.name,
                "command": row.command,
                "timeout_seconds": row.timeout_seconds,
            })
        })
        .collect();
    Ok(hex::encode(Sha256::digest(
        crate::php_json::encode(&Value::Array(serialized)).as_bytes(),
    )))
}

fn protected_source_roots(gateway_checkout: &str) -> Vec<String> {
    let mut roots: Vec<String> = [
        "/boot",
        "/dev",
        "/etc",
        "/proc",
        "/run",
        "/sys",
        "/usr",
        "/opt/orbit",
        "/var/lib/orbit",
        "/var/www",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let trimmed = gateway_checkout.trim_end_matches('/');
    if !trimmed.is_empty()
        && trimmed.starts_with('/')
        && !trimmed.contains(['\0', '\n'])
        && !trimmed.split('/').any(|part| part == "..")
    {
        roots.push(trimmed.to_owned());
        // Mirror `GatewayReleaseLayout`: any `/<base>/<checkout>/apps/gateway` with `<base>` != `/`.
        if let Some(current) = trimmed.strip_suffix("/apps/gateway")
            && let Some((base, _)) = current.rsplit_once('/')
            && !base.is_empty()
        {
            roots.push(current.to_owned());
            roots.push(format!("{base}/releases"));
            roots.push(format!("{base}/shared"));
        }
    }
    roots
}

fn valid_linux_user(user: &str) -> bool {
    let bytes = user.as_bytes();
    (1..=32).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'_' | b'-'))
}

async fn load_destroy_row_conn(
    db: &laravel::db::AnyConnection,
    instance_id: i64,
) -> laravel::Result<Option<DestroyRow>> {
    db.query(DESTROY_ROW_SQL)
        .bind(instance_id)
        .select_one_as::<DestroyRow>()
        .await
}

async fn load_destroy_row_tx(
    tx: &mut AnyTransaction<'_>,
    instance_id: i64,
) -> laravel::Result<Option<DestroyRow>> {
    tx.query(DESTROY_ROW_SQL)
        .bind(instance_id)
        .select_one_as::<DestroyRow>()
        .await
}

const DESTROY_ROW_SQL: &str = "select
        i.id,i.project_id,i.node_id,i.name,i.status,i.source_layout,i.checkout_path,i.root,
        i.branch,i.starting_commit,i.seed_repository,i.seed_commit,i.source_prepare_id,
        i.registration_request_id,i.failed_step,i.error_code,i.task_workspace_routed,
        i.retained_git_path,i.retained_git_at,
        (i.production_release_started_at is not null or i.production_release is not null) as has_production_release,
        p.root as project_root,p.repository_url as project_repository_url,
        p.repository_identity as project_repository_identity,
        n.name as node_name,n.status as node_status,n.user as node_user,n.cluster_id as node_cluster_id,
        exists(select 1 from instance_runtimes r where r.instance_id=i.id) as has_runtime,
        exists(select 1 from node_roles nr where nr.node_id=i.node_id and nr.role='app-dev' and nr.status='active') as placed_on_app_dev
     from instances i
     join projects p on p.id=i.project_id
     join nodes n on n.id=i.node_id
     where i.id=?";

fn gateway_unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "conn.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!([]),
    )
}

pub(super) fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "An unexpected Gateway error occurred.",
        json!([]),
    )
}
