//! Admission for the Metrics credential rotation, run on the Metrics Node's executor.
use laravel::axum::http::StatusCode;
use laravel::db::AnyTransaction;
use serde_json::json;
use sha2::{Digest, Sha256};

pub(super) use super::metrics_credentials_worker::KIND;
use super::metrics_credentials_worker::{
    ACTION, ACTIVE_KEY, FENCE, PENDING_KEY, admit_step, protected_setting, recipient,
};
use crate::activity_http::{Answer, error, gateway_db};
use crate::credential_admission::Replay;
use crate::engine;
use crate::public_http::{operation_receipt, operation_replay_receipt};

#[derive(laravel::db::FromRow)]
struct MetricNode {
    id: i64,
    status: String,
    platform: String,
    wireguard_ip: Option<String>,
}

fn reject(status: StatusCode, code: &'static str, message: &str) -> Answer {
    error(status, code, message, json!({}))
}

/// The Metrics Node cannot run the rotation on its executor: no WireGuard address for Grafana, no recorded recipient key,
/// or no report of `grafana.admin_password.rotate`. Nothing is recorded.
fn executor_unavailable() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "metrics.executor_unavailable",
        "The Metrics Node cannot run the credential reset on its executor. Converge it with node:converge --base, then retry.",
    )
}

struct Target {
    node: i64,
    address: String,
}

async fn target(tx: &mut AnyTransaction<'_>) -> laravel::Result<Result<Target, Answer>> {
    let metrics = tx
        .query(
            "select n.id, n.status, n.platform, n.wireguard_ip
                from node_roles r join nodes n on n.id = r.node_id
                where r.role = 'metrics' and r.status = 'active' limit 2",
        )
        .select_as::<MetricNode>()
        .await?;
    let [node] = metrics.as_slice() else {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "metrics.assignment_missing",
            "Credential reset requires one active Metrics assignment.",
        )));
    };
    if node.status != "active" || node.platform != "linux" {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "metrics.node_inactive",
            "Reset requires its active Linux Metrics Node.",
        )));
    }
    Ok(Ok(Target {
        node: node.id,
        address: node.wireguard_ip.clone().unwrap_or_default(),
    }))
}

/// Whether the Node can run the rotation: Grafana's address, the recorded recipient key, and the reported action.
async fn executor_ready(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    address: &str,
) -> laravel::Result<bool> {
    if address.parse::<std::net::Ipv4Addr>().is_err() || recipient(tx, node).await?.is_none() {
        return Ok(false);
    }
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|report| {
            serde_json::from_value::<orbit_nats::machine::NodeCapabilities>(report).ok()
        });
    Ok(reports(report.as_ref()))
}

fn reports(report: Option<&orbit_nats::machine::NodeCapabilities>) -> bool {
    let name = ACTION.name();
    report.is_some_and(|report| {
        report.actions.iter().any(|action| action == name)
            && report.node_targets.iter().any(|target| target == name)
    })
}

async fn pending_fingerprint(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<String> {
    let exists = tx
        .query("select count(*) from settings where scope_type = 'node' and scope_id = ? and key = ? and value is not null and value <> ''")
        .bind(node).bind(PENDING_KEY).scalar::<i64>().await? == Some(1);
    let plaintext = if exists {
        protected_setting(tx, node, PENDING_KEY)
            .await?
            .ok_or_else(|| engine::fail("could not read pending Metrics credential"))?
            .1
    } else {
        let mut bytes = [0; 24];
        getrandom::fill(&mut bytes).map_err(engine::fail)?;
        use base64::Engine as _;
        let pending = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let encrypted = laravel::crypt::encrypt_string(&pending)?;
        tx.query("insert into settings (scope_type,scope_id,key,value,is_secret,created_at,updated_at)
                  values ('node',?,?,?,1,datetime('now'),datetime('now'))
                  on conflict(scope_type,scope_id,key) do update set value = excluded.value, is_secret = 1, updated_at = excluded.updated_at")
            .bind(node).bind(PENDING_KEY).bind(encrypted).statement().await?;
        pending
    };
    Ok(hex::encode(Sha256::digest(plaintext.as_bytes())))
}

pub(crate) async fn commit(request_id: &str, identity: Option<Replay>) -> laravel::Result<Answer> {
    let writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    if let Some(identity) = &identity
        && let Some(answer) = operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(answer);
    }
    if tx.query("select id from operations where lock_key = ? or
        (status in ('queued','running','waiting') and
         (kind in ('metrics.enable','metrics.disable','metrics.credentials_reset') or
          (kind in ('node.role_add','node.role_converge','node.role_remove','node.role_relocate') and json_extract(input,'$.role') = 'metrics'))) limit 1")
        .bind(FENCE).scalar::<i64>().await?.is_some()
    {
        return Ok(reject(StatusCode::CONFLICT, "operation.target_busy", "Another Metrics Operation holds the role or its credential."));
    }
    let Target { node, address } = match target(&mut tx).await? {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    if protected_setting(&mut tx, node, ACTIVE_KEY)
        .await?
        .is_none()
    {
        return Ok(reject(
            StatusCode::CONFLICT,
            "metrics.credentials_missing",
            "The stored Grafana credential is missing.",
        ));
    }
    // Checked before the pending generation exists, so a refusal records nothing.
    if !executor_ready(&mut tx, node, &address).await? {
        return Ok(executor_unavailable());
    }
    let fingerprint = pending_fingerprint(&mut tx, node).await?;
    let now = engine::now();
    let longest = tx
        .query("select unixepoch(finished_at) - unixepoch(started_at) from operations
                where kind = ? and status = 'succeeded' and json_extract(state,'$.swamp_run_id') is not null
                and finished_at between datetime('now','-14 days') and datetime('now')
                and unixepoch(finished_at) >= unixepoch(started_at)
                order by unixepoch(finished_at) - unixepoch(started_at) desc limit 1")
        .bind(KIND)
        .scalar::<i64>()
        .await?;
    let budget = longest.map_or(900, |seconds| 900.max(((seconds + 39) / 40) * 60));
    let input = json!({"address":address,"pending_fingerprint":fingerprint});
    let id = tx
        .query("insert into operations
             (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,
              triggered_by,request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at)
             values (1,?,'metrics',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?) returning id")
        .bind(KIND).bind(node).bind(node).bind(input.to_string()).bind(request_id)
        .bind(identity.as_ref().map(|r| r.key.as_str()))
        .bind(identity.as_ref().map(|r| r.fingerprint.as_str()))
        .bind(FENCE).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("missing Metrics operation ID"))?;
    let state = json!({
        "engine":{"owner":"rust","local_plan":KIND,"deadline_ms":engine::now_ms()+budget*1000,
                  "budget_seconds":budget,"start_pending":true},
        "swamp_run_id":format!("engine-{id}")
    });
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    admit_step(&mut tx, id, node).await?;
    crate::firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = operation_receipt(&mut tx, id, request_id).await?;
    crate::credential_admission::commit(tx).await?;
    drop(writer);
    if let Err(error) = engine::publish_start(id).await {
        tracing::warn!(operation = id, %error, "Metrics start remains pending");
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::crypt::{Cipher, Encrypter};

    #[test]
    fn the_node_must_report_the_rotation_as_a_node_target() {
        let report = |actions: &[&str], targets: &[&str]| orbit_nats::machine::NodeCapabilities {
            actions: actions.iter().map(|name| (*name).to_owned()).collect(),
            node_targets: targets.iter().map(|name| (*name).to_owned()).collect(),
            features: vec![],
            version: "0.0.0".into(),
            clock_synchronized: None,
        };
        let name = ACTION.name();
        assert!(reports(Some(&report(&[name], &[name]))));
        assert!(!reports(Some(&report(&[name], &[]))));
        assert!(!reports(Some(&report(&[], &[name]))));
        assert!(!reports(None));
    }

    #[tokio::test]
    async fn pending_generation_is_encrypted_and_reused_until_settlement() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db().unwrap();
            db.query("create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer, created_at text, updated_at text, unique(scope_type, scope_id, key))")
                .statement().await.unwrap();
            let mut tx = db.begin().await.unwrap();
            let fingerprint = pending_fingerprint(&mut tx, 4).await.unwrap();
            let (stored, pending) = protected_setting(&mut tx, 4, PENDING_KEY).await.unwrap().unwrap();
            assert_eq!(fingerprint, hex::encode(Sha256::digest(pending.as_bytes())));
            assert!(!stored.contains(&pending));
            assert_eq!(pending_fingerprint(&mut tx, 4).await.unwrap(), fingerprint);
            tx.commit().await.unwrap();

            let mut tx = db.begin().await.unwrap();
            assert_eq!(pending_fingerprint(&mut tx, 4).await.unwrap(), fingerprint);
            tx.query("update settings set value = 'corrupt'").statement().await.unwrap();
            assert!(pending_fingerprint(&mut tx, 4).await.is_err());
            assert_eq!(tx.query("select value from settings").scalar::<String>().await.unwrap().as_deref(), Some("corrupt"));
            tx.rollback().await.unwrap();
        }).await;
    }
}
