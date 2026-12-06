use std::{net::IpAddr, path::Path, sync::LazyLock, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::Mutex, time::Instant};

use crate::{
    activity_http::gateway_db,
    engine::{TERMINAL, WRITER, change, claim, fail, now, now_ms, operation, state_of, steps},
};

use super::{
    super::EngineHandler,
    control_ssh::{Endpoint, ReadError, SshIdentity, scan},
    ssh_operations::{IDENTITY, control_node, stopped},
};

const KIND: &str = "node.add";
// not declared with local_plan!: ssh_operations::plans() serves it only while this Gateway controls SSH.
pub(crate) const PLAN: &str = "node.add.existing_mac.v1";
const BIND: &str = "Bind the Node identity";
const CHECK: &str = "Check the Node";
static LOCAL_ENROLLMENT: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

#[derive(Deserialize)]
struct Intent {
    platform: String,
    expected_architecture: Option<String>,
    address: IpAddr,
    managed_user: String,
    bootstrap: Bootstrap,
    identity: Identity,
}

#[derive(Deserialize)]
struct Bootstrap {
    host: String,
    port: u16,
    user: String,
    fingerprint: String,
}

#[derive(Deserialize)]
struct Identity {
    control_node_id: i64,
    public_key: String,
}

async fn advance(id: i64) -> laravel::Result<()> {
    let _local = LOCAL_ENROLLMENT.lock().await;
    let (saved, intent, deadline) = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else {
            return Ok(());
        };
        let mut state = state_of(&row);
        if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let deadline = state["engine"]["deadline_ms"]
            .as_i64()
            .ok_or_else(|| fail("engine.owner_mismatch"))?;
        let saved: Value = serde_json::from_str(&row.input).map_err(fail)?;
        let intent: Intent = serde_json::from_value(saved["intent"].clone()).map_err(fail)?;
        let target: Option<(Option<i64>, i64, String)> = tx
            .query("select node_id, target_id, target_type from operations where id=?")
            .bind(id)
            .select_one_as()
            .await?;
        let admitted = &saved["intent"];
        if state["engine"]["owner"] != "rust"
            || state["engine"]["plan"] != PLAN
            || state["swamp_run_id"] != format!("engine-{id}")
            || !target.is_some_and(|(node, target, kind)| {
                kind == "node"
                    && node == Some(target)
                    && row.lock_key.as_deref() == Some(&format!("node:{target}"))
                    && saved["participant_node_ids"]
                        == json!([intent.identity.control_node_id, target])
            })
            || intent.platform != "macos"
            || admitted["roles"] != json!([])
            || saved["execution_secrets"] != json!([])
            || !steps(&mut tx, id).await?.is_empty()
        {
            return Err(fail("engine.owner_mismatch"));
        }
        let time = now_ms();
        if state["engine"]["started_ms"].is_null() {
            state["engine"]["started_ms"] = json!(time);
        }
        if let Some(outcome) = stopped(&row, time, deadline) {
            finish(&mut tx, id, state, outcome).await?;
            tx.commit().await?;
            return Ok(());
        }
        change(
            &mut tx,
            id,
            false,
            "status='running', started_at=coalesce(started_at,?), state=?, current_step=?",
            vec![json!(now()), state, json!("Read the host key")],
        )
        .await?;
        tx.commit().await?;
        (saved, intent, deadline)
    };

    let end =
        Instant::now() + Duration::from_millis(deadline.saturating_sub(now_ms()).max(0) as u64);
    let observed = tokio::select! {
        outcome = read(&intent, end) => Some(outcome),
        stop = wait_for_stop(id) => { stop?; None },
    };
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else {
        return Ok(());
    };
    let state = state_of(&row);
    if TERMINAL.contains(&row.status.as_str()) || !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    if serde_json::from_str::<Value>(&row.input).map_err(fail)? != saved {
        return Err(fail("engine.owner_mismatch"));
    }
    let outcome = stopped(&row, now_ms(), deadline)
        .or(observed)
        .ok_or_else(|| fail("engine.stop_unconfirmed"))?;
    finish(&mut tx, id, state, outcome).await?;
    tx.commit().await
}

async fn wait_for_stop(id: i64) -> laravel::Result<()> {
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    loop {
        interval.tick().await;
        let mut tx = gateway_db()?.begin().await?;
        let row = operation(&mut tx, id).await?;
        tx.commit().await?;
        match row {
            Some(row)
                if row.cancel_requested_at.is_some() || TERMINAL.contains(&row.status.as_str()) =>
            {
                return Ok(());
            }
            None => return Ok(()),
            _ => {}
        }
    }
}

async fn finish(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: i64,
    mut state: Value,
    outcome: Value,
) -> laravel::Result<()> {
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["finished_ms"] = json!(now_ms());
    state["engine"]["node_outcome"] = outcome;
    change(
        tx,
        id,
        false,
        "status='running', started_at=coalesce(started_at,?), state=?, current_step=null",
        vec![json!(now()), state],
    )
    .await
}

async fn read(intent: &Intent, deadline: Instant) -> Value {
    let result = async {
        let phase = |_| Failure::new("Read the platform");
        let identity = SshIdentity::configured(Path::new(IDENTITY)).map_err(phase)?;
        if control_node() != Some(intent.identity.control_node_id)
            || !identity
                .matches_public_key(&intent.identity.public_key, deadline)
                .await
        {
            return Err(Failure::new("Read the platform"));
        }
        let bootstrap = Endpoint::new(
            &intent.bootstrap.host,
            intent.bootstrap.port,
            &intent.bootstrap.user,
        )
        .map_err(phase)?;
        let address = intent.address.to_string();
        let managed = Endpoint::new(&address, 22, &intent.managed_user).map_err(phase)?;
        observe_existing_mac(
            &identity,
            &bootstrap,
            &managed,
            intent.address,
            &intent.bootstrap.fingerprint,
            intent.expected_architecture.as_deref(),
            deadline,
        )
        .await
    }
    .await;
    match result {
        Ok(observation) => json!({"status":"succeeded","result":{"steps":{
            (BIND): observation.evidence(), (CHECK): {"status":"succeeded"}
        }}}),
        Err(failure) => {
            let mut steps = json!({(failure.step): {"status":"failed"}});
            if let Some(code) = failure.code {
                steps[failure.step]["error_code"] = json!(code);
            }
            if let Some(observation) = failure.observation {
                steps[BIND] = observation.evidence();
            }
            json!({"status":"failed","failed_step":failure.step,
                "result":{"steps":steps,"failed_step":failure.step}})
        }
    }
}

#[derive(Debug)]
pub(super) struct Failure {
    step: &'static str,
    observation: Option<Observation>,
    code: Option<&'static str>,
}

impl Failure {
    fn new(step: &'static str) -> Self {
        Self {
            step,
            observation: None,
            code: None,
        }
    }

    fn binding(code: &'static str) -> Self {
        Self {
            code: Some(code),
            ..Self::new(BIND)
        }
    }

    fn after_binding(step: &'static str, observation: &Observation) -> Self {
        Self {
            observation: Some(observation.clone()),
            ..Self::new(step)
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Observation {
    pub architecture: &'static str,
    pub fingerprint: String,
    pub public_key: String,
}

impl Observation {
    fn evidence(&self) -> Value {
        let (algorithm, key) = self.public_key.split_once(' ').expect("validated SSH pin");
        json!({"status":"succeeded","stdout":json!({"probed":true,"architecture":self.architecture,
            "host_type":algorithm,"public_key":key,"host_key_fingerprint":self.fingerprint}).to_string()})
    }
}

pub(super) async fn observe_existing_mac(
    identity: &SshIdentity<'_>,
    bootstrap: &Endpoint<'_>,
    managed: &Endpoint<'_>,
    address: IpAddr,
    fingerprint: &str,
    expected_architecture: Option<&str>,
    deadline: Instant,
) -> Result<Observation, Failure> {
    if !managed.is_managed(address, bootstrap) || !address.is_ipv4() {
        return Err(Failure::new("Read the platform"));
    }
    let pin = scan(bootstrap, fingerprint, deadline)
        .await
        .map_err(|error| {
            let step = if error == ReadError::PinMismatch {
                "Require approved host key"
            } else {
                "Read the host key"
            };
            Failure::new(step)
        })?;
    let read = |endpoint, command, limit| {
        identity.read(
            endpoint,
            &pin,
            command,
            &[],
            limit,
            deadline,
            Duration::from_secs(30),
        )
    };
    let platform = read(bootstrap, "uname -sm", 256)
        .await
        .map_err(|_| Failure::new("Read the platform"))?;
    let platform = std::str::from_utf8(&platform)
        .map_err(|_| Failure::binding("node.platform_mismatch"))?
        .trim();
    let mut fields = platform.split_ascii_whitespace();
    if fields.next() != Some("Darwin") {
        return Err(Failure::binding("node.platform_mismatch"));
    }
    let architecture = match fields.next() {
        Some("arm64" | "aarch64") => "arm64",
        Some("x86_64" | "amd64") => "x86_64",
        _ => return Err(Failure::binding("node.architecture_unsupported")),
    };
    if expected_architecture.is_some_and(|value| value != architecture) {
        return Err(Failure::binding("node.architecture_mismatch"));
    }
    let observation = Observation {
        architecture,
        fingerprint: pin.fingerprint().into(),
        public_key: pin.public_key(),
    };
    let managed_platform = read(managed, "uname -sm", 256)
        .await
        .map_err(|_| Failure::after_binding("Verify managed access", &observation))?;
    let tunnel = read(managed, "ifconfig", 64 * 1024)
        .await
        .map_err(|_| Failure::after_binding("Inspect the Mac tunnel-0", &observation))?;
    if std::str::from_utf8(&managed_platform).map(str::trim) != Ok(platform)
        || !std::str::from_utf8(&tunnel)
            .is_ok_and(|output| output.contains(&format!("inet {address} ")))
    {
        return Err(Failure::after_binding(CHECK, &observation));
    }
    Ok(observation)
}

crate::families::engine_handler!(HANDLER);
