//! Public admission for `POST /api/v1/conn/projects/{project}/instances` (`conn:instance:create`).
use std::{collections::BTreeMap, process::Stdio, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;

use crate::{
    activity_http::{Answer, active_peer, error, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    families::instance::{
        admission::{default_for_conn, ready_default},
        alias_intents::{
            self, attachments,
            branch::{self, ObservedHeads, Selection},
            clone_environment, container, create_request, placement, route,
        },
    },
    node_work_admission::{self, Work},
    public_http::{
        accepted_operation, idempotency_key, operation_fingerprint_preserving_fractions,
        replay_operation_answer,
    },
    swamp_start,
};

use super::{development_unit, readiness};

const KIND: &str = "instance.create";
pub(super) const COMMAND: &str = "conn:instance:create";

#[derive(laravel::db::FromRow)]
struct ProjectRow {
    id: i64,
    slug: String,
    kind: String,
    source_access: String,
    default_branch: Option<String>,
    repository_url: Option<String>,
    repository_identity: Option<String>,
    php_version: Option<String>,
    is_laravel: Option<bool>,
}

#[derive(laravel::db::FromRow)]
struct ExistingInstance {
    id: i64,
    node_id: i64,
    status: String,
    failed_step: Option<String>,
    first_setup_pending: bool,
    root: Option<String>,
    branch_override: Option<String>,
    source_layout: String,
    checkout_path: String,
    source_prepare_id: Option<String>,
    seed_repository: Option<String>,
    seed_commit: Option<String>,
    seed_path: Option<String>,
    has_runtime: bool,
}

#[derive(laravel::db::FromRow)]
struct NodeInfo {
    user: String,
    instance_bridge: Option<String>,
}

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
    let Some(project_id) = selector.parse::<i64>().ok().filter(|id| *id > 0) else {
        return Ok(super::missing());
    };
    let db = gateway_db()?;
    let exists = db
        .query("select id from projects where id = ?")
        .bind(project_id)
        .scalar::<i64>()
        .await?
        .is_some();
    if !exists {
        return Ok(super::missing());
    }
    *subject = Some(("App\\Models\\Project", project_id, None));
    if !super::collection_access(caller.id, super::active_gateway().await?).await? {
        return Ok(super::denied(&caller, None));
    }
    let body = &request.body[..];
    let key = match idempotency_key(headers) {
        Ok(key) => key.map(str::to_owned),
        Err(answer) => return Ok(answer),
    };
    let replay = key.map(|key| Replay {
        fingerprint: operation_fingerprint_preserving_fractions(
            Some((caller.id, COMMAND)),
            &format!(r#"{{"project":{project_id}}}"#),
            body,
        ),
        key,
    });
    if let Some(replay) = &replay {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, request_id)
                .await?
        {
            return Ok(answer);
        }
    }
    let Some(answer) = credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::ConnAliasCreate {
            deadline: request.deadline,
            project_id,
            body: body.to_vec(),
        },
    })
    .await
    else {
        return Ok(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "conn.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        ));
    };
    Ok(answer)
}

/// Private-worker admission entrypoint for `conn:instance:create`.
pub(crate) async fn commit(
    request_id: &str,
    caller: i64,
    replay: Option<Replay>,
    project_id: i64,
    body: Vec<u8>,
) -> laravel::Result<Answer> {
    if project_id <= 0 {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "operation.admission_invalid",
            "The worker admission request is invalid.",
            json!({}),
        ));
    }
    let db = gateway_db()?;
    let unrestricted = super::gateway_authority(caller, super::active_gateway().await?).await?;

    // Phase 1: pre-tx read-only authorization, request validation, name-free check,
    // agent digest, remote heads (if branch selection), and Route contributions (if web-serving).
    let (project, default_node_id, name, selection) = {
        let mut tx = db.begin().await?;
        if let Some(replay) = &replay
            && let Some(answer) =
                replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, request_id)
                    .await?
        {
            return Ok(answer);
        }
        let reachable = reachable_nodes(&mut tx, caller, unrestricted).await?;
        let ready = match default_for_conn(&mut tx, project_id, &reachable).await? {
            Ok(ready) => ready,
            Err(answer) => return Ok(answer),
        };
        if let Some(refusal) = readiness::qualify(&mut tx, project_id, ready.node_id).await? {
            return Ok(refusal);
        }
        let Some(project) = load_project(&mut tx, project_id).await? else {
            return Ok(super::missing());
        };
        let default_branch = project.default_branch.as_deref().unwrap_or_default();
        let (name, selection) = match create_request::parse(&body, default_branch) {
            Ok(parsed) => parsed,
            Err(answer) => return Ok(answer),
        };
        if let Some(refusal) = assert_name_free(&mut tx, caller, &project, &name).await? {
            return Ok(refusal);
        }
        (project, ready.node_id, name, selection)
    };

    // Read extension-supplied agent instructions digest outside the write transaction.
    let agent_digest = read_agent_instructions_digest(project.id).await?;

    // Fetch remote branch heads only when branch selection is given and the clone does not exist yet.
    let observed_heads = if selection.is_some() {
        let exists = db
            .query("select id from instances where project_id=? and name=? limit 1")
            .bind(project.id)
            .bind(&name)
            .scalar::<i64>()
            .await?
            .is_some();
        if exists {
            Some(BTreeMap::new())
        } else {
            match fetch_remote_heads(&project).await? {
                Ok(heads) => Some(heads),
                Err(answer) => return Ok(answer),
            }
        }
    } else {
        None
    };

    // Pre-fetch Caddy/DNS contributions if the Project serves web traffic.
    let prepared_route = if is_web_serving(&project.kind) {
        Some(route::prepare_contributions(&db, default_node_id).await?)
    } else {
        None
    };

    // Phase 2: transactional admission under the writer lock.
    let mut needs_agent_refresh = false;
    let answer = {
        let _writer = crate::engine::WRITER.lock().await;
        let mut tx = db.begin().await?;
        crate::engine::claim(&mut tx, 0).await?;
        let outcome = admit_in_tx(
            &mut tx,
            caller,
            request_id,
            replay.as_ref(),
            &project,
            &name,
            selection,
            observed_heads.as_ref(),
            agent_digest.as_deref(),
            prepared_route.as_ref(),
            &mut needs_agent_refresh,
        )
        .await?;
        match outcome {
            Ok(answer) => {
                crate::credential_admission::commit(tx).await?;
                answer
            }
            Err(answer) => {
                tx.rollback().await?;
                answer
            }
        }
    };

    if needs_agent_refresh && agent_digest.is_some() {
        dispatch_refresh_agent_instructions(project.id).await;
    }

    Ok(answer)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Carries the pre-fetched worker observations into the single SQLite writer transaction"
)]
async fn admit_in_tx(
    tx: &mut AnyTransaction<'_>,
    caller: i64,
    request_id: &str,
    replay: Option<&Replay>,
    observed_project: &ProjectRow,
    name: &str,
    selection: Option<Selection>,
    observed_heads: Option<&BTreeMap<String, String>>,
    agent_digest: Option<&str>,
    prepared_route: Option<&route::PreparedRouteContributions>,
    needs_agent_refresh: &mut bool,
) -> laravel::Result<Result<Answer, Answer>> {
    if let Some(replay) = replay
        && let Some(answer) =
            replay_operation_answer(tx, KIND, &replay.key, &replay.fingerprint, request_id).await?
    {
        return Ok(Ok(answer));
    }
    let Some(project) = load_project(tx, observed_project.id).await? else {
        return Ok(Err(super::missing()));
    };
    if let Some(refusal) = assert_name_free(tx, caller, &project, name).await? {
        return Ok(Err(refusal));
    }

    // Reserve branch under the transaction lock before creating any Instance row.
    let selection = if let Some(sel) = selection {
        let heads = observed_heads.cloned().unwrap_or_default();
        let observed = ObservedHeads {
            repository_url: observed_project
                .repository_url
                .as_deref()
                .unwrap_or_default(),
            source_access: &observed_project.source_access,
            heads: &heads,
        };
        match branch::reserve(tx, project.id, name, caller, sel, &observed).await? {
            Ok(reserved) => Some(reserved),
            Err(answer) => return Ok(Err(answer)),
        }
    } else {
        None
    };

    // Check existing clone vs fresh clone & default readiness.
    let existing = load_existing_instance(tx, project.id, name).await?;
    let (source_id, node_id) = if let Some(inst) = &existing
        && inst.status == "active"
    {
        let source = tx
            .query("select clone_source_instance_id from instance_runtimes where instance_id=?")
            .bind(inst.id)
            .scalar::<i64>()
            .await?
            .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
        (source, inst.node_id)
    } else {
        let ready = match ready_default(tx, project.id, agent_digest).await? {
            Ok(ready) => ready,
            Err(answer) => {
                if answer.2 == Some("instance.default_seed_in_flight")
                    && answer.1["error"]["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("agent instructions"))
                {
                    *needs_agent_refresh = true;
                }
                return Ok(Err(answer));
            }
        };
        (ready.instance_id, ready.node_id)
    };

    let branch_override = selection.as_ref().map(|s| s.target.clone());
    if let Some(inst) = &existing {
        if let Some(refusal) = assert_retry(inst, name, node_id, branch_override.as_deref()) {
            return Ok(Err(refusal));
        }
        if inst.status == "active"
            && (inst.failed_step.as_deref() == Some("setup") || inst.first_setup_pending)
        {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "instance.setup_step_failed",
                "Setup is incomplete. Run instance:setup before using this Instance.",
                json!({}),
            )));
        }
    }

    let now = crate::engine::now();
    let created = existing.is_none();
    let (
        instance_id,
        initial_status,
        first_setup_pending,
        source_prepare_id,
        seed_repository,
        seed_commit,
        seed_path,
        source_layout,
        checkout_path,
    ) = if let Some(inst) = existing {
        if !inst.has_runtime {
            let (rt_ver, ag_ver) = source_folder_versions(tx, source_id).await?;
            if let Err(answer) =
                placement::reserve_runtime(tx, inst.id, source_id, node_id, &rt_ver, &ag_ver)
                    .await?
            {
                return Ok(Err(answer));
            }
        }
        let checkout = tx
            .query("select checkout_path from instances where id=?")
            .bind(inst.id)
            .scalar::<String>()
            .await?
            .unwrap_or(inst.checkout_path);
        (
            inst.id,
            inst.status,
            inst.first_setup_pending,
            inst.source_prepare_id,
            inst.seed_repository,
            inst.seed_commit,
            inst.seed_path,
            inst.source_layout,
            checkout,
        )
    } else {
        let prepare_id = uuid::Uuid::new_v4().to_string();
        let placeholder = format!(
            "/var/lib/orbit/instance-reservations/{}",
            uuid::Uuid::new_v4()
        );
        let id = tx
            .query(
                "insert into instances (
                    project_id,node_id,name,source_layout,checkout_path,source_prepare_id,
                    root,branch_override,status,first_setup_pending,created_at,updated_at
                ) values (?,?,?,'checkout',?,?,null,?,'reserved',1,?,?) returning id",
            )
            .bind(project.id)
            .bind(node_id)
            .bind(name)
            .bind(&placeholder)
            .bind(&prepare_id)
            .bind(&branch_override)
            .bind(&now)
            .bind(&now)
            .insert_returning_id()
            .await?
            .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
        let (rt_ver, ag_ver) = source_folder_versions(tx, source_id).await?;
        if let Err(answer) =
            placement::reserve_runtime(tx, id, source_id, node_id, &rt_ver, &ag_ver).await?
        {
            return Ok(Err(answer));
        }
        let checkout = tx
            .query("select checkout_path from instances where id=?")
            .bind(id)
            .scalar::<String>()
            .await?
            .unwrap_or(placeholder);
        (
            id,
            "reserved".to_owned(),
            true,
            Some(prepare_id),
            None,
            None,
            None,
            "checkout".to_owned(),
            checkout,
        )
    };

    let node = tx
        .query("select user, instance_bridge from nodes where id=?")
        .bind(node_id)
        .select_one_as::<NodeInfo>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;

    let (setup_digest, setup_steps) = container::lifecycle_digest(tx, project.id, "setup").await?;
    let (teardown_digest, _) = container::lifecycle_digest(tx, project.id, "teardown").await?;
    let ssh_execution = match swamp_start::ssh_input(tx, node_id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(Err(answer)),
    };

    let is_laravel = project.is_laravel == Some(true);
    let already_active = initial_status == "active" && !first_setup_pending;
    let mut route_id: Option<i64> = None;
    let mut route_domain: Option<String> = None;
    if !already_active {
        tx.query(
            "update instances set selected_php_version=?, source_is_laravel=?, updated_at=? where id=?",
        )
        .bind(&project.php_version)
        .bind(is_laravel)
        .bind(&now)
        .bind(instance_id)
        .statement()
        .await?;
        if is_web_serving(&project.kind) {
            let prepared = prepared_route
                .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
            let (rid, domain) = match route::ensure_generated_private_route(
                tx,
                instance_id,
                &prepared.dns,
            )
            .await?
            {
                Ok(pair) => pair,
                Err(answer) => return Ok(Err(answer)),
            };
            route_id = Some(rid);
            route_domain = Some(domain);
        }
    }

    let mut env_keys: Vec<String> = Vec::new();
    let mut mail_keys_set: Vec<String> = Vec::new();
    let mut env_clone: Option<Value> = None;
    let mut server_database = Value::Null;
    let mut server_valkey = Value::Null;
    let mut primary_connection_id: Option<i64> = None;
    let mut processes: Vec<Value> = Vec::new();
    let mut mail_endpoint: Option<container::MailEndpoint> = None;

    if !already_active {
        let db_plan =
            match attachments::prepare_clone_databases(tx, instance_id, source_id, is_laravel)
                .await?
            {
                Ok(plan) => plan,
                Err(answer) => return Ok(Err(answer)),
            };
        primary_connection_id = db_plan.primary_connection_id;
        server_database = db_plan.server_database;
        server_valkey = db_plan.server_valkey;

        processes = development_unit::capture_for_development(tx, instance_id).await?;

        let seeded = match clone_environment::seed_detailed(
            tx,
            instance_id,
            source_id,
            &db_plan.owned_values,
            &db_plan.owned_forget,
        )
        .await?
        {
            Ok(seeded) => seeded,
            Err(answer) => return Ok(Err(answer)),
        };
        mail_endpoint = match container::development_mail_endpoint(
            tx,
            node_id,
            node.instance_bridge.as_deref(),
        )
        .await?
        {
            Ok(ep) => ep,
            Err(answer) => return Ok(Err(answer)),
        };
        if seeded.mail_mailer.as_deref() == Some("log") && mail_endpoint.is_some() {
            mail_keys_set.push("MAIL_MAILER".to_owned());
        }
        let mut own = seeded.own_keys;
        own.extend(mail_keys_set.iter().cloned());
        env_clone = Some(
            attachments::seed_merge(tx, source_id, instance_id, &own, &seeded.shared_keys).await?,
        );
        env_keys = seeded.keys;
    }

    let route_capture = if let Some(rid) = route_id {
        let prepared = prepared_route
            .ok_or_else(|| laravel::abort_with(503, "caddy.contributions_unavailable"))?;
        route::capture_unpublished(tx, rid, instance_id, prepared).await?
    } else {
        None
    };

    let branch_name = branch_override.as_deref().unwrap_or(name);
    let mut direct_provisioning = match container::build_direct_provisioning(
        tx,
        instance_id,
        source_id,
        primary_connection_id,
        branch_name,
        route_domain.as_deref(),
        &processes,
        mail_endpoint.as_ref(),
        selection.as_ref(),
        server_database,
        server_valkey,
        &setup_steps,
    )
    .await?
    {
        Ok(dp) => dp,
        Err(answer) => return Ok(Err(answer)),
    };

    let model_route = container::model_route_status(tx).await?;

    let mut input = json!({
        "instance_id": instance_id,
        "project_id": project.id,
        "created": created,
        "name": name,
        "name_converted_from": Value::Null,
        "root": Value::Null,
        "domain": Value::Null,
        "branch_override": branch_override,
        "checkout": checkout_path,
        "prepare_id": source_prepare_id,
        "repository": project.repository_url,
        "repository_identity": project.repository_identity,
        "default_branch": project.default_branch,
        "task_vm": false,
        "node_id": node_id,
        "initial_status": initial_status,
        "first_setup_pending": first_setup_pending,
        "user": node.user,
        "source_root": checkout_path,
        "participant_node_ids": [node_id],
        "seed_repository": seed_repository,
        "seed_commit": seed_commit,
        "seed_path": seed_path,
        "source_layout": source_layout,
        "route_id": route_id,
        "route_domain": route_domain,
        "setup_digest": setup_digest,
        "teardown_digest": teardown_digest,
        "php_version": project.php_version,
        "laravel": is_laravel,
        "ssh_execution": ssh_execution,
        "environment_keys": env_keys,
        "mail_keys_set": mail_keys_set,
        "members": [],
        "model_route": model_route,
        "run_budget_seconds": 1800,
    });
    if let Some(sel) = &selection {
        input["branch_selection"] = json!(sel);
    }
    if let Some(merge) = env_clone {
        input["environment_clone"] = merge;
    }
    if let Some(capture) = route_capture {
        if let Some(rc) = capture.get("route_create") {
            direct_provisioning["route"] = rc.clone();
        }
        if let Some(obj) = input.as_object_mut() {
            for (k, v) in capture {
                obj.insert(k, v);
            }
        }
    }
    input["direct_provisioning"] = direct_provisioning;

    if let Some(answer) = alias_intents::refuse_beside_engine_route_write(tx, &input).await? {
        return Ok(Err(answer));
    }
    if let Some(answer) = node_work_admission::check_on_worker(
        tx,
        Work {
            kind: KIND,
            node: node_id,
            input: &input,
            parent: None,
            caller,
            request_id,
        },
    )
    .await?
    {
        return Ok(Err(answer));
    }

    let lock = format!("instance:{instance_id}");
    if tx
        .query(
            "select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1",
        )
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        )));
    }

    let write_nodes = alias_intents::write_nodes(&input);
    let write_nodes_json = (!write_nodes.is_empty())
        .then(|| serde_json::to_string(&write_nodes))
        .transpose()?;
    let id = tx
        .query(
            "insert into operations
        (kind,operation_version,child_versions,target_type,target_id,node_id,lock_key,input,write_nodes,state,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (?,1,'[]','instance',?,?,?,?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id",
        )
        .bind(KIND)
        .bind(instance_id)
        .bind(node_id)
        .bind(&lock)
        .bind(input.to_string())
        .bind(write_nodes_json)
        .bind(format!("node:{caller}"))
        .bind(request_id)
        .bind(replay.map(|r| r.key.as_str()))
        .bind(replay.map(|r| r.fingerprint.as_str()))
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;

    // Clear fleet_start_pending if retrying an Instance (InstanceFleetOperation::admitted).
    tx.query("update instance_runtimes set fleet_start_pending=0 where instance_id=? and fleet_start_pending<>0")
        .bind(instance_id)
        .statement()
        .await?;

    let mut state = json!({
        "swamp_start": {
            "key": format!("operation:{id}"),
            "workflow": "operation-instance-create",
        }
    });
    if let Some(reason) = alias_intents::admit_clone_create_publication(tx, id, &mut input).await? {
        state["route_publication_reason"] = json!(reason);
        let updated_write_nodes = alias_intents::write_nodes(&input);
        let updated_write_nodes_json = (!updated_write_nodes.is_empty())
            .then(|| serde_json::to_string(&updated_write_nodes))
            .transpose()?;
        tx.query("update operations set input=?, write_nodes=?, state=?, sequence=sequence+1, updated_at=? where id=?")
            .bind(input.to_string())
            .bind(updated_write_nodes_json)
            .bind(state.to_string())
            .bind(&now)
            .bind(id)
            .statement()
            .await?;
    } else {
        tx.query("update operations set state=?, updated_at=? where id=?")
            .bind(state.to_string())
            .bind(&now)
            .bind(id)
            .statement()
            .await?;
    }
    swamp_start::enqueue_start(tx, id).await?;
    crate::firewall_notices::operation(tx, id, true, true).await?;
    let answer = accepted_operation(tx, id, false, request_id).await?;
    Ok(Ok(answer))
}

async fn reachable_nodes(
    tx: &mut AnyTransaction<'_>,
    caller: i64,
    unrestricted: bool,
) -> laravel::Result<Vec<i64>> {
    #[derive(laravel::db::FromRow)]
    struct NodeId {
        id: i64,
    }
    Ok(tx
        .query(
            "select id from nodes where ? or id in (
                select serving_node_id from node_access where consumer_node_id = ?
            )",
        )
        .bind(unrestricted)
        .bind(caller)
        .select_as::<NodeId>()
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect())
}

async fn load_project(
    tx: &mut AnyTransaction<'_>,
    project_id: i64,
) -> laravel::Result<Option<ProjectRow>> {
    tx.query(
        "select id, slug, type as kind, source_access, default_branch, repository_url,
                repository_identity, php_version, is_laravel
         from projects where id = ?",
    )
    .bind(project_id)
    .select_one_as::<ProjectRow>()
    .await
}

async fn assert_name_free(
    tx: &mut AnyTransaction<'_>,
    caller: i64,
    project: &ProjectRow,
    name: &str,
) -> laravel::Result<Option<Answer>> {
    let existing = tx
        .query("select id from instances where project_id=? and name=? limit 1")
        .bind(project.id)
        .bind(name)
        .scalar::<i64>()
        .await?;
    let Some(existing_id) = existing else {
        return Ok(None);
    };
    let owned = tx
        .query(
            "select id from operations where kind='instance.create' and target_type='instance'
             and target_id=? and triggered_by=? limit 1",
        )
        .bind(existing_id)
        .bind(format!("node:{caller}"))
        .scalar::<i64>()
        .await?
        .is_some();
    if !owned {
        return Ok(Some(error(
            StatusCode::CONFLICT,
            "instance.name_taken",
            &format!(
                "Project [{}] already has an Instance named [{name}].",
                project.slug
            ),
            json!({}),
        )));
    }
    Ok(None)
}

async fn load_existing_instance(
    tx: &mut AnyTransaction<'_>,
    project_id: i64,
    name: &str,
) -> laravel::Result<Option<ExistingInstance>> {
    tx.query(
        "select i.id, i.node_id, i.status, i.failed_step, i.first_setup_pending,
                i.root, i.branch_override, i.source_layout, i.checkout_path,
                i.source_prepare_id, i.seed_repository, i.seed_commit, i.seed_path,
                exists(select 1 from instance_runtimes r where r.instance_id=i.id) as has_runtime
         from instances i where i.project_id=? and i.name=? limit 1",
    )
    .bind(project_id)
    .bind(name)
    .select_one_as::<ExistingInstance>()
    .await
}

fn assert_retry(
    inst: &ExistingInstance,
    name: &str,
    node_id: i64,
    branch_override: Option<&str>,
) -> Option<Answer> {
    if inst.status == "removing" {
        return Some(error(
            StatusCode::CONFLICT,
            "instance.removal_conflict",
            &format!("Instance [{name}] is being removed."),
            json!({}),
        ));
    }
    if inst.node_id != node_id
        || inst.root.is_some()
        || inst.branch_override.as_deref() != branch_override
        || !(inst.source_layout == "checkout"
            || (inst.source_layout == "worktree" && inst.seed_repository.is_some()))
    {
        return Some(error(
            StatusCode::CONFLICT,
            "instance.placement_conflict",
            "Instance placement is immutable.",
            json!({}),
        ));
    }
    None
}

async fn source_folder_versions(
    tx: &mut AnyTransaction<'_>,
    source_id: i64,
) -> laravel::Result<(String, String)> {
    #[derive(laravel::db::FromRow)]
    struct SourceRuntime {
        incus_project: String,
        runtime_version: Option<String>,
        agent_version: Option<String>,
    }
    let row = tx
        .query("select incus_project, runtime_version, agent_version from instance_runtimes where instance_id=?")
        .bind(source_id)
        .select_one_as::<SourceRuntime>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let unshifted = row.incus_project == "orbit-instances-nested";
    Ok(container::folder_versions(
        unshifted,
        row.runtime_version.as_deref().unwrap_or_default(),
        row.agent_version.as_deref().unwrap_or_default(),
    ))
}

fn is_web_serving(kind: &str) -> bool {
    matches!(kind, "laravel-app" | "symfony-app")
}

async fn read_agent_instructions_digest(project_id: i64) -> laravel::Result<Option<String>> {
    #[derive(Deserialize)]
    struct Reply {
        digest: Option<String>,
    }
    let unavailable = || laravel::abort_with(503, "operation.admission_unavailable");
    let path = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER").ok_or_else(unavailable)?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP").ok_or_else(unavailable)?;
    let mut child = tokio::process::Command::new(php)
        .arg(path)
        .arg("agent-instructions-digest")
        .arg(project_id.to_string())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable())?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    let bytes = tokio::time::timeout(Duration::from_secs(3), async {
        let mut bytes = Vec::new();
        stdout.take(65_536).read_to_end(&mut bytes).await?;
        if !child.wait().await?.success() {
            return Err(std::io::Error::other("agent-instructions-digest failed"));
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    let reply: Reply = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    Ok(reply.digest)
}

async fn dispatch_refresh_agent_instructions(project_id: i64) {
    let (Some(path), Some(php)) = (
        std::env::var_os("ORBIT_RUST_CADDY_PROVIDER"),
        std::env::var_os("ORBIT_RUST_CADDY_PHP"),
    ) else {
        return;
    };
    let Ok(mut child) = tokio::process::Command::new(php)
        .arg(path)
        .arg("refresh-agent-instructions")
        .arg(project_id.to_string())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return;
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

async fn fetch_remote_heads(
    project: &ProjectRow,
) -> laravel::Result<Result<BTreeMap<String, String>, Answer>> {
    let head_unavailable = || {
        error(
            StatusCode::BAD_GATEWAY,
            "source.head_unavailable",
            &format!(
                "The Gateway could not read the remote branches of Project [{}].",
                project.slug
            ),
            json!({}),
        )
    };
    let Some(origin) = project.repository_url.as_deref() else {
        return Ok(Err(head_unavailable()));
    };
    let read = match super::worker_php_json("repository-read", &[project.id.to_string()]).await {
        Ok(read) if read["origin"] == origin && read["source_access"] == project.source_access => {
            read
        }
        _ => return Ok(Err(head_unavailable())),
    };
    let mut cmd = remote_heads_command(origin, read["token"].as_str());
    let Ok(mut child) = cmd.spawn() else {
        return Ok(Err(head_unavailable()));
    };
    let Some(stdout) = child.stdout.take() else {
        return Ok(Err(head_unavailable()));
    };
    const MAX_BYTES: u64 = 4_194_304;
    let output = tokio::time::timeout(Duration::from_secs(10), async {
        let mut bytes = Vec::new();
        stdout.take(MAX_BYTES + 1).read_to_end(&mut bytes).await?;
        let status = child.wait().await?;
        if bytes.len() as u64 > MAX_BYTES || !status.success() {
            return Err(std::io::Error::other("git ls-remote failed"));
        }
        Ok(bytes)
    })
    .await;
    let Ok(Ok(bytes)) = output else {
        return Ok(Err(head_unavailable()));
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(Err(head_unavailable()));
    };
    let mut heads = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Some((sha, refname)) = line.split_once('\t') else {
            return Ok(Err(head_unavailable()));
        };
        let Some(branch) = refname.strip_prefix("refs/heads/") else {
            return Ok(Err(head_unavailable()));
        };
        if !(sha.len() == 40 || sha.len() == 64)
            || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Ok(Err(head_unavailable()));
        }
        heads.insert(branch.to_owned(), sha.to_owned());
    }
    Ok(Ok(heads))
}

fn remote_heads_command(origin: &str, token: Option<&str>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-C")
        .arg("/");
    if let Some(token) = token {
        let encoded = STANDARD.encode(format!("x-access-token:{token}"));
        cmd.env("GIT_CONFIG_COUNT", "3")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {encoded}"),
            )
            .env("GIT_CONFIG_KEY_1", "url.https://github.com/.insteadOf")
            .env("GIT_CONFIG_VALUE_1", "git@github.com:")
            .env("GIT_CONFIG_KEY_2", "url.https://github.com/.insteadOf")
            .env("GIT_CONFIG_VALUE_2", "ssh://git@github.com/");
    }
    cmd.arg("ls-remote")
        .arg("--heads")
        .arg("--")
        .arg(origin)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

pub(super) fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

#[cfg(test)]
mod git_read_tests {
    use super::*;

    #[test]
    fn public_repository_without_installation_gets_an_anonymous_read() {
        let cmd = remote_heads_command("https://github.com/example/public.git", None);
        assert_eq!(
            cmd.as_std().get_args().last().unwrap(),
            "https://github.com/example/public.git"
        );
        assert!(
            !cmd.as_std()
                .get_envs()
                .any(|(key, _)| key == "GIT_CONFIG_VALUE_0")
        );
    }

    #[test]
    fn scoped_read_header_is_only_in_the_child_environment() {
        let cmd = remote_heads_command("https://github.com/example/private.git", Some("fixture"));
        let credential = STANDARD.encode("x-access-token:fixture");
        assert!(
            !cmd.as_std()
                .get_args()
                .any(|arg| arg.to_string_lossy().contains(&credential))
        );
        let env: BTreeMap<_, _> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert_eq!(
            env["GIT_CONFIG_KEY_0"],
            "http.https://github.com/.extraheader"
        );
        assert!(env["GIT_CONFIG_VALUE_0"] == format!("Authorization: Basic {credential}"));
    }

    #[test]
    fn git_resolves_both_authenticated_ssh_origins_over_https() {
        for origin in [
            "git@github.com:example/private.git",
            "ssh://git@github.com/example/private.git",
        ] {
            let cmd = remote_heads_command(origin, Some("fixture"));
            let output = std::process::Command::new("git")
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .envs(cmd.as_std().get_envs().filter_map(|(k, v)| Some((k, v?))))
                .args(["ls-remote", "--get-url", "--", origin])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(
                std::str::from_utf8(&output.stdout).unwrap().trim(),
                "https://github.com/example/private.git"
            );
        }
    }
}
