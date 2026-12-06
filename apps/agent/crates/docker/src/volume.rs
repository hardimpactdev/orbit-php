//! Converge or observe one named Docker volume.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{encode, Answer, NodeSystem, API_FAILED};
use crate::container::{invalid, system, target, unexpected};
use crate::Failure;

/// The most ownership labels one order may name.
const MAX_LABELS: usize = 32;
/// The most bytes in one label key or value.
const MAX_LABEL_BYTES: usize = 256;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Presence,
    /// Labels that mark this volume. The order names every key and value. Create writes them. A delete requires them.
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
    /// With `absent` (feature `docker.volume.ensure_unlabelled`): a volume of this exact name that carries none of the
    /// order's label keys is Orbit's older volume and goes too. One that names another owner in those keys stays.
    #[serde(default)]
    unlabelled: bool,
}

/// Whether `absent` also takes a volume of the exact name that predates Orbit's labels.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unlabelled {
    Refused,
    Accepted,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeReadInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Presence {
    Present,
    Absent,
}

/// What a volume inspect reports that this primitive uses.
struct Inspected {
    name: String,
    /// `UsageData.RefCount`. `-1` means Docker did not count containers.
    ref_count: i64,
    labels: BTreeMap<String, String>,
}

/// Converges one named Docker volume and answers the number of changes. A repeat answers 0.
///
/// `present` creates a missing volume with the order's labels and leaves an existing matching volume's data in place.
/// `absent` removes the volume only when Docker reports that name, the labels the order names are present with those
/// values, and no container mounts it. A missing volume ordered `absent` is 0 changes.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.volume_unrelated` when the inspected volume
/// is not the named one; `docker.volume_label_mismatch` when a label the order names is missing or different;
/// `docker.volume_in_use` when a container mounts it or Docker refuses the delete; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the volume
/// does not read back as ordered.
pub fn volume_ensure(input: &Value) -> Result<u32, Failure> {
    let input: VolumeInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !labels_valid(&input.labels) || (input.unlabelled && input.state == Presence::Present) {
        return Err(invalid("labels"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let found = inspect(&docker, &input.name)?;
    match input.state {
        Presence::Present => present(&docker, &input.name, &input.labels, found),
        Presence::Absent => absent(
            &docker,
            &input.name,
            &input.labels,
            found,
            if input.unlabelled { Unlabelled::Accepted } else { Unlabelled::Refused },
        ),
    }
}

/// Observes one named volume. A 404 answers `null`. A matching volume answers its name and the ordered labels only.
///
/// # Errors
///
/// Refuses invalid input, a different name, different ownership labels, and unexpected Docker responses.
pub fn volume_read(input: &Value) -> Result<Value, Failure> {
    let input: VolumeReadInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !labels_valid(&input.labels) {
        return Err(invalid("labels"));
    }

    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let Some(found) = inspect(&docker, &input.name)? else {
        return Ok(Value::Null);
    };
    same_volume(&input.name, &input.labels, &found)?;
    Ok(json!({"name": found.name, "labels": input.labels}))
}

/// Creates or confirms one operation-owned local volume with the default driver options.
///
/// # Errors
///
/// The volume is in use, its provenance differs, or Docker rejects the request.
pub fn volume_dedicated(input: &Value) -> Result<Value, Failure> {
    let identity: DedicatedVolume = serde_json::from_value(input.clone())
        .map_err(|_| invalid("invalid dedicated volume identity"))?;
    identity.check()?;
    let docker = system(None, 30);
    let name = &identity.name;
    let url = format!("/volumes/{name}");
    if docker.request("GET", &url)?.status == 404 {
        let body = json!({"Name":name,"Driver":"local","Labels":identity.labels});
        let answer = docker.request_json("POST", "/volumes/create", body.to_string().as_bytes())?;
        if answer.status != 201 {
            return Err(unexpected("/volumes/create", &answer));
        }
    }
    identity.unmounted_path(&docker)?;
    Ok(json!({"name":name}))
}

/// The exact labels and name of a dedicated Docker volume.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DedicatedVolume {
    pub(crate) name: String,
    pub(crate) labels: BTreeMap<String, String>,
}

impl DedicatedVolume {
    fn check(&self) -> Result<(), Failure> {
        target(None, &self.name, 30)?;
        if !labels_valid(&self.labels) {
            return Err(invalid("labels"));
        }
        Ok(())
    }

    /// Resolves an unused default local volume to its canonical path within Docker's data root.
    ///
    /// # Errors
    ///
    /// Docker cannot establish the exact provenance or reports a mounted volume.
    pub fn unmounted_path(&self, docker: &NodeSystem) -> Result<std::path::PathBuf, Failure> {
        let path = self.local_path(docker)?;
        if mounted(docker, &self.name)? {
            return Err(Failure::new(
                "docker.volume_in_use",
                "the dedicated volume is mounted",
            ));
        }
        Ok(path)
    }

    pub(crate) fn local_path(&self, docker: &NodeSystem) -> Result<std::path::PathBuf, Failure> {
        self.path(docker, None)
    }

    /// The caller attests the exact Process and its attached mount before using this path.
    pub(crate) fn attached_database_path(
        &self, docker: &NodeSystem, owner_label: &str,
    ) -> Result<std::path::PathBuf, Failure> {
        if !self.labels.contains_key(owner_label) {
            return Err(invalid("missing ownership label"));
        }
        self.path(docker, Some(owner_label))
    }

    fn path(&self, docker: &NodeSystem, owner_label: Option<&str>) -> Result<std::path::PathBuf, Failure> {
        self.check()?;
        let refused = || {
            Failure::new(
                "docker.volume_provenance",
                "dedicated volume provenance differs",
            )
        };
        let info = docker.request("GET", "/info")?;
        let root = info.body["DockerRootDir"]
            .as_str()
            .filter(|root| info.status == 200 && root.starts_with('/'))
            .ok_or_else(refused)?;
        let path = std::path::Path::new(root)
            .join("volumes")
            .join(&self.name)
            .join("_data");
        let answer = docker.request("GET", &format!("/volumes/{}", self.name))?;
        let body = answer.body;
        if answer.status != 200
            || body["Name"] != self.name
            || body["Driver"] != "local"
            || body["Scope"] != "local"
            || (!body["Options"].is_null()
                && body["Options"]
                    .as_object()
                    .is_none_or(|options| !options.is_empty()))
            || path.to_str() != body["Mountpoint"].as_str()
            || !read_labels(&body).is_ok_and(|labels| {
                labels == self.labels || owner_label.is_some_and(|owner|
                    labels.is_empty() || labels.get(owner).is_some_and(|id| self.labels.get(owner) == Some(id)))
            })
        {
            return Err(refused());
        }
        Ok(path)
    }
}

/// One to [`MAX_LABELS`] entries. Each key and value is non-empty, at most [`MAX_LABEL_BYTES`] bytes, and holds no space
/// or control character.
fn labels_valid(labels: &BTreeMap<String, String>) -> bool {
    !labels.is_empty()
        && labels.len() <= MAX_LABELS
        && labels
            .iter()
            .all(|(key, value)| label_text(key) && label_text(value))
}

fn label_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_LABEL_BYTES
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn present(
    docker: &NodeSystem,
    name: &str,
    labels: &BTreeMap<String, String>,
    found: Option<Inspected>,
) -> Result<u32, Failure> {
    if let Some(found) = found {
        // A different volume is not this one, so it is not kept in its place and it is not created over.
        same_volume(name, labels, &found)?;
        // Read it again and leave it: creating an existing volume is not this order's job, so its data stays.
        confirm(docker, name, labels, Presence::Present)?;
        return Ok(0);
    }
    let body = serde_json::to_vec(&json!({"Name": name, "Driver": "local", "Labels": labels}))
        .expect("a volume name is JSON");
    match docker.request_json("POST", "/volumes/create", &body)? {
        Answer { status: 201, .. } => {}
        other => return Err(unexpected("/volumes/create", &other)),
    }
    confirm(docker, name, labels, Presence::Present)?;
    Ok(1)
}

fn absent(
    docker: &NodeSystem,
    name: &str,
    labels: &BTreeMap<String, String>,
    found: Option<Inspected>,
    unlabelled: Unlabelled,
) -> Result<u32, Failure> {
    let Some(found) = found else { return Ok(0) };
    // Name and labels before any delete. A volume someone else created under this name is left in place. An older Orbit
    // volume carries none of the label keys at all; with `unlabelled` its exact name is enough.
    let older = unlabelled == Unlabelled::Accepted && labels.keys().all(|key| !found.labels.contains_key(key));
    if older {
        if found.name != name {
            return Err(Failure::new(
                "docker.volume_unrelated",
                format!("{name} is not {}", found.name),
            ));
        }
    } else {
        same_volume(name, labels, &found)?;
    }
    if found.ref_count > 0 || mounted(docker, name)? {
        return Err(Failure::new(
            "docker.volume_in_use",
            format!("{name} is in use"),
        ));
    }
    let url = format!("/volumes/{name}");
    let changes = match docker.request("DELETE", &url)? {
        Answer { status: 204, .. } => 1,
        Answer { status: 404, .. } => 0,
        Answer { status: 409, .. } => {
            return Err(Failure::new(
                "docker.volume_in_use",
                format!("{name} is in use"),
            ))
        }
        other => return Err(unexpected(&url, &other)),
    };
    confirm(docker, name, labels, Presence::Absent)?;
    Ok(changes)
}

/// The named volume for `Present`, or its absence. A different `Name`, or labels other than the order's, is never this volume.
fn confirm(
    docker: &NodeSystem,
    name: &str,
    labels: &BTreeMap<String, String>,
    state: Presence,
) -> Result<(), Failure> {
    match (state, inspect(docker, name)?) {
        (Presence::Present, Some(found))
            if found.name == name && labels_match(&found.labels, labels) =>
        {
            Ok(())
        }
        (Presence::Absent, None) => Ok(()),
        (_, Some(found)) if found.name != name => Err(Failure::new(
            "docker.volume_unrelated",
            format!("{name} is not {}", found.name),
        )),
        _ => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{name} reads back wrong"),
        )),
    }
}

/// The inspected volume is the named one, and every label the order names is present with the same value.
fn same_volume(
    name: &str,
    labels: &BTreeMap<String, String>,
    found: &Inspected,
) -> Result<(), Failure> {
    if found.name != name {
        return Err(Failure::new(
            "docker.volume_unrelated",
            format!("{name} is not {}", found.name),
        ));
    }
    if !labels_match(&found.labels, labels) {
        return Err(Failure::new(
            "docker.volume_label_mismatch",
            format!("{name} labels differ"),
        ));
    }
    Ok(())
}

/// Every label `expected` names is on `found` with the same value. Labels `expected` does not name are not compared.
fn labels_match(found: &BTreeMap<String, String>, expected: &BTreeMap<String, String>) -> bool {
    expected
        .iter()
        .all(|(key, value)| found.get(key) == Some(value))
}

/// Whether any container mounts `name`. Docker's volume inspect often leaves `RefCount` at -1, so the container list is
/// the check that refuses an in-use volume before a delete.
pub(crate) fn mounted(docker: &NodeSystem, name: &str) -> Result<bool, Failure> {
    let filters = serde_json::json!({"volume": {name: true}}).to_string();
    let url = format!("/containers/json?all=1&filters={}", encode(&filters));
    match docker.request("GET", &url)? {
        Answer { status: 200, body } => match body.as_array() {
            Some(containers) => Ok(!containers.is_empty()),
            None => Err(Failure::new(
                API_FAILED,
                format!("{url}: a list that is not an array"),
            )),
        },
        other => Err(unexpected(&url, &other)),
    }
}

fn inspect(docker: &NodeSystem, name: &str) -> Result<Option<Inspected>, Failure> {
    let url = format!("/volumes/{name}");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let reported = match answer.body.pointer("/Name").and_then(Value::as_str) {
        Some(reported) if !reported.is_empty() => reported.to_owned(),
        _ => return Err(Failure::new(API_FAILED, format!("{url}: no Name"))),
    };
    let ref_count = answer
        .body
        .pointer("/UsageData/RefCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let labels = read_labels(&answer.body)
        .map_err(|detail| Failure::new(API_FAILED, format!("{url}: {detail}")))?;
    Ok(Some(Inspected {
        name: reported,
        ref_count,
        labels,
    }))
}

/// `Labels` as a string map. A missing field or `null` is an empty map.
fn read_labels(body: &Value) -> Result<BTreeMap<String, String>, String> {
    match body.get("Labels") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut labels = BTreeMap::new();
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err("a label value is not a string".to_owned());
                };
                labels.insert(key.clone(), text.to_owned());
            }
            Ok(labels)
        }
        Some(_) => Err("Labels is not an object".to_owned()),
    }
}
