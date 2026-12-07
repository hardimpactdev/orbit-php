//! Guarded publication and retirement of the exact host unit owned by a Process.
use std::os::unix::fs::MetadataExt as _;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    conditional::Entry, fs, invalid, parse, private_file, sha256, unit, unit_parity, BlobRef,
    Failure, Ids, System, DIGEST,
};

const UNIT_LIMIT: usize = 2 * 1024 * 1024;
const BUDGET: u64 = 20_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    unit: String,
    owner_line: String,
    activation_path: String,
    verified_revision: Option<String>,
    installation: Option<Installation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installation {
    running: bool,
    pending: bool,
    content: Vec<BlobRef>,
}

fn foreign() -> Failure {
    Failure::new(
        "process.unit_foreign",
        "the live unit does not belong to this Process",
    )
}

fn conflict() -> Failure {
    Failure::new(
        "process.unit_revision_changed",
        "the Process unit changed during update",
    )
}

fn failed() -> Failure {
    Failure::new(
        "process.unit_update_failed",
        "the Process unit could not be verified",
    )
}

/// Writes and activates an owned systemd unit or retires it. The unit bytes, native systemd fragment
/// and exact invocation are rechecked before a changed running unit is restarted.
///
/// # Errors
///
/// Refuses a foreign unit or a changed revision, an unsafe path, or a failed systemd change.
pub fn process_unit_converge(system: &impl System, value: &Value) -> Result<Value, Failure> {
    let input: Input = parse(value)?;
    if !crate::unit_once::concrete_service(&input.unit)
        || !crate::bounded(&input.activation_path)
        || input.owner_line.is_empty()
        || input.owner_line.len() > 256
        || input.owner_line.chars().any(char::is_control)
        || input
            .verified_revision
            .as_ref()
            .is_some_and(|digest| !DIGEST.is_match(digest))
    {
        return Err(invalid("unit file convergence"));
    }
    let path = format!("/etc/systemd/system/{}", input.unit);
    let entry = Entry::open(system, &path).map_err(|_| foreign())?;
    let (uid, gid) = system.root_ids();
    let meta = entry.folder.metadata().map_err(|_| failed())?;
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(foreign());
    }
    let marked = |bytes: &[u8]| {
        bytes
            .split(|byte| *byte == b'\n')
            .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == input.owner_line.as_bytes())
    };
    let before = private_file::snapshot(system, &entry, UNIT_LIMIT).map_err(|_| foreign())?;
    if let Some(file) = &before {
        let known = input
            .verified_revision
            .as_ref()
            .is_some_and(|hash| *hash == sha256(&file.bytes));
        if file.meta.uid() != uid
            || file.meta.mode() & 0o022 != 0
            || (!marked(&file.bytes) && !known)
        {
            return Err(foreign());
        }
    }
    let live = effective(system, &input.unit)?;
    match live["load_state"].as_str() {
        Some("loaded")
            if live["fragment_path"] == path
                && (before.is_some()
                    || (input.installation.is_none() && live["active_state"] == "inactive")) => {}
        Some("not-found") => {}
        _ => return Err(foreign()),
    }
    let Some(installation) = &input.installation else {
        return retire(system, &input, &entry, before.as_ref(), &live);
    };
    let bytes = private_file::process_content(system, &installation.content, UNIT_LIMIT)?;
    if !marked(&bytes) {
        return Err(invalid("rendered process unit"));
    }
    let revision = sha256(&bytes);
    let needs_publication = before.as_ref().is_none_or(|file| {
        file.bytes.as_slice() != bytes
            || file.meta.mode() & 0o7777 != 0o644
            || file.meta.gid() != gid
    });
    let changes = if needs_publication {
        private_file::replace(
            system,
            &entry,
            before.as_ref(),
            Ids {
                uid,
                gid,
                mode: 0o644,
            },
            &bytes,
            UNIT_LIMIT,
            conflict,
        )?
    } else {
        0
    };
    let published = private_file::snapshot(system, &entry, UNIT_LIMIT)
        .map_err(|_| conflict())?
        .ok_or_else(conflict)?;
    if published.bytes.as_slice() != bytes {
        return Err(conflict());
    }
    activate(
        system,
        &input,
        installation,
        &entry,
        &published,
        &path,
        &live,
        &revision,
        changes,
    )
}

fn effective(system: &impl System, name: &str) -> Result<Value, Failure> {
    let input = json!({"unit": name, "budget_ms": BUDGET, "effective": true});
    serde_json::from_str(&unit_parity::unit_read(system, &input)?).map_err(|_| failed())
}

fn reload(system: &impl System) -> Result<u32, Failure> {
    unit::manager_ensure(
        system,
        &json!({"reloaded": true, "force": true, "budget_ms": BUDGET}),
    )
}

fn identity(value: &Value) -> Value {
    json!({"fragment_path": value["fragment_path"], "drop_in_paths": value["drop_in_paths"]})
}

#[expect(
    clippy::too_many_arguments,
    reason = "The revision and invocation guards belong to the same activation"
)]
fn activate(
    system: &impl System,
    input: &Input,
    installation: &Installation,
    entry: &Entry,
    published: &private_file::Snapshot,
    path: &str,
    before: &Value,
    revision: &str,
    changes: u32,
) -> Result<Value, Failure> {
    let marker = system.path(&input.activation_path);
    let live_before = effective(system, &input.unit)?;
    if before["load_state"] == "loaded"
        && (identity(before) != identity(&live_before)
            || before["invocation_id"] != live_before["invocation_id"])
    {
        return Err(conflict());
    }
    let activated = activation(revision, &live_before);
    let was_verified = fs::read(&marker)
        .ok()
        .flatten()
        .is_some_and(|(bytes, _)| bytes == activated);
    let running = installation.running;
    let unverified = changes > 0
        || (!was_verified
            && (installation.pending || input.verified_revision.as_deref() != Some(revision)));
    let restart = running && live_before["active_state"] == "active" && unverified;
    if unverified || live_before["load_state"] == "not-found" {
        reload(system)?;
    }
    let loaded = effective(system, &input.unit)?;
    if loaded["load_state"] != "loaded"
        || loaded["fragment_path"] != path
        || (before["load_state"] == "loaded" && identity(before) != identity(&loaded))
        || !private_file::unchanged(&entry.path, &published.meta)
    {
        return Err(conflict());
    }
    if restart {
        if loaded["invocation_id"] != live_before["invocation_id"] {
            return Err(conflict());
        }
        let restarted = unit::unit_ensure_answer(
            system,
            &json!({
                "unit": input.unit, "enabled": false, "budget_ms": BUDGET, "try_restart": true,
                "from_invocation": loaded["invocation_id"], "expected_identity": identity(&loaded),
            }),
        )?;
        if restarted.changes == 0 {
            return Err(conflict());
        }
    }
    unit::unit_ensure_answer(
        system,
        &json!({
            "unit": input.unit, "enabled": running, "budget_ms": BUDGET, "strict": true,
            "state": if running { "running" } else { "stopped" },
        }),
    )?;
    let after = effective(system, &input.unit)?;
    if identity(&after) != identity(&loaded)
        || !private_file::unchanged(&entry.path, &published.meta)
        || after["active_state"] != if running { "active" } else { "inactive" }
    {
        return Err(conflict().with_runtime_state(after["active_state"].as_str()));
    }
    let (uid, gid) = system.root_ids();
    fs::ensure(
        &marker,
        &activation(revision, &after),
        Ids {
            uid,
            gid,
            mode: 0o600,
        },
    )
    .map_err(|_| failed().with_runtime_state(after["active_state"].as_str()))?;
    Ok(json!({"invocation_id": after["invocation_id"], "active_state": after["active_state"]}))
}

fn activation(revision: &str, unit: &Value) -> Vec<u8> {
    format!(
        "{revision}\n{}\n",
        unit["invocation_id"].as_str().unwrap_or_default()
    )
    .into_bytes()
}

fn retire(
    system: &impl System,
    input: &Input,
    entry: &Entry,
    file: Option<&private_file::Snapshot>,
    live: &Value,
) -> Result<Value, Failure> {
    if let Some(file) = file {
        if live["load_state"] == "loaded" {
            unit::unit_ensure_answer(
                system,
                &json!({
                    "unit": input.unit, "enabled": false, "budget_ms": BUDGET, "state": "stopped",
                    "expected_identity": identity(live),
                }),
            )?;
        }
        if !private_file::unchanged(&entry.path, &file.meta) {
            return Err(conflict());
        }
        std::fs::remove_file(&entry.path).map_err(|_| failed())?;
        entry.folder.sync_all().map_err(|_| failed())?;
    }
    if file.is_some() || live["load_state"] == "loaded" {
        reload(system)?;
    }
    let after = effective(system, &input.unit)?;
    if after["load_state"] != "not-found"
        || !matches!(
            after["active_state"].as_str(),
            Some("inactive" | "failed" | "unknown")
        )
    {
        return Err(conflict());
    }
    Ok(json!({}))
}
