//! Committed snapshots for the ordinary PHP Gateway's private dashboard channels.
//! The stand-alone fixture runs its own engine. Only the shared PHP-consumer topology has a relay.
use laravel::db::{
    AnyTransaction,
    sqlx::{AssertSqlSafe, SqlSafeStr, SqlStr},
};

pub(crate) const OPERATION_SNAPSHOT: &str = "insert into rust_firewall_notices (type, fleet, notice)
        select ?, ?, json_object('id',id,'kind',kind,'target_type',target_type,'target_id',target_id,
            'status',status,'sequence',sequence,'current_step',current_step) from operations where id = ?";

pub(crate) fn shared_worker() -> bool {
    std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty())
}

/// A command whose Activity the Rust ingress stages for Reverb. Each operation declares its commands in its own module with
/// `activity_command!`, so parallel operations never edit one shared list.
pub(crate) struct ActivityCommand(pub &'static str);

inventory::collect!(ActivityCommand);

/// Declare a command whose Activity the Rust ingress broadcasts.
macro_rules! activity_command {
    ($command:literal) => {
        ::inventory::submit! { $crate::firewall_notices::ActivityCommand($command) }
    };
}

pub(crate) use activity_command;

/// The declared commands, sorted and unique, as one SQL list: `'a','b'`.
fn activity_command_list() -> String {
    let mut commands: Vec<&str> = inventory::iter::<ActivityCommand>
        .into_iter()
        .map(|command| command.0)
        .collect();
    commands.sort_unstable();
    commands.dedup();
    assert!(
        commands.iter().all(|command| command
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b':' || byte == b'_' || byte == b'-')),
        "an Activity command holds only lower-case letters, ':', '_' and '-'"
    );
    commands
        .iter()
        .map(|command| format!("'{command}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Only the Rust ingress connection stages Activity here. PHP ingress
/// publishes its own Activity through its observers.
pub(crate) fn activity_hooks() -> [SqlStr; 2] {
    let commands = activity_command_list();
    [
        ("created", "INSERT", ""),
        ("updated", "UPDATE", "AND OLD.status = 'running' AND NEW.status != 'running'"),
    ]
    .map(|(event, operation, changed)| {
        AssertSqlSafe(format!(
            "CREATE TEMP TRIGGER orbit_firewall_activity_{event} AFTER {operation} ON main.activity_log
             WHEN NEW.log_name = 'commands' AND NEW.command IN ({commands}) {changed}
             BEGIN
                 INSERT INTO rust_firewall_notices(type, fleet, notice)
                 VALUES ('activity.{event}', 1, json_object(
                     'id', NEW.id, 'request_id', NEW.request_id, 'command', NEW.command, 'status', NEW.status,
                     'caller_node_id', NEW.caller_node_id, 'target_node_id', NEW.target_node_id, 'error_code', NEW.error_code,
                     'duration_ms', NEW.duration_ms,
                     'occurred_at', coalesce(strftime('%Y-%m-%dT%H:%M:%S', NEW.created_at)||'+00:00', '')));
             END"
        )).into_sql_str()
    })
}

/// A worker-side Activity has no ingress trigger when PHP relays committed notices.
pub(crate) async fn worker_activity(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    created: bool,
) -> laravel::Result<()> {
    if !shared_worker() || crate::broadcast_stage::enabled() {
        return Ok(());
    }
    tx.query("insert into rust_firewall_notices (type, fleet, notice)
        select ?, 1, json_object('id',id,'request_id',request_id,'command',command,'status',status,
        'caller_node_id',caller_node_id,'target_node_id',target_node_id,'error_code',error_code,
        'duration_ms',duration_ms,'occurred_at',coalesce(strftime('%Y-%m-%dT%H:%M:%S',created_at)||'+00:00',''))
        from activity_log where id=?")
        .bind(if created { "activity.created" } else { "activity.updated" })
        .bind(id).statement().await?;
    Ok(())
}

pub async fn operation(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    created: bool,
    fleet: bool,
) -> laravel::Result<()> {
    if shared_worker() {
        committed_operation(tx, id, created, fleet).await?;
    }
    Ok(())
}

pub(crate) async fn committed_operation(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    created: bool,
    fleet: bool,
) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        return Ok(());
    }
    tx.query(OPERATION_SNAPSHOT)
        .bind(if created {
            "operation.created"
        } else {
            "operation.updated"
        })
        .bind(fleet)
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

pub async fn deleted(tx: &mut AnyTransaction<'_>, rule: i64) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query("INSERT INTO rust_broadcast_outbox(event, channel, snapshot) SELECT 'firewall.deleted', 'orbit', json_array(id,port,protocol,source) FROM firewall_rules WHERE id = ?")
            .bind(rule).statement().await?;
        return Ok(());
    }

    if shared_worker() {
        tx.query("insert into rust_firewall_notices (type, fleet, notice)
            select 'firewall.deleted', 1, json_object('id',id,'port',port,'protocol',protocol,'source',source)
            from firewall_rules where id = ?").bind(rule).statement().await?;
    }
    Ok(())
}

pub async fn created(tx: &mut AnyTransaction<'_>, rule: i64) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query("INSERT INTO rust_broadcast_outbox(event, channel, snapshot) SELECT 'firewall.created', 'orbit', json_array(r.id,r.node_id,n.name,r.label,r.action,r.source,r.protocol,r.port,
                r.status,'active',r.failed_step,r.error_code) FROM firewall_rules r JOIN nodes n ON n.id=r.node_id WHERE r.id = ?")
            .bind(rule).statement().await?;
        return Ok(());
    }

    if shared_worker() {
        tx.query("insert into rust_firewall_notices (type, fleet, notice)
            select 'firewall.created', 1, json_object('id',r.id,'node_id',r.node_id,'node',n.name,'label',r.label,
            'action',r.action,'source',r.source,'protocol',r.protocol,'port',r.port,'status',r.status,
            'backend_status','active','failed_step',r.failed_step,'error_code',r.error_code)
            from firewall_rules r join nodes n on n.id=r.node_id where r.id=?").bind(rule).statement().await?;
    }
    Ok(())
}

#[cfg(test)]
mod activity_command_tests {
    use super::{activity_command_list, activity_hooks};

    #[test]
    fn the_declared_commands_form_one_sorted_sql_list_in_both_hooks() {
        let list = activity_command_list();
        let commands: Vec<&str> = list
            .split(',')
            .map(|item| item.trim_matches('\''))
            .collect();
        assert!(
            commands.contains(&"firewall:allow") && commands.contains(&"conn:environment:renew")
        );
        assert!(
            commands.windows(2).all(|pair| pair[0] < pair[1]),
            "sorted and unique: {list}"
        );
        for hook in activity_hooks() {
            assert!(hook.as_str().contains(&format!("NEW.command IN ({list})")));
        }
    }
}
