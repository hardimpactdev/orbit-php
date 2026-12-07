//! Immutable container identity and pending predecessor for Conn removals.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

/// Conn requires explicit consent or a successful live workspace read.
#[allow(
    dead_code,
    reason = "The Conn destroy alias consumes this after replay"
)]
pub(crate) fn acknowledge_unsaved(bytes: &[u8]) -> Result<bool, crate::activity_http::Answer> {
    use crate::public_http::{strict_body, validation_error};

    const FIELD: &str = "acknowledge_unsaved";
    let fields = strict_body(bytes, &[FIELD], false)?;
    match fields.get(FIELD) {
        Some(Value::Bool(value)) => Ok(*value),
        None | Some(Value::Null) => Err(validation_error(
            FIELD,
            "The acknowledge unsaved field is required.",
        )),
        Some(Value::String(value)) if value.trim().is_empty() => Err(validation_error(
            FIELD,
            "The acknowledge unsaved field is required.",
        )),
        Some(Value::Array(value)) if value.is_empty() => Err(validation_error(
            FIELD,
            "The acknowledge unsaved field is required.",
        )),
        Some(Value::Object(value)) if value.is_empty() => Err(validation_error(
            FIELD,
            "The acknowledge unsaved field is required.",
        )),
        _ => Err(validation_error(
            FIELD,
            "The acknowledge unsaved field must be true or false.",
        )),
    }
}

/// Record the public alias after request replay, workspace consent and capture.
#[allow(
    dead_code,
    reason = "The Conn destroy handler consumes this after capture"
)]
pub(crate) async fn record(
    tx: &mut AnyTransaction<'_>,
    envelope: Value,
    capture: crate::families::instance::native_destroy::Captured,
    caller_node: i64,
    request_id: &str,
    key: &str,
    fingerprint: &str,
) -> laravel::Result<i64> {
    use crate::families::instance::{admission, native_destroy};

    let input = native_destroy::intent(envelope, capture)?;
    admission::record_destroy(
        tx,
        &input,
        &format!("node:{caller_node}"),
        Some(request_id),
        Some(admission::ConnDestroyKey {
            caller_node,
            key,
            fingerprint,
        }),
    )
    .await
}

/// Record a retained-retry or already-assembled native destroy input with Conn's replay key.
pub(crate) async fn record_prepared(
    tx: &mut AnyTransaction<'_>,
    input: &Value,
    caller_node: i64,
    request_id: &str,
    key: &str,
    fingerprint: &str,
) -> laravel::Result<i64> {
    use crate::families::instance::admission;

    admission::record_destroy(
        tx,
        input,
        &format!("node:{caller_node}"),
        Some(request_id),
        Some(admission::ConnDestroyKey {
            caller_node,
            key,
            fingerprint,
        }),
    )
    .await
}

#[derive(laravel::db::FromRow)]
struct Runtime {
    incus_project: String,
    container_name: String,
    clone_source_instance_id: Option<i64>,
    inner_volume: Option<String>,
    ci_hold: bool,
}

/// Capture the removal's container identity from its reservation. The
/// removal ledger must keep this snapshot when the operation is retried.
pub(crate) async fn container(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Option<Value>> {
    let runtime = tx.query(
        "select r.incus_project,r.container_name,r.clone_source_instance_id,r.inner_volume,
            coalesce(r.incus_project='orbit-instances-nested' and i.task_workspace_owner_id is not null
                and exists(select 1 from operations o where o.kind='proof.command' and o.target_type='task_group'
                           and o.target_id=i.task_workspace_owner_id),0) as ci_hold
         from instance_runtimes r join instances i on i.id=r.instance_id where i.id=?",
    ).bind(instance).select_one_as::<Runtime>().await?;
    Ok(runtime.map(|runtime| identity(instance, runtime)))
}

fn identity(instance: i64, runtime: Runtime) -> Value {
    let mut result = json!({
        "instance_id": instance,
        "project": runtime.incus_project,
        "name": runtime.container_name,
        "acl": runtime.container_name,
        "pool": "orbit-instances",
        "mirror": format!("/var/lib/orbit/instance-repositories/{instance}.git"),
        "firewall_prefix": format!("orbit:instance-{instance}-"),
        "asleep_marker": format!("/data/caddy/orbit/hibernation/app-instance-{instance}.asleep"),
    });
    if let Some(source) = runtime.clone_source_instance_id {
        result["clone_source_instance_id"] = json!(source);
    }
    if let Some(volume) = runtime.inner_volume {
        result["inner_volume"] = json!(volume);
    }
    if runtime.ci_hold {
        result["ci_hold"] = json!(true);
    }
    result
}

/// The fenced create or completion a Conn removal waits for. The caller
/// requests its cancellation in the transaction that admits the removal.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) async fn predecessor(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
) -> laravel::Result<Option<i64>> {
    tx.query(
        "select id from operations where lock_key=? and (
            (kind='instance.create' and status not in ('succeeded','failed','cancelled','interrupted'))
                or kind='instance.complete')
         order by kind='instance.create' desc limit 1",
    )
    .bind(format!("instance:{instance}"))
    .scalar()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_consent_requires_an_explicit_json_boolean() {
        assert!(acknowledge_unsaved(br#"{"acknowledge_unsaved":true}"#).unwrap());
        assert!(!acknowledge_unsaved(br#"{"acknowledge_unsaved":false}"#).unwrap());
        let answer = acknowledge_unsaved(br#"{"acknowledge_unsaved":"true"}"#).unwrap_err();
        assert_eq!(
            answer.1["error"]["details"]["acknowledge_unsaved"],
            json!(["The acknowledge unsaved field must be true or false."])
        );
        let answer = acknowledge_unsaved(b"{}").unwrap_err();
        assert_eq!(
            answer.1["error"]["details"]["acknowledge_unsaved"],
            json!(["The acknowledge unsaved field is required."])
        );
    }

    #[test]
    fn removal_preserves_the_recorded_container_and_its_cleanup_ownership() {
        let captured = identity(
            12,
            Runtime {
                incus_project: "orbit-instances-nested".into(),
                container_name: "instance-12".into(),
                clone_source_instance_id: Some(5),
                inner_volume: Some("volume-12".into()),
                ci_hold: true,
            },
        );
        assert_eq!(
            captured,
            json!({
                "instance_id": 12,
                "project": "orbit-instances-nested",
                "name": "instance-12",
                "acl": "instance-12",
                "pool": "orbit-instances",
                "clone_source_instance_id": 5,
                "inner_volume": "volume-12",
                "ci_hold": true,
                "mirror": "/var/lib/orbit/instance-repositories/12.git",
                "firewall_prefix": "orbit:instance-12-",
                "asleep_marker": "/data/caddy/orbit/hibernation/app-instance-12.asleep",
            })
        );
    }
}
