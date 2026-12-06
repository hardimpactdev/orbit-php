use super::*;
use orbit_executor_core::executor::ORDER_EXPIRED;
use orbit_nats::machine::Outcome;

const REMOVE_FAILED: &str = "database.server_remove_failed";
const REMOVE_INCOMPLETE: &str = "database.server_remove_incomplete";
const READBACK_MISMATCH: &str = "docker.readback_mismatch";

static DEFINITION: Definition = Definition {
    kind: "database.test",
    fence: |input| input["fence"].as_str().map(str::to_owned),
    steps: &[
        StepDefinition {
            name: "inspect",
            action: Action::DockerContainerRead,
            budget_ms: 60_000,
            resend_ms: 10_000,
            order_input: |intent, _| Ok(intent["read"].clone()),
            evidence: |_, _, outcome| match outcome {
                Outcome::Output { stdout } if stdout == "observed" => Some(json!(stdout)),
                _ => None,
            },
            failure_code: |_| REMOVE_FAILED,
        },
        StepDefinition {
            name: "ensure",
            action: Action::DockerContainerEnsure,
            budget_ms: 60_000,
            resend_ms: 10_000,
            order_input: |_, _| unreachable!("these tests never publish a host action"),
            evidence: |_, prior, outcome| {
                (prior == Some(&json!("observed")) && matches!(outcome, Outcome::Applied { .. }))
                    .then(|| json!({"backend":"absent"}))
            },
            failure_code: |raw| match raw {
                Some(READBACK_MISMATCH) => REMOVE_INCOMPLETE,
                _ => REMOVE_FAILED,
            },
        },
    ],
    project: |tx, _, proof| {
        Box::pin(async move {
            tx.query("delete from resource where id=1")
                .statement()
                .await?;
            Ok(proof.clone())
        })
    },
    project_failure: Some(|tx, _, _, step, code| {
        Box::pin(async move {
            tx.query("update resource set error_code=?")
                .bind(code)
                .statement()
                .await?;
            Ok(match (step, code) {
                ("inspect", _) => "Inspect fixture",
                (_, REMOVE_INCOMPLETE) => "Check it is gone",
                _ => "Remove fixture",
            })
        })
    }),
};

fn setup(file: &tempfile::NamedTempFile) -> laravel::Application {
    let uri = format!("sqlite://{}", file.path().display());
    laravel::Application::configure()
        .with_config(move |config, _| {
            config.database.add_connection(
                "gateway",
                laravel::config::database::ConnectionConfig::new(uri),
            );
        })
        .try_create()
        .unwrap()
}

async fn admit() {
    let db = gateway_db().unwrap();
    for sql in [
        "create table operations (id integer primary key, kind text, node_id integer,
         status text, lock_key text, cancel_requested_at text, state text, input text,
         sequence integer default 0, current_step text, started_at text, finished_at text,
         updated_at text, error_code text, failed_step text, result text)",
        "create table operation_engine_steps (id integer primary key, operation_id integer,
         name text, node_id integer, action text, target text, after text, status text,
         sends integer, budget_ms integer, resend_ms integer, created_at text, updated_at text,
         first_sent_ms integer, first_order_expires_ms integer, resend_at_ms integer, done_ms integer,
         output text, error_code text)",
        "create table resource (id integer primary key, error_code text)",
        "insert into resource (id) values (1)",
        r#"insert into operations (id,kind,node_id,status,lock_key,input)
           values (1,'database.test',9,'queued','process:1','{"fence":"process:1","read":{"replay":"first"}}')"#,
    ] {
        db.query(laravel::db::sqlx::AssertSqlSafe(sql)).statement().await.unwrap();
    }
    let mut tx = db.begin().await.unwrap();
    record_start(&mut tx, 1, &DEFINITION).await.unwrap();
    tx.commit().await.unwrap();
}

async fn published(name: &str) {
    let db = gateway_db().unwrap();
    db.query("update operation_engine_steps set status='sent',sends=1,first_order_expires_ms=?,resend_at_ms=?
              where name=?").bind(bus::now_ms() + 8_000).bind(bus::now_ms() + 10_000)
        .bind(name).statement().await.unwrap();
    db.query("update operations set status='running'")
        .statement()
        .await
        .unwrap();
}

async fn current() -> Run {
    let mut tx = gateway_db().unwrap().begin().await.unwrap();
    load(&mut tx, 1, &DEFINITION).await.unwrap().unwrap()
}

#[tokio::test]
async fn cancelled_unpublished_run_clears_its_fence_without_sending() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file)
        .scope(async || {
            admit().await;
            let db = gateway_db().unwrap();
            db.query("update operations set cancel_requested_at='requested'")
                .statement()
                .await
                .unwrap();
            advance(&DEFINITION, 1, true).await.unwrap();
            assert_eq!(
                db.query("select status from operations where lock_key is null")
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .as_deref(),
                Some("cancelled")
            );
            assert_eq!(
                db.query("select sum(sends) from operation_engine_steps")
                    .scalar::<i64>()
                    .await
                    .unwrap(),
                Some(0)
            );
        })
        .await;
}

#[tokio::test]
async fn published_run_retains_fence_on_cancel_and_stops_resending_at_journal_limit() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file)
        .scope(async || {
            admit().await;
            published("inspect").await;
            let db = gateway_db().unwrap();
            db.query("update operations set cancel_requested_at='requested'")
                .statement()
                .await
                .unwrap();
            let run = current().await;
            assert_eq!(next(&run, bus::now_ms(), true), Next::Wait);
            assert_eq!(
                next(&run, run.step.resend_at_ms.unwrap(), false),
                Next::Wait
            );
            assert_eq!(next(&run, run.step.resend_at_ms.unwrap(), true), Next::Send);
            assert_eq!(
                next(
                    &run,
                    run.step.first_order_expires_ms.unwrap() + DONE_RETENTION_MS as i64,
                    true
                ),
                Next::Hold
            );
            assert_eq!(run.op.lock_key.as_deref(), Some("process:1"));
        })
        .await;
}

#[tokio::test]
async fn cancellation_after_read_prevents_the_next_order() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file)
        .scope(async || {
            admit().await;
            published("inspect").await;
            let db = gateway_db().unwrap();
            db.query("update operations set cancel_requested_at='requested'")
                .statement()
                .await
                .unwrap();
            on_receipt(
                &DEFINITION,
                9,
                json!({
                    "operation":"1:inspect","action":"docker.container.read","target":"9",
                    "status":"output","stdout":"observed"
                }),
            )
            .await
            .unwrap();
            assert_eq!(
                db.query("select status from operations")
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .as_deref(),
                Some("cancelled")
            );
            assert_eq!(
                db.query("select sends from operation_engine_steps where name='ensure'")
                    .scalar::<i64>()
                    .await
                    .unwrap(),
                Some(0)
            );
            assert_eq!(
                db.query("select count(*) from resource")
                    .scalar::<i64>()
                    .await
                    .unwrap(),
                Some(1)
            );
        })
        .await;
}

#[tokio::test]
async fn bound_terminal_receipt_qualifies_and_accepts_replay() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file).scope(async || {
        admit().await;
        let db = gateway_db().unwrap();
        db.query("update operation_engine_steps set status='done',output=?,done_ms=? where name='inspect'")
            .bind(json!("observed").to_string()).bind(bus::now_ms()).statement().await.unwrap();
        let result = json!({
            "status":"applied","operation":"1:ensure","target":"9","action":"docker.container.ensure","changes":1
        });
        on_receipt(&DEFINITION, 9, result.clone()).await.unwrap(); // Nothing sent.
        published("ensure").await;
        on_receipt(&DEFINITION, 8, result.clone()).await.unwrap();
        for (field, invalid) in [("target", "8"), ("action", "docker.container.read"), ("operation", "1:inspect"), ("operation", "01:ensure")] {
            let mut line = result.clone();
            line[field] = json!(invalid);
            on_receipt(&DEFINITION, 9, line).await.unwrap();
        }
        let expired = json!({"status":"failed","operation":"1:ensure","target":"9",
            "action":"docker.container.ensure","code":ORDER_EXPIRED});
        on_receipt(&DEFINITION, 9, expired).await.unwrap();
        assert_eq!(db.query("select count(*) from resource").scalar::<i64>().await.unwrap(), Some(1));
        assert_eq!(current().await.previous, Some(json!("observed")));
        let replay = json!({"status":"refused","reason":"replayed_nonce","operation":"1:ensure","first":result});
        db.query("update operations set cancel_requested_at='requested'").statement().await.unwrap();
        on_receipt(&DEFINITION, 9, replay.clone()).await.unwrap();
        on_receipt(&DEFINITION, 9, replay).await.unwrap();
        assert_eq!(db.query("select count(*) from resource").scalar::<i64>().await.unwrap(), Some(0));
        assert_eq!(db.query("select result from operations where status='succeeded' and lock_key is null and sequence=1")
            .scalar::<String>().await.unwrap(), Some(json!({"backend":"absent"}).to_string()));
    }).await;
}

#[tokio::test]
async fn projection_error_settles_after_one_receipt() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file).scope(async || {
        admit().await;
        let db = gateway_db().unwrap();
        db.query("update operation_engine_steps set status='done',output=?,done_ms=? where name='inspect'")
            .bind(json!("observed").to_string()).bind(bus::now_ms()).statement().await.unwrap();
        published("ensure").await;
        db.query("update operation_engine_steps set resend_at_ms=0 where name='ensure'")
            .statement().await.unwrap();
        assert_eq!(next(&current().await, bus::now_ms(), true), Next::Send);

        let definition = Definition {
            project: |tx, _, proof| Box::pin(async move {
                tx.query("delete from resource where id=1").statement().await?;
                Err(bus::fail(format!("fixture projection rejected {proof}")))
            }),
            ..DEFINITION
        };
        let code = "engine.projection_failed";
        let receipt = json!({
            "status":"applied","operation":"1:ensure","target":"9","action":"docker.container.ensure","changes":1
        });
        on_receipt(&definition, 9, receipt.clone()).await.unwrap();

        let settled = db.query("select result from operations where status='failed' and error_code=?
                             and failed_step='Remove fixture' and lock_key is null and sequence=1")
            .bind(code).scalar::<String>().await.unwrap();
        assert_eq!(settled, Some(json!({"error_code":code}).to_string()));
        assert_eq!(db.query("select error_code from resource where id=1")
            .scalar::<String>().await.unwrap().as_deref(), Some(code));

        advance(&definition, 1, true).await.unwrap();
        on_receipt(&definition, 9, receipt).await.unwrap();
        assert_eq!(db.query("select sends from operation_engine_steps where name='ensure' and status='failed'
                            and error_code=? and resend_at_ms is null and output is null and done_ms is not null")
            .bind(code).scalar::<i64>().await.unwrap(), Some(1));
        assert_eq!(db.query("select sequence from operations").scalar::<i64>().await.unwrap(), Some(1));
    }).await;
}

#[tokio::test]
async fn unpublished_deadline_projects_failure_with_public_step_name() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file)
        .scope(async || {
            admit().await;
            let db = gateway_db().unwrap();
            db.query("update operations set state=json_set(state,'$.engine.admitted_ms',0)")
                .statement()
                .await
                .unwrap();
            advance(&DEFINITION, 1, true).await.unwrap();
            assert_eq!(
                db.query(
                    "select failed_step from operations where status='failed' and lock_key is null"
                )
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
                Some("Inspect fixture")
            );
            assert_eq!(
                db.query("select error_code from resource")
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .as_deref(),
                Some(REMOVE_FAILED)
            );
        })
        .await;
}

#[tokio::test]
async fn receipt_failure_maps_executor_code_before_projection() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file).scope(async || {
        admit().await;
        let db = gateway_db().unwrap();
        db.query("update operation_engine_steps set status='done',output=?,done_ms=? where name='inspect'")
            .bind(json!("observed").to_string()).bind(bus::now_ms()).statement().await.unwrap();
        published("ensure").await;
        on_receipt(&DEFINITION, 9, json!({
            "status":"failed","operation":"1:ensure","target":"9",
            "action":"docker.container.ensure","code":READBACK_MISMATCH
        })).await.unwrap();
        assert_eq!(db.query("select failed_step from operations where status='failed' and lock_key is null")
            .scalar::<String>().await.unwrap().as_deref(), Some("Check it is gone"));
        assert_eq!(db.query("select error_code from resource").scalar::<String>().await.unwrap().as_deref(),
            Some(REMOVE_INCOMPLETE));
        assert_eq!(db.query("select result from operations").scalar::<String>().await.unwrap(),
            Some(json!({"error_code":REMOVE_INCOMPLETE}).to_string()));
    }).await;
}

#[tokio::test]
async fn a_resumed_removal_drop_runs_even_with_cancellation() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file)
        .scope(async || {
            admit().await;
            let mut run = current().await;
            let definition = &super::super::destroy::worker::ENGINE;
            let check = &definition.steps[1];
            let resume = super::super::destroy::worker::recovery(&definition.steps[2]).unwrap();
            run.op.kind = super::super::destroy::KIND.to_owned();
            run.op.cancel_requested_at = Some("requested".into());
            run.spec = *check;
            assert_eq!(next(&run, run.ready_ms, false), Next::Cancel);
            run.spec = resume;
            assert_eq!(
                next(&run, run.ready_ms + resume.budget_ms, false),
                Next::Send
            );
        })
        .await;
}

async fn admit_create() -> &'static Definition {
    admit().await;
    let db = gateway_db().unwrap();
    db.query("delete from operation_engine_steps")
        .statement()
        .await
        .unwrap();
    db.query("update operations set kind='database.create',lock_key='database_server:7',state=null,input=?")
        .bind(json!({"server_id":7,"create_attempt":"0123456789abcdef0123456789abcdef"}).to_string())
        .statement().await.unwrap();
    let def = &super::super::create::worker::ENGINE;
    let mut tx = db.begin().await.unwrap();
    record_start(&mut tx, 1, def).await.unwrap();
    tx.commit().await.unwrap();
    def
}

async fn ready_create(name: &str) {
    let db = gateway_db().unwrap();
    db.query(
        "update operation_engine_steps set status='done',output=?,done_ms=? where id <
              (select id from operation_engine_steps where name=?)",
    )
    .bind(
        json!({"id":"a".repeat(64),"started_at":"2026-12-05T00:00:00Z","server":"pgsql:7:23"})
            .to_string(),
    )
    .bind(bus::now_ms())
    .bind(name)
    .statement()
    .await
    .unwrap();
    published(name).await;
}

#[tokio::test]
async fn definitive_create_login_failure_releases_the_server_fence() {
    let fixture = tempfile::NamedTempFile::new().unwrap();
    setup(&fixture)
        .scope(async || {
            let def = admit_create().await;
            ready_create("attest-login").await;
            on_receipt(
                def,
                9,
                json!({
                    "status":"failed","operation":"1:attest-login","target":"9",
                    "action":"database.login.read","code":"database.login_unverified"
                }),
            )
            .await
            .unwrap();
            let db = gateway_db().unwrap();
            assert_eq!(
                db.query(
                    "select error_code from operations where status='failed' and lock_key is null"
                )
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
                Some("database.owner_login_failed")
            );
        })
        .await;
}

#[tokio::test]
async fn ambiguous_create_recovery_keeps_the_same_intent_and_ignores_cancellation_until_confirmed()
{
    let fixture = tempfile::NamedTempFile::new().unwrap();
    setup(&fixture)
        .scope(async || {
            let def = admit_create().await;
            ready_create("create-database").await;
            let db = gateway_db().unwrap();
            let mut tx = db.begin().await.unwrap();
            let original = load(&mut tx, 1, def).await.unwrap().unwrap();
            assert!(
                begin_create_recovery(&mut tx, 1, def, &original)
                    .await
                    .unwrap()
            );
            tx.commit().await.unwrap();
            db.query("update operations set cancel_requested_at='requested'")
                .statement()
                .await
                .unwrap();
            let mut tx = db.begin().await.unwrap();
            let recovery = load(&mut tx, 1, def).await.unwrap().unwrap();
            assert_eq!(recovery.spec.name, "resume-create-database");
            assert_eq!(recovery.intent, original.intent);
            assert_eq!(recovery.previous, original.previous);
            assert_eq!(recovery.op.lock_key, original.op.lock_key);
            assert_eq!(
                next(&recovery, recovery.ready_ms + recovery.spec.budget_ms, true),
                Next::Send
            );
            assert!(
                !begin_create_recovery(&mut tx, 1, def, &recovery)
                    .await
                    .unwrap()
            );
            tx.commit().await.unwrap();
            published("resume-create-database").await;
            on_receipt(def, 9, json!({
                "status":"output","operation":"1:resume-create-database","target":"9",
                "action":"database.schema.create",
                "stdout":json!({"server":"pgsql:7:23","owner":null,"databases":null}).to_string()
            })).await.unwrap();
            assert_eq!(
                db.query("select status from operations where lock_key is null")
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .as_deref(),
                Some("cancelled")
            );
        })
        .await;
}

#[test]
fn only_the_imports_poll_is_an_order_outside_the_journal() {
    let import = &super::super::import::ENGINE;
    let poll = &import.steps[2];
    let intent = json!({"load":"0123456789abcdef0123456789abcdef"});
    assert!(order_input(import.kind, poll, &intent, None).is_ok());
    assert!(order_input("database.test", poll, &intent, None).is_err());
    assert!(polled(import.kind, "read-load"));
    assert!(!polled(import.kind, "start-load") && !polled("database.test", "read-load"));
    assert!(
        fleet_broadcast(import.kind)
            && fleet_broadcast(super::super::create::worker::KIND)
            && fleet_broadcast(super::super::read::KIND)
            && !fleet_broadcast("database.test")
    );
}

#[test]
fn the_read_step_may_run_outside_the_journal_only_for_reads() {
    let read = &super::super::read::ENGINE;
    let step = &read.steps[1];
    assert_eq!(step.name, super::super::read::READ_STEP);
    assert!(step.action.read_only());
    let intent = json!({"container_port":5432,"host":"10.45.0.2","port":15432,"user":"shop","driver":"pgsql",
        "database":"shop","mode":"tables","table":null});
    let inspected = json!({"id":"c","started_at":"2026-12-06T00:00:00Z"});
    assert!(order_input(read.kind, &read.steps[0], &intent, None).is_ok());
    assert!(order_input(read.kind, step, &intent, Some(&inspected)).is_ok());
    assert!(order_input("database.test", step, &intent, Some(&inspected)).is_err());
}

#[test]
fn an_external_read_runs_only_its_read_step() {
    let read = &super::super::read::ENGINE;
    let intent = json!({"external":true,"host":"db.example.com","port":5432,"user":"shop","driver":"pgsql",
        "database":"shop","mode":"query","table":null});
    let steps = steps_for(read, &intent);
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].name, super::super::read::READ_STEP);
    let order = order_input(read.kind, &steps[0], &intent, None).unwrap();
    assert_eq!(
        order["external"],
        json!({"host":"db.example.com","port":5432,"user":"shop"})
    );
    assert!(order.get("run").is_none());
    let managed = json!({"container_port":5432,"host":"10.45.0.2","port":15432,"user":"shop","driver":"pgsql",
        "database":"shop","mode":"tables","table":null});
    assert_eq!(steps_for(read, &managed).len(), 2);
}

#[tokio::test]
async fn sql_write_recovery_keeps_its_identity_and_never_uses_read_resends() {
    let file = tempfile::NamedTempFile::new().unwrap();
    setup(&file)
        .scope(async || {
            admit().await;
            published("inspect").await;
            let mut run = current().await;
            run.op.kind = super::super::write::KIND.to_owned();
            run.spec = super::super::write::ENGINE.steps[1];
            run.step.action = run.spec.action.name().to_owned();
            run.ready_ms = 10_000;
            run.step.first_order_expires_ms = Some(18_000);
            run.step.resend_at_ms = Some(45_000);

            assert!(!unjournaled_read(&run.op.kind, run.spec.name));
            assert!(!run.spec.action.read_only());
            assert!(run.spec.action.receipt_fenced());
            assert!(run.spec.action.at_most_once());
            assert_eq!(
                run.spec.action.replay(&json!({})),
                orbit_executor_core::action::Replay::AtMostOnce
            );
            assert!(!run.spec.action.outside_journal(&json!({})));
            let first = bus::order_payload(
                1,
                run.spec.name,
                run.op.node_id,
                run.spec.action.name(),
                &run.step.target,
                json!({}),
            )
            .unwrap();
            let recovered = bus::order_payload(
                1,
                run.spec.name,
                run.op.node_id,
                run.spec.action.name(),
                &run.step.target,
                json!({}),
            )
            .unwrap();
            assert_eq!(first.operation, recovered.operation);
            assert_eq!(first.target, recovered.target);
            assert_eq!(next(&run, 45_000, true), Next::Send);
            run.op.cancel_requested_at = Some("requested".to_owned());
            assert_eq!(next(&run, 45_000, true), Next::DrainWrite(130_000));
            run.op.cancel_requested_at = None;
            run.step.resend_at_ms = Some(write_drain_deadline(&run));
            assert_eq!(next(&run, 45_000, true), Next::Wait);
            assert_eq!(next(&run, 130_000, true), Next::WriteUnknown);
        })
        .await;
}
