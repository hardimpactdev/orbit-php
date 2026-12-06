//! Read an Instance's `.env` through owner-guarded sealed ranges: on the Node for a host placement (a development checkout or
//! its application folder, or a production home), or inside the serving production release container. The projection, which
//! opens the ranges, parses and stores the values, stays in PHP (`NativeInstanceEnvironmentImportProjection`).
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use orbit_nats::machine::Outcome;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{claim, end, gateway_db, incompatible, load};
use crate::engine::{now_ms, request_read};
use crate::families::instance::admission::environment_import_available;

const KIND: &str = "instance.env_import";
const PLAN: &str = "instance.env_import.host";
const LIMIT: u64 = 1024 * 1024;
const RANGE: u64 = 32 * 1024;

pub(super) const HANDLER: crate::families::EngineHandler = crate::families::EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, _| Box::pin(advance(id)),
    on_receipt: |_, _| Box::pin(async { Ok(()) }),
};

struct Checkout {
    checkout_path: String,
    user: String,
}

/// The serving production release an import reads inside: its container, commit and Instance.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Release {
    pub(super) instance: i64,
    pub(super) name: String,
    pub(super) commit: String,
}

/// Where an admitted import reads: on the Node, or inside the serving release container.
enum Placement {
    Host(Checkout),
    Release(Checkout, Release),
}

/// The folder inside a release container that holds the application, as the release layout places it.
pub(super) const RELEASE_ROOT: &str = "/srv/workspace/current";

pub(super) fn path_ok(base: &str) -> bool {
    base.len() <= 4096
        && base.starts_with('/')
        && base != "/"
        && !base.chars().any(char::is_control)
        && base
            .split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The admitted serving release: `production_control` names this Instance and Node, the `orbit-releases` project, a
/// commit and the container `instance-<id>-<commit's first 12>`; `direct_import` names the application folder under
/// `/srv/workspace/current` and the `orbit` account. `None` for anything else.
fn release_placement(input: &Value, node: i64, instance: i64) -> Option<Placement> {
    let control = &input["production_control"];
    let plan = &input["direct_import"];
    let commit = control["release"].as_str()?;
    let name = control["name"].as_str()?;
    let base = plan["base"].as_str()?;
    let commit_ok = commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    let base_ok =
        path_ok(base) && (base == RELEASE_ROOT || base.starts_with(&format!("{RELEASE_ROOT}/")));
    (input["replace"].is_boolean()
        && control["instance_id"] == instance
        && control["node_id"] == node
        && control["project"] == "orbit-releases"
        && commit_ok
        && name == format!("instance-{instance}-{}", &commit[..12])
        && plan["node_id"] == node
        && plan["user"] == "orbit"
        && base_ok)
        .then(|| {
            Placement::Release(
                Checkout {
                    checkout_path: base.to_owned(),
                    user: "orbit".to_owned(),
                },
                Release {
                    instance,
                    name: name.to_owned(),
                    commit: commit.to_owned(),
                },
            )
        })
}

fn placement(input: &Value, node: i64, instance: i64) -> Option<Placement> {
    host_placement(input, node)
        .map(Placement::Host)
        .or_else(|| release_placement(input, node, instance))
}

/// The admitted host placement: `direct_import` names this Node, an absolute folder with no empty, `.` or `..` part and
/// no control character, and a Linux account name; `production_control` is absent. `None` for anything else.
fn host_placement(input: &Value, node: i64) -> Option<Checkout> {
    if !input["production_control"].is_null() || !input["replace"].is_boolean() {
        return None;
    }
    let plan = &input["direct_import"];
    let base = plan["base"].as_str()?;
    let user = plan["user"].as_str()?;
    let path_ok = path_ok(base);
    let user_ok = (1..=32).contains(&user.len())
        && user
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_lowercase() || *c == b'_')
        && user
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c));
    (plan["node_id"] == node && path_ok && user_ok).then(|| Checkout {
        checkout_path: base.to_owned(),
        user: user.to_owned(),
    })
}

#[derive(Deserialize)]
struct File {
    state: String,
    #[serde(rename = "type")]
    kind: String,
    uid: u32,
    size: u64,
    sha256: String,
    content: Range,
}

#[derive(Deserialize)]
struct Range {
    offset: u64,
    length: u64,
    sealed: String,
}

impl File {
    fn matches(&self, uid: u32, offset: u64, previous: Option<&(u64, String)>) -> bool {
        self.state == "present"
            && self.kind == "file"
            && self.uid == uid
            && self.size <= LIMIT
            && offset <= self.size
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && previous.is_none_or(|(size, digest)| self.size == *size && self.sha256 == *digest)
            && self.content.offset == offset
            && self.content.length == RANGE.min(self.size - offset)
            && !self.content.sealed.is_empty()
    }
}

fn failure(code: &str) -> Value {
    json!({"status": "failed", "error_code": code})
}

/// The sealed ranges of `<path>/.env` owned by `user`: on the Node with the executor's owner guard, or with `at` inside a
/// container, where the answer's type, owner and size are checked here. Every range must name the same size and digest.
async fn read(
    id: i64,
    node: i64,
    path: &str,
    user: &str,
    recipient: &str,
    at: Option<&Value>,
) -> laravel::Result<Value> {
    if at.is_none() && !environment_import_available(node).await? {
        return Ok(failure("operation.execution_forbidden"));
    }
    let mut account = json!({"user": user});
    if let Some(at) = at {
        account["at"] = at.clone();
    }
    let Some(Outcome::Output { stdout }) =
        point(id, node, "account", "account.read", account).await?
    else {
        return Ok(failure("env.import_source_missing"));
    };
    let account: Value = serde_json::from_str(&stdout).map_err(|_| incompatible())?;
    let Some(uid) = account["uid"]
        .as_u64()
        .and_then(|uid| u32::try_from(uid).ok())
        .filter(|_| account["state"] == "present" && account["user"] == user)
    else {
        return Ok(failure("operation.native_failed"));
    };
    let mut offset = 0;
    let mut identity = None;
    let mut ranges = Vec::new();
    loop {
        let mut order = json!({
            "path": format!("{path}/.env"),
            "content": {"offset": offset, "length": RANGE},
            "seal_to": recipient,
        });
        match at {
            Some(at) => order["at"] = at.clone(),
            None => order["guard"] = json!({"uid": uid, "max_size": LIMIT}),
        }
        let receipt = point(id, node, &format!("read-{offset}"), "file.read", order).await?;
        let answer: Value = match receipt {
            Some(Outcome::Output { stdout }) => {
                serde_json::from_str(&stdout).map_err(|_| incompatible())?
            }
            Some(Outcome::Failed { code, .. }) if code == "file.read_guard_unmet" => {
                return Ok(failure("env.import_source_missing"));
            }
            _ => return Ok(failure("operation.native_failed")),
        };
        if identity.is_none() && answer["state"] == "absent" {
            return Ok(failure("env.import_source_missing"));
        }
        // Inside a container no executor guard applies: a first range that is not a plain file of the owner within the
        // limit is a missing source, as the Node's guard answers it.
        if identity.is_none()
            && at.is_some()
            && (answer["type"] != "file"
                || answer["uid"].as_u64() != Some(u64::from(uid))
                || answer["size"].as_u64().is_none_or(|size| size > LIMIT))
        {
            return Ok(failure("env.import_source_missing"));
        }
        let Ok(file) = serde_json::from_value::<File>(answer) else {
            return Ok(failure("env.import_unconfirmed"));
        };
        if !file.matches(uid, offset, identity.as_ref()) {
            return Ok(failure("env.import_unconfirmed"));
        }
        offset += file.content.length;
        ranges.push(file.content.sealed);
        if offset == file.size {
            return Ok(
                json!({"status": "succeeded", "size": file.size, "sha256": file.sha256, "read_orders": ranges.len() + 1, "sealed_ranges": ranges}),
            );
        }
        identity.get_or_insert((file.size, file.sha256));
    }
}

/// What decides which release serves: the `live` link's target digest, the inventory's live commit, and whether a switch
/// holds the release's operation record (one that is neither retired nor cleaned).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Selection {
    link_sha256: String,
    /// The whole inventory and operation record: a switch that ran and switched back still changes them.
    inventory: Value,
    operation: Value,
    switching: bool,
}

pub(super) fn file_json(answer: &Value) -> Option<Value> {
    if answer["state"] == "absent" {
        return Some(Value::Null);
    }
    let bytes = STANDARD
        .decode(answer["content"]["base64"].as_str()?)
        .ok()?;
    (answer["type"] == "file" && answer["size"].as_u64() == u64::try_from(bytes.len()).ok())
        .then(|| serde_json::from_slice(&bytes).ok())
        .flatten()
}

/// Python's truth of a JSON value, as the release control helper tests `retired` and `cleaned`.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

pub(super) fn selection(link: &Value, inventory: &Value, operation: &Value) -> Option<Selection> {
    if link["type"] != "symlink" {
        return None;
    }
    let inventory = file_json(inventory)?;
    let operation = file_json(operation)?;
    let settled = operation.is_null()
        || operation.as_object().is_some_and(serde_json::Map::is_empty)
        || truthy(&operation["retired"])
        || truthy(&operation["cleaned"]);
    Some(Selection {
        link_sha256: link["link_sha256"].as_str()?.to_owned(),
        inventory,
        operation,
        switching: !settled,
    })
}

/// Whether `selection` serves `release`: the `live` link names its container, the inventory's live commit is its commit,
/// and no switch is under way.
pub(super) fn serves(selection: &Selection, release: &Release) -> bool {
    selection.link_sha256 == hex::encode(Sha256::digest(release.name.as_bytes()))
        && selection.inventory["live"] == release.commit.as_str()
        && !selection.switching
}

/// Whether the container is the release's own: present, running, and labelled with its Instance and commit.
pub(super) fn release_identity(read: &Value, release: &Release) -> bool {
    let config = &read["config"];
    read["state"] == "present"
        && read["status"] == "Running"
        && config["user.orbit.release.target"] == format!("instance-{}", release.instance)
        && config["user.orbit.release.commit"] == release.commit.as_str()
}

/// Every folder from `/srv` down to `base`: each must be a folder, not a link, so the read stays in the release layout.
pub(super) fn ancestors(base: &str) -> Vec<String> {
    let mut path = String::new();
    base.split('/')
        .skip(1)
        .map(|part| {
            path.push('/');
            path.push_str(part);
            path.clone()
        })
        .collect()
}

async fn release_selection(
    id: i64,
    node: i64,
    release: &Release,
    phase: &str,
) -> laravel::Result<Option<Selection>> {
    let root = format!("/var/lib/orbit/production/{}", release.instance);
    let mut answers = Vec::new();
    for (name, input) in [
        (
            "live",
            json!({"path": format!("{root}/live"), "link_revision": true}),
        ),
        (
            "inventory",
            json!({"path": format!("{root}/.release/inventory.json"), "content": {"offset": 0, "length": 8192}}),
        ),
        (
            "operation",
            json!({"path": format!("{root}/.release/operation.json"), "content": {"offset": 0, "length": 8192}}),
        ),
    ] {
        let Some(Outcome::Output { stdout }) =
            point(id, node, &format!("{phase}-{name}"), "file.read", input).await?
        else {
            return Ok(None);
        };
        answers.push(serde_json::from_str::<Value>(&stdout).map_err(|_| incompatible())?);
    }
    Ok(selection(&answers[0], &answers[1], &answers[2]))
}

/// The optimistic release read. The selection is read before and after; it must serve the admitted release both times and
/// not change, as the release control helper checks it under the release's switch lock. The container's identity and every
/// folder down to the application are checked before the guarded `.env` read inside the container. The ranges' own size
/// and digest check still catches a `.env` rewritten during the read.
async fn read_release(
    id: i64,
    node: i64,
    checkout: &Checkout,
    release: &Release,
    recipient: &str,
) -> laravel::Result<Value> {
    if !crate::families::instance::admission::release_environment_import_available(node).await? {
        return Ok(failure("operation.execution_forbidden"));
    }
    let Some(before) = release_selection(id, node, release, "before").await? else {
        return Ok(failure("env.import_unconfirmed"));
    };
    if !serves(&before, release) {
        return Ok(failure("env.import_unconfirmed"));
    }
    let Some(Outcome::Output { stdout }) = point(
        id,
        node,
        "identity",
        "incus.instance.read",
        json!({"project": "orbit-releases", "name": release.name, "timeout_seconds": 5}),
    )
    .await?
    else {
        return Ok(failure("env.import_unconfirmed"));
    };
    if !release_identity(
        &serde_json::from_str(&stdout).map_err(|_| incompatible())?,
        release,
    ) {
        return Ok(failure("env.import_unconfirmed"));
    }
    let at = json!({"instance": {"project": "orbit-releases", "name": release.name}});
    for (index, folder) in ancestors(&checkout.checkout_path).into_iter().enumerate() {
        let Some(Outcome::Output { stdout }) = point(
            id,
            node,
            &format!("folder-{index}"),
            "file.read",
            json!({"path": folder, "at": at}),
        )
        .await?
        else {
            return Ok(failure("env.import_source_missing"));
        };
        let found: Value = serde_json::from_str(&stdout).map_err(|_| incompatible())?;
        if found["state"] != "present" || found["type"] != "directory" {
            return Ok(failure("env.import_source_missing"));
        }
    }
    let outcome = read(
        id,
        node,
        &checkout.checkout_path,
        &checkout.user,
        recipient,
        Some(&at),
    )
    .await?;
    if outcome["status"] != "succeeded" {
        return Ok(outcome);
    }
    match release_selection(id, node, release, "after").await? {
        Some(after) if after == before => Ok(outcome),
        _ => Ok(failure("env.import_unconfirmed")),
    }
}

async fn point(
    id: i64,
    node: i64,
    name: &str,
    action: &str,
    input: Value,
) -> laravel::Result<Option<Outcome>> {
    request_read(id, node, name, action, input)
        .await?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| incompatible())
}

async fn advance(id: i64) -> laravel::Result<()> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, input, mut state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(());
    };
    if !state["engine"]["finished_ms"].is_null() {
        return Ok(());
    }
    let deadline = state["engine"]["deadline_ms"]
        .as_i64()
        .ok_or_else(incompatible)?;
    // Admission resolved the host placement (a development checkout or its application folder, or a production home, with
    // its owner, root included); the settlement resolves it again before it stores anything. Here the Instance and its Node
    // must still be active, on the admitted Node, with no container runtime and no production release container.
    let active = tx
        .query(
            "select i.id from instances i join nodes n on i.node_id=n.id
        where i.id=? and i.node_id=? and i.status='active' and i.provisioning_step='active' and n.status='active'
        and not exists (select 1 from instance_runtimes where instance_id=i.id)",
        )
        .bind(row.target_id)
        .bind(row.node_id)
        .scalar::<i64>()
        .await?
        .is_some();
    let checkout = placement(&input, row.node_id, row.target_id).filter(|_| active);
    let outcome = if row.cancel_requested_at.is_some() {
        Some(json!({"status": "cancelled", "error_code": null}))
    } else if now_ms() >= deadline {
        Some(failure("operation.timed_out"))
    } else if checkout.is_none() {
        Some(failure("operation.execution_forbidden"))
    } else {
        None
    };
    if let Some(outcome) = outcome {
        end(&mut tx, id, state, outcome).await?;
        tx.commit().await?;
        return Ok(());
    }
    let checkout = checkout.ok_or_else(incompatible)?;
    let recipient = state["engine"]["seal_recipient"]
        .as_str()
        .ok_or_else(incompatible)?
        .to_owned();
    claim(&mut tx, id, &row, &mut state).await?;
    tx.commit().await?;

    // Point reads are read-only and can be repeated after an interrupted HTTP delivery. A read inside a container takes one
    // `incus` copy per range and several checks around it, so it gets a longer bound.
    let bound = if matches!(checkout, Placement::Release(..)) {
        60_000
    } else {
        7_000
    };
    let budget =
        u64::try_from((deadline - now_ms()).clamp(1, bound)).map_err(|_| incompatible())?;
    let reading = async {
        match &checkout {
            Placement::Host(host) => {
                read(
                    id,
                    row.node_id,
                    &host.checkout_path,
                    &host.user,
                    &recipient,
                    None,
                )
                .await
            }
            Placement::Release(release_checkout, release) => {
                read_release(id, row.node_id, release_checkout, release, &recipient).await
            }
        }
    };
    let outcome = tokio::time::timeout(Duration::from_millis(budget), reading)
        .await
        .map_err(|_| incompatible())??;
    let mut tx = db.begin().await?;
    if let Some((current, _, state)) = load(&mut tx, id, KIND, PLAN).await?
        && state["engine"]["finished_ms"].is_null()
    {
        let outcome = if current.cancel_requested_at.is_some() {
            json!({"status": "cancelled", "error_code": null})
        } else if now_ms() >= deadline {
            failure("operation.timed_out")
        } else {
            outcome
        };
        end(&mut tx, id, state, outcome).await?;
    }
    tx.commit().await?;
    Ok(())
}

crate::families::engine_handler!(HANDLER);

#[cfg(test)]
mod tests {
    use super::*;

    fn input(base: &str, user: &str) -> Value {
        json!({"instance_id": 3, "replace": false, "node_id": 7,
            "direct_import": {"node_id": 7, "base": base, "user": user}})
    }

    #[test]
    fn every_host_placement_with_a_safe_path_and_account_is_admitted() {
        for (base, user) in [
            ("/home/orbit/projects/shop", "orbit"),
            ("/home/orbit/projects/shop/apps/web", "orbit"),
            ("/srv/production/shop", "shop_prod"),
            ("/root/projects/tool", "root"),
        ] {
            let found = host_placement(&input(base, user), 7).expect(base);
            assert_eq!(
                (found.checkout_path.as_str(), found.user.as_str()),
                (base, user)
            );
        }
        let mut replace = input("/home/orbit/projects/shop", "orbit");
        replace["replace"] = json!(true);
        assert!(
            host_placement(&replace, 7).is_some(),
            "replace is a projection flag"
        );
    }

    #[test]
    fn another_node_an_unsafe_path_or_account_or_a_release_is_refused() {
        assert!(host_placement(&input("/home/orbit/shop", "orbit"), 8).is_none());
        for base in [
            "relative/shop",
            "/",
            "/home/../etc",
            "/home//shop",
            "/home/./shop",
            "/home/sh\nop",
        ] {
            assert!(host_placement(&input(base, "orbit"), 7).is_none(), "{base}");
        }
        for user in [
            "",
            "Orbit",
            "1orbit",
            "or bit",
            "a-very-long-user-name-that-is-over-32",
        ] {
            assert!(
                host_placement(&input("/home/orbit/shop", user), 7).is_none(),
                "{user}"
            );
        }
        let mut release = input("/srv/workspace/current", "orbit");
        release["production_control"] = json!({"instance_id": 3});
        assert!(host_placement(&release, 7).is_none());
        let mut missing = input("/home/orbit/shop", "orbit");
        missing
            .as_object_mut()
            .map(|fields| fields.remove("replace"));
        assert!(host_placement(&missing, 7).is_none());
    }
    const COMMIT: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn release_input() -> Value {
        json!({"instance_id": 3, "replace": true, "node_id": 7,
            "direct_import": {"node_id": 7, "base": "/srv/workspace/current/apps/web", "user": "orbit"},
            "production_control": {"instance_id": 3, "node_id": 7, "project": "orbit-releases",
                "name": "instance-3-cccccccccccc", "release": COMMIT}})
    }

    fn release() -> Release {
        Release {
            instance: 3,
            name: "instance-3-cccccccccccc".into(),
            commit: COMMIT.into(),
        }
    }

    fn file(json: &Value) -> Value {
        let bytes = json.to_string().into_bytes();
        json!({"state": "present", "type": "file", "size": bytes.len(),
            "content": {"offset": 0, "base64": STANDARD.encode(bytes)}})
    }

    fn link() -> Value {
        json!({"state": "present", "type": "symlink",
            "link_sha256": hex::encode(Sha256::digest(b"instance-3-cccccccccccc"))})
    }

    #[test]
    fn the_serving_release_is_admitted_only_with_its_exact_identity() {
        let Some(Placement::Release(checkout, found)) = placement(&release_input(), 7, 3) else {
            panic!("a release placement");
        };
        assert_eq!(found, release());
        assert_eq!(
            (checkout.checkout_path.as_str(), checkout.user.as_str()),
            ("/srv/workspace/current/apps/web", "orbit")
        );
        for (pointer, value) in [
            ("/production_control/instance_id", json!(4)),
            ("/production_control/node_id", json!(8)),
            ("/production_control/project", json!("orbit-instances")),
            ("/production_control/name", json!("instance-3-dddddddddddd")),
            ("/production_control/release", json!("C".repeat(40))),
            ("/direct_import/user", json!("root")),
            ("/direct_import/base", json!("/srv/workspace/other")),
            (
                "/direct_import/base",
                json!("/srv/workspace/current/../etc"),
            ),
        ] {
            let mut input = release_input();
            *input.pointer_mut(pointer).expect(pointer) = value;
            assert!(placement(&input, 7, 3).is_none(), "{pointer}");
        }
    }

    #[test]
    fn a_release_serves_only_while_its_link_and_inventory_name_it_and_no_switch_runs() {
        let none = json!({"state": "absent"});
        let settled =
            selection(&link(), &file(&json!({"live": COMMIT, "old": null})), &none).expect("read");
        assert!(serves(&settled, &release()));
        let retired = file(&json!({"retired": true}));
        assert!(serves(
            &selection(&link(), &file(&json!({"live": COMMIT})), &retired).expect("read"),
            &release()
        ));
        let switching = file(&json!({"operation": 9, "sha": "d".repeat(40)}));
        assert!(!serves(
            &selection(&link(), &file(&json!({"live": COMMIT})), &switching).expect("read"),
            &release()
        ));
        let other = file(&json!({"live": "d".repeat(40)}));
        assert!(!serves(
            &selection(&link(), &other, &none).expect("read"),
            &release()
        ));
        let moved = json!({"state": "present", "type": "symlink", "link_sha256": "0".repeat(64)});
        assert!(!serves(
            &selection(&moved, &file(&json!({"live": COMMIT})), &none).expect("read"),
            &release()
        ));
        let not_link = json!({"state": "present", "type": "directory"});
        assert!(selection(&not_link, &file(&json!({"live": COMMIT})), &none).is_none());
        // A switch that started and ended during the read changes what the second read finds.
        let before = selection(&link(), &file(&json!({"live": COMMIT, "old": null})), &none);
        let after = selection(
            &link(),
            &file(&json!({"live": COMMIT, "old": "e".repeat(40)})),
            &none,
        );
        assert_ne!(before, after);
    }

    #[test]
    fn the_container_must_be_the_running_release_of_this_instance_and_commit() {
        let good = json!({"state": "present", "status": "Running",
            "config": {"user.orbit.release.target": "instance-3", "user.orbit.release.commit": COMMIT}});
        assert!(release_identity(&good, &release()));
        for (pointer, value) in [
            ("/status", json!("Stopped")),
            ("/state", json!("absent")),
            ("/config/user.orbit.release.target", json!("instance-4")),
            ("/config/user.orbit.release.commit", json!("d".repeat(40))),
        ] {
            let mut read = good.clone();
            *read.pointer_mut(pointer).expect(pointer) = value;
            assert!(!release_identity(&read, &release()), "{pointer}");
        }
    }

    #[test]
    fn every_folder_down_to_the_application_is_checked() {
        assert_eq!(
            ancestors("/srv/workspace/current/apps/web"),
            [
                "/srv",
                "/srv/workspace",
                "/srv/workspace/current",
                "/srv/workspace/current/apps",
                "/srv/workspace/current/apps/web"
            ]
        );
    }
}
