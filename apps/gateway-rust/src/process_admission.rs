//! Process placement, unit projection and Instance registration admission.

pub(crate) mod digest;
pub mod instance_layout;
pub mod node;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{
    engine,
    route_engine::{self, Step},
};

#[derive(laravel::db::FromRow)]
struct Registration {
    node_id: i64,
    lock_key: String,
    state: String,
}

/// Bind the prepared member steps under the registration's existing Process fence.
/// The caller holds the writer transaction and publishes the start after commit.
pub async fn admit_registration_member(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    process: i64,
    native_run: uuid::Uuid,
    deadline_ms: i64,
    steps: &[(String, Value)],
) -> laravel::Result<()> {
    let invalid = || engine::fail("engine.native_member_invalid");
    let fence = format!("process:{process}");
    let row = tx
        .query(
            "select node_id, lock_key, state from operations
             where id = ? and kind = 'instance.register' and status = 'running'
                 and cancel_requested_at is null and lock_key = ?
                 and json_extract(input, '$.rust_process_member') = ?
                 and exists (select 1 from processes p join instances i on i.id = p.owner_id
                     where p.id = ? and p.owner_type = 'instance' and i.id = operations.target_id
                         and i.node_id = operations.node_id)",
        )
        .bind(operation)
        .bind(&fence)
        .bind(process)
        .bind(process)
        .select_one_as::<Registration>()
        .await?
        .ok_or_else(invalid)?;
    let admitted_ms = engine::now_ms();
    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| invalid())?;
    if state["swamp_run_id"] != native_run.to_string()
        || state.get("engine").is_some()
        || deadline_ms <= admitted_ms
        || steps.is_empty()
    {
        return Err(invalid());
    }

    let target = row.node_id.to_string();
    let mut graph = Vec::with_capacity(steps.len());
    let mut prepared = serde_json::Map::new();
    for (name, spec) in steps {
        let action = spec["action"].as_str().ok_or_else(invalid)?;
        if !spec["input"].is_object()
            || !matches!(
                action,
                "account.read"
                    | "file.ensure"
                    | "file.read"
                    | "systemd.manager.ensure"
                    | "systemd.unit.ensure"
                    | "systemd.unit.read"
            )
            || spec.get("node").is_some_and(|node| *node != row.node_id)
            || spec.get("target").is_some_and(|value| *value != target)
        {
            return Err(invalid());
        }
        let after = graph
            .last()
            .map(|step: &Step| step.name.clone())
            .into_iter()
            .collect();
        graph.push(Step {
            name: name.clone(),
            node_id: row.node_id,
            action: action.to_owned(),
            target: target.clone(),
            after,
            budget_ms: spec["budget_ms"].as_i64().unwrap_or(180_000),
            resend_ms: spec["resend_ms"].as_i64().unwrap_or(10_000),
        });
        let mut spec = spec.clone();
        spec["node"] = json!(row.node_id);
        prepared.insert(name.clone(), spec);
    }
    route_engine::bind_steps(tx, operation, &graph).await?;
    state["engine"] = json!({
        "owner": "rust",
        "start_pending": true,
        "admitted_ms": admitted_ms,
        "started_ms": admitted_ms,
        "deadline_ms": deadline_ms,
        "budget_seconds": (deadline_ms - admitted_ms - 1) / 1000 + 1,
        "receipt_plan": {
            "kind": "instance.register",
            "fence": row.lock_key,
            "steps": prepared,
            "native_run": native_run.to_string(),
        },
    });
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}

/// Placement and account evidence captured by Instance registration.
pub struct RegistrationUnit<'a> {
    pub process: i64,
    pub name: &'a str,
    pub rendered_unit: &'a str,
    pub user: &'a str,
    pub group: &'a str,
    pub uid: u32,
    pub home: &'a str,
}

/// Build and bind the signed host-unit installation plan for a registration.
/// The caller supplies the qualified account and rendered unit.
pub async fn admit_registration_unit(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    native_run: uuid::Uuid,
    deadline_ms: i64,
    unit: &RegistrationUnit<'_>,
) -> laravel::Result<()> {
    let steps = installation_steps(unit)?;
    admit_registration_member(tx, operation, unit.process, native_run, deadline_ms, &steps).await
}

fn service_name(id: i64, name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let alphanumeric = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    (id > 0
        && bytes.first().is_some_and(alphanumeric)
        && bytes.last().is_some_and(alphanumeric)
        && bytes.iter().all(|byte| alphanumeric(byte) || *byte == b'-'))
    .then(|| format!("orbit-process-{id}-{name}.service"))
}

fn installation_steps(unit: &RegistrationUnit<'_>) -> laravel::Result<Vec<(String, Value)>> {
    let invalid = || engine::fail("process.installation_input_invalid");
    if unit.user.is_empty()
        || unit.user == "root"
        || unit.group.is_empty()
        || unit.uid == 0
        || !unit.home.starts_with('/')
        || unit.rendered_unit.is_empty()
    {
        return Err(invalid());
    }

    let service = service_name(unit.process, unit.name).ok_or_else(invalid)?;
    let path = format!("/etc/systemd/system/{service}");
    let marker = format!("/run/orbit-process-reload-{}", unit.process);
    let encoded = STANDARD.encode(unit.rendered_unit);
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| invalid())?;
    const BUDGET_MS: i64 = 20_000;

    Ok([
        ("confirm-account", json!({
            "action":"account.read", "input":{"user":unit.user},
            "expect":{"state":"present","user":unit.user,"group":unit.group,"uid":unit.uid,"home":unit.home},
        })),
        ("check-mount", json!({
            "action":"file.read", "input":{"path":"/"}, "expect":{"state":"present","type":"directory"},
        })),
        ("publish-unit", json!({
            "action":"file.ensure", "input":{"path":path,"state":"file","content":{"blob":{"base64":encoded}},
                "owner":{"user":"root","group":"root","mode":"0644"}},
        })),
        ("load-unit-file", json!({
            "action":"systemd.manager.ensure",
            "input":{"reloaded":true,"budget_ms":BUDGET_MS,"files":{"nonce":hex::encode(nonce),"marker":marker,"units":[service]}},
            "when":{"step":"publish-unit","changed":true},
        })),
        ("apply-unit", json!({
            "action":"systemd.unit.ensure",
            "input":{"unit":service,"enabled":false,"state":"running","budget_ms":BUDGET_MS,"strict":true},
        })),
        ("verify-unit", json!({
            "action":"systemd.unit.read", "input":{"unit":service,"budget_ms":BUDGET_MS},
            "expect":{"load_state":"loaded","active_state":"active","unit_file_state":"disabled"},
        })),
        ("clear-reload-marker", json!({
            "action":"file.ensure", "input":{"path":marker,"state":"absent"},
        })),
    ].into_iter().map(|(name, spec)| (name.to_owned(), spec)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn binds_only_the_registrations_process_and_native_run() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for schema in [
                "create table instances (id integer, node_id integer)",
                "create table processes (id integer, owner_id integer, owner_type text)",
                "create table operations (id integer, kind text, status text, node_id integer, target_id integer,
                    lock_key text, state text, input text, cancel_requested_at text)",
                "create table operation_engine_steps (operation_id integer, name text, node_id integer,
                    action text, target text, after text, status text, sends integer, budget_ms integer,
                    resend_ms integer, on_failure integer, optional integer, created_at text, updated_at text)",
                "insert into instances values (9,2)",
                "insert into processes values (7,9,'instance'), (8,10,'instance')",
            ] {
                db.query(schema).statement().await?;
            }
            let run = uuid::Uuid::new_v4();
            db.query(
                "insert into operations values (1,'instance.register','running',2,9,'process:7',?,?,null)",
            )
            .bind(json!({"swamp_run_id": run.to_string()}).to_string())
            .bind(json!({"rust_process_member": 7}).to_string())
            .statement()
            .await?;
            let unit = RegistrationUnit {
                process: 7,
                name: "worker",
                rendered_unit: "[Service]\nExecStart=/bin/true\n",
                user: "orbit",
                group: "orbit",
                uid: 1000,
                home: "/home/orbit",
            };
            let steps = installation_steps(&unit)?;
            assert_eq!(steps[2].1["input"]["path"], "/etc/systemd/system/orbit-process-7-worker.service");
            let mut tx = db.begin().await?;
            let deadline = engine::now_ms() + 60_000;
            assert!(admit_registration_member(&mut tx, 1, 8, run, deadline, &steps).await.is_err());
            assert!(admit_registration_member(&mut tx, 1, 7, uuid::Uuid::new_v4(), deadline, &steps).await.is_err());
            admit_registration_unit(&mut tx, 1, run, deadline, &unit).await?;
            assert!(admit_registration_member(&mut tx, 1, 7, run, deadline, &steps).await.is_err());
            tx.commit().await?;
            assert_eq!(db.query("select count(*) from operation_engine_steps")
                .scalar::<i64>().await?, Some(7));
            assert_eq!(db.query("select json_extract(state, '$.engine.receipt_plan.native_run') from operations")
                .scalar::<String>().await?, Some(run.to_string()));
            Ok(())
        }).await
    }
}
