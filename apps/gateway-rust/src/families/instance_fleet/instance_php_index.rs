//! Receipt-bound refresh for a Gateway-admitted application seed.
use std::time::Duration;

use laravel::Result;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Operation, claim, end, gateway_db, incompatible,
    instance_php_index_policy::{
        FingerprintCursor, Observer, PendingFingerprint, Promotion, PromotionStep, Quiescence,
        Snapshot,
    },
    load,
};
use crate::engine::{self, StepRow, WRITER, receipt_bound};

const KIND: &str = "instance.php_index";
pub(crate) const PLAN: &str = "instance.php_index.r1";
const RETRY_MS: i64 = 10_000;
const FAILURE: &str = "instance.container_seed_failed";
const BUILD_FAILURE: &str = "instance.php_index_failed";
const MOVED: &str = "instance.php_index_seed_moved";

#[derive(Deserialize)]
struct Target {
    at: Value,
    git_read: Value,
    build: Value,
    seed_commit: String,
    units: Vec<String>,
    #[serde(default)]
    manifest: Value,
    manifest_sha256: String,
}

impl Target {
    fn validate(&self, row: &Operation, input: &Value) -> Result<()> {
        let c = &input["container"];
        let instance = &self.at["instance"];
        if row.lock_key.as_deref() != Some(&format!("instance:{}", row.target_id))
            || c["project"] != "orbit-instances"
            || c["name"] != format!("instance-{}", row.target_id)
            || c["project"] != instance["project"]
            || c["name"] != instance["name"]
            || self.build["at"] != self.at
            || self.build["checkout"] != c["php_index"]["root"]
            || self.git_read["worktree"] != c["workspace"]
            || input["seed_commit"] != self.seed_commit
            || !matches!(self.seed_commit.len(), 40 | 64)
            || !self
                .seed_commit
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            || !["inner_volume", "fleet", "seed_hold", "seed_keep"]
                .iter()
                .all(|field| c[*field].is_null())
            || input["seed_refresh"] == true
            || self.units.len() > 64
            || !self.manifest.is_object()
            || self.manifest_sha256.len() != 64
            || !self
                .manifest_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(incompatible());
        }
        Ok(())
    }

    fn home(&self) -> Result<&str> {
        self.build["home"].as_str().ok_or_else(incompatible)
    }

    fn root(&self) -> Result<&str> {
        self.build["checkout"].as_str().ok_or_else(incompatible)
    }

    fn account(&self) -> Result<(u32, u32)> {
        let number = |name| {
            self.build[name]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or_else(incompatible)
        };
        Ok((number("uid")?, number("gid")?))
    }

    fn seed(&self) -> String {
        format!("seed-{}", self.seed_commit)
    }

    fn stage(&self) -> String {
        format!("next-{}", self.seed_commit)
    }

    fn resource(&self) -> Value {
        json!({"project":self.at["instance"]["project"], "instance":self.at["instance"]["name"], "timeout_ms":120_000})
    }

    fn snapshot(&self, name: &str, state: &str) -> Value {
        let mut order = self.resource();
        order["name"] = json!(name);
        order["state"] = json!(state);
        if state == "present" {
            order["stateful"] = json!(false);
        }
        order
    }
}

struct PlanStep {
    name: String,
    action: &'static str,
    input: Value,
    success: &'static str,
    cleanup: bool,
}

impl PlanStep {
    fn new(name: &str, action: &'static str, input: Value) -> Self {
        Self {
            name: name.into(),
            action,
            input,
            success: "applied",
            cleanup: false,
        }
    }

    fn output(mut self) -> Self {
        self.success = "output";
        self
    }

    fn cleanup(mut self) -> Self {
        self.cleanup = true;
        self
    }
}

enum Next {
    Send(PlanStep),
    End(Value),
    Observe,
}

fn output(rows: &[StepRow], name: &str) -> Option<Value> {
    rows.iter()
        .find(|row| row.name == name && row.status == "done")
        .and_then(|row| row.output.as_deref())
        .and_then(|output| serde_json::from_str(output).ok())
}

fn row<'a>(rows: &'a [StepRow], name: &str) -> Option<&'a StepRow> {
    rows.iter().find(|row| row.name == name)
}

fn finish(
    status: &str,
    code: Option<&str>,
    phase: Option<&str>,
    commit: &str,
    promoted: bool,
    agent: &Value,
    skipped: bool,
) -> Next {
    let mut result = if status == "succeeded" {
        json!({"commit":commit, "phases_passed":["php_index","seed"]})
    } else {
        json!({"error_code":code, "failed_phase":phase,
            "phases_passed":if phase==Some("seed") {json!(["php_index"])} else {json!([])}})
    };
    if promoted {
        result["seed_promoted"] = true.into();
        result["seed_agent_digest"] = agent.clone();
    }
    if skipped {
        result["php_index_skipped"] =
            "The Node's runtime folder has no phpactor yet: converge the Node.".into();
    }
    Next::End(json!({"status":status,"error_code":code,"result":result}))
}

pub(super) async fn read(id: i64, node: i64, action: &str, input: Value) -> Result<Value> {
    let reply = engine::request_read(id, node, "index-point", action, input)
        .await?
        .filter(|reply| reply["status"] == "output")
        .ok_or_else(incompatible)?;
    serde_json::from_str(reply["stdout"].as_str().ok_or_else(incompatible)?).map_err(engine::fail)
}

async fn snapshots(id: i64, node: i64, target: &Target) -> Result<Vec<Snapshot>> {
    let reply = read(id, node, "incus.instance.read", json!({
        "name":target.at["instance"]["name"],"project":target.at["instance"]["project"],"timeout_seconds":10,
    })).await?;
    if reply["state"] != "present" || reply["status"] != "Running" {
        return Err(incompatible());
    }
    serde_json::from_value(reply["snapshots"].clone()).map_err(engine::fail)
}

enum Fingerprint {
    More,
    OlderRuntime,
    Ready(String),
}

async fn fingerprint(
    observer: &Observer<'_>,
    target: &Target,
    active: &mut Value,
    phase: &str,
) -> Result<Fingerprint> {
    let mut cursor = if active[phase].is_null() {
        let php = observer
            .resolve(target.build["php"].as_str().ok_or_else(incompatible)?)
            .await?
            .ok_or_else(incompatible)?;
        let Some(phpactor) = observer
            .resolve(target.build["phpactor"].as_str().ok_or_else(incompatible)?)
            .await?
        else {
            return Ok(Fingerprint::OlderRuntime);
        };
        // Tool resolution is its own continuation. Keep reads from sharing the page's time budget.
        active[phase] = json!(FingerprintCursor::new(&phpactor, &php, target.root()?));
        return Ok(Fingerprint::More);
    } else {
        serde_json::from_value::<FingerprintCursor>(active[phase].clone()).map_err(engine::fail)?
    };
    let next = cursor
        .advance(
            observer,
            target.root()?,
            &format!("{}/.cache/phpactor/index", target.home()?),
        )
        .await?;
    if let Some(digest) = next {
        active[phase] = Value::Null;
        Ok(Fingerprint::Ready(digest))
    } else {
        active[phase] = json!(cursor);
        Ok(Fingerprint::More)
    }
}

fn captured_file(reply: &Value) -> Result<Option<Value>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    if reply["state"] == "absent" {
        return Ok(None);
    }
    let bytes = STANDARD
        .decode(
            reply["content"]["base64"]
                .as_str()
                .ok_or_else(incompatible)?,
        )
        .map_err(engine::fail)?;
    if reply["size"].as_u64() != Some(bytes.len() as u64) {
        return Err(incompatible());
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

async fn observe_fingerprint(observer: &Observer<'_>, target: &Target) -> Result<Option<String>> {
    let value = observer
        .read(
            "file.read",
            &format!("{}/.cache/orbit-php-index.json", target.home()?),
            json!({"content":{"offset":0,"length":32768}}),
        )
        .await?;
    Ok(captured_file(&value)?
        .and_then(|file| file[target.root().ok()?].as_str().map(str::to_owned)))
}

/// The stock seed writes this workspace flag with the units stopped. The admission already
/// verified the rest of the manifest against its captured seed plan.
fn manifest_order(target: &Target, tree: &Value) -> Result<Value> {
    let modified = tree["modified"].as_u64().ok_or_else(incompatible)?;
    let untracked = tree["untracked"].as_u64().ok_or_else(incompatible)?;
    let hidden = tree["hidden_index_flags"]
        .as_bool()
        .ok_or_else(incompatible)?;
    let clean = modified == 0 && untracked == 0 && !hidden;
    Ok(
        json!({"at":target.at,"path":"/etc/orbit/seed-manifest.json",
        "from_sha256":target.manifest_sha256,"owner":{"uid":0,"gid":0,"mode":"0644"},
        "keys":[{"pointer":"/workspace_clean","state":"present","value":clean}]}),
    )
}

async fn next(
    id: i64,
    row_state: &Operation,
    target: &Target,
    state: &mut Value,
    steps: &[StepRow],
    stop: Option<&str>,
) -> Result<Next> {
    let observer = Observer {
        id,
        node: row_state.node_id,
        guest: &target.at,
    };
    let active = &mut state["engine"]["index_worker"];
    let result = |status, code, phase, promoted: bool, skipped| {
        finish(
            status,
            code,
            phase,
            &target.seed_commit,
            promoted,
            &target.manifest["agent_digest"],
            skipped,
        )
    };
    let send = |step| Ok(Next::Send(step));

    let entered = active["retake_entered"] == true;
    if !entered {
        if let Some(code) = stop {
            return Ok(result(
                if code == "operation.cancelled" {
                    "cancelled"
                } else {
                    "failed"
                },
                Some(code),
                None,
                false,
                false,
            ));
        }
        if steps.iter().any(|step| step.status == "failed") {
            return Ok(result(
                "failed",
                Some(BUILD_FAILURE),
                Some("php_index"),
                false,
                false,
            ));
        }
        if row(steps, "head").is_none() {
            return send(
                PlanStep::new("head", "git.worktree.read", target.git_read.clone()).output(),
            );
        }
        if output(steps, "head").is_none_or(|head| head["head"] != target.seed_commit) {
            return Ok(result(
                "failed",
                Some(MOVED),
                Some("php_index"),
                false,
                false,
            ));
        }
        if row(steps, "build").is_none() {
            let current = match fingerprint(&observer, target, active, "fingerprint_before").await?
            {
                Fingerprint::More => return Ok(Next::Observe),
                Fingerprint::OlderRuntime => None,
                Fingerprint::Ready(digest) => {
                    let saved = observe_fingerprint(&observer, target).await?;
                    if Some(&digest) == saved.as_ref() {
                        return Ok(result("succeeded", None, None, false, false));
                    }
                    Some(digest)
                }
            };
            // A missing executable reaches the primitive to distinguish a broken
            // runtime from one that has no Phpactor at all.
            let _ = current;
            return send(
                PlanStep::new("build", "phpactor.index.ensure", target.build.clone()).output(),
            );
        }
        if output(steps, "build").is_some_and(|build| build["index"] == "skipped") {
            return Ok(result("succeeded", None, None, false, true));
        }
        if output(steps, "build").is_none_or(|build| build["index"] != "updated") {
            return Ok(result(
                "failed",
                Some(BUILD_FAILURE),
                Some("php_index"),
                false,
                false,
            ));
        }
        if active["fingerprint"].is_null() {
            let digest = match fingerprint(&observer, target, active, "fingerprint_after").await? {
                Fingerprint::More => return Ok(Next::Observe),
                Fingerprint::OlderRuntime => return Err(incompatible()),
                Fingerprint::Ready(digest) => digest,
            };
            active["fingerprint"] = json!(PendingFingerprint::new(
                target.home()?,
                target.root()?,
                &digest
            ));
        }
        let pending: PendingFingerprint =
            serde_json::from_value(active["fingerprint"].clone()).map_err(engine::fail)?;
        let (uid, gid) = target.account()?;
        if row(steps, "cache").is_none() {
            return send(PlanStep::new(
                "cache",
                "file.ensure",
                pending.directory_order(&target.at, uid, gid),
            ));
        }
        if row(steps, "pending").is_none() {
            return send(PlanStep::new(
                "pending",
                "file.ensure",
                pending.write_order(&target.at, uid, gid),
            ));
        }
        if row(steps, "recheck").is_none() {
            return send(
                PlanStep::new("recheck", "git.worktree.read", target.git_read.clone()).output(),
            );
        }
        if output(steps, "recheck").is_none_or(|tree| tree["head"] != target.seed_commit) {
            return Ok(result("failed", Some(MOVED), Some("seed"), false, false));
        }
        let live = snapshots(id, row_state.node_id, target).await?;
        let seed = target.seed();
        let stage = target.stage();
        if live
            .iter()
            .any(|snap| snap.name != seed && snap.name != stage)
        {
            return Ok(result("failed", Some(FAILURE), Some("seed"), false, false));
        }
        active["old"] = json!(live.iter().find(|snap| snap.name == seed));
        if let Some(staged) = live.iter().find(|snap| snap.name == stage) {
            active["recovery"] = json!(Promotion {
                name: seed,
                old: live.iter().find(|snap| snap.name == target.seed()).cloned(),
                staged: staged.clone()
            });
        }
        active["retake_entered"] = true.into();
    }

    let quiescence = Quiescence {
        units: target.units.clone(),
    };
    let failed = steps.iter().any(|step| step.status == "failed");
    if !failed && stop.is_none() {
        for (index, unit) in target.units.iter().enumerate() {
            let name = format!("stop-{index}");
            if row(steps, &name).is_none() {
                return send(PlanStep::new(
                    &name,
                    "systemd.unit.ensure",
                    quiescence.order(&target.at, unit, false)?,
                ));
            }
        }
        if row(steps, "clean-read").is_none() {
            return send(
                PlanStep::new("clean-read", "git.worktree.read", target.git_read.clone()).output(),
            );
        }
        if row(steps, "manifest").is_none() {
            let tree = output(steps, "clean-read").ok_or_else(incompatible)?;
            if tree["head"] != target.seed_commit {
                active["seed_error"] = MOVED.into();
            } else if let Ok(order) = manifest_order(target, &tree) {
                return send(PlanStep::new("manifest", "json.ensure", order));
            } else {
                active["seed_error"] = FAILURE.into();
            }
        }
        if active["seed_error"].is_null() {
            if let Some(recovery) = active.get("recovery").filter(|value| !value.is_null()) {
                let plan: Promotion =
                    serde_json::from_value(recovery.clone()).map_err(engine::fail)?;
                if let Some(step) = promote(
                    "recover",
                    target,
                    &plan,
                    &snapshots(id, row_state.node_id, target).await?,
                )? {
                    return send(step);
                }
                active["old"] = json!({"name":target.seed(),"created_at":plan.staged.created_at});
                active["recovery"] = Value::Null;
                active["promoted"] = true.into();
            }
            let take = if active["old"].is_null() {
                target.seed()
            } else {
                target.stage()
            };
            if row(steps, "take").is_none() {
                return send(PlanStep::new(
                    "take",
                    "incus.snapshot.ensure",
                    target.snapshot(&take, "present"),
                ));
            }
            if output(steps, "take").and_then(|value| value.as_u64()) != Some(1) {
                return Err(incompatible());
            }
            let live = snapshots(id, row_state.node_id, target).await?;
            if active["take"].is_null() {
                let staged = live
                    .iter()
                    .find(|snap| snap.name == take)
                    .cloned()
                    .ok_or_else(incompatible)?;
                active["take"] = json!(Promotion {
                    name: target.seed(),
                    staged,
                    old: serde_json::from_value(active["old"].clone()).map_err(engine::fail)?,
                });
            }
            let plan: Promotion =
                serde_json::from_value(active["take"].clone()).map_err(engine::fail)?;
            if plan.staged.name != plan.name
                && let Some(step) = promote("promote", target, &plan, &live)?
            {
                return send(step);
            }
            active["promoted"] = true.into();
        }
    }
    for (index, unit) in target.units.iter().enumerate() {
        let name = format!("resume-{index}");
        if row(steps, &name).is_none() {
            return send(
                PlanStep::new(
                    &name,
                    "systemd.unit.ensure",
                    quiescence.order(&target.at, unit, true)?,
                )
                .cleanup(),
            );
        }
    }

    let promoted = active["promoted"] == true;
    if let Some(code) = stop {
        return Ok(result(
            if code == "operation.cancelled" {
                "cancelled"
            } else {
                "failed"
            },
            Some(code),
            Some("seed"),
            promoted,
            false,
        ));
    }
    if failed || !active["seed_error"].is_null() {
        return Ok(result(
            "failed",
            active["seed_error"].as_str().or(Some(FAILURE)),
            Some("seed"),
            promoted,
            false,
        ));
    }
    if row(steps, "stamp").is_none() {
        let pending: PendingFingerprint =
            serde_json::from_value(active["fingerprint"].clone()).map_err(engine::fail)?;
        let (uid, gid) = target.account()?;
        return send(PlanStep::new(
            "stamp",
            "file.ensure",
            pending.promote_order(&target.at, uid, gid),
        ));
    }
    Ok(result("succeeded", None, None, promoted, false))
}

fn promote(
    prefix: &str,
    target: &Target,
    plan: &Promotion,
    live: &[Snapshot],
) -> Result<Option<PlanStep>> {
    Ok(match plan.next(live)? {
        PromotionStep::Promoted => None,
        PromotionStep::Delete(snapshot) => {
            let mut input = target.snapshot(&snapshot.name, "absent");
            input["created_at"] = json!(snapshot.created_at);
            Some(PlanStep::new(
                &format!("{prefix}-delete"),
                "incus.snapshot.ensure",
                input,
            ))
        }
        PromotionStep::Rename(snapshot, to) => {
            let mut input = target.resource();
            input["from"] = json!(snapshot.name);
            input["to"] = json!(to);
            input["created_at"] = json!(snapshot.created_at);
            Some(PlanStep::new(
                &format!("{prefix}-rename"),
                "incus.snapshot.rename",
                input,
            ))
        }
    })
}

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt(node, line)),
};

async fn open(id: i64) -> Result<Option<(Operation, Value, Vec<StepRow>, Target)>> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    let Some((operation, input, mut state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(None);
    };
    if !state["engine"]["finished_ms"].is_null() {
        return Ok(None);
    }
    let target: Target =
        serde_json::from_value(input["rust_index"].clone()).map_err(engine::fail)?;
    target.validate(&operation, &input)?;
    claim(&mut tx, id, &operation, &mut state).await?;
    let mut rows = engine::steps(&mut tx, id).await?;
    let publication = &state["engine"]["receipt_publication"];
    let journal = &state["engine"]["receipt_journal"];
    if publication.is_object()
        && journal["publication"] == *publication
        && let Some(sent) = rows.iter().find(|row| {
            row.status == "sent"
                && row.first_order_expires_ms.is_some()
                && publication["step"] == row.name
        })
    {
        let identity = format!("{id}:{}", sent.name);
        let recovered = if journal["result"] == "absent" {
            Some(receipt_bound::Receipt::Failed {
                code: "engine.order_not_run".into(),
            })
        } else {
            parse_receipt(sent, &journal["result"], &identity)
        };
        if let Some(recovered) = recovered {
            receipt_bound::record(&mut tx, sent, recovered).await?;
            rows = engine::steps(&mut tx, id).await?;
        }
    }
    tx.commit().await?;
    Ok(Some((operation, state, rows, target)))
}

async fn advance(id: i64, deadline: bool) -> Result<()> {
    let Some((operation, mut state, rows, target)) = open(id).await? else {
        return Ok(());
    };
    let now = engine::now_ms();
    let expires = state["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(incompatible)?;
    let interrupted = if operation.cancel_requested_at.is_some() {
        Some("operation.cancelled")
    } else if now >= expires {
        Some("operation.timed_out")
    } else {
        None
    };
    if let Some(sent) = rows.iter().find(|row| row.status == "sent") {
        if deadline && sent.resend_at_ms.is_some_and(|at| at <= now) {
            resend(id, &operation, &state, sent).await?;
        }
        return Ok(());
    }

    // Point observations do not hold the SQLite writer. A second delivery that completes
    // this phase first invalidates the remembered step count before any order can publish.
    let budget = Duration::from_millis(
        u64::try_from((expires - now).clamp(1, 8_000)).map_err(engine::fail)?,
    );
    let next = match tokio::time::timeout(
        budget,
        next(id, &operation, &target, &mut state, &rows, interrupted),
    )
    .await
    {
        Ok(Ok(next)) => next,
        // A failed observation after entering retake still runs the resumption path.
        _ if state["engine"]["index_worker"]["retake_entered"] == true => {
            state["engine"]["index_worker"]["seed_error"] = json!(FAILURE);
            next(id, &operation, &target, &mut state, &rows, Some(FAILURE)).await?
        }
        _ => finish(
            "failed",
            Some(BUILD_FAILURE),
            Some("php_index"),
            &target.seed_commit,
            false,
            &Value::Null,
            false,
        ),
    };
    let mut continuation = None;
    let observed_sequence = state["engine"]["index_worker"]["observation_sequence"]
        .as_i64()
        .unwrap_or(0);
    let order = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        let Some((current, _, live)) = load(&mut tx, id, KIND, PLAN).await? else {
            return Ok(());
        };
        if !live["engine"]["finished_ms"].is_null()
            || engine::steps(&mut tx, id).await?.len() != rows.len()
            || current.cancel_requested_at != operation.cancel_requested_at
            || live["engine"]["index_worker"]["observation_sequence"]
                .as_i64()
                .unwrap_or(0)
                != observed_sequence
        {
            return Ok(());
        }
        let order = match next {
            Next::Observe => {
                let sequence = observed_sequence.checked_add(1).ok_or_else(incompatible)?;
                state["engine"]["index_worker"]["observation_sequence"] = json!(sequence);
                continuation = Some(sequence);
                engine::change(&mut tx, id, false, "state=?", vec![state]).await?;
                None
            }
            Next::End(outcome) => {
                end(&mut tx, id, state, outcome).await?;
                None
            }
            Next::Send(step) => {
                let timestamp = engine::now();
                let due = engine::now_ms() + RETRY_MS;
                state["engine"]["index_worker"]["order"] = step.input.clone();
                if step.cleanup {
                    state["engine"]["receipt_plan"]["steps"][&step.name]["cleanup_after"] =
                        json!("recheck");
                }

                tx.query("insert into operation_engine_steps (operation_id,name,node_id,action,target,after,status,sends,
                    budget_ms,resend_ms,first_sent_ms,resend_at_ms,on_failure,optional,success,created_at,updated_at)
                    values (?,?,?,?,?,'[]','sent',1,?,?,?,?,?,0,?,?,?)")
                    .bind(id).bind(&step.name).bind(operation.node_id).bind(step.action).bind(operation.node_id.to_string())
                    .bind(if step.name=="build" {630_000} else {180_000}).bind(RETRY_MS).bind(engine::now_ms()).bind(due)
                    .bind(i64::from(step.cleanup)).bind(step.success).bind(&timestamp).bind(&timestamp).statement().await?;
                engine::change(
                    &mut tx,
                    id,
                    false,
                    "state=?,current_step=?",
                    vec![state, json!(step.name)],
                )
                .await?;
                let row = engine::steps(&mut tx, id)
                    .await?
                    .pop()
                    .ok_or_else(incompatible)?;
                Some((row, step.input))
            }
        };
        tx.commit().await?;
        order
    };
    if let Some(sequence) = continuation {
        engine::publish(
            orbit_nats::subjects::ENGINE_DEADLINE.to_owned(),
            engine::headers(&[("Nats-Msg-Id", format!("index-observe-{id}-{sequence}"))]),
            json!({"operation":id,"step":"index-observe"})
                .to_string()
                .into_bytes(),
        )
        .await?;
    }
    if let Some((step, input)) = order {
        publish(id, &operation, &step, input).await?;
    }
    Ok(())
}

async fn publish(id: i64, operation: &Operation, step: &StepRow, mut input: Value) -> Result<()> {
    engine::put_content(operation.node_id, &mut input).await?;
    let fence = operation.lock_key.as_deref().ok_or_else(incompatible)?;
    receipt_bound::publish_step(id, step, input, fence).await?;
    Ok(())
}

async fn resend(id: i64, operation: &Operation, state: &Value, original: &StepRow) -> Result<()> {
    let step = {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        let Some((current, _, _)) = load(&mut tx, id, KIND, PLAN).await? else {
            return Ok(());
        };
        let rows = engine::steps(&mut tx, id).await?;
        let Some(mut step) = rows
            .last()
            .filter(|step| {
                step.id == original.id && step.sends == original.sends && step.status == "sent"
            })
            .cloned()
        else {
            return Ok(());
        };
        let budget_elapsed = state["engine"]["deadline_ms"]
            .as_i64()
            .is_some_and(|at| engine::now_ms() >= at);
        if (current.cancel_requested_at.is_some() || budget_elapsed)
            && step.first_order_expires_ms.is_none()
            && step.on_failure == 0
        {
            engine::step_update(
                &mut tx,
                step.id,
                "status='failed',error_code='operation.cancelled',done_ms=?",
                vec![json!(engine::now_ms())],
            )
            .await?;
            tx.commit().await?;
            None
        } else {
            step.sends += 1;
            step.resend_at_ms = Some(engine::now_ms() + RETRY_MS);
            engine::step_update(
                &mut tx,
                step.id,
                "sends=?,resend_at_ms=?",
                vec![json!(step.sends), json!(step.resend_at_ms)],
            )
            .await?;
            tx.commit().await?;
            Some(step)
        }
    };
    let Some(step) = step else {
        return Box::pin(advance(id, false)).await;
    };
    publish(
        id,
        operation,
        &step,
        state["engine"]["index_worker"]["order"].clone(),
    )
    .await
}

async fn receipt(node: i64, line: Value) -> Result<()> {
    let Some((id, name)) = engine::receipt_step(&line)? else {
        return Ok(());
    };
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        let Some((operation, _, state)) = load(&mut tx, id, KIND, PLAN).await? else {
            return Ok(());
        };
        if node != operation.node_id || !state["engine"]["finished_ms"].is_null() {
            return Ok(());
        }
        let rows = engine::steps(&mut tx, id).await?;
        let Some(step) = row(&rows, &name) else {
            return Ok(());
        };
        let identity = format!("{id}:{name}");
        let Some(receipt) = parse_receipt(step, &line, &identity) else {
            return Ok(());
        };
        receipt_bound::record(&mut tx, step, receipt).await?;
        tx.commit().await?;
    }
    advance(id, false).await
}

fn parse_receipt(step: &StepRow, line: &Value, identity: &str) -> Option<receipt_bound::Receipt> {
    receipt_bound::result(
        step,
        line,
        identity,
        step.success.as_deref().unwrap_or("applied"),
        |stdout| serde_json::from_str::<Value>(stdout).is_ok_and(|value| value.is_object()),
    )
}

#[derive(Deserialize)]
pub(crate) struct Qualification {
    id: i64,
    node: i64,
    runtime_id: i64,
    seed_commit: String,
    container: Value,
    ca: String,
    ca_subject_hash: String,
}

pub(crate) async fn qualify(
    laravel::axum::Json(request): laravel::axum::Json<Qualification>,
) -> laravel::axum::response::Response {
    use laravel::axum::{Json, http::StatusCode, response::IntoResponse as _};

    let mut phase = "input";
    match tokio::time::timeout(Duration::from_secs(55), qualified(&request, &mut phase)).await {
        Ok(Ok(Some(target))) => (StatusCode::OK, Json(target)),
        Ok(_) => (
            StatusCode::PRECONDITION_FAILED,
            Json(json!({"phase":phase})),
        ),
        Err(_) => (
            StatusCode::PRECONDITION_FAILED,
            Json(json!({"phase":"budget"})),
        ),
    }
    .into_response()
}

async fn qualified(request: &Qualification, phase: &mut &'static str) -> Result<Option<Value>> {
    use sha2::{Digest, Sha256};
    let project = "orbit-instances";
    let name = format!("instance-{}", request.id);
    let at = json!({"instance":{"project":project,"name":name}});
    let c = &request.container;
    let commit = &request.seed_commit;
    if request.id <= 0
        || request.node <= 0
        || request.runtime_id <= 0
        || c["instance_id"] != request.id
        || c["project"] != project
        || c["name"] != name
        || !c["php_index"].is_object()
        || request.ca.len() > 32768
        || ![40, 64].contains(&commit.len())
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || !["inner_volume", "fleet", "seed_hold", "seed_keep"]
            .iter()
            .all(|field| c[*field].is_null())
    {
        return Ok(None);
    }
    *phase = "target";
    let eligible = gateway_db()?.query("select count(*) from instances i join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
        where i.id=? and i.node_id=? and r.id=? and r.seed_commit=? and i.status='active' and i.name='default'
        and i.source_is_laravel=1 and r.power_state='running' and r.incus_project='orbit-instances' and r.container_name=?
        and r.inner_volume is null and exists (select 1 from node_roles nr where nr.node_id=i.node_id and nr.role='app-dev' and nr.status='active')
        and not exists (select 1 from operations o where o.target_type='instance' and o.target_id=i.id and o.status in ('queued','running','waiting'))")
        .bind(request.id).bind(request.node).bind(request.runtime_id).bind(commit).bind(&name).scalar::<i64>().await?;
    if eligible != Some(1) {
        return Ok(None);
    }
    *phase = "manifest";
    let observer = Observer {
        id: request.id,
        node: request.node,
        guest: &at,
    };
    let Some(bytes) = observer
        .bounded_bytes("/etc/orbit/seed-manifest.json", 128 * 1024)
        .await?
    else {
        return Ok(None);
    };
    let manifest: Value = serde_json::from_slice(&bytes).map_err(engine::fail)?;
    *phase = "effects";
    if !super::instance_php_index_policy::qualified_seed(
        &observer,
        c,
        &manifest,
        &request.ca,
        &request.ca_subject_hash,
        phase,
    )
    .await?
    {
        return Ok(None);
    }
    *phase = "snapshots";
    let live = read(
        request.id,
        request.node,
        "incus.instance.read",
        json!({"project":project,"name":name,"timeout_seconds":10}),
    )
    .await?;
    if live["state"] != "present" || live["status"] != "Running" {
        return Ok(None);
    }
    let expected = format!("seed-{commit}");
    let recovery = format!("next-{commit}");
    let snapshots: Vec<Snapshot> =
        serde_json::from_value(live["snapshots"].clone()).map_err(engine::fail)?;
    if !snapshots.iter().any(|snapshot| snapshot.name == expected)
        || snapshots
            .iter()
            .any(|snapshot| snapshot.name != expected && snapshot.name != recovery)
    {
        return Ok(None);
    }
    Ok(Some(
        json!({"manifest":manifest,"manifest_sha256":hex::encode(Sha256::digest(bytes))}),
    ))
}

crate::families::local_plan!(PLAN);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_matches_stock_public_success_fields_and_keeps_finished_promotion_on_failure() {
        let Next::End(success) = finish(
            "succeeded",
            None,
            None,
            "matched",
            true,
            &Value::Null,
            false,
        ) else {
            panic!("outcome")
        };
        assert_eq!(
            success["result"],
            json!({"commit":"matched","phases_passed":["php_index","seed"],
            "seed_promoted":true,"seed_agent_digest":null})
        );
        let Next::End(failure) = finish(
            "failed",
            Some(FAILURE),
            Some("seed"),
            "matched",
            true,
            &json!("agent"),
            false,
        ) else {
            panic!("outcome")
        };
        assert_eq!(
            failure["result"],
            json!({"error_code":FAILURE,"failed_phase":"seed","phases_passed":["php_index"],
            "seed_promoted":true,"seed_agent_digest":"agent"})
        );
    }
}

crate::families::engine_handler!(HANDLER);
