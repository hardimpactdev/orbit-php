//! `docker.container.ensure`, `docker.container.restart` and `docker.container.read`: one existing Docker container, by its
//! exact name.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Failure;
use crate::api::{API_FAILED, Answer, NodeSystem, TIMEOUT};

/// The socket of a system Docker Engine, used when the input names none.
pub(crate) const DEFAULT_SOCKET: &str = "/var/run/docker.sock";
/// The longest budget an order may give.
const MAX_SECONDS: u64 = 600;
/// How long a read-back waits between two reads.
const PAUSE: Duration = Duration::from_millis(250);
/// How many reads a parity restart's read-back makes at most.
const SETTLE_READS: u32 = 30;
/// How long a parity restart's read-back waits between two reads; the tests wait less.
const SETTLE_PAUSE: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(1)
};
/// The most label names one `labels` order may name.
const MOST_LABELS: usize = 32;
/// The most bytes in one label name.
const LABEL_NAME_BYTES: usize = 256;

/// A container name as Docker admits it: no wildcard, no separator, nothing to escape in a URL.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").expect("a valid pattern"));
/// A `State.StartedAt` as Docker writes it: UTC, with an optional fraction of up to nine digits.
static STARTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?Z$")
        .expect("a valid pattern")
});

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: State,
    #[serde(default)]
    stop_seconds: Option<u64>,
    #[serde(default)]
    force: bool,
    timeout_seconds: u64,
}

/// A `parity` order (feature `docker.container.parity`): it has no field for a removal, a stop wait or `force`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParityInput {
    parity: bool,
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Converge,
    /// The image the read-back requires as `Config.Image`.
    #[serde(default)]
    image: Option<String>,
    /// With a full ID fence, only that container may be changed or verified.
    #[serde(default)]
    expected_id: Option<String>,
    /// Each request's own limit.
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Converge {
    Running,
    Stopped,
}

/// The fields a parity read takes from a container's inspect; it skips every other field, however large.
#[derive(Debug, Deserialize)]
struct Inspected {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "State")]
    state: InspectedState,
    #[serde(rename = "Config", default)]
    config: InspectedConfig,
}

#[derive(Debug, Deserialize)]
struct InspectedState {
    #[serde(rename = "Status")]
    status: String,
}

#[derive(Debug, Default, Deserialize)]
struct InspectedConfig {
    #[serde(rename = "Image", default)]
    image: String,
}

/// The fields a read of a run takes from a container's inspect, each as `docker container inspect` decodes it: a missing or
/// `null` string is empty, and a value of another type fails the read.
#[derive(Debug, Deserialize)]
struct InspectedRun {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<RunState>,
    #[serde(rename = "Config", default)]
    config: Option<RunConfig>,
}

#[derive(Debug, Deserialize)]
struct RunState {
    #[serde(rename = "Status", default)]
    status: Option<String>,
    #[serde(rename = "StartedAt", default)]
    started_at: Option<String>,
    /// `State.Running`, kept only for a `runtime` read.
    #[serde(rename = "Running", default)]
    running: Option<bool>,
    /// `State.Pid`, kept only for a `runtime` read.
    #[serde(rename = "Pid", default)]
    pid: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RunConfig {
    #[serde(rename = "Image", default)]
    image: Option<String>,
}

/// A read that also keeps the named labels and the network names. Every other inspect field is ignored, so it is never
/// copied into the answer or a failure.
#[derive(Debug, Deserialize)]
struct MembershipRun {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<RunState>,
    #[serde(rename = "Config", default)]
    config: Option<MembershipConfig>,
    #[serde(rename = "NetworkSettings", default)]
    network_settings: Option<NetworkSettings>,
    /// `RestartCount`, kept only for a `runtime` read.
    #[serde(rename = "RestartCount", default)]
    restart_count: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct MembershipConfig {
    #[serde(rename = "Image", default)]
    image: Option<String>,
    #[serde(rename = "Labels", default)]
    labels: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct NetworkSettings {
    #[serde(rename = "Networks", default)]
    networks: Option<Value>,
}

/// The parts of a run [`assemble`] checks. `config` is whether `Config` was present. `image` is `Config.Image`.
struct RunFields {
    id: Option<String>,
    name: Option<String>,
    state: Option<RunState>,
    config: bool,
    image: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    #[serde(default)]
    stop_seconds: Option<u64>,
    timeout_seconds: u64,
}

/// A `parity` restart (feature `docker.container.restart_parity`): it has no stop wait, and it names the run it may replace.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartParityInput {
    parity: bool,
    #[serde(default)]
    socket: Option<String>,
    name: String,
    /// An image check for callers that address the restart by name. Without it, use the full expected ID.
    #[serde(default)]
    image: Option<String>,
    /// The run the restart replaces: any other run answers `already` and is not restarted.
    expect: Expected,
    /// Each read's own limit.
    timeout_seconds: u64,
    /// The restart request's own limit.
    restart_seconds: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    id: String,
    started_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    timeout_seconds: u64,
}

/// The input without its `replay`, which only the named field `"replay": "first"` sets: the executor's journal reads it from
/// the order (`Action::replay`), and the read itself is the same. Any other value is refused. A positional input keeps the
/// read's own slots and no more, so an added slot, `"first"` included, is refused as any extra element is.
fn without_replay(input: &Value) -> Result<Value, Failure> {
    let mut input = input.clone();
    match input
        .as_object_mut()
        .and_then(|fields| fields.remove("replay"))
    {
        Some(Value::String(replay)) if replay == "first" => Ok(input),
        Some(_) => Err(invalid("replay")),
        None => Ok(input),
    }
}

/// Removes `labels` from an object order. `None` when the field is absent, including a positional order, which has no slot
/// for it. The list is 0 to [`MOST_LABELS`] names, each 1 to [`LABEL_NAME_BYTES`] bytes, with no whitespace, control
/// character or duplicate.
fn take_labels(input: &mut Value) -> Result<Option<Vec<String>>, Failure> {
    let Some(raw) = input
        .as_object_mut()
        .and_then(|fields| fields.remove("labels"))
    else {
        return Ok(None);
    };
    let Value::Array(names) = raw else {
        return Err(invalid("labels"));
    };
    if names.len() > MOST_LABELS {
        return Err(invalid("labels"));
    }
    let mut seen = BTreeSet::new();
    let mut labels = Vec::with_capacity(names.len());
    for name in names {
        let Value::String(name) = name else {
            return Err(invalid("labels"));
        };
        if !label_name(&name) || !seen.insert(name.clone()) {
            return Err(invalid("labels"));
        }
        labels.push(name);
    }
    Ok(Some(labels))
}

/// One label name: non-empty, bounded, and free of whitespace and control characters.
fn label_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= LABEL_NAME_BYTES
        && name.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

/// The answer of `docker.container.read`: one container's run, status and image. `labels` and `networks` are set only when
/// the order names `labels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Container {
    /// `Id`.
    pub id: String,
    /// `State.StartedAt`.
    pub started_at: String,
    /// `State.Status`.
    pub status: String,
    /// `Config.Image`.
    pub image: String,
    /// The named labels the container has. A name it does not have is left out. Absent when the order names no `labels`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    /// The networks the container is attached to, sorted by name. Absent when the order names no `labels`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub networks: Option<Vec<String>>,
    /// `State.Running`, `State.Pid` and `RestartCount`. Present only for a `runtime` read (feature
    /// `docker.container.read_runtime`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Runtime>,
}

/// The run fields a `runtime` read adds: whether it runs, its main process ID (0 when none) and Docker's restart count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Runtime {
    /// `State.Running`.
    pub running: bool,
    /// `State.Pid`, 0 for a run that has no process.
    pub pid: u32,
    /// `RestartCount`.
    pub restart_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Stopped,
    Absent,
}

/// What the primitive reads of the container.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    id: String,
    status: String,
    started_at: String,
    /// `HostConfig.AutoRemove`: Docker deletes the container when it stops.
    auto_remove: bool,
}

/// Which execution of its order a restart is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Attempt<'record> {
    /// The order's first execution: no earlier one can have acted.
    Fresh,
    /// A repeat the journal handed back for crash recovery, with the record an earlier execution journaled, if any.
    Recovered(Option<&'record Value>),
}

/// The answer of `docker.container.restart`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Restart {
    /// `now` for this execution's restart, `recovered` for a repeat that found the record of an earlier one, and under
    /// `parity` `already` for a run other than the expected one, which it did not restart.
    pub restarted: &'static str,
    /// The new run's `Id`, answered only under `parity`, where a new run may be another container of that name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The new run's `State.StartedAt`.
    pub started_at: String,
}

/// Converges one container to the order's state and answers the number of changes; a repeat answers 0.
///
/// Without `create` it never creates a container. `absent` deletes exactly the container of that name, by its ID, and
/// never a volume; a running one only with `force`. A container that Docker removes when it stops is never started,
/// stopped or deleted. With `create` (feature `docker.container.create`) a missing container is created from the named
/// image. See [`crate::create::ensure`].
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container
/// ordered `running` or `stopped`; `docker.container_auto_remove` for any change, removal included, of a container that
/// Docker deletes when it stops; `docker.container_running` for a running container to remove without `force`;
/// `docker.container_state_unsupported` for a container neither running nor exited; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the container
/// does not read back as ordered. An order with a `parity` field, whatever its value, is a parity order: see
/// [`ensure_parity`].
pub fn container_ensure(input: &Value) -> Result<u32, Failure> {
    if input.get("parity").is_some() {
        return ensure_parity(input);
    }
    if input.get("create").is_some() {
        return crate::create::ensure(input);
    }
    let mut input = input.clone();
    let expected_id = input
        .as_object_mut()
        .and_then(|fields| fields.remove("expected_id"));
    let input: EnsureInput =
        serde_json::from_value(input).map_err(|error| invalid(&error.to_string()))?;
    let fence = match fence(&input, expected_id)? {
        Fence::Removed(changes) => return Ok(changes),
        Fence::Stop(id) => Some(id),
        Fence::None => None,
    };
    check(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        input.stop_seconds,
    )?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let stop = input.stop_seconds.unwrap_or(10);
    let found = read(&docker, &input.name)?;

    if input.state == State::Absent {
        let Some(container) = found else { return Ok(0) };
        // Docker may already be removing it, and a delete would race that removal: whatever its status, with or without
        // `force`, the order refuses it like a start or a stop.
        refuse_auto_remove(
            &input.name,
            if container.auto_remove {
                WhenStopped::Removed
            } else {
                WhenStopped::Kept
            },
        )?;
        if container.status != "exited" && container.status != "created" && !input.force {
            return Err(Failure::new(
                "docker.container_running",
                format!("{} is {}", input.name, container.status),
            ));
        }
        // `v=false`: the container's volumes stay, so one order never removes a second resource.
        let url = format!("/containers/{}?v=false&force={}", container.id, input.force);
        // A 404 means the container went meanwhile; only the final read decides absence.
        let changes = match docker.request("DELETE", &url)? {
            Answer { status: 204, .. } => 1,
            Answer { status: 404, .. } => 0,
            other => return Err(unexpected(&url, &other)),
        };
        return match read(&docker, &input.name)? {
            None => Ok(changes),
            Some(_) => Err(Failure::new(
                "docker.readback_mismatch",
                format!("{} is still there", input.name),
            )),
        };
    }

    let container = fenced_run(found, &input.name, fence)?;
    let (want, url) = match (input.state, container.status.as_str()) {
        (State::Running, "running") | (State::Stopped, "exited") => return Ok(0),
        (State::Running, "exited" | "created") => {
            ("running", format!("/containers/{}/start", container.id))
        }
        (State::Stopped, "running") => (
            "exited",
            format!("/containers/{}/stop?t={stop}", container.id),
        ),
        (_, status) => {
            return Err(Failure::new(
                "docker.container_state_unsupported",
                format!("{} is {status}", input.name),
            ));
        }
    };
    refuse_auto_remove(
        &input.name,
        if container.auto_remove {
            WhenStopped::Removed
        } else {
            WhenStopped::Kept
        },
    )?;
    // 304: Docker found the container already in that state, so this order changed nothing.
    let changes = match docker.request("POST", &url)? {
        Answer { status: 204, .. } => 1,
        Answer { status: 304, .. } => 0,
        other => return Err(unexpected(&url, &other)),
    };
    match read(&docker, &input.name)? {
        Some(after) if after.id == container.id && after.status == want => Ok(changes),
        other => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} reads {other:?}, not {want}", input.name),
        )),
    }
}

/// `parity`: the container branch of `process.ensure_state`, for its start and stop. One read, the start or stop only when
/// the status is not `running` or `exited` as ordered, whatever it is, and one read-back of the status and, with `image`,
/// of `Config.Image`. Each request has `timeout_seconds` of its own, as each `docker` command of that branch had
/// `timeout 20`, and the stop sends no `t`, so Docker waits the container's own stop timeout, as `docker container stop`.
///
/// # Errors
///
/// Each code names one phase: `docker.input_invalid` for the input, which needs `parity: true`, refuses a field the parity
/// input lacks (`stop_seconds`, `force`) by its presence, whatever its value, and refuses an explicit `null` for any field; `docker.container_missing` for any failure of the
/// first read, `docker.api_failed` for any failure of the start or stop, `docker.readback_failed` for any failure of the
/// read-back, then `docker.readback_mismatch` for another status and `docker.image_mismatch` for another image. As the base,
/// it stops a container that Docker deletes when it stops, and its read-back then fails `docker.readback_failed`.
fn ensure_parity(input: &Value) -> Result<u32, Failure> {
    // A `null` is a present field, not an omitted one.
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let input: ParityInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if !input.parity {
        return Err(invalid("parity must be true"));
    }
    let want = match input.state {
        Converge::Running => "running",
        Converge::Stopped => "exited",
    };
    if input
        .image
        .as_deref()
        .is_some_and(|image| !image_valid(image))
    {
        return Err(invalid("image"));
    }
    if input
        .expected_id
        .as_deref()
        .is_some_and(|id| !immutable_id(id))
    {
        return Err(invalid("expected_id"));
    }
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    // A new deadline for each request.
    let docker = || system(input.socket.as_deref(), input.timeout_seconds);
    let phase = |code: &'static str| move |failure: Failure| Failure::new(code, failure.detail);
    let container = inspect(&docker(), &input.name)
        .map_err(phase("docker.container_missing"))?
        .ok_or_else(|| {
            Failure::new(
                "docker.container_missing",
                format!("{} is missing", input.name),
            )
        })?;
    verify_id(input.expected_id.as_deref(), &container.id)?;
    let mut changes = 0;
    if container.state.status != want {
        let verb = if input.state == Converge::Running {
            "start"
        } else {
            "stop"
        };
        let url = format!("/containers/{}/{verb}", container.id);
        // `docker container start` and `stop` exit 0 on a 304 too, and the base counted every command that exited 0.
        match docker().request("POST", &url).map_err(phase(API_FAILED))? {
            Answer {
                status: 204 | 304, ..
            } => changes = 1,
            other => return Err(Failure::new(API_FAILED, unexpected(&url, &other).detail)),
        }
    }
    let after = inspect(&docker(), &input.name)
        .map_err(phase("docker.readback_failed"))?
        .ok_or_else(|| {
            Failure::new(
                "docker.readback_failed",
                format!("{} is missing", input.name),
            )
        })?;
    verify_id(input.expected_id.as_deref(), &after.id)?;
    if after.state.status != want {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!(
                "{}: State.Status={}, not {want}",
                input.name, after.state.status
            ),
        ).with_runtime_state(after.state.status));
    }
    if let Some(image) = input
        .image
        .as_deref()
        .filter(|image| after.config.image != *image)
    {
        return Err(Failure::new(
            "docker.image_mismatch",
            format!(
                "{}: Config.Image={}, not {image}",
                input.name, after.config.image
            ),
        ).with_runtime_state(after.state.status));
    }
    Ok(changes)
}

/// Restarts one container at most once per order and answers its new run.
///
/// `recorded` is the record an earlier execution of this order journaled, and `record` journals this execution's record
/// before it calls Docker: the container's ID and `State.StartedAt`. Only a missing record of a fresh order allows the
/// restart: a `recovered` order without one may have acted before its record was lost, so it refuses. A repeat
/// that finds the record never restarts again: it waits within the budget for a run of that container that started after
/// the recorded one. A record without both fields refuses, and neither restarts nor proves a restart.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container;
/// `docker.container_auto_remove` for a container that Docker deletes when it stops; `docker.record_invalid` for an
/// incomplete record; `docker.record_failed` when the record cannot be journaled; `docker.api_failed` for a request Docker
/// refuses or answers unexpectedly; `docker.restart_unverified` when no newer run shows within the budget,
/// `docker.restart_unresolved` when none shows after an earlier attempt, or a recovered order has no record. An order with
/// a `parity` field, whatever its value, is a parity order: see [`restart_parity`].
pub fn container_restart(
    input: &Value,
    attempt: Attempt<'_>,
    record: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Restart, Failure> {
    if input.get("parity").is_some() {
        return restart_parity(input, attempt, record);
    }
    let input: RestartInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    check(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        input.stop_seconds,
    )?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let (id, before, restarted, unverified) = if let Attempt::Recovered(Some(recorded)) = attempt {
        let field = |key: &str| {
            recorded
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let (Some(id), Some(before)) = (field("id"), field("started_at").and_then(started)) else {
            return Err(Failure::new(
                "docker.record_invalid",
                format!("{}: the record {recorded}", input.name),
            ));
        };
        (
            id.to_owned(),
            before,
            "recovered",
            "docker.restart_unresolved",
        )
    } else if attempt != Attempt::Fresh {
        return Err(Failure::new(
            "docker.restart_unresolved",
            format!("{}: a recovered order without a record", input.name),
        ));
    } else {
        let container = read(&docker, &input.name)?.ok_or_else(|| {
            Failure::new(
                "docker.container_missing",
                format!("{} is missing", input.name),
            )
        })?;
        refuse_auto_remove(
            &input.name,
            if container.auto_remove {
                WhenStopped::Removed
            } else {
                WhenStopped::Kept
            },
        )?;
        let before = started(&container.started_at).ok_or_else(|| {
            Failure::new(
                API_FAILED,
                format!("{}: StartedAt {}", input.name, container.started_at),
            )
        })?;
        record(&json!({"id": container.id, "started_at": container.started_at}))
            .map_err(|detail| Failure::new("docker.record_failed", detail))?;
        let url = format!(
            "/containers/{}/restart?t={}",
            container.id,
            input.stop_seconds.unwrap_or(10)
        );
        match docker.request("POST", &url)? {
            Answer { status: 204, .. } => {}
            other => return Err(unexpected(&url, &other)),
        }
        (container.id, before, "now", "docker.restart_unverified")
    };
    loop {
        let after = read(&docker, &input.name)?;
        if let Some(after) = &after {
            if after.id == id
                && after.status == "running"
                && started(&after.started_at).is_some_and(|run| run > before)
            {
                return Ok(Restart {
                    restarted,
                    id: None,
                    started_at: after.started_at.clone(),
                });
            }
        }
        if docker.remaining().is_none_or(|left| left <= PAUSE) {
            return Err(Failure::new(
                unverified,
                format!(
                    "{}: no run of {id} newer than the record: {after:?}",
                    input.name
                ),
            ));
        }
        std::thread::sleep(PAUSE);
    }
}

/// `parity`: the container branch of `process.restart`. One read of the run, then the restart only for a fresh order, or a
/// recovered one without a record, whose run is still the expected one: `POST /containers/<name>/restart` without `t`, so
/// Docker waits the container's own stop timeout, as `docker container restart`, and with no auto-remove refusal. A recovered
/// order with a record never restarts again. Then up to 30 reads, 1 s apart, while the run is still the expected one or the
/// new run is `restarting` or `created`. A new run is any other `Id@StartedAt`; it is ready `running` with `image`. Each read
/// has `timeout_seconds` of its own, and the restart `restart_seconds`.
///
/// # Errors
///
/// Each code names one phase: `docker.input_invalid` for the input, which needs `parity: true` and refuses `stop_seconds`
/// and an explicit `null` for any field; `docker.container_missing` for any failure of the first read; `docker.record_failed`
/// when the record cannot be journaled; `docker.api_failed` for any failure of the restart; `docker.readback_failed` for any
/// failure of a later read; `docker.restart_unverified` when the expected run is still in place, `docker.restart_unresolved`
/// for that after an earlier attempt; then `docker.readback_mismatch` for a new run that is not `running`, and
/// `docker.image_mismatch` for one with another image.
fn restart_parity(
    input: &Value,
    attempt: Attempt<'_>,
    record: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Restart, Failure> {
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let input: RestartParityInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if !input.parity {
        return Err(invalid("parity must be true"));
    }
    let image = input.image.as_deref();
    if image.is_some_and(|image| !image_valid(image)) {
        return Err(invalid("image"));
    }
    let expected_id = image.is_none().then_some(input.expect.id.as_str());
    if expected_id.is_some_and(|id| !immutable_id(id)) {
        return Err(invalid("expect.id"));
    }
    if [&input.expect.id, &input.expect.started_at]
        .iter()
        .any(|field| field.is_empty() || field.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        return Err(invalid("expect"));
    }
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if input.restart_seconds == 0 || input.restart_seconds > MAX_SECONDS {
        return Err(invalid("restart_seconds"));
    }
    let name = input.name.as_str();
    let read =
        |code: &'static str| run_of(input.socket.as_deref(), name, input.timeout_seconds, code);
    let pinned = format!("{}@{}", input.expect.id, input.expect.started_at);
    let run = |found: &Container| format!("{}@{}", found.id, found.started_at);
    let current = read("docker.container_missing")?;
    verify_id(expected_id, &current.id)?;
    let restarted = if let Attempt::Recovered(Some(_)) = attempt {
        "recovered"
    } else if run(&current) != pinned {
        "already"
    } else {
        record(&json!({"id": current.id, "started_at": current.started_at}))
            .map_err(|detail| Failure::new("docker.record_failed", detail))?;
        // No `t`, so the container's own stop timeout applies.
        let selector = expected_id.unwrap_or(name);
        let url = format!("/containers/{selector}/restart");
        // As the Docker client of `docker container restart`: any 2xx or 3xx answer succeeds, whatever its body, except a
        // redirect it would follow, which it refuses for a POST.
        match system(input.socket.as_deref(), input.restart_seconds).status("POST", &url) {
            Ok((status @ 200..=399, location))
                if !(location && matches!(status, 301 | 302 | 303 | 307 | 308)) => {}
            Ok((status, location)) => {
                return Err(Failure::new(
                    API_FAILED,
                    format!("POST {url}: HTTP {status}, Location {location}"),
                ));
            }
            Err(failure) => return Err(Failure::new(API_FAILED, failure.detail)),
        }
        "now"
    };
    let new = |found: &Container| run(found) != pinned;
    let mut after = read("docker.readback_failed")?;
    for _ in 1..SETTLE_READS {
        let ready = after.status == "running" && image.is_none_or(|image| after.image == image);
        let settling = matches!(after.status.as_str(), "restarting" | "created");
        if new(&after) && (ready || !settling) {
            break;
        }
        std::thread::sleep(SETTLE_PAUSE);
        after = read("docker.readback_failed")?;
    }
    let detail = format!(
        "{name}: {} State.Status={} Config.Image={}",
        run(&after),
        after.status,
        after.image
    );
    verify_id(expected_id, &after.id)?;
    if !new(&after) {
        let code = if restarted == "recovered" {
            "docker.restart_unresolved"
        } else {
            "docker.restart_unverified"
        };
        return Err(Failure::new(
            code,
            format!("the expected run {pinned} is still in place: {detail}"),
        ).with_runtime_state(after.status));
    }
    if after.status != "running" {
        return Err(Failure::new("docker.readback_mismatch", detail).with_runtime_state(after.status));
    }
    if image.is_some_and(|image| after.image != image) {
        return Err(Failure::new("docker.image_mismatch", detail).with_runtime_state(after.status));
    }
    Ok(Restart {
        restarted,
        id: Some(after.id),
        started_at: after.started_at,
    })
}

/// Reads one container's run, status and image by its exact name, and changes nothing. With `labels`, it also answers
/// those labels and the networks the container is attached to.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape, which refuses an explicit `null` for any field;
/// `docker.container_missing` for any failure of the read: a missing container, an answer for another name, a refused or
/// late request, or a run that `docker container inspect` would not give as five fields (see [`run_of`]). With `labels`,
/// the same code covers a `Labels` or `Networks` value of the wrong shape. The detail names the field, not its value.
/// `docker.output_too_large` when that membership answer does not fit one reply. Its detail is the encoded size, not a
/// copied value.
pub fn container_read(input: &Value) -> Result<Container, Failure> {
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let mut input = without_replay(input)?;
    let labels = take_labels(&mut input)?;
    let input: ReadInput =
        serde_json::from_value(input).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    match labels {
        None => run_of(
            input.socket.as_deref(),
            &input.name,
            input.timeout_seconds,
            "docker.container_missing",
        ),
        Some(labels) => read_membership(
            input.socket.as_deref(),
            &input.name,
            input.timeout_seconds,
            &labels,
            MembershipRead::Required,
            RuntimeRead::Without,
        )
        .and_then(|found| found.ok_or_else(|| Failure::new("docker.container_missing", "absent"))),
    }
}

/// Reads a named container with the requested labels. Only Docker's 404 establishes absence.
///
/// # Errors
///
/// Returns a failure for invalid input, an unexpected Docker response, or a reply too large for the relay.
pub fn container_read_presence(input: &Value) -> Result<Option<Container>, Failure> {
    let mut input = without_replay(input)?;
    if input
        .as_object_mut()
        .and_then(|fields| fields.remove("presence"))
        != Some(Value::Bool(true))
        || input
            .as_object()
            .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("presence"));
    }
    let labels = take_labels(&mut input)?.unwrap_or_default();
    let runtime = take_runtime(&mut input)?;
    let input: ReadInput =
        serde_json::from_value(input).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    read_membership(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        &labels,
        MembershipRead::Presence,
        runtime,
    )
}

/// Read and pin an exact container by name and label, or establish that the name is absent.
///
/// # Errors
///
/// Refuses invalid input, an unexpected Docker response, or a container whose labels differ.
pub fn container_read_owned(input: &Value) -> Result<Value, Failure> {
    let mut input = input.clone();
    let labels: BTreeMap<String, String> = input
        .as_object_mut()
        .and_then(|fields| fields.remove("owner_labels"))
        .and_then(|value| serde_json::from_value(value).ok())
        .filter(|labels: &BTreeMap<String, String>| !labels.is_empty())
        .ok_or_else(|| invalid("owner_labels"))?;
    if input.get("labels").is_some() || input.get("presence").is_some() || input.get("runtime").is_some() {
        return Err(invalid("owner_labels cannot combine with labels, presence or runtime"));
    }
    input["labels"] = serde_json::json!(labels.keys().collect::<Vec<_>>());
    input["presence"] = Value::Bool(true);
    let Some(found) = container_read_presence(&input)? else {
        return Ok(serde_json::json!({"state": "absent", "id": "", "status": "absent"}));
    };
    if found.labels.as_ref() != Some(&labels) || !immutable_id(&found.id) {
        return Err(Failure::new("docker.container_owner_mismatch", "container ownership differs"));
    }
    Ok(serde_json::json!({"state": "present", "id": found.id, "status": found.status}))
}

/// One read of a container's run by its exact name, within its own `timeout` seconds, as the process family's
/// `docker container inspect --format '{{.Name}} {{.Id}} {{.State.StartedAt}} {{.State.Status}} {{.Config.Image}}'`, which
/// needed exactly five whitespace-separated fields. Any failure is `code`: a failed request, an answer the Docker client
/// would not read, a missing container, another `Name`, no `State` or `Config`, or an `Id`, `StartedAt`, `Status` or
/// `Image` that is empty or holds whitespace.
fn run_of(
    socket: Option<&str>,
    name: &str,
    timeout: u64,
    code: &'static str,
) -> Result<Container, Failure> {
    let url = format!("/containers/{name}/json");
    let fail = |detail: String| Failure::new(code, detail);
    // As the Docker client of `docker container inspect`: a 2xx or 3xx answer, a redirect included, carries the inspect.
    // A 204 or a 304 has no body, so it fails as the client's decode of an empty body does.
    let found = match system(socket, timeout).read_fields_when::<InspectedRun>(&url, |status| {
        (200..400).contains(&status) && status != 204 && status != 304
    }) {
        Ok((_, Some(found))) => found,
        Ok((status, None)) => return Err(fail(format!("{url}: HTTP {status}"))),
        Err(failure) => return Err(fail(failure.detail)),
    };
    let (config, image) = match found.config {
        Some(config) => (true, config.image),
        None => (false, None),
    };
    assemble(
        &url,
        name,
        RunFields {
            id: found.id,
            name: found.name,
            state: found.state,
            config,
            image,
        },
        code,
    )
}

#[derive(Clone, Copy)]
enum MembershipRead {
    Required,
    Presence,
}

/// Whether a read also answers the run's [`Runtime`] (feature `docker.container.read_runtime`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimeRead {
    Without,
    With,
}

/// The same read as [`run_of`], also keeping the named labels and the network names. A value that is not copied is not
/// formatted into the failure. An answer that does not fit one reply fails `docker.output_too_large`.
fn read_membership(
    socket: Option<&str>,
    name: &str,
    timeout: u64,
    wanted: &[String],
    mode: MembershipRead,
    runtime: RuntimeRead,
) -> Result<Option<Container>, Failure> {
    let presence = matches!(mode, MembershipRead::Presence);
    let url = format!("/containers/{name}/json");
    let code = if presence {
        API_FAILED
    } else {
        "docker.container_missing"
    };
    let fail = |detail: String| Failure::new(code, detail);
    let found = match system(socket, timeout).read_fields_when::<MembershipRun>(&url, |status| {
        status == 200
            || (!presence && (200..400).contains(&status) && status != 204 && status != 304)
    }) {
        Ok((_, Some(found))) => found,
        Ok((404, None)) if presence => return Ok(None),
        Ok((status, None)) => return Err(fail(format!("{url}: HTTP {status}"))),
        Err(failure) if presence => return Err(failure),
        Err(failure) => return Err(fail(failure.detail)),
    };
    let labels = found
        .config
        .as_ref()
        .and_then(|config| config.labels.clone());
    let networks = found
        .network_settings
        .and_then(|settings| settings.networks);
    let run = (runtime == RuntimeRead::With)
        .then(|| run_runtime(found.state.as_ref(), found.restart_count, &url, code))
        .transpose()?;
    let (config, image) = match found.config {
        Some(config) => (true, config.image),
        None => (false, None),
    };
    let mut container = assemble(
        &url,
        name,
        RunFields {
            id: found.id,
            name: found.name,
            state: found.state,
            config,
            image,
        },
        code,
    )?;
    if presence && !immutable_id(&container.id) {
        return Err(fail(format!("{url}: expected a full container ID")));
    }
    container.labels = Some(named_labels(labels, wanted, &url)?);
    container.networks = Some(network_names(networks, &url)?);
    container.runtime = run;
    // A label value or a network name has no input limit. The relay copies at most one reply, and a cut reply is not
    // JSON, so an answer that does not fit fails and nothing of it is returned.
    within_reply(&container, &url)?;
    Ok(Some(container))
}

/// Removes `runtime` from an object order: `true` asks for [`Runtime`], an absent field for none. Any other value refuses.
fn take_runtime(input: &mut Value) -> Result<RuntimeRead, Failure> {
    match input
        .as_object_mut()
        .and_then(|fields| fields.remove("runtime"))
    {
        None => Ok(RuntimeRead::Without),
        Some(Value::Bool(true)) => Ok(RuntimeRead::With),
        Some(_) => Err(invalid("runtime")),
    }
}

/// The [`Runtime`] of one inspect: `State.Running`, a `State.Pid` from 0 to `u32::MAX` and a `RestartCount` from 0 to
/// `u32::MAX`, each required. A running container must name a process.
fn run_runtime(state: Option<&RunState>, restarts: Option<i64>, url: &str, code: &'static str) -> Result<Runtime, Failure> {
    let fail = |detail: &str| Failure::new(code, format!("{url}: {detail}"));
    let state = state.ok_or_else(|| fail("no State"))?;
    let running = state.running.ok_or_else(|| fail("no State.Running"))?;
    let pid = state.pid.and_then(|pid| u32::try_from(pid).ok()).ok_or_else(|| fail("no State.Pid"))?;
    let restart_count = restarts.and_then(|count| u32::try_from(count).ok()).ok_or_else(|| fail("no RestartCount"))?;
    if running && pid == 0 {
        return Err(fail("a running container without a process"));
    }
    Ok(Runtime { running, pid, restart_count })
}

/// Refuses an answer whose JSON, encoded again as the reply's string, does not fit one relay reply
/// ([`orbit_executor_core::relay::output_fits`]).
///
/// # Errors
///
/// `docker.output_too_large` when the answer does not fit. The detail is that encoded size, never a label value or a
/// network name.
fn within_reply(container: &Container, url: &str) -> Result<(), Failure> {
    // `json` in the executor sorts the object, which is the stdout the reply carries.
    let stdout = serde_json::to_value(container)
        .map_err(|_| {
            Failure::new(
                "docker.output_too_large",
                format!("{url}: the answer is not JSON"),
            )
        })?
        .to_string();
    if orbit_executor_core::relay::output_fits(&stdout) {
        Ok(())
    } else {
        let bytes = serde_json::to_string(&stdout).map_or(stdout.len(), |encoded| encoded.len());
        Err(Failure::new(
            "docker.output_too_large",
            format!("{url}: {bytes} bytes"),
        ))
    }
}

/// The run [`run_of`] answers. A missing `Config` fails before `Config.Image` is read.
fn assemble(
    url: &str,
    name: &str,
    fields: RunFields,
    code: &'static str,
) -> Result<Container, Failure> {
    let fail = |detail: String| Failure::new(code, detail);
    let RunFields {
        id,
        name: found_name,
        state,
        config,
        image,
    } = fields;
    let Some(state) = state.filter(|_| config) else {
        return Err(fail(format!("{url}: no State or Config")));
    };
    if found_name.as_deref() != Some(format!("/{name}").as_str()) {
        return Err(fail(format!("{url}: an answer for {found_name:?}")));
    }
    let field = |value: Option<String>, key: &str| match value {
        Some(value) if !value.is_empty() && !value.chars().any(char::is_whitespace) => Ok(value),
        other => Err(fail(format!("{url}: {key} {other:?}"))),
    };
    Ok(Container {
        id: field(id, "Id")?,
        started_at: field(state.started_at, "State.StartedAt")?,
        status: field(state.status, "State.Status")?,
        image: field(image, "Config.Image")?,
        labels: None,
        networks: None,
        runtime: None,
    })
}

/// The labels `wanted` names, and no others. A missing or `null` label is left out. The detail does not include a value.
fn named_labels(
    labels: Option<Value>,
    wanted: &[String],
    url: &str,
) -> Result<BTreeMap<String, String>, Failure> {
    let fail = |detail: String| Failure::new("docker.container_missing", detail);
    let map = match labels {
        None | Some(Value::Null) => return Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(fail(format!("{url}: Config.Labels is not an object"))),
    };
    let mut kept = BTreeMap::new();
    for name in wanted {
        match map.get(name) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) => {
                kept.insert(name.clone(), value.clone());
            }
            Some(_) => return Err(fail(format!("{url}: label {name} is not a string"))),
        }
    }
    Ok(kept)
}

/// The names of the networks the container is attached to, sorted by name. Endpoint fields are dropped, not formatted.
fn network_names(networks: Option<Value>, url: &str) -> Result<Vec<String>, Failure> {
    let fail = |detail: String| Failure::new("docker.container_missing", detail);
    match networks {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => {
            let mut names: Vec<String> = map.into_iter().map(|(name, _value)| name).collect();
            names.sort();
            Ok(names)
        }
        Some(_) => Err(fail(format!(
            "{url}: NetworkSettings.Networks is not an object"
        ))),
    }
}

/// An image reference as an order may name it: no whitespace or control character, at most 512 bytes.
fn image_valid(image: &str) -> bool {
    !image.is_empty()
        && image.len() <= 512
        && !image.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A `State.StartedAt` as a value that orders runs: its seconds, then its fraction in nanoseconds.
pub(crate) fn started(text: &str) -> Option<(String, u32)> {
    let parts = STARTED.captures(text)?;
    let fraction = parts.get(2).map_or("", |fraction| fraction.as_str());
    let nanos = format!("{fraction:0<9}").parse().ok()?;
    Some((parts[1].to_owned(), nanos))
}

/// Whether `name` is one Docker name: no wildcard and nothing to escape in a URL.
pub(crate) fn name_ok(name: &str) -> bool {
    NAME.is_match(name)
}

/// What Docker does with a container when it stops.
#[derive(Clone, Copy)]
pub(crate) enum WhenStopped {
    /// `HostConfig.AutoRemove`: a stop deletes the container.
    Removed,
    /// The container stays after it stops.
    Kept,
}

/// Docker deletes a container with `HostConfig.AutoRemove` once it stops, so a start, a stop or a restart of it would be a
/// deletion.
pub(crate) fn refuse_auto_remove(name: &str, when_stopped: WhenStopped) -> Result<(), Failure> {
    match when_stopped {
        WhenStopped::Removed => Err(Failure::new(
            "docker.container_auto_remove",
            format!("{name} is removed when it stops"),
        )),
        WhenStopped::Kept => Ok(()),
    }
}

/// An input the order does not admit.
pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("docker.input_invalid", detail)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    signal: String,
    timeout_seconds: u64,
}

/// The signals a reload may send. A reload never stops a container: TERM, KILL and INT are not on the list.
const SIGNALS: &[&str] = &["HUP", "USR1", "USR2"];

/// Sends one reload signal to one running container and answers its run, which must be the same before and after: the
/// signal reloads the process in place and never replaces the run. Repeating it sends the signal again, as a reload may.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape or a signal not on the reload list;
/// `docker.container_missing` for a missing container; `docker.container_not_running` for a stopped one;
/// `docker.api_failed` for a request Docker refuses or answers unexpectedly; `docker.signal_replaced_run` when the run
/// after the signal is not the run it was sent to.
pub fn container_signal(input: &Value) -> Result<Value, Failure> {
    let input: SignalInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !SIGNALS.contains(&input.signal.as_str()) {
        return Err(invalid("signal"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let before = read(&docker, &input.name)?.ok_or_else(|| {
        Failure::new("docker.container_missing", format!("{} is missing", input.name))
    })?;
    if before.status != "running" {
        return Err(Failure::new(
            "docker.container_not_running",
            format!("{} is {}", input.name, before.status),
        ));
    }
    let url = format!("/containers/{}/kill?signal={}", before.id, input.signal);
    match docker.request("POST", &url)? {
        Answer { status: 204, .. } => {}
        other => return Err(unexpected(&url, &other)),
    }
    let after = read(&docker, &input.name)?;
    match after {
        Some(after) if after.id == before.id && after.started_at == before.started_at && after.status == "running" => {
            Ok(json!({"id": after.id, "started_at": after.started_at, "signal": input.signal}))
        }
        other => Err(Failure::new(
            "docker.signal_replaced_run",
            format!("{}: the run after {} is {other:?}", input.name, input.signal),
        )),
    }
}

fn check(socket: Option<&str>, name: &str, timeout: u64, stop: Option<u64>) -> Result<(), Failure> {
    target(socket, name, timeout)?;
    if stop.unwrap_or(10) >= timeout {
        return Err(invalid("stop_seconds must be under timeout_seconds"));
    }
    Ok(())
}

/// The socket, the resource name and the budget of an order.
pub(crate) fn target(socket: Option<&str>, name: &str, timeout: u64) -> Result<(), Failure> {
    if let Some(socket) = socket {
        if !socket.starts_with('/') || socket.split('/').any(|part| part == "..") {
            return Err(invalid("socket"));
        }
    }
    if !name_ok(name) {
        return Err(invalid("name"));
    }
    if timeout == 0 || timeout > MAX_SECONDS {
        return Err(invalid("timeout_seconds"));
    }
    Ok(())
}

/// The Docker Engine for one order, on its one deadline.
pub(crate) fn system(socket: Option<&str>, timeout: u64) -> NodeSystem {
    NodeSystem::new(
        socket.unwrap_or(DEFAULT_SOCKET),
        Instant::now() + Duration::from_secs(timeout),
    )
}

/// The container of exactly that name, or `None` when Docker holds none. Docker also resolves an ID prefix, so an answer
/// for another name is refused. An answer without its auto-remove policy is refused too.
fn read(docker: &NodeSystem, name: &str) -> Result<Option<Found>, Failure> {
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let text = |pointer: &str| {
        answer
            .body
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if text("/Name").as_deref() != Some(format!("/{name}").as_str()) {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: an answer for {:?}", text("/Name")),
        ));
    }
    let auto_remove = answer
        .body
        .pointer("/HostConfig/AutoRemove")
        .and_then(Value::as_bool);
    match (
        text("/Id"),
        text("/State/Status"),
        text("/State/StartedAt"),
        auto_remove,
    ) {
        (Some(id), Some(status), Some(started_at), Some(auto_remove)) if !id.is_empty() => {
            Ok(Some(Found {
                id,
                status,
                started_at,
                auto_remove,
            }))
        }
        _ => Err(Failure::new(
            API_FAILED,
            format!("{url}: no Id, State or HostConfig.AutoRemove"),
        )),
    }
}

/// A parity read: the container of exactly that name, or `None` for a 404. It reads only the fields of [`Inspected`], so an
/// inspect of any size is read, as `docker container inspect` reads it. An answer for another name is refused.
fn inspect(docker: &NodeSystem, name: &str) -> Result<Option<Inspected>, Failure> {
    let url = format!("/containers/{name}/json");
    let found = match docker.read_fields::<Inspected>(&url)? {
        (200, Some(found)) => found,
        (404, _) => return Ok(None),
        (status, _) => return Err(Failure::new(API_FAILED, format!("{url}: HTTP {status}"))),
    };
    if found.name != format!("/{name}") || found.id.is_empty() {
        return Err(Failure::new(
            API_FAILED,
            format!(
                "{url}: an answer for {:?} with Id {:?}",
                found.name, found.id
            ),
        ));
    }
    Ok(Some(found))
}

pub(crate) fn immutable_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn verify_id(expected: Option<&str>, observed: &str) -> Result<(), Failure> {
    if expected.is_some_and(|id| id != observed) {
        return Err(Failure::new(
            "docker.container_id_mismatch",
            "the named container does not have the recorded ID",
        ));
    }
    Ok(())
}

/// A null expected ID asserts absence without deleting anything. A full ID also fences
/// removal against rename and replacement, and makes a retry verify both selectors.
/// What an ensure order's `expected_id` asks.
enum Fence {
    /// No expected ID.
    None,
    /// `stopped` with an expected ID (feature `docker.container.stop_expected`): stop only that run.
    Stop(String),
    /// Any other state with an expected ID is a fenced removal, done: its changes.
    Removed(u32),
}

/// The container to start or stop: it must be there, and under a fenced stop it must be the expected run.
fn fenced_run(found: Option<Found>, name: &str, fence: Option<String>) -> Result<Found, Failure> {
    let container = found.ok_or_else(|| Failure::new("docker.container_missing", format!("{name} is missing")))?;
    if fence.is_some_and(|id| container.id != id) {
        return Err(Failure::new("docker.container_id_mismatch", name.to_owned()));
    }
    Ok(container)
}

fn fence(input: &EnsureInput, expected_id: Option<Value>) -> Result<Fence, Failure> {
    match expected_id {
        Some(Value::String(id)) if input.state == State::Stopped && immutable_id(&id) => Ok(Fence::Stop(id)),
        Some(_) if input.state == State::Stopped => Err(invalid("expected_id")),
        Some(expected_id) => remove_expected(input, &expected_id).map(Fence::Removed),
        None => Ok(Fence::None),
    }
}

fn remove_expected(input: &EnsureInput, expected_id: &Value) -> Result<u32, Failure> {
    if input.state != State::Absent {
        return Err(invalid("expected_id requires state absent"));
    }
    let expected_id = match expected_id {
        Value::Null => None,
        Value::String(id) if immutable_id(id) => Some(id.as_str()),
        _ => return Err(invalid("expected_id")),
    };
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    let system = system(input.socket.as_deref(), input.timeout_seconds);
    let docker = &system;
    let name = input.name.as_str();
    let force = input.force;
    let mismatch = || Failure::new("docker.container_id_mismatch", name);
    let readback = || Failure::new("docker.readback_mismatch", name);
    // Docker resolves IDs ahead of names. A 200 for a different name cannot prove absence.
    let by_name = read(docker, name)?;
    let changes = match (by_name, expected_id) {
        (None, _) => 0,
        (Some(container), Some(id)) if container.id == id => {
            if container.auto_remove {
                refuse_auto_remove(name, WhenStopped::Removed)?;
            }
            if !matches!(container.status.as_str(), "created" | "exited") && !force {
                return Err(Failure::new("docker.container_running", name));
            }
            let url = format!("/containers/{id}?v=false&force={force}");
            match docker.request("DELETE", &url)? {
                Answer { status: 204, .. } => 1,
                Answer { status: 404, .. } => 0,
                other => return Err(unexpected(&url, &other)),
            }
        }
        (Some(_), _) => return Err(mismatch()),
    };

    if let Some(id) = expected_id {
        let url = format!("/containers/{id}/json");
        match docker.status("GET", &url)?.0 {
            404 => {}
            200 => return Err(readback()),
            status => return Err(Failure::new(API_FAILED, format!("{url}: HTTP {status}"))),
        }
    }
    if read(docker, name)?.is_some() {
        return Err(readback());
    }
    Ok(changes)
}

/// A Docker answer this primitive does not accept.
pub(crate) fn unexpected(url: &str, answer: &Answer) -> Failure {
    let code = if answer.status == 408 {
        TIMEOUT
    } else {
        API_FAILED
    };
    Failure::new(
        code,
        format!("{url}: HTTP {} {}", answer.status, answer.body),
    )
}
