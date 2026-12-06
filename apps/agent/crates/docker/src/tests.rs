//! The docker primitives against a fake Docker Engine that answers its API on a unix socket in a scratch folder.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{
    container_ensure, container_read, container_restart, image_ensure, promtool_validate,
    volume_ensure, volume_read, Attempt,
};

#[derive(Clone)]
struct Container {
    id: String,
    status: String,
    started_at: String,
    auto_remove: bool,
    image: String,
    /// The reference create sent. Empty means `Config.Image` is `image`.
    config_image: String,
    /// The bytes of one label, to make an inspect as large as a container with large labels.
    label_bytes: usize,
    /// Labels besides the large one. A read returns only the names the order asks for.
    labels: BTreeMap<String, String>,
    /// Network names the container is attached to. The inspect also carries an address for each.
    networks: Vec<String>,
    /// Placed in the environment, an unrequested label, an address and `LogPath`. A read must not answer it.
    secret: Option<String>,
    volumes: Vec<String>,
    mounts: Vec<HeldMount>,
    env: Vec<String>,
    /// Bytes of the writable layer. A stop, a start or a rename keeps them; a delete drops them.
    layer: String,
}

#[derive(Clone)]
struct HeldMount {
    kind: String,
    source: String,
    target: String,
    read_only: bool,
}

struct HeldImage {
    name: String,
    /// The local image id. On the classic store this is the config digest, which can differ from the manifest digest.
    /// The map key is `name@manifest`.
    id: String,
    /// Destinations the image declares with `VOLUME`.
    volumes: Vec<String>,
}

/// One named volume the fake holds. `reported` is the `Name` inspect returns, which differs from the key when the
/// volume is not the one that key names. `data` is the bytes at its mount, so a test can see that a keep left them.
/// `files` are named files at that mount. `labels` is the inspect `Labels` object, or `None` when the field is null.
struct KeptVolume {
    reported: String,
    data: String,
    files: BTreeMap<String, String>,
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Default)]
struct State {
    containers: BTreeMap<String, Container>,
    /// The volumes Docker holds, whether a container uses them or not.
    volumes: Vec<String>,
    /// Volumes addressed by `docker.volume.ensure`.
    named_volumes: BTreeMap<String, KeptVolume>,
    /// Images addressed by `docker.image.ensure`, keyed by `name@digest`.
    images: BTreeMap<String, HeldImage>,
    /// When set, a pull answers this error in the stream and stores nothing.
    pull_error: Option<String>,
    /// The registry's tags: `name:tag` to the manifest digest a pull of that tag fetches.
    registry: BTreeMap<String, String>,
    /// The tags Docker holds locally: `name:tag` to the `name@digest` key of its image.
    local_tags: BTreeMap<String, String>,
    /// The `X-Registry-Auth` header of each pull, or `None` for an anonymous one.
    pull_auth: Vec<Option<String>>,
    /// The body of each container create, so a test can see an env value reached Docker and nowhere else.
    create_bodies: Vec<String>,
    requests: Vec<String>,
    runs: u32,
    /// A restart that Docker accepts but that starts no new run.
    stuck: bool,
    /// A start or stop that Docker answers 304, as a container already in that state.
    already: bool,
    /// How many reads Docker answers before it fails every one with a 500.
    reads_left: Option<u32>,
    /// A start, stop or restart that Docker fails with a 500.
    refuse_changes: bool,
    /// How many container creates Docker answers 500, storing nothing.
    fail_creates: u32,
    /// How many starts Docker answers 500, leaving the container as it is.
    fail_starts: u32,
    /// Exit status of the disposable validator container.
    validation_exit: i32,
    /// How long Docker takes to answer each request, in order; a request past the list answers at once.
    delays: Vec<std::time::Duration>,
    /// The status each next read finds, in order, as a container that settles after a restart; a read past the list finds
    /// the container as it is.
    statuses: Vec<&'static str>,
    /// Changes to every inspect answer: a JSON pointer set to a value, or removed for `None`.
    patches: Vec<(&'static str, Option<Value>)>,
    /// The last container inspect body, after patches, so a test can see a secret reached Docker and not the answer.
    last_inspect: Option<String>,
    /// Another status line, `Location` and raw body for every answer to a request whose last path part is the key, such as
    /// `restart` or `json`; Docker still does what it answers for.
    overrides: BTreeMap<&'static str, (u16, Option<&'static str>, Option<&'static str>)>,
}

struct Fake {
    directory: tempfile::TempDir,
    socket: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).expect("the fake socket");
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                serve(stream, &shared);
            }
        });
        Self {
            directory: dir,
            socket: socket.display().to_string(),
            state,
        }
    }

    fn with(&self, name: &str, id: &str, status: &str) {
        self.state.lock().expect("state").containers.insert(
            name.to_owned(),
            Container {
                id: id.to_owned(),
                status: status.to_owned(),
                started_at: "2026-11-28T10:00:00.5Z".to_owned(),
                auto_remove: false,
                image: "redis:7".to_owned(),
                config_image: String::new(),
                label_bytes: 0,
                labels: BTreeMap::new(),
                networks: Vec::new(),
                secret: None,
                volumes: Vec::new(),
                mounts: Vec::new(),
                env: Vec::new(),
                layer: String::new(),
            },
        );
    }

    fn change(&self, name: &str, change: impl FnOnce(&mut Container)) {
        change(
            self.state
                .lock()
                .expect("state")
                .containers
                .get_mut(name)
                .expect("a container"),
        );
    }

    fn status(&self, name: &str) -> Option<String> {
        self.state
            .lock()
            .expect("state")
            .containers
            .get(name)
            .map(|found| found.status.clone())
    }

    fn changing(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("state")
            .requests
            .iter()
            .filter(|request| !request.starts_with("GET"))
            .cloned()
            .collect()
    }

    fn order(&self, extra: &Value) -> Value {
        let mut order = json!({"socket": self.socket, "name": "web-1", "timeout_seconds": 3, "stop_seconds": 1});
        for (key, value) in extra.as_object().expect("an object") {
            order[key] = value.clone();
        }
        order
    }

    /// A parity order as the Gateway sends it: the name, the state, the image and the budget of each request.
    fn parity(&self, state: &str) -> Value {
        json!({"socket": self.socket, "name": "web-1", "state": state, "image": "redis:7", "timeout_seconds": 20, "parity": true})
    }

    /// A parity restart as the Gateway sends it: the name, the admitted image, the run it read and each request's limit.
    fn restart_parity(&self, id: &str, started_at: &str) -> Value {
        json!({"socket": self.socket, "name": "web-1", "image": "redis:7", "expect": {"id": id, "started_at": started_at},
            "timeout_seconds": 20, "restart_seconds": 60, "parity": true})
    }

    fn requests(&self) -> Vec<String> {
        self.state.lock().expect("state").requests.clone()
    }

    /// The last container inspect, so a test can see what Docker returned.
    fn inspect(&self) -> String {
        self.state
            .lock()
            .expect("state")
            .last_inspect
            .clone()
            .unwrap_or_default()
    }

    fn keep(&self, name: &str, data: &str) {
        self.insert(name, name, data, BTreeMap::new(), label_map(&managed_labels()));
    }

    /// Inspect of `name` reports `reported`, a different volume.
    fn keep_as(&self, name: &str, reported: &str, data: &str) {
        self.insert(name, reported, data, BTreeMap::new(), label_map(&managed_labels()));
    }

    /// A volume at `name` with one file and the given `labels`. `Null` is a volume whose inspect has `"Labels": null`.
    fn keep_sentinel(&self, name: &str, file: &str, content: &str, labels: &Value) {
        let mut files = BTreeMap::new();
        files.insert(file.to_owned(), content.to_owned());
        let labels = if labels.is_null() { None } else { label_map(labels) };
        self.insert(name, name, "", files, labels);
    }

    fn insert(
        &self,
        name: &str,
        reported: &str,
        data: &str,
        files: BTreeMap<String, String>,
        labels: Option<BTreeMap<String, String>>,
    ) {
        self.state.lock().expect("state").named_volumes.insert(
            name.to_owned(),
            KeptVolume { reported: reported.to_owned(), data: data.to_owned(), files, labels },
        );
    }

    fn volume_data(&self, name: &str) -> Option<String> {
        self.state
            .lock()
            .expect("state")
            .named_volumes
            .get(name)
            .map(|volume| volume.data.clone())
    }

    fn file(&self, volume: &str, name: &str) -> Option<String> {
        self.state.lock().expect("state").named_volumes.get(volume).and_then(|volume| volume.files.get(name).cloned())
    }

    fn volume_labels(&self, name: &str) -> Option<BTreeMap<String, String>> {
        self.state.lock().expect("state").named_volumes.get(name).and_then(|volume| volume.labels.clone())
    }

    fn volume_order(&self, state: &str) -> Value {
        json!({"socket": self.socket, "name": "data", "state": state, "timeout_seconds": 3, "labels": managed_labels()})
    }
}

/// The volume labels `MetricsContainerPlan` writes for one service volume: `com.orbit.managed` is `metrics`, and
/// `com.orbit.metrics.volume` is the service. The order carries them as data. The executor does not name them.
fn managed_labels() -> Value {
    json!({"com.orbit.managed": "metrics", "com.orbit.metrics.volume": "prometheus"})
}

fn label_map(value: &Value) -> Option<BTreeMap<String, String>> {
    let map = value.as_object()?;
    let mut labels = BTreeMap::new();
    for (key, item) in map {
        labels.insert(key.clone(), item.as_str()?.to_owned());
    }
    Some(labels)
}

fn serve(mut stream: UnixStream, state: &Arc<Mutex<State>>) {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
        }
    }
    let head_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let length = head.lines().find_map(|line| {
        line.split_once(':').and_then(|(key, value)| key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok()))
    }).flatten().unwrap_or(0);
    let content_type = head.lines().skip(1).find_map(|line| {
        line.split_once(':')
            .and_then(|(key, value)| key.trim().eq_ignore_ascii_case("content-type").then(|| value.trim().to_owned()))
    });
    let registry_auth = head.lines().skip(1).find_map(|line| {
        line.split_once(':')
            .and_then(|(key, value)| key.trim().eq_ignore_ascii_case("x-registry-auth").then(|| value.trim().to_owned()))
    });
    if head.starts_with("POST /images/create") {
        state.lock().expect("state").pull_auth.push(registry_auth);
    }
    let mut body_bytes = raw.split_off(head_end + 4);
    while body_bytes.len() < length {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => body_bytes.extend_from_slice(&buffer[..read]),
        }
    }
    body_bytes.truncate(length);
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
    let line = head.lines().next().unwrap_or_default().to_owned();
    let mut parts = line.split(' ');
    let (method, target) = (
        parts.next().unwrap_or_default().to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    );
    let (status, body, delay, location) = {
        let mut state = state.lock().expect("state");
        let (mut status, found) = answer(&mut state, &method, &target, content_type.as_deref(), &body_text);
        let mut body = found.map(|mut found| {
            if target.ends_with("/json") {
                for (pointer, value) in &state.patches {
                    patch(&mut found, pointer, value.clone());
                }
            }
            let text = found.to_string();
            if target.contains("/containers/") && target.ends_with("/json") {
                state.last_inspect = Some(text.clone());
            }
            text
        });
        let last = target
            .split('?')
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let mut location = None;
        if let Some((code, at, raw)) = state.overrides.get(last) {
            status = *code;
            location = *at;
            if let Some(raw) = raw {
                body = Some((*raw).to_owned());
            }
        }
        let delay = if state.delays.is_empty() {
            None
        } else {
            Some(state.delays.remove(0))
        };
        (status, body, delay, location)
    };
    if let Some(delay) = delay {
        std::thread::sleep(delay);
    }
    let body = body.unwrap_or_default();
    let location = location
        .map(|at| format!("Location: {at}\r\n"))
        .unwrap_or_default();
    let _ = stream.write_all(format!("HTTP/1.1 {status} X\r\n{location}Connection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
}

/// Sets the value at `pointer`, or removes its key for `None`.
fn patch(found: &mut Value, pointer: &str, value: Option<Value>) {
    let (parent, key) = pointer.rsplit_once('/').expect("a pointer");
    let Some(Value::Object(fields)) = found.pointer_mut(parent) else {
        return;
    };
    match value {
        Some(value) => fields.insert(key.to_owned(), value),
        None => fields.remove(key),
    };
}

fn container_body(state: &State, name: &str) -> Value {
    let found = &state.containers[name];
    let mut env = vec!["PATH=/usr/bin".to_owned()];
    env.extend(found.env.iter().cloned());
    let mounts: Vec<Value> = found
        .mounts
        .iter()
        .map(|mount| {
            json!({
                "Type": mount.kind,
                "Name": if mount.kind == "volume" { mount.source.clone() } else { String::new() },
                "Source": if mount.kind == "bind" { mount.source.clone() } else { format!("/var/lib/docker/volumes/{}/_data", mount.source) },
                "Destination": mount.target,
                "RW": !mount.read_only,
            })
        })
        .collect();
    let config_image = if found.config_image.is_empty() {
        found.image.as_str()
    } else {
        found.config_image.as_str()
    };
    let mut labels = found.labels.clone();
    if found.label_bytes > 0 {
        labels.insert("big".to_owned(), "x".repeat(found.label_bytes));
    }
    let mut networks = serde_json::Map::new();
    for network in &found.networks {
        let address = found
            .secret
            .clone()
            .unwrap_or_else(|| "172.17.0.2".to_owned());
        networks.insert(
            network.clone(),
            json!({"IPAddress": address, "Gateway": "172.17.0.1", "MacAddress": "02:42:ac:11:00:02"}),
        );
    }
    if let Some(secret) = &found.secret {
        env.push(format!("DB_PASSWORD={secret}"));
        labels
            .entry("token".to_owned())
            .or_insert_with(|| secret.clone());
    }
    let mut body = json!({"Id": found.id, "Name": format!("/{name}"), "Image": found.image,
        "State": {"Status": found.status, "StartedAt": found.started_at, "Running": found.status == "running",
                  "Pid": if found.status == "running" { 4242 } else { 0 }},
        "RestartCount": 2,
        "HostConfig": {"AutoRemove": found.auto_remove},
        "Mounts": mounts,
        "NetworkSettings": {"Networks": networks, "IPAddress": found.secret.clone().unwrap_or_else(|| "172.17.0.2".to_owned())},
        "Config": {"Image": config_image, "Env": env, "Labels": labels}});
    if let Some(secret) = &found.secret {
        body["LogPath"] = json!(format!("/tmp/{secret}"));
    }
    body
}

/// `GET /containers/json`. A volume filter names the containers that mount it. Without `all=1` Docker
/// lists running containers only, so a stopped container is invisible.
fn list_containers(state: &State, query: &str) -> (u16, Option<Value>) {
    if let Some(wanted) = volume_filter(query) {
        let found: Vec<Value> = state
            .containers
            .iter()
            .filter(|(_, container)| container.volumes.iter().any(|volume| volume == &wanted))
            .map(|(name, _)| json!({"Names": [format!("/{name}")]}))
            .collect();
        return (200, Some(json!(found)));
    }
    let all = query.split('&').any(|part| part == "all=1");
    let found: Vec<Value> = state
        .containers
        .iter()
        .filter(|(_, container)| all || container.status == "running")
        .map(|(name, container)| json!({"Id": container.id, "Names": [format!("/{name}")], "ImageID": container.image, "State": container.status}))
        .collect();
    (200, Some(json!(found)))
}

fn answer(state: &mut State, method: &str, target: &str, content_type: Option<&str>, body: &str) -> (u16, Option<Value>) {
    state.requests.push(format!("{method} {target}"));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path == "/containers/json" {
        return list_containers(state, query);
    }
    if let Some(rest) = path.strip_prefix("/volumes") {
        return volume_route(state, method, rest, content_type, body);
    }
    if path == "/containers/create" {
        return create_container(state, query, body);
    }
    if let Some(rest) = path.strip_prefix("/images") {
        return image_route(state, method, rest, query);
    }
    let rest = path.strip_prefix("/containers/").unwrap_or_default();
    let (reference, verb) = rest.split_once('/').unwrap_or((rest, ""));
    // Docker resolves a name, a full ID or an ID prefix.
    let Some(name) = state
        .containers
        .iter()
        .find(|(name, found)| *name == reference || found.id.starts_with(reference))
        .map(|(name, _)| name.clone())
    else {
        return (404, Some(json!({"message": "No such container"})));
    };
    match (method, verb) {
        ("GET", "json") => {
            if let Some(left) = state.reads_left.as_mut() {
                if *left == 0 {
                    return (500, Some(json!({"message": "read failed"})));
                }
                *left -= 1;
            }
            if !state.statuses.is_empty() {
                let status = state.statuses.remove(0);
                state.containers.get_mut(&name).expect("found").status = status.to_owned();
            }
            (200, Some(container_body(state, &name)))
        }
        ("POST", "start") if state.fail_starts > 0 => {
            state.fail_starts -= 1;
            (500, Some(json!({"message": "start refused"})))
        }
        ("POST", "start" | "stop" | "restart") if state.refuse_changes => (500, Some(json!({"message": "refused"}))),
        // As Docker: a paused container refuses a start; a running or restarting one answers a start 304, as does a stop of a
        // container that does not run. A stop ends a paused or restarting container too.
        ("POST", "start") if state.containers[&name].status == "paused" => (
            409,
            Some(json!({"message": "cannot start a paused container"})),
        ),
        ("POST", "start")
            if ["running", "restarting"].contains(&state.containers[&name].status.as_str()) =>
        {
            (304, None)
        }
        ("POST", "stop")
            if ["created", "exited"].contains(&state.containers[&name].status.as_str()) =>
        {
            (304, None)
        }
        ("POST", "start" | "stop" | "restart") => {
            let (stuck, already) = (state.stuck, state.already);
            state.runs += 1;
            let runs = state.runs;
            let found = state.containers.get_mut(&name).expect("found");
            // As Docker: a stopped container with `AutoRemove` is deleted.
            if verb == "stop" && found.auto_remove {
                state.containers.remove(&name);
                return (204, None);
            }
            let status = if verb == "stop" { "exited" } else { "running" };
            found.status = status.to_owned();
            if already {
                return (304, None);
            }
            if verb != "stop" && !stuck {
                found.started_at = format!("2026-11-28T11:00:{runs:02}Z");
            }
            (204, None)
        }
        ("POST", "rename") => rename_container(state, &name, query),
        ("POST", "wait") => (200, Some(json!({"StatusCode": state.validation_exit}))),
        ("DELETE", "") => {
            if state.containers[&name].status == "running" && !query.contains("force=true") {
                return (409, Some(json!({"message": "running"})));
            }
            let removed = state.containers.remove(&name).expect("found");
            if query.contains("v=true") {
                state
                    .volumes
                    .retain(|volume| !removed.volumes.contains(volume));
            }
            (204, None)
        }
        _ => (400, None),
    }
}

/// The volume name in a container-list `filters` query, when it names one.
fn volume_filter(query: &str) -> Option<String> {
    let encoded = query
        .split('&')
        .find_map(|part| part.strip_prefix("filters="))?;
    let text = percent_decode(encoded);
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("volume")?.as_object()?.keys().next().cloned()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_json_content_type(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|part| {
        let (found, value) = part.split_once('=')?;
        (found == key).then(|| percent_decode(value))
    })
}

fn rename_container(state: &mut State, name: &str, query: &str) -> (u16, Option<Value>) {
    let Some(new_name) = query_param(query, "name").filter(|name| !name.is_empty()) else {
        return (400, Some(json!({"message": "name"})));
    };
    if state.containers.contains_key(&new_name) {
        return (409, Some(json!({"message": "name in use"})));
    }
    let container = state.containers.remove(name).expect("found");
    state.containers.insert(new_name, container);
    (204, None)
}

fn create_container(state: &mut State, query: &str, body: &str) -> (u16, Option<Value>) {
    if state.fail_creates > 0 {
        state.fail_creates -= 1;
        return (500, Some(json!({"message": "create refused"})));
    }
    let name = query_param(query, "name").unwrap_or_default();
    if name.is_empty() || state.containers.contains_key(&name) {
        return (409, Some(json!({"message": "name"})));
    }
    let spec: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let requested = spec.get("Image").and_then(Value::as_str).unwrap_or("").to_owned();
    // A bare digest is the local image id on the classic store, never the manifest digest.
    let Some((image, declared)) = lookup_image(state, &requested).map(|image| (image.id.clone(), image.volumes.clone())) else {
        return (404, Some(json!({"message": "No such image"})));
    };
    let mounts = spec.pointer("/HostConfig/Mounts").and_then(Value::as_array).cloned().unwrap_or_default();
    let env = spec
        .get("Env")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut held: Vec<HeldMount> = mounts
        .iter()
        .filter_map(|mount| {
            Some(HeldMount {
                kind: mount.get("Type")?.as_str()?.to_owned(),
                source: mount.get("Source")?.as_str()?.to_owned(),
                target: mount.get("Target")?.as_str()?.to_owned(),
                read_only: mount
                    .get("ReadOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect();
    state.runs += 1;
    let runs = state.runs;
    for dest in declared {
        if held.iter().any(|mount| mount.target == dest) {
            continue;
        }
        let anon = format!("anon{runs:04}");
        state.named_volumes.insert(
            anon.clone(),
            KeptVolume {
                reported: anon.clone(),
                data: String::new(),
                files: BTreeMap::new(),
                labels: None,
            },
        );
        held.push(HeldMount { kind: "volume".to_owned(), source: anon, target: dest, read_only: false });
    }
    state.create_bodies.push(body.to_owned());
    let validator = spec.get("Entrypoint").is_some();
    let id = if validator { format!("{runs:064x}") } else { format!("made{runs:04}") };
    state.containers.insert(
        name,
        Container {
            id: id.clone(),
            status: "created".to_owned(),
            started_at: "2026-11-28T10:00:00.5Z".to_owned(),
            auto_remove: false,
            image,
            config_image: requested,
            label_bytes: 0,
            labels: spec.get("Labels").and_then(label_map).unwrap_or_default(),
            networks: Vec::new(),
            secret: None,
            volumes: Vec::new(),
            mounts: held,
            env,
            layer: String::new(),
        },
    );
    (201, Some(json!({"Id": id})))
}

fn image_route(state: &mut State, method: &str, rest: &str, query: &str) -> (u16, Option<Value>) {
    if rest == "/create" && method == "POST" {
        if let Some(message) = state.pull_error.clone() {
            return (200, Some(json!({"error": message})));
        }
        let name = query_param(query, "fromImage").unwrap_or_default();
        let tag = query_param(query, "tag").unwrap_or_default();
        if name.is_empty() || tag.is_empty() {
            return (400, Some(json!({"message": "fromImage"})));
        }
        let digest = if tag.starts_with("sha256:") {
            tag.clone()
        } else {
            match state.registry.get(&format!("{name}:{tag}")) {
                Some(digest) => digest.clone(),
                None => return (200, Some(json!({"error": "manifest unknown"}))),
            }
        };
        let key = format!("{name}@{digest}");
        if !tag.starts_with("sha256:") {
            state.local_tags.insert(format!("{name}:{tag}"), key.clone());
        }
        state.images.retain(|_, image| image.name != name);
        state.images.insert(key, HeldImage { name, id: digest.clone(), volumes: Vec::new() });
        return (200, Some(json!({"status": "Pull complete", "id": digest})));
    }
    if method == "GET" && rest == "/json" {
        return (200, Some(image_list(state)));
    }
    let raw = rest.trim_start_matches('/');
    let (raw, inspect) = raw
        .strip_suffix("/json")
        .map_or((raw, false), |raw| (raw, true));
    let reference = percent_decode(raw);
    if method == "GET" && inspect {
        let Some(image) = lookup_image(state, &reference) else {
            return (404, Some(json!({"message": "No such image"})));
        };
        return (200, Some(image_inspect(state, image)));
    }
    if method == "DELETE" && !inspect {
        return delete_image(state, &reference);
    }
    (400, None)
}

/// A repository reference is that key. A bare digest is the local image id, as on the classic store.
fn lookup_image<'state>(state: &'state State, reference: &str) -> Option<&'state HeldImage> {
    if let Some(found) = state.images.get(reference) {
        return Some(found);
    }
    if let Some(found) = state.local_tags.get(reference).and_then(|key| state.images.get(key)) {
        return Some(found);
    }
    if reference.starts_with("sha256:") {
        return state.images.values().find(|image| image.id == reference);
    }
    None
}

fn image_list(state: &State) -> Value {
    let mut ids = Vec::new();
    for image in state.images.values() {
        if !ids.contains(&image.id) {
            ids.push(image.id.clone());
        }
    }
    json!(ids
        .into_iter()
        .map(|id| {
            let digests: Vec<&String> = state.images.iter().filter(|(_, image)| image.id == id).map(|(reference, _)| reference).collect();
            json!({"Id": id, "RepoDigests": digests, "RepoTags": []})
        })
        .collect::<Vec<_>>())
}

fn image_inspect(state: &State, image: &HeldImage) -> Value {
    let digests: Vec<&String> = state.images.iter().filter(|(_, found)| found.id == image.id).map(|(reference, _)| reference).collect();
    let mut volumes = serde_json::Map::new();
    for path in &image.volumes {
        volumes.insert(path.clone(), json!({}));
    }
    json!({"Id": image.id, "RepoDigests": digests, "Config": {"Volumes": if volumes.is_empty() { Value::Null } else { Value::Object(volumes) }}})
}

/// Classic store: deleting one of several repository references untags only that reference and does not ask whether a
/// container uses the image. The conflict is checked only for the last reference.
fn delete_image(state: &mut State, reference: &str) -> (u16, Option<Value>) {
    let Some(id) = lookup_image(state, reference).map(|image| image.id.clone()) else {
        return (404, Some(json!({"message": "No such image"})));
    };
    let refs: Vec<String> = state.images.iter().filter(|(_, image)| image.id == id).map(|(key, _)| key.clone()).collect();
    if state.images.contains_key(reference) && refs.len() > 1 {
        state.images.remove(reference);
        return (200, Some(json!([{"Untagged": reference}])));
    }
    let used = state.containers.values().any(|container| container.image == id);
    if used {
        return (409, Some(json!({"message": "in use"})));
    }
    state.images.retain(|_, image| image.id != id);
    (200, Some(json!([{"Deleted": id}])))
}

fn volume_route(state: &mut State, method: &str, rest: &str, content_type: Option<&str>, body: &str) -> (u16, Option<Value>) {
    if method == "POST" && rest == "/create" {
        if !body.is_empty() && !is_json_content_type(content_type) {
            return (400, Some(json!({"message": "unsupported Content-Type header: must be 'application/json'"})));
        }
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let Some(name) = parsed
            .get("Name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return (400, Some(json!({"message": "bad volume"})));
        };
        if parsed.get("Driver").and_then(Value::as_str) != Some("local") {
            return (400, Some(json!({"message": "bad volume"})));
        }
        let labels = match parsed.get("Labels") {
            None => None,
            Some(value) => match label_map(value) {
                Some(labels) => Some(labels),
                None => return (400, Some(json!({"message": "bad labels"}))),
            },
        };
        state.named_volumes.entry(name.to_owned()).or_insert_with(|| KeptVolume {
            reported: name.to_owned(),
            data: String::new(),
            files: BTreeMap::new(),
            labels,
        });
        return (201, Some(volume_body(state, name)));
    }
    let Some(name) = rest.strip_prefix('/') else {
        return (400, None);
    };
    if name.is_empty() || name.contains('/') {
        return (400, None);
    }
    match method {
        "GET" => {
            if !state.named_volumes.contains_key(name) {
                return (404, Some(json!({"message": "no such volume"})));
            }
            (200, Some(volume_body(state, name)))
        }
        "DELETE" => {
            let used = state
                .containers
                .values()
                .any(|container| container.volumes.iter().any(|volume| volume == name));
            if used {
                return (409, Some(json!({"message": "volume is in use"})));
            }
            if state.named_volumes.remove(name).is_some() {
                (204, None)
            } else {
                (404, Some(json!({"message": "no such volume"})))
            }
        }
        _ => (400, None),
    }
}

fn volume_body(state: &State, name: &str) -> Value {
    let volume = state.named_volumes.get(name);
    let reported = volume.map(|volume| volume.reported.clone()).unwrap_or_default();
    let labels = volume.and_then(|volume| volume.labels.clone());
    json!({
        "Name": reported,
        "Driver": "local",
        "Scope": "local",
        "Labels": labels.map_or(Value::Null, |labels| json!(labels)),
        "UsageData": {"RefCount": -1, "Size": -1}
    })
}

/// A journal for one order: what `record` wrote, and how often.
#[derive(Default)]
struct Journal {
    notes: RefCell<Vec<Value>>,
}

impl Journal {
    fn restart(&self, order: &Value) -> Result<super::Restart, &'static str> {
        let recorded = self.notes.borrow().last().cloned();
        // A journal that holds a note hands the order back as a recovered repeat; an empty one runs it fresh.
        let attempt = recorded
            .as_ref()
            .map_or(Attempt::Fresh, |note| Attempt::Recovered(Some(note)));
        container_restart(order, attempt, &|note| {
            self.notes.borrow_mut().push(note.clone());
            Ok(())
        })
        .map_err(|failure| failure.code)
    }
}

#[test]
fn ensure_starts_and_stops_by_id_and_a_repeat_answers_zero() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "running"}))),
        Ok(1)
    );
    assert_eq!(fake.status("web-1").as_deref(), Some("running"));
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "running"}))),
        Ok(0)
    );
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "stopped"}))),
        Ok(1)
    );
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "stopped"}))),
        Ok(0)
    );
    assert_eq!(
        fake.changing(),
        [
            "POST /containers/abc123/start",
            "POST /containers/abc123/stop?t=1"
        ]
    );
}

#[test]
fn docker_already_in_that_state_answers_zero_changes_and_is_still_read_back() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    fake.state.lock().expect("state").already = true;
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "running"}))),
        Ok(0)
    );
    assert_eq!(fake.changing(), ["POST /containers/abc123/start"]);
    let reads = fake
        .state
        .lock()
        .expect("state")
        .requests
        .iter()
        .filter(|request| request.starts_with("GET"))
        .count();
    assert_eq!(reads, 2, "the read before and the read-back after the 304");
}

#[test]
fn an_auto_remove_container_is_never_started_stopped_or_restarted() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.auto_remove = true);
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(
        code(fake.order(&json!({"state": "stopped"}))),
        Err("docker.container_auto_remove")
    );
    assert_eq!(
        Journal::default()
            .restart(&fake.order(&json!({})))
            .map(|_| ()),
        Err("docker.container_auto_remove")
    );
    // Nor deleted: for every status, with or without `force`.
    for status in ["running", "exited", "created", "paused"] {
        fake.change("web-1", |container| container.status = status.to_owned());
        assert_eq!(
            code(fake.order(&json!({"state": "absent"}))),
            Err("docker.container_auto_remove"),
            "{status}"
        );
        assert_eq!(
            code(fake.order(&json!({"state": "absent", "force": true}))),
            Err("docker.container_auto_remove"),
            "{status}"
        );
    }
    fake.change("web-1", |container| container.status = "exited".to_owned());
    assert_eq!(
        code(fake.order(&json!({"state": "running"}))),
        Err("docker.container_auto_remove")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
    assert_eq!(fake.status("web-1").as_deref(), Some("exited"));
}

#[test]
fn ensure_never_creates_and_refuses_unsupported_states() {
    let fake = Fake::new();
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(
        code(fake.order(&json!({"state": "running"}))),
        Err("docker.container_missing")
    );
    fake.with("web-1", "abc123", "paused");
    assert_eq!(
        code(fake.order(&json!({"state": "stopped"}))),
        Err("docker.container_state_unsupported")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn absent_deletes_exactly_that_container_and_never_its_volumes() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.with("web-10", "abd999", "exited");
    fake.change("web-1", |container| {
        container.volumes = vec!["data".to_owned()];
    });
    fake.state.lock().expect("state").volumes = vec!["data".to_owned()];
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(
        code(fake.order(&json!({"state": "absent"}))),
        Err("docker.container_running")
    );
    assert_eq!(
        code(fake.order(&json!({"state": "absent", "force": true}))),
        Ok(1)
    );
    assert_eq!(code(fake.order(&json!({"state": "absent"}))), Ok(0));
    assert_eq!(fake.status("web-10").as_deref(), Some("exited"));
    assert_eq!(fake.state.lock().expect("state").volumes, ["data"]);
    assert_eq!(
        fake.changing(),
        ["DELETE /containers/abc123?v=false&force=true"]
    );
    // The input has no volume field at all.
    assert_eq!(
        code(fake.order(&json!({"state": "absent", "remove_volumes": true}))),
        Err("docker.input_invalid")
    );
}

#[test]
fn presence_read_distinguishes_a_missing_container_from_an_inspect_failure() {
    let fake = Fake::new();
    let input = json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 3,
                       "presence": true, "replay": "first", "labels": ["owner"]});
    let read = || crate::container_read_presence(&input).map_err(|error| error.code);
    assert_eq!(read(), Ok(None));

    let id = "a".repeat(64);
    fake.with("web-1", &id, "running");
    fake.change("web-1", |container| {
        container.labels.insert("owner".into(), "fixture".into());
    });
    let container = read().unwrap().unwrap();
    assert_eq!(container.id, id);
    assert_eq!(
        container.labels.unwrap().get("owner").map(String::as_str),
        Some("fixture")
    );

    fake.state
        .lock()
        .unwrap()
        .overrides
        .insert("json", (500, None, None));
    assert_eq!(read(), Err("docker.api_failed"));
    assert_eq!(fake.changing().len(), 0);
}

#[test]
fn presence_runtime_read_adds_the_run_process_and_restart_count() {
    let fake = Fake::new();
    let input = json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 3, "presence": true, "runtime": true});
    let read = || crate::container_read_presence(&input).map_err(|error| error.code);
    assert_eq!(read(), Ok(None));

    fake.with("web-1", &"a".repeat(64), "running");
    let runtime = read().unwrap().unwrap().runtime.unwrap();
    assert_eq!((runtime.running, runtime.pid, runtime.restart_count), (true, 4242, 2));
    let answer = serde_json::to_value(read().unwrap().unwrap()).unwrap();
    assert_eq!(answer["runtime"], json!({"running": true, "pid": 4242, "restart_count": 2}));

    let plain = json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 3, "presence": true});
    assert!(crate::container_read_presence(&plain).unwrap().unwrap().runtime.is_none());
    for bad in [json!(false), json!("yes"), Value::Null] {
        let mut order = input.clone();
        order["runtime"] = bad;
        assert_eq!(crate::container_read_presence(&order).map_err(|error| error.code), Err("docker.input_invalid"));
    }
}

#[test]
fn fenced_absence_deletes_by_full_id_and_retries_without_changes() {
    let fake = Fake::new();
    let id = "a".repeat(64);
    fake.with("web-1", &id, "running");
    let order = fake.order(&json!({"state": "absent", "expected_id": id, "force": true}));
    assert_eq!(container_ensure(&order), Ok(1));
    assert_eq!(container_ensure(&order), Ok(0));
    assert_eq!(
        fake.changing(),
        [format!("DELETE /containers/{id}?v=false&force=true")]
    );
}

#[test]
fn a_fenced_stop_stops_only_the_expected_run_and_retries_without_changes() {
    let fake = Fake::new();
    let id = "a".repeat(64);
    fake.with("web-1", &id, "running");
    let order = fake.order(&json!({"state": "stopped", "expected_id": id}));
    assert_eq!(container_ensure(&order), Ok(1));
    assert_eq!(container_ensure(&order), Ok(0));
    assert_eq!(fake.changing(), [format!("POST /containers/{id}/stop?t=1")]);
}

#[test]
fn a_fenced_stop_refuses_another_run_a_missing_container_and_a_bad_id() {
    let fake = Fake::new();
    let id = "a".repeat(64);
    let code = |order: &Value| container_ensure(order).map_err(|failure| failure.code);
    let order = fake.order(&json!({"state": "stopped", "expected_id": id}));
    assert_eq!(code(&order), Err("docker.container_missing"));
    fake.with("web-1", &"b".repeat(64), "running");
    assert_eq!(code(&order), Err("docker.container_id_mismatch"));
    for bad in [json!("abc"), Value::Null, json!(7)] {
        assert_eq!(code(&fake.order(&json!({"state": "stopped", "expected_id": bad}))), Err("docker.input_invalid"));
    }
    // A running state with an expected ID stays a fenced removal's input, which refuses it.
    assert_eq!(code(&fake.order(&json!({"state": "running", "expected_id": id}))), Err("docker.input_invalid"));
    assert_eq!(fake.changing().len(), 0);
}

#[test]
fn fenced_absence_refuses_a_replacement_a_rename_and_an_ambiguous_inspect() {
    let fake = Fake::new();
    let id = "a".repeat(64);
    let order = fake.order(&json!({"state": "absent", "expected_id": id, "force": true}));
    let assert_absent = fake.order(&json!({"state": "absent", "expected_id": null}));
    let code = |order| container_ensure(order).map_err(|failure| failure.code);
    fake.with("web-1", &"b".repeat(64), "exited");
    assert_eq!(code(&order), Err("docker.container_id_mismatch"));
    assert_eq!(code(&assert_absent), Err("docker.container_id_mismatch"));
    fake.state.lock().unwrap().containers.clear();
    fake.with("renamed", &id, "exited");
    assert_eq!(code(&order), Err("docker.readback_mismatch"));
    assert_eq!(code(&assert_absent), Ok(0));
    fake.state
        .lock()
        .unwrap()
        .overrides
        .insert("json", (500, None, None));
    assert_eq!(code(&assert_absent), Err("docker.api_failed"));
    assert_eq!(
        code(&fake.order(&json!({"state": "absent", "expected_id": "abc"}))),
        Err("docker.input_invalid")
    );
    assert_eq!(fake.changing().len(), 0);
}

#[test]
fn an_answer_for_another_name_is_refused() {
    let fake = Fake::new();
    // `abc` is no container name, but Docker resolves it as the ID prefix of web-1.
    fake.with("web-1", "abc123", "running");
    let order = fake.order(&json!({"name": "abc", "state": "absent", "force": true}));
    assert_eq!(
        container_ensure(&order).map_err(|failure| failure.code),
        Err("docker.api_failed")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn the_input_is_typed_and_refuses_wildcards_and_commands() {
    let fake = Fake::new();
    for order in [
        fake.order(&json!({"state": "running", "name": "web-*"})),
        fake.order(&json!({"state": "running", "name": "../x"})),
        fake.order(&json!({"state": "running", "command": ["sh"]})),
        fake.order(&json!({"state": "running", "socket": "relative.sock"})),
        fake.order(&json!({"state": "running", "timeout_seconds": 0})),
        fake.order(&json!({"state": "running", "stop_seconds": 3})),
        fake.order(&json!({"state": "created"})),
    ] {
        assert_eq!(
            container_ensure(&order).map_err(|failure| failure.code),
            Err("docker.input_invalid"),
            "{order}"
        );
    }
    assert_eq!(
        Journal::default()
            .restart(&fake.order(&json!({"image": "redis"})))
            .map(|_| ()),
        Err("docker.input_invalid")
    );
    assert_eq!(
        fake.state.lock().expect("state").requests,
        Vec::<String>::new()
    );
}

#[test]
fn restart_runs_once_per_order_and_a_repeat_reads_back_a_newer_run() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let journal = Journal::default();
    let first = journal.restart(&fake.order(&json!({}))).expect("a restart");
    assert_eq!(first.restarted, "now");
    assert_eq!(
        *journal.notes.borrow(),
        [json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.5Z"})]
    );
    // A repeat of the same order finds its record and never restarts again.
    let replay = journal.restart(&fake.order(&json!({}))).expect("a repeat");
    assert_eq!(
        (replay.restarted, replay.started_at),
        ("recovered", first.started_at)
    );
    assert_eq!(journal.notes.borrow().len(), 1);
    // Another order has no record, so it restarts again.
    assert_eq!(
        Journal::default()
            .restart(&fake.order(&json!({})))
            .expect("a restart")
            .restarted,
        "now"
    );
    assert_eq!(
        fake.changing(),
        [
            "POST /containers/abc123/restart?t=1",
            "POST /containers/abc123/restart?t=1"
        ]
    );
}

#[test]
fn recovered_needs_a_run_newer_than_the_recorded_one() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // The record holds a run later than the container's: an older run never proves the restart.
    let journal = Journal::default();
    journal
        .notes
        .borrow_mut()
        .push(json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.51Z"}));
    assert_eq!(
        journal
            .restart(&fake.order(&json!({"timeout_seconds": 2})))
            .map(|_| ()),
        Err("docker.restart_unresolved")
    );
    // A shorter fraction is not an earlier run: .5 is .500000000.
    let same = Journal::default();
    same.notes
        .borrow_mut()
        .push(json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.500Z"}));
    assert_eq!(
        same.restart(&fake.order(&json!({"timeout_seconds": 2})))
            .map(|_| ()),
        Err("docker.restart_unresolved")
    );
    let older = Journal::default();
    older
        .notes
        .borrow_mut()
        .push(json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.49Z"}));
    assert_eq!(
        older
            .restart(&fake.order(&json!({})))
            .map(|restart| restart.restarted),
        Ok("recovered")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn an_incomplete_record_refuses_and_neither_restarts_nor_proves_one() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    for record in [
        json!({}),
        json!({"id": "abc123"}),
        json!({"started_at": "2026-11-28T09:00:00Z"}),
        json!({"id": "abc123", "started_at": "soon"}),
        json!("abc123"),
    ] {
        let journal = Journal::default();
        journal.notes.borrow_mut().push(record.clone());
        assert_eq!(
            journal.restart(&fake.order(&json!({}))).map(|_| ()),
            Err("docker.record_invalid"),
            "{record}"
        );
    }
    // A record that cannot be journaled stops the restart before Docker is called.
    let refused = container_restart(&fake.order(&json!({})), Attempt::Fresh, &|_| {
        Err("disk full".to_owned())
    })
    .map_err(|failure| failure.code);
    assert_eq!(refused, Err("docker.record_failed"));
    // A recovered order whose record is missing never restarts: only a fresh order may.
    let recovered = container_restart(&fake.order(&json!({})), Attempt::Recovered(None), &|_| {
        Ok(())
    })
    .map_err(|failure| failure.code);
    assert_eq!(recovered, Err("docker.restart_unresolved"));
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn restart_fails_without_a_new_run_within_the_budget() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").stuck = true;
    let journal = Journal::default();
    let order = fake.order(&json!({"timeout_seconds": 2}));
    assert_eq!(
        journal.restart(&order).map(|_| ()),
        Err("docker.restart_unverified")
    );
    assert_eq!(
        journal.restart(&order).map(|_| ()),
        Err("docker.restart_unresolved")
    );
    assert_eq!(fake.changing().len(), 1);
    assert_eq!(
        Journal::default()
            .restart(&fake.order(&json!({"name": "web-2"})))
            .map(|_| ()),
        Err("docker.container_missing")
    );
}

fn parity_code(order: &Value) -> Result<u32, &'static str> {
    container_ensure(order).map_err(|failure| failure.code)
}

#[test]
fn parity_reads_changes_and_reads_back_as_the_process_family_and_a_repeat_only_reads() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    assert_eq!(parity_code(&fake.parity("stopped")), Ok(1));
    assert_eq!(parity_code(&fake.parity("stopped")), Ok(0));
    assert_eq!(parity_code(&fake.parity("running")), Ok(1));
    assert_eq!(parity_code(&fake.parity("running")), Ok(0));
    // The stop sends no `t`, as `docker container stop` without `-t`: Docker waits the container's own stop timeout.
    let read = "GET /containers/web-1/json";
    assert_eq!(
        fake.requests(),
        [
            read,
            "POST /containers/abc123/stop",
            read,
            read,
            read,
            read,
            "POST /containers/abc123/start",
            read,
            read,
            read
        ]
    );
}

#[test]
fn parity_reads_back_the_image_after_the_change_and_fails_another_one_image_mismatch() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.image = "redis:8".to_owned());
    // As the base: the image is checked by the read-back only, so the stop runs first.
    assert_eq!(
        parity_code(&fake.parity("stopped")),
        Err("docker.image_mismatch")
    );
    assert_eq!(fake.status("web-1").as_deref(), Some("exited"));
    assert_eq!(
        parity_code(&fake.parity("running")),
        Err("docker.image_mismatch")
    );
    assert_eq!(
        fake.changing(),
        [
            "POST /containers/abc123/stop",
            "POST /containers/abc123/start"
        ]
    );
    // Without an image the read-back checks the status alone.
    let mut order = fake.parity("running");
    order.as_object_mut().expect("an object").remove("image");
    assert_eq!(parity_code(&order), Ok(0));
}

#[test]
fn parity_start_and_stop_with_an_expected_id_refuse_a_replacement() {
    let fake = Fake::new();
    let id = "a".repeat(64);
    fake.with("web-1", &id, "exited");
    let order = |state| {
        json!({"socket": fake.socket, "name": "web-1", "state": state,
        "expected_id": id, "timeout_seconds": 20, "parity": true})
    };

    assert_eq!(parity_code(&order("running")), Ok(1));
    assert_eq!(parity_code(&order("stopped")), Ok(1));
    fake.change("web-1", |container| container.id = "b".repeat(64));
    assert_eq!(
        parity_code(&order("running")),
        Err("docker.container_id_mismatch")
    );
    assert_eq!(
        fake.changing(),
        [
            format!("POST /containers/{id}/start"),
            format!("POST /containers/{id}/stop")
        ]
    );
}

#[test]
fn parity_changes_a_created_paused_or_restarting_container_as_the_base_did() {
    let fake = Fake::new();
    let from = |status: &str, state: &str| {
        fake.with("web-1", "abc123", status);
        let answer = parity_code(&fake.parity(state));
        (answer, fake.status("web-1").unwrap_or_default())
    };
    assert_eq!(from("created", "running"), (Ok(1), "running".to_owned()));
    // Docker answers a stop of a created container 304, which the base counted, and it stays created.
    assert_eq!(
        from("created", "stopped"),
        (Err("docker.readback_mismatch"), "created".to_owned())
    );
    // Docker refuses to start a paused container: the change fails.
    assert_eq!(
        from("paused", "running"),
        (Err("docker.api_failed"), "paused".to_owned())
    );
    assert_eq!(from("paused", "stopped"), (Ok(1), "exited".to_owned()));
    // Docker answers a start of a restarting container 304, and the read-back finds it restarting.
    assert_eq!(
        from("restarting", "running"),
        (Err("docker.readback_mismatch"), "restarting".to_owned())
    );
    assert_eq!(from("restarting", "stopped"), (Ok(1), "exited".to_owned()));
    assert_eq!(fake.changing().len(), 6);
}

#[test]
fn parity_names_each_phase_by_its_own_code() {
    let fake = Fake::new();
    assert_eq!(
        parity_code(&fake.parity("running")),
        Err("docker.container_missing")
    );
    fake.with("web-1", "abc123", "exited");
    fake.state.lock().expect("state").reads_left = Some(0);
    assert_eq!(
        parity_code(&fake.parity("running")),
        Err("docker.container_missing")
    );
    // The first read answers, the read-back fails.
    fake.state.lock().expect("state").reads_left = Some(1);
    assert_eq!(
        parity_code(&fake.parity("running")),
        Err("docker.readback_failed")
    );
    assert_eq!(fake.status("web-1").as_deref(), Some("running"));
    fake.state.lock().expect("state").reads_left = None;
    fake.state.lock().expect("state").refuse_changes = true;
    assert_eq!(
        parity_code(&fake.parity("stopped")),
        Err("docker.api_failed")
    );
    // The first read refuses an answer for another name, as the base's inspect did.
    fake.state.lock().expect("state").refuse_changes = false;
    let mut order = fake.parity("stopped");
    order["name"] = json!("abc");
    assert_eq!(
        parity_code(&order),
        Err("docker.container_missing"),
        "an answer for another name"
    );
}

#[test]
fn parity_counts_a_304_as_the_base_counted_a_docker_command_that_exited_0() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    fake.state.lock().expect("state").already = true;
    assert_eq!(parity_code(&fake.parity("running")), Ok(1));
}

#[test]
fn parity_input_is_typed_and_takes_no_removal_stop_wait_or_force() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let with = |key: &str, value: Value| {
        let mut order = fake.parity("stopped");
        order[key] = value;
        order
    };
    for order in [
        fake.parity("absent"),
        with("stop_seconds", json!(1)),
        with("force", json!(true)),
        with("image", json!("")),
        with("image", json!("redis 7")),
        with("timeout_seconds", json!(601)),
        with("timeout_seconds", json!(0)),
        with("argv", json!(["docker", "stop"])),
        // A field the parity input lacks is refused by its presence, whatever its value.
        with("force", json!(false)),
        with("stop_seconds", json!(null)),
        with("stop_seconds", json!(0)),
        // An explicit null is not an omitted field.
        with("image", json!(null)),
        with("socket", json!(null)),
        with("parity", json!(null)),
        with("parity", json!(false)),
        with("parity", json!("true")),
        // `image` is a parity field, by its presence too.
        fake.order(&json!({"state": "running", "image": "redis:7"})),
        fake.order(&json!({"state": "absent", "force": true, "image": null})),
        fake.order(&json!({"state": "running", "image": null})),
    ] {
        assert_eq!(parity_code(&order), Err("docker.input_invalid"), "{order}");
    }
    assert_eq!(fake.requests(), Vec::<String>::new());
}

#[test]
fn parity_stops_an_auto_remove_container_as_the_base_did_and_its_read_back_fails() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.auto_remove = true);
    assert_eq!(
        parity_code(&fake.parity("stopped")),
        Err("docker.readback_failed")
    );
    assert_eq!(fake.status("web-1"), None);
}

#[test]
fn an_order_without_parity_keeps_its_answers_and_a_parity_field_is_refused_by_its_presence() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    // Main refuses `image` as an unknown field, `null` included, so the container stays.
    assert_eq!(
        parity_code(&fake.order(&json!({"state": "absent", "image": null}))),
        Err("docker.input_invalid")
    );
    assert_eq!(
        parity_code(&fake.order(&json!({"state": "stopped", "parity": false}))),
        Err("docker.input_invalid")
    );
    assert_eq!(fake.requests(), Vec::<String>::new());
    // As main, an order without parity takes a null `stop_seconds` or `socket` as omitted.
    assert_eq!(
        parity_code(
            &fake.order(&json!({"state": "running", "stop_seconds": null, "timeout_seconds": 20}))
        ),
        Ok(1)
    );
    assert_eq!(
        parity_code(
            &fake.order(&json!({"state": "stopped", "socket": fake.socket, "force": false}))
        ),
        Ok(1)
    );
    assert_eq!(parity_code(&fake.order(&json!({"state": "absent"}))), Ok(1));
}

#[test]
fn parity_reads_an_inspect_over_the_answer_limit_in_both_reads_and_other_reads_keep_the_limit() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    // Over the 4 MiB of a whole answer, as a container with large labels.
    fake.change("web-1", |container| container.label_bytes = 4_405_534);
    assert_eq!(parity_code(&fake.parity("running")), Ok(1));
    assert_eq!(fake.status("web-1").as_deref(), Some("running"));
    assert_eq!(parity_code(&fake.parity("running")), Ok(0));
    // Its read-back reads the image past the labels.
    fake.change("web-1", |container| container.image = "redis:8".to_owned());
    assert_eq!(
        parity_code(&fake.parity("stopped")),
        Err("docker.image_mismatch")
    );
    assert_eq!(fake.status("web-1").as_deref(), Some("exited"));
    // Without parity the limit stays.
    assert_eq!(
        parity_code(&fake.order(&json!({"state": "running"}))),
        Err("docker.api_failed")
    );
}

#[test]
fn parity_gives_each_request_its_own_limit() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    // Each of the three requests takes most of the 2 s each one may take: one deadline across them would expire.
    fake.state.lock().expect("state").delays = vec![std::time::Duration::from_millis(1500); 3];
    let order = json!({"socket": fake.socket, "name": "web-1", "state": "running", "image": "redis:7", "timeout_seconds": 2, "parity": true});
    assert_eq!(parity_code(&order), Ok(1));
    assert_eq!(fake.requests().len(), 3);
}

#[test]
fn parity_names_a_request_past_its_limit_by_its_phase() {
    let late = std::time::Duration::from_millis(1500);
    let quick = std::time::Duration::ZERO;
    let cases = [
        (vec![late], "docker.container_missing"),
        (vec![quick, late], "docker.api_failed"),
        (vec![quick, quick, late], "docker.readback_failed"),
    ];
    std::thread::scope(|scope| {
        for (delays, code) in cases {
            scope.spawn(move || {
                let fake = Fake::new();
                fake.with("web-1", "abc123", "exited");
                fake.state.lock().expect("state").delays = delays;
                let order = json!({"socket": fake.socket, "name": "web-1", "state": "running", "timeout_seconds": 1, "parity": true});
                assert_eq!(parity_code(&order), Err(code));
            });
        }
    });
}

const RUN: &str = "2026-11-28T10:00:00.5Z";

fn restarted(journal: &Journal, order: &Value) -> Result<Value, &'static str> {
    journal.restart(order).map(|restart| json!(restart))
}

#[test]
fn read_answers_the_run_status_and_image_of_exactly_that_name_and_changes_nothing() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    let order = json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20});
    let read = container_read(&order).map(|found| json!(found));
    assert_eq!(
        read,
        Ok(json!({"id": "abc123", "started_at": RUN, "status": "exited", "image": "redis:7"}))
    );
    // An inspect over the 4 MiB of a whole answer is read, as `docker container inspect` reads it.
    fake.change("web-1", |container| container.label_bytes = 4_405_534);
    assert_eq!(
        container_read(&order).map(|found| found.id),
        Ok("abc123".to_owned())
    );
    assert_eq!(
        fake.requests(),
        ["GET /containers/web-1/json", "GET /containers/web-1/json"]
    );
}

#[test]
fn read_fails_container_missing_for_any_failure_of_its_read() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let read = |name: &str, timeout: u64| {
        container_read(&json!({"socket": fake.socket, "name": name, "timeout_seconds": timeout}))
            .map_err(|failure| failure.code)
    };
    assert_eq!(read("web-2", 20), Err("docker.container_missing"), "a 404");
    assert_eq!(
        read("abc", 20),
        Err("docker.container_missing"),
        "an answer for another name"
    );
    fake.change("web-1", |container| container.started_at = String::new());
    assert_eq!(
        read("web-1", 20),
        Err("docker.container_missing"),
        "no StartedAt"
    );
    fake.change("web-1", |container| container.started_at = RUN.to_owned());
    fake.state.lock().expect("state").delays = vec![std::time::Duration::from_millis(1500)];
    assert_eq!(
        read("web-1", 1),
        Err("docker.container_missing"),
        "past its limit"
    );
    fake.state.lock().expect("state").reads_left = Some(0);
    assert_eq!(
        read("web-1", 20),
        Err("docker.container_missing"),
        "a refused read"
    );
    assert_eq!(
        container_read(
            &json!({"socket": "/nowhere/docker.sock", "name": "web-1", "timeout_seconds": 1})
        )
        .map_err(|failure| failure.code),
        Err("docker.container_missing")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn read_input_is_typed() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    for order in [
        json!({"socket": fake.socket, "name": "web-*", "timeout_seconds": 20}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 0}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 601}),
        json!({"socket": fake.socket, "name": "web-1"}),
        json!({"socket": "docker.sock", "name": "web-1", "timeout_seconds": 20}),
        json!({"socket": null, "name": "web-1", "timeout_seconds": 20}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "image": "redis:7"}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": "last"}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": null}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": "First"}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": {"first": null}}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": ["first"]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": ["first", 1]}),
    ] {
        assert_eq!(
            container_read(&order).map_err(|failure| failure.code),
            Err("docker.input_invalid"),
            "{order}"
        );
    }
    assert_eq!(fake.requests(), Vec::<String>::new());
    // `replay: "first"` is for the executor's journal: the read itself is the same one request and answer.
    let first = container_read(
        &json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "replay": "first"}),
    );
    assert_eq!(
        first,
        container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20}))
    );
    assert_eq!(
        fake.requests(),
        ["GET /containers/web-1/json", "GET /containers/web-1/json"]
    );
}

#[test]
fn read_refuses_an_added_positional_slot_before_any_request_and_reads_its_own_slots_as_before() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // `replay` is a named field only: an array keeps the read's three slots, so any fourth element is refused.
    for order in [
        json!([fake.socket, "web-1", 20, "first"]),
        json!([fake.socket, "web-1", 20, 1]),
        json!([fake.socket, "web-1", 20, null]),
    ] {
        assert_eq!(
            container_read(&order).map_err(|failure| failure.code),
            Err("docker.input_invalid"),
            "{order}"
        );
    }
    assert_eq!(fake.requests(), Vec::<String>::new(), "no Docker inspect");
    let positional = container_read(&json!([fake.socket, "web-1", 20]));
    assert_eq!(
        positional,
        container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20}))
    );
    assert_eq!(
        fake.requests(),
        ["GET /containers/web-1/json", "GET /containers/web-1/json"]
    );
}

/// A value the inspect carries and the answer must not.
const SECRET: &str = "s3cret-token-9f3a";

#[test]
fn read_with_labels_returns_the_named_label_and_keeps_todays_answer() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container
            .labels
            .insert("com.example.role".to_owned(), "web".to_owned());
        container.networks = vec!["bridge".to_owned()];
        container.secret = Some(SECRET.to_owned());
    });
    // Without `labels` the answer is the four fields it has always been, even when the inspect holds more.
    let today =
        container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20}))
            .map(|found| json!(found));
    assert_eq!(
        today,
        Ok(json!({"id": "abc123", "started_at": RUN, "status": "running", "image": "redis:7"}))
    );
    assert!(
        fake.inspect().contains(SECRET),
        "the inspect carries the secret"
    );
    assert!(!today.unwrap().to_string().contains(SECRET));

    let read = container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["com.example.role", "com.example.missing"]})).map(|found| json!(found));
    let read = read.expect("read");
    assert_eq!(
        read,
        json!({
            "id": "abc123", "started_at": RUN, "status": "running", "image": "redis:7",
            "labels": {"com.example.role": "web"}, "networks": ["bridge"],
        })
    );
    let text = read.to_string();
    assert!(!text.contains(SECRET), "{text}");
    assert!(
        !text.contains("MacAddress")
            && !text.contains("Gateway")
            && !text.contains("DB_PASSWORD")
            && !text.contains("LogPath"),
        "{text}"
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn read_with_labels_leaves_out_a_missing_label_and_answers_no_network() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    fake.change("web-1", |container| {
        container
            .labels
            .insert("other".to_owned(), "kept-out".to_owned());
    });
    // A null label is absent, as a missing name is.
    fake.state
        .lock()
        .expect("state")
        .patches
        .push(("/Config/Labels/com.example.role", Some(Value::Null)));
    let read = container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["com.example.role"]})).map(|found| json!(found));
    assert_eq!(
        read,
        Ok(json!({
            "id": "abc123", "started_at": RUN, "status": "exited", "image": "redis:7",
            "labels": {}, "networks": [],
        }))
    );
    assert!(
        fake.inspect().contains("kept-out"),
        "the unrequested label is in the inspect"
    );
    assert!(!read.unwrap().to_string().contains("kept-out"));
}

#[test]
fn read_with_labels_lists_every_network() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container
            .labels
            .insert("com.example.role".to_owned(), "web".to_owned());
        // Inserted out of order, so the sorted answer is not the inspect's order.
        container.networks = vec!["bridge".to_owned(), "app".to_owned()];
        container.secret = Some(SECRET.to_owned());
    });
    let read = |labels: Value| {
        container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": labels})).map(|found| json!(found))
    };
    let both = read(json!(["com.example.role"])).expect("read");
    assert_eq!(both["networks"], json!(["app", "bridge"]));
    assert_eq!(both["labels"], json!({"com.example.role": "web"}));
    assert!(
        fake.inspect().contains(SECRET),
        "each attachment carries the secret address"
    );
    assert!(!both.to_string().contains(SECRET), "{both}");
    // An empty name list still returns every network, and no label.
    let only = read(json!([])).expect("networks only");
    assert_eq!(only["labels"], json!({}));
    assert_eq!(only["networks"], json!(["app", "bridge"]));
    assert!(!only.to_string().contains(SECRET), "{only}");
}

/// One signed `replay: "first"` read, run through the executor's journal the way a journaled read is delivered.
struct MembershipRead;

impl orbit_executor_core::executor::Run for MembershipRead {
    fn run(
        &self,
        order: &orbit_executor_core::order::VerifiedOrder,
    ) -> orbit_executor_core::journal::Outcome {
        container_read(order.input()).map_or_else(
            |failure| orbit_executor_core::journal::Outcome::failed(failure.code),
            |found| orbit_executor_core::journal::Outcome::Output {
                stdout: json!(found).to_string(),
            },
        )
    }
}

/// The clock both deliveries share. The order's expiry is ahead of it, and of the resend.
const READ_AT: u64 = 1_800_000_000_000;

fn read_clock() -> u64 {
    READ_AT
}

fn signed_membership(input: &Value) -> orbit_executor_core::order::VerifiedOrder {
    use base64::Engine as _;
    use ed25519_dalek::Signer as _;
    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let encoded = base64::engine::general_purpose::STANDARD;
    let payload = serde_json::to_vec(&json!({
        "action": "docker.container.read",
        "node": "7",
        "target": "7",
        "operation": "42:read",
        "nonce": "00000000000000000000000000000001",
        "expires_ms": READ_AT + 5_000,
        "input": input,
    }))
    .expect("payload");
    let wire = format!(
        "{}.{}",
        encoded.encode(&payload),
        encoded.encode(key.sign(&payload).to_bytes())
    );
    let pinned = orbit_executor_core::order::PinnedKeys::parse(
        &encoded.encode(key.verifying_key().as_bytes()),
    )
    .expect("key");
    let enabled = orbit_executor_core::action::Enabled::parse("docker").expect("family");
    let node = "7".parse().expect("node");
    orbit_executor_core::order::check(
        wire.as_bytes(),
        &orbit_executor_core::order::Checks {
            keys: &pinned,
            enabled: &enabled,
            node: &node,
        },
        READ_AT,
    )
    .expect("signed read")
}

fn membership_of(outcome: &orbit_executor_core::journal::Outcome) -> Value {
    match outcome {
        orbit_executor_core::journal::Outcome::Output { stdout } => {
            serde_json::from_str(stdout).expect("membership JSON")
        }
        other => panic!("a membership answer: {other:?}"),
    }
}

#[test]
fn read_with_labels_and_replay_answers_the_membership_the_journal_keeps() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container
            .labels
            .insert("com.example.role".to_owned(), "web".to_owned());
        container.networks = vec!["bridge".to_owned()];
    });
    let order = signed_membership(&json!({
        "socket": fake.socket,
        "name": "web-1",
        "timeout_seconds": 20,
        "labels": ["com.example.role"],
        "replay": "first",
    }));
    let kept = json!({
        "id": "abc123", "started_at": RUN, "status": "running", "image": "redis:7",
        "labels": {"com.example.role": "web"}, "networks": ["bridge"],
    });
    let dir = tempfile::tempdir().expect("journal directory");
    let path = dir.path().join("journal");
    {
        let (executor, recovered) = orbit_executor_core::executor::Executor::start(
            &path,
            MembershipRead,
            read_clock,
            |_| {},
        )
        .expect("start");
        assert!(recovered.is_empty(), "the read has not run");
        let first = executor.handle(&order, READ_AT).expect("reads");
        assert!(!first.repeat);
        assert_eq!(membership_of(&first.outcome), kept);
    }
    // The container changes after the receipt is lost. Reopening the journal and resending the same order must answer
    // the membership it recorded, and must not inspect again.
    fake.change("web-1", |container| {
        container
            .labels
            .insert("com.example.role".to_owned(), "changed".to_owned());
        container.networks = vec!["app".to_owned(), "db".to_owned()];
    });
    let (executor, recovered) =
        orbit_executor_core::executor::Executor::start(&path, MembershipRead, read_clock, |_| {})
            .expect("reopen");
    assert!(recovered.is_empty(), "the first read finished");
    let resent = executor.handle(&order, READ_AT + 1_000);
    let stored = match resent {
        Err(orbit_executor_core::executor::StateRefusal::ReplayedNonce { first: Some(reply) }) => {
            *reply
        }
        other => panic!("a resend is the stored answer: {other:?}"),
    };
    assert!(stored.repeat);
    assert_eq!(membership_of(&stored.outcome), kept);
    assert_eq!(fake.requests(), ["GET /containers/web-1/json"]);
}

#[test]
fn read_with_labels_refuses_an_answer_that_does_not_fit_one_reply() {
    use orbit_executor_core::relay::{output_fits, MAX_OUTPUT_BYTES};
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container.networks = vec!["bridge".to_owned()];
    });
    let read = |value: &str| {
        fake.change("web-1", |container| {
            container.labels.insert("role".to_owned(), value.to_owned());
        });
        container_read(&json!({
            "socket": fake.socket,
            "name": "web-1",
            "timeout_seconds": 20,
            "labels": ["role"],
        }))
    };
    let encoded = |stdout: &str| serde_json::to_string(stdout).expect("a JSON string").len();
    // The empty value measures the answer around it, as the executor encodes it. Plain text then fills the cap.
    let empty = read("").expect("an empty label fits");
    let empty_stdout = json!(&empty).to_string();
    let empty_encoded = encoded(&empty_stdout);
    let room = MAX_OUTPUT_BYTES - empty_encoded;
    assert!(room > 4, "the fixed answer leaves room in the reply");
    let fits = "a".repeat(room);
    let answered = read(&fits).expect("the boundary fits");
    let stdout = json!(&answered).to_string();
    assert_eq!(encoded(&stdout), MAX_OUTPUT_BYTES);
    assert!(output_fits(&stdout));
    assert_eq!(
        answered.labels.expect("labels").get("role").expect("role"),
        &fits
    );
    let over = "a".repeat(room + 1);
    let failed = read(&over).expect_err("one byte over");
    assert_eq!(failed.code, "docker.output_too_large");
    assert!(failed.detail.len() < 80, "{}", failed.detail);
    assert!(
        !failed.detail.contains(&"a".repeat(32)),
        "{}",
        failed.detail
    );

    // A quote encodes to four bytes in the reply's string, so fewer quotes than the plain text still pass the cap.
    let fit_quotes = "\"".repeat(room / 4);
    let quoted = read(&fit_quotes).expect("escaped quotes fit");
    let quoted_stdout = json!(&quoted).to_string();
    assert_eq!(
        encoded(&quoted_stdout),
        empty_encoded + fit_quotes.len() * 4
    );
    assert!(output_fits(&quoted_stdout));
    let over_quotes = "\"".repeat(room / 4 + 1);
    let failed = read(&over_quotes).expect_err("one more quote");
    assert_eq!(failed.code, "docker.output_too_large");
    assert!(failed.detail.len() < 80, "{}", failed.detail);
    assert!(
        !failed.detail.contains(&"\"".repeat(8)),
        "{}",
        failed.detail
    );

    // The same plain text that fit, with one more byte of network name, does not.
    fake.change("web-1", |container| {
        container.networks = vec!["bridgeX".to_owned()];
    });
    let failed = read(&fits).expect_err("a longer network name");
    assert_eq!(failed.code, "docker.output_too_large");
    assert!(!failed.detail.contains("bridgeX"), "{}", failed.detail);
}

#[test]
fn read_with_labels_keeps_unrelated_inspect_data_out_of_the_detail() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container
            .labels
            .insert("com.example.role".to_owned(), "web".to_owned());
        container.networks = vec!["bridge".to_owned()];
        container.secret = Some(SECRET.to_owned());
    });
    let order = json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["com.example.role"]});
    let mut state = fake.state.lock().expect("state");
    state
        .patches
        .push(("/NetworkSettings/Networks", Some(json!(SECRET))));
    drop(state);
    let failed = container_read(&order).expect_err("networks are not an object");
    assert_eq!(failed.code, "docker.container_missing");
    assert!(fake.inspect().contains(SECRET));
    assert!(!failed.detail.contains(SECRET), "{}", failed.detail);

    let mut state = fake.state.lock().expect("state");
    state.patches.clear();
    state.patches.push((
        "/Config/Labels/com.example.role",
        Some(json!({"password": SECRET})),
    ));
    drop(state);
    let failed = container_read(&order).expect_err("a label is not a string");
    assert_eq!(failed.code, "docker.container_missing");
    assert!(!failed.detail.contains(SECRET), "{}", failed.detail);

    let mut state = fake.state.lock().expect("state");
    state.patches.clear();
    state.patches.push(("/Config/Labels", Some(json!(SECRET))));
    drop(state);
    let failed = container_read(&order).expect_err("labels are not an object");
    assert_eq!(failed.code, "docker.container_missing");
    assert!(!failed.detail.contains(SECRET), "{}", failed.detail);
}

#[test]
fn read_refuses_a_bad_labels_list_before_any_request() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let too_many: Vec<String> = (0..33).map(|n| format!("label{n}")).collect();
    let orders = [
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": "role"}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": null}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": [""]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["role", "role"]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": [1]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["has space"]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["bad\u{0000}name"]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["a".repeat(257)]}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": too_many}),
        json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": ["role"], "replay": "last"}),
        json!([fake.socket, "web-1", 20, ["role"]]),
    ];
    for order in orders {
        assert_eq!(
            container_read(&order).map_err(|failure| failure.code),
            Err("docker.input_invalid"),
            "{order}"
        );
    }
    assert_eq!(fake.requests(), Vec::<String>::new());
    // 256 bytes is admitted. The container has no such label, so the answer leaves it out and still lists no network.
    let long = "b".repeat(256);
    let read = container_read(
        &json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20, "labels": [long]}),
    )
    .map(|found| json!(found))
    .expect("a long name");
    assert_eq!(read["labels"], json!({}));
    assert_eq!(read["networks"], json!([]));
    assert_eq!(fake.requests(), ["GET /containers/web-1/json"]);
}

#[test]
fn parity_restart_sends_no_t_by_name_and_answers_the_new_run() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let journal = Journal::default();
    assert_eq!(
        restarted(&journal, &fake.restart_parity("abc123", RUN)),
        Ok(json!({"restarted": "now", "id": "abc123", "started_at": "2026-11-28T11:00:01Z"}))
    );
    // As `docker container restart <name>`: by name, and no `t`, so Docker waits the container's own stop timeout.
    assert_eq!(
        fake.requests(),
        [
            "GET /containers/web-1/json",
            "POST /containers/web-1/restart",
            "GET /containers/web-1/json"
        ]
    );
    assert_eq!(
        *journal.notes.borrow(),
        [json!({"id": "abc123", "started_at": RUN})]
    );
}

#[test]
fn parity_restart_starts_a_stopped_or_created_container_as_docker_container_restart_does() {
    for status in ["exited", "created"] {
        let fake = Fake::new();
        fake.with("web-1", "abc123", status);
        assert_eq!(
            restarted(&Journal::default(), &fake.restart_parity("abc123", RUN))
                .map(|answer| answer["restarted"].clone()),
            Ok(json!("now")),
            "{status}"
        );
        assert_eq!(fake.status("web-1").as_deref(), Some("running"));
    }
}

#[test]
fn parity_restarts_an_auto_remove_container_as_the_process_family_did() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.auto_remove = true);
    assert_eq!(
        restarted(&Journal::default(), &fake.restart_parity("abc123", RUN))
            .map(|answer| answer["restarted"].clone()),
        Ok(json!("now"))
    );
    assert_eq!(fake.changing(), ["POST /containers/web-1/restart"]);
    // Without parity the refusal stays.
    fake.change("web-1", |container| container.started_at = RUN.to_owned());
    assert_eq!(
        Journal::default()
            .restart(&fake.order(&json!({})))
            .map(|_| ()),
        Err("docker.container_auto_remove")
    );
}

#[test]
fn parity_answers_already_for_another_run_and_sends_nothing() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let journal = Journal::default();
    // Another StartedAt of the same container, or another container of that name, is not the expected run.
    for expect in [("abc123", "2026-11-28T09:00:00Z"), ("def456", RUN)] {
        assert_eq!(
            restarted(&journal, &fake.restart_parity(expect.0, expect.1)),
            Ok(json!({"restarted": "already", "id": "abc123", "started_at": RUN})),
            "{expect:?}"
        );
    }
    assert_eq!(fake.changing(), Vec::<String>::new());
    assert_eq!(*journal.notes.borrow(), Vec::<Value>::new());
    // A run that differs but is not ready fails as a restarted one would.
    fake.change("web-1", |container| container.status = "exited".to_owned());
    assert_eq!(
        Journal::default()
            .restart(&fake.restart_parity("def456", RUN))
            .map(|_| ()),
        Err("docker.readback_mismatch")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn parity_counts_any_other_id_as_a_new_run() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // A restart that Docker accepts without a new StartedAt, while another container of that name took the place of the
    // expected one: a new run by its Id, as the process family's `<Id>@<StartedAt>`.
    fake.state.lock().expect("state").stuck = true;
    let state = Arc::clone(&fake.state);
    let swapped = container_restart(&fake.restart_parity("abc123", RUN), Attempt::Fresh, &|_| {
        state
            .lock()
            .expect("state")
            .containers
            .get_mut("web-1")
            .expect("found")
            .id = "def456".to_owned();
        Ok(())
    });
    assert_eq!(
        swapped.map(|restart| json!(restart)),
        Ok(json!({"restarted": "now", "id": "def456", "started_at": RUN}))
    );
}

#[test]
fn parity_restart_without_an_image_uses_the_full_expected_id() {
    let fake = Fake::new();
    let id = "a".repeat(64);
    fake.with("web-1", &id, "running");
    fake.change("web-1", |container| {
        container.image = format!("redis@sha256:{}", "c".repeat(64));
    });
    let mut order = fake.restart_parity(&id, RUN);
    order.as_object_mut().expect("an object").remove("image");

    let journal = Journal::default();
    let outcome = restarted(&journal, &order).expect("restart of the pinned container");
    assert_eq!(outcome["restarted"], "now");
    assert_eq!(outcome["id"], id);
    assert_eq!(fake.changing(), [format!("POST /containers/{id}/restart")]);

    fake.change("web-1", |container| container.id = "b".repeat(64));
    assert_eq!(
        Journal::default().restart(&order).map(|_| ()),
        Err("docker.container_id_mismatch")
    );
    assert_eq!(fake.changing(), [format!("POST /containers/{id}/restart")]);
}

#[test]
fn parity_settles_while_the_new_run_is_restarting_or_created() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // The first read finds it running; after the restart it reads restarting, created, then running.
    fake.state.lock().expect("state").statuses =
        vec!["running", "restarting", "created", "restarting", "running"];
    assert_eq!(
        restarted(&Journal::default(), &fake.restart_parity("abc123", RUN))
            .map(|answer| answer["restarted"].clone()),
        Ok(json!("now"))
    );
    // 1 read, the restart, 3 settling reads and the read that finds it running.
    assert_eq!(fake.requests().len(), 6);
}

#[test]
fn parity_stops_at_a_new_run_that_settled_anywhere_but_ready() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").statuses = vec!["running", "exited"];
    assert_eq!(
        Journal::default()
            .restart(&fake.restart_parity("abc123", RUN))
            .map(|_| ()),
        Err("docker.readback_mismatch")
    );
    // It fails at once: one read-back, no wait to the deadline.
    assert_eq!(fake.requests().len(), 3);
    // A new run of another image: ready is `running` and the admitted image.
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.image = "redis:8".to_owned());
    assert_eq!(
        Journal::default()
            .restart(&fake.restart_parity("abc123", RUN))
            .map(|_| ()),
        Err("docker.image_mismatch")
    );
    assert_eq!(fake.requests().len(), 3);
    // A new run still restarting after the last read is not ready either.
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").statuses = [vec!["running"], vec!["restarting"; 30]].concat();
    assert_eq!(
        Journal::default()
            .restart(&fake.restart_parity("abc123", RUN))
            .map(|_| ()),
        Err("docker.readback_mismatch")
    );
    assert_eq!(fake.requests().len(), 32);
}

#[test]
fn parity_fails_restart_unverified_after_thirty_reads_of_the_expected_run() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").stuck = true;
    let journal = Journal::default();
    let order = fake.restart_parity("abc123", RUN);
    assert_eq!(
        journal.restart(&order).map(|_| ()),
        Err("docker.restart_unverified")
    );
    // 1 read, the restart and 30 reads.
    assert_eq!(fake.requests().len(), 32);
    // The replay finds the note: it never restarts again, and waits for the new run as long.
    assert_eq!(
        journal.restart(&order).map(|_| ()),
        Err("docker.restart_unresolved")
    );
    assert_eq!(fake.changing().len(), 1);
    assert_eq!(fake.requests().len(), 32 + 31);
}

#[test]
fn parity_replay_with_a_note_never_restarts_and_without_one_restarts() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let journal = Journal::default();
    let order = fake.restart_parity("abc123", RUN);
    let first = restarted(&journal, &order).expect("a restart");
    // The order is replayed with its note: the new run shows, `recovered`, and no second restart.
    let replay = restarted(&journal, &order).expect("a replay");
    assert_eq!(
        replay,
        json!({"restarted": "recovered", "id": "abc123", "started_at": first["started_at"]})
    );
    assert_eq!(fake.changing().len(), 1);
    // A note answers `recovered` even when the run differs from the expected one, as the process family's attempt did.
    let stale = fake.restart_parity("def456", RUN);
    assert_eq!(
        restarted(&journal, &stale).map(|answer| answer["restarted"].clone()),
        Ok(json!("recovered"))
    );
    // A recovered order without a note died before it acted: it compares and restarts.
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let notes = RefCell::new(Vec::new());
    let replay = container_restart(
        &fake.restart_parity("abc123", RUN),
        Attempt::Recovered(None),
        &|note| {
            notes.borrow_mut().push(note.clone());
            Ok(())
        },
    );
    assert_eq!(replay.map(|restart| restart.restarted), Ok("now"));
    assert_eq!(notes.borrow().len(), 1);
    assert_eq!(fake.changing(), ["POST /containers/web-1/restart"]);
    // ... and answers `already` when the run changed meanwhile.
    let other = container_restart(
        &fake.restart_parity("abc123", RUN),
        Attempt::Recovered(None),
        &|_| Ok(()),
    );
    assert_eq!(other.map(|restart| restart.restarted), Ok("already"));
    assert_eq!(fake.changing().len(), 1);
}

#[test]
fn parity_restart_names_each_phase_by_its_own_code() {
    let code = |fake: &Fake| {
        Journal::default()
            .restart(&fake.restart_parity("abc123", RUN))
            .map(|_| ())
    };
    let fake = Fake::new();
    assert_eq!(code(&fake), Err("docker.container_missing"), "a 404");
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").reads_left = Some(0);
    assert_eq!(
        code(&fake),
        Err("docker.container_missing"),
        "a refused first read"
    );
    fake.state.lock().expect("state").reads_left = Some(1);
    assert_eq!(
        code(&fake),
        Err("docker.readback_failed"),
        "a refused read after the restart"
    );
    fake.state.lock().expect("state").reads_left = None;
    fake.state.lock().expect("state").refuse_changes = true;
    fake.change("web-1", |container| container.started_at = RUN.to_owned());
    assert_eq!(code(&fake), Err("docker.api_failed"), "a refused restart");
    // A record that cannot be journaled stops the restart before Docker is called.
    fake.state.lock().expect("state").refuse_changes = false;
    let before = fake.changing().len();
    let refused = container_restart(&fake.restart_parity("abc123", RUN), Attempt::Fresh, &|_| {
        Err("disk full".to_owned())
    })
    .map_err(|failure| failure.code);
    assert_eq!(refused, Err("docker.record_failed"));
    assert_eq!(fake.changing().len(), before);
    // The container went between the first read and the restart.
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let state = Arc::clone(&fake.state);
    let gone = container_restart(&fake.restart_parity("abc123", RUN), Attempt::Fresh, &|_| {
        state.lock().expect("state").containers.clear();
        Ok(())
    });
    assert_eq!(
        gone.map_err(|failure| failure.code),
        Err("docker.api_failed"),
        "the restart of a container that went"
    );
}

#[test]
fn parity_restart_gives_each_read_its_own_limit_and_the_restart_its_own() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // Each read takes most of its 2 s and the restart most of its 3 s: one deadline across them would expire.
    let delays = vec![
        std::time::Duration::from_millis(1500),
        std::time::Duration::from_millis(2500),
        std::time::Duration::from_millis(1500),
    ];
    fake.state.lock().expect("state").delays = delays;
    let mut order = fake.restart_parity("abc123", RUN);
    order["timeout_seconds"] = json!(2);
    order["restart_seconds"] = json!(3);
    assert_eq!(
        restarted(&Journal::default(), &order).map(|answer| answer["restarted"].clone()),
        Ok(json!("now"))
    );
}

#[test]
fn parity_restart_names_a_request_past_its_limit_by_its_phase() {
    let late = std::time::Duration::from_millis(1500);
    let quick = std::time::Duration::ZERO;
    let cases = [
        (vec![late], "docker.container_missing"),
        (vec![quick, late], "docker.api_failed"),
        (vec![quick, quick, late], "docker.readback_failed"),
    ];
    std::thread::scope(|scope| {
        for (delays, code) in cases {
            scope.spawn(move || {
                let fake = Fake::new();
                fake.with("web-1", "abc123", "running");
                fake.state.lock().expect("state").delays = delays;
                let mut order = fake.restart_parity("abc123", RUN);
                order["timeout_seconds"] = json!(1);
                order["restart_seconds"] = json!(1);
                assert_eq!(Journal::default().restart(&order).map(|_| ()), Err(code));
            });
        }
    });
}

#[test]
fn parity_restart_reads_an_inspect_over_the_answer_limit() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.label_bytes = 4_405_534);
    assert_eq!(
        restarted(&Journal::default(), &fake.restart_parity("abc123", RUN))
            .map(|answer| answer["restarted"].clone()),
        Ok(json!("now"))
    );
}

#[test]
fn parity_restart_input_is_typed_and_takes_no_stop_wait() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let with = |key: &str, value: Value| {
        let mut order = fake.restart_parity("abc123", RUN);
        order[key] = value;
        order
    };
    let without = |key: &str| {
        let mut order = fake.restart_parity("abc123", RUN);
        order.as_object_mut().expect("an object").remove(key);
        order
    };
    for order in [
        // A stop wait is refused by its presence, whatever its value.
        with("stop_seconds", json!(10)),
        with("stop_seconds", json!(null)),
        with("t", json!(10)),
        with("parity", json!(false)),
        with("parity", json!(null)),
        with("image", json!("")),
        with("image", json!("redis 7")),
        with("image", json!(null)),
        with("expect", json!({"id": "abc123"})),
        with("expect", json!({"id": "", "started_at": RUN})),
        with("expect", json!({"id": "abc123", "started_at": ""})),
        with(
            "expect",
            json!({"id": "abc123", "started_at": RUN, "status": "running"}),
        ),
        with("expect", json!("abc123@2026-11-28T10:00:00.5Z")),
        with("timeout_seconds", json!(0)),
        with("timeout_seconds", json!(601)),
        with("restart_seconds", json!(0)),
        with("restart_seconds", json!(601)),
        with("name", json!("web-*")),
        with("socket", json!(null)),
        without("image"),
        without("expect"),
        without("restart_seconds"),
        without("timeout_seconds"),
    ] {
        assert_eq!(
            Journal::default().restart(&order).map(|_| ()),
            Err("docker.input_invalid"),
            "{order}"
        );
    }
    assert_eq!(fake.requests(), Vec::<String>::new());
}

#[test]
fn a_restart_without_parity_keeps_its_answers_and_a_parity_field_is_refused_by_its_presence() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // Main refuses each parity field as an unknown one.
    for extra in [
        json!({"parity": false}),
        json!({"expect": {"id": "abc123", "started_at": RUN}}),
        json!({"restart_seconds": 60}),
    ] {
        assert_eq!(
            Journal::default().restart(&fake.order(&extra)).map(|_| ()),
            Err("docker.input_invalid"),
            "{extra}"
        );
    }
    assert_eq!(fake.requests(), Vec::<String>::new());
    // Its answer has no `id`, and it sends its stop wait by ID.
    assert_eq!(
        restarted(&Journal::default(), &fake.order(&json!({}))),
        Ok(json!({"restarted": "now", "started_at": "2026-11-28T11:00:01Z"}))
    );
    assert_eq!(fake.changing(), ["POST /containers/abc123/restart?t=1"]);
}

/// Inspect answers that `docker container inspect --format '{{.Name}} {{.Id}} {{.State.StartedAt}} {{.State.Status}}
/// {{.Config.Image}}'` would not give as five fields, so the process family failed its read.
fn unusable_runs() -> Vec<(&'static str, Option<Value>)> {
    vec![
        ("/Config", None),
        ("/Config", Some(Value::Null)),
        ("/Config/Image", None),
        ("/Config/Image", Some(Value::Null)),
        ("/Config/Image", Some(json!(""))),
        ("/Config/Image", Some(json!("redis :7"))),
        ("/State/Status", Some(json!(""))),
        ("/State/Status", Some(json!("run ning"))),
        ("/State/StartedAt", Some(Value::Null)),
        ("/State/StartedAt", Some(json!(""))),
        ("/State/StartedAt", Some(json!(17))),
        ("/State", None),
        ("/Id", Some(json!("abc 123"))),
    ]
}

#[test]
fn read_and_restart_fail_an_unusable_run_before_any_note_or_post() {
    for unusable in unusable_runs() {
        let fake = Fake::new();
        fake.with("web-1", "abc123", "running");
        fake.state.lock().expect("state").patches = vec![unusable.clone()];
        let read =
            container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20}))
                .map_err(|failure| failure.code);
        assert_eq!(read, Err("docker.container_missing"), "read {unusable:?}");
        let journal = Journal::default();
        assert_eq!(
            journal
                .restart(&fake.restart_parity("abc123", RUN))
                .map(|_| ()),
            Err("docker.container_missing"),
            "restart {unusable:?}"
        );
        assert_eq!(*journal.notes.borrow(), Vec::<Value>::new(), "{unusable:?}");
        assert_eq!(fake.changing(), Vec::<String>::new(), "{unusable:?}");
    }
}

#[test]
fn restart_settle_fails_an_unusable_run_readback_failed() {
    for unusable in unusable_runs() {
        let fake = Fake::new();
        fake.with("web-1", "abc123", "running");
        let state = Arc::clone(&fake.state);
        let answer =
            container_restart(&fake.restart_parity("abc123", RUN), Attempt::Fresh, &|_| {
                state.lock().expect("state").patches = vec![unusable.clone()];
                Ok(())
            });
        assert_eq!(
            answer.map_err(|failure| failure.code),
            Err("docker.readback_failed"),
            "{unusable:?}"
        );
        assert_eq!(
            fake.changing(),
            ["POST /containers/web-1/restart"],
            "{unusable:?}"
        );
    }
}

#[test]
fn restart_answers_as_the_docker_client_classifies_them() {
    // As `docker container restart` 29.1.3: any 2xx or 3xx succeeds whatever its body, except a 301, 302, 303, 307 or 308
    // with a Location, a redirect the client refuses for a POST.
    let succeed = [
        (200, None, Some("restarted")),
        (202, None, None),
        (204, None, Some("not json")),
        (302, None, None),
        (304, None, None),
        (300, Some("/elsewhere"), None),
    ];
    let fail = [
        (302, Some("/elsewhere"), None),
        (301, Some("/elsewhere"), None),
        (307, Some("/elsewhere"), None),
        (308, Some("/elsewhere"), None),
        (303, Some("/elsewhere"), None),
        (400, None, None),
        (500, None, None),
    ];
    for (answer, code) in succeed
        .iter()
        .map(|answer| (answer, Ok("now")))
        .chain(fail.iter().map(|answer| (answer, Err("docker.api_failed"))))
    {
        let fake = Fake::new();
        fake.with("web-1", "abc123", "running");
        fake.state
            .lock()
            .expect("state")
            .overrides
            .insert("restart", *answer);
        let restart = Journal::default().restart(&fake.restart_parity("abc123", RUN));
        assert_eq!(restart.map(|restart| restart.restarted), code, "{answer:?}");
    }
}

#[test]
fn read_and_restart_read_an_inspect_as_the_docker_client_does() {
    // As `docker container inspect` 29.1.3: a 2xx or 3xx answer carries the inspect, a redirect included; a 304 has no body.
    for (status, location) in [
        (201, None),
        (203, None),
        (206, None),
        (302, None),
        (302, Some("/elsewhere")),
        (307, Some("/elsewhere")),
    ] {
        let fake = Fake::new();
        fake.with("web-1", "abc123", "running");
        fake.state
            .lock()
            .expect("state")
            .overrides
            .insert("json", (status, location, None));
        let read =
            container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20}))
                .map(|found| found.id);
        assert_eq!(read, Ok("abc123".to_owned()), "{status} {location:?}");
        assert_eq!(
            Journal::default()
                .restart(&fake.restart_parity("abc123", RUN))
                .map(|restart| restart.restarted),
            Ok("now"),
            "{status} {location:?}"
        );
    }
    for status in [304, 404, 500] {
        let fake = Fake::new();
        fake.with("web-1", "abc123", "running");
        fake.state
            .lock()
            .expect("state")
            .overrides
            .insert("json", (status, None, None));
        let read =
            container_read(&json!({"socket": fake.socket, "name": "web-1", "timeout_seconds": 20}))
                .map_err(|failure| failure.code);
        assert_eq!(read, Err("docker.container_missing"), "{status}");
        assert_eq!(fake.changing(), Vec::<String>::new());
    }
}

#[test]
fn ensure_ignores_started_at_whatever_its_type() {
    for started_at in [Value::Null, json!(17), json!(true), json!({"at": "now"})] {
        let fake = Fake::new();
        fake.with("web-1", "abc123", "running");
        fake.state.lock().expect("state").patches =
            vec![("/State/StartedAt", Some(started_at.clone()))];
        assert_eq!(parity_code(&fake.parity("running")), Ok(0), "{started_at}");
        assert_eq!(parity_code(&fake.parity("stopped")), Ok(1), "{started_at}");
    }
}

fn volume_code(order: &Value) -> Result<u32, &'static str> {
    volume_ensure(order).map_err(|failure| failure.code)
}

#[test]
fn volume_read_confirms_retention_and_returns_only_requested_labels() {
    let fake = Fake::new();
    let order = json!({
        "socket": fake.socket,
        "name": "data",
        "timeout_seconds": 3,
        "labels": {"managed": "yes"}
    });

    assert_eq!(volume_read(&order).expect("absent volume"), Value::Null);
    fake.insert(
        "data",
        "data",
        "kept",
        BTreeMap::new(),
        label_map(&json!({"managed": "yes", "other": "private"})),
    );
    assert_eq!(
        volume_read(&order).expect("matching volume"),
        json!({"name": "data", "labels": {"managed": "yes"}})
    );
    assert_eq!(fake.volume_data("data").as_deref(), Some("kept"));
    assert_eq!(fake.changing().len(), 0);
}

#[test]
fn volume_read_refuses_unrelated_or_unowned_volumes_without_writes() {
    let fake = Fake::new();
    let order = json!({
        "socket": fake.socket,
        "name": "data",
        "timeout_seconds": 3,
        "labels": managed_labels()
    });

    fake.insert("data", "data", "foreign", BTreeMap::new(), None);
    assert_eq!(
        volume_read(&order).expect_err("ownership mismatch").code,
        "docker.volume_label_mismatch"
    );
    fake.keep_as("data", "other", "foreign");
    assert_eq!(
        volume_read(&order).expect_err("name mismatch").code,
        "docker.volume_unrelated"
    );
    assert_eq!(fake.volume_data("data").as_deref(), Some("foreign"));
    assert_eq!(fake.changing().len(), 0);
}

#[test]
fn volume_read_rejects_mutation_and_invalid_ownership_inputs() {
    let fake = Fake::new();
    let mut order = fake.volume_order("present");
    assert_eq!(
        volume_read(&order).expect_err("mutation field").code,
        "docker.input_invalid"
    );
    order.as_object_mut().expect("order object").remove("state");
    order["labels"] = json!({});
    assert_eq!(
        volume_read(&order).expect_err("empty ownership labels").code,
        "docker.input_invalid"
    );
    assert_eq!(fake.changing().len(), 0);
}

#[test]
fn a_kept_volume_stays_and_a_removed_one_is_read_back_gone() {
    let fake = Fake::new();
    fake.keep("data", "kept");
    fake.keep("other", "neighbor");
    assert_eq!(volume_code(&fake.volume_order("present")), Ok(0));
    assert_eq!(fake.volume_data("data").as_deref(), Some("kept"));
    assert_eq!(fake.changing(), Vec::<String>::new());

    assert_eq!(volume_code(&fake.volume_order("absent")), Ok(1));
    assert_eq!(fake.volume_data("data"), None);
    assert_eq!(fake.volume_data("other").as_deref(), Some("neighbor"));
    let delete = fake.changing();
    assert_eq!(delete, ["DELETE /volumes/data"]);
    // A repeat of the removal finds nothing and changes nothing.
    assert_eq!(volume_code(&fake.volume_order("absent")), Ok(0));
    assert_eq!(fake.changing(), delete);
}

#[test]
fn a_missing_volume_is_created_once_and_a_missing_removal_is_zero() {
    let fake = Fake::new();
    assert_eq!(volume_code(&fake.volume_order("absent")), Ok(0));
    assert_eq!(volume_code(&fake.volume_order("absent")), Ok(0));
    assert_eq!(fake.changing(), Vec::<String>::new());

    assert_eq!(volume_code(&fake.volume_order("present")), Ok(1));
    assert_eq!(fake.volume_data("data").as_deref(), Some(""));
    assert_eq!(fake.volume_labels("data"), label_map(&managed_labels()));
    fake.state.lock().expect("state").named_volumes.get_mut("data").expect("created").data = "kept".to_owned();
    assert_eq!(volume_code(&fake.volume_order("present")), Ok(0));
    assert_eq!(fake.volume_data("data").as_deref(), Some("kept"));
    assert_eq!(fake.changing(), ["POST /volumes/create"]);
}

#[test]
fn absent_refuses_an_in_use_volume_and_a_volume_that_is_not_the_named_one() {
    let fake = Fake::new();
    fake.keep("data", "kept");
    fake.with("web-1", "abc123", "exited");
    fake.change("web-1", |container| {
        container.volumes = vec!["data".to_owned()];
    });
    assert_eq!(
        volume_code(&fake.volume_order("absent")),
        Err("docker.volume_in_use")
    );
    assert_eq!(fake.volume_data("data").as_deref(), Some("kept"));
    assert_eq!(fake.changing(), Vec::<String>::new());

    let other = Fake::new();
    other.keep_as("data", "other", "kept");
    assert_eq!(
        volume_code(&other.volume_order("absent")),
        Err("docker.volume_unrelated")
    );
    assert_eq!(
        volume_code(&other.volume_order("present")),
        Err("docker.volume_unrelated")
    );
    assert_eq!(other.volume_data("data").as_deref(), Some("kept"));
    assert_eq!(other.changing(), Vec::<String>::new());
}

#[test]
fn an_unused_same_name_foreign_volume_keeps_its_sentinel_file() {
    // Someone else created the expected name. It has no ownership labels, other labels, or only part of the order's map.
    // Either order leaves the sentinel file, and neither list nor delete runs.
    for labels in [
        Value::Null,
        json!({"owner": "else"}),
        json!({"com.orbit.managed": "metrics"}),
        json!({"com.orbit.managed": "metrics", "com.orbit.metrics.volume": "other"}),
    ] {
        let fake = Fake::new();
        fake.keep_sentinel("data", "sentinel", "survives", &labels);
        assert_eq!(volume_code(&fake.volume_order("absent")), Err("docker.volume_label_mismatch"), "{labels}");
        assert_eq!(volume_code(&fake.volume_order("present")), Err("docker.volume_label_mismatch"), "{labels}");
        assert_eq!(fake.file("data", "sentinel").as_deref(), Some("survives"), "{labels}");
        assert_eq!(fake.changing(), Vec::<String>::new(), "{labels}");
    }

    // An empty map names nothing, so it is not an ownership check and must not reach Docker.
    let fake = Fake::new();
    fake.keep_sentinel("data", "sentinel", "survives", &Value::Null);
    let mut order = fake.volume_order("absent");
    order["labels"] = json!({});
    assert_eq!(volume_code(&order), Err("docker.input_invalid"));
    assert_eq!(fake.file("data", "sentinel").as_deref(), Some("survives"));
    assert_eq!(fake.requests(), Vec::<String>::new());
}

#[test]
fn volume_input_is_typed() {
    let fake = Fake::new();
    let mut many = serde_json::Map::new();
    for index in 0..33 {
        many.insert(format!("k{index}"), Value::String("v".to_owned()));
    }
    let mut long_key = serde_json::Map::new();
    long_key.insert("k".repeat(257), Value::String("v".to_owned()));
    let mut long_value = serde_json::Map::new();
    long_value.insert("k".to_owned(), Value::String("v".repeat(257)));
    let base = json!({"socket": fake.socket, "name": "data", "state": "absent", "timeout_seconds": 3});
    let with_labels = |labels: Value| {
        let mut order = base.clone();
        order["labels"] = labels;
        order
    };
    for order in [
        json!({"socket": fake.socket, "name": "data-*", "state": "absent", "timeout_seconds": 3}),
        json!({"socket": fake.socket, "name": "data", "state": "absent", "timeout_seconds": 3, "command": ["docker", "volume", "rm"]}),
        json!({"socket": "relative.sock", "name": "data", "state": "present", "timeout_seconds": 3}),
        json!({"socket": fake.socket, "name": "data", "state": "gone", "timeout_seconds": 3}),
        with_labels(json!({})),
        with_labels(json!([])),
        with_labels(json!({"a": 1})),
        with_labels(json!({"": "x"})),
        with_labels(json!({"a": ""})),
        with_labels(json!({"a b": "c"})),
        with_labels(json!({"a": "b\n"})),
        with_labels(Value::Object(many)),
        with_labels(Value::Object(long_key)),
        with_labels(Value::Object(long_value)),
    ] {
        assert_eq!(volume_code(&order), Err("docker.input_invalid"), "{order}");
        assert_eq!(fake.requests(), Vec::<String>::new(), "{order}");
    }
}

#[test]
fn volume_create_rejects_missing_json_content_type_and_client_sends_it() {
    let fake = Fake::new();
    let payload = br#"{"Name":"raw","Driver":"local"}"#;
    let mut raw = UnixStream::connect(&fake.socket).expect("connect to fake docker socket");
    let request = format!(
        "POST /volumes/create HTTP/1.0\r\nHost: docker\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    );
    raw.write_all(request.as_bytes()).expect("write request header");
    raw.write_all(payload).expect("write request body");
    let mut answer = String::new();
    raw.read_to_string(&mut answer).expect("read answer");
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert_eq!(fake.volume_data("raw"), None);

    assert_eq!(volume_code(&fake.volume_order("present")), Ok(1));
    assert_eq!(fake.volume_data("data").as_deref(), Some(""));
}

fn validator_order(fake: &Fake) -> Value {
    let path = fake.directory.path().join("candidate.yml");
    std::fs::write(&path, "scrape_configs: []\n").expect("stage the candidate");
    let digest = format!("sha256:{}", "a".repeat(64));
    hold_image(fake, "prom/prometheus", &digest, "local-image", &[]);
    json!({
        "socket": fake.socket,
        "name": "candidate-validator",
        "image": format!("prom/prometheus@{digest}"),
        "path": path,
        "timeout_seconds": 10
    })
}

#[test]
fn promtool_runs_only_the_fixed_check_and_cleans_up_on_success_and_failure() {
    for (exit, want) in [(0, Ok(0)), (1, Err("docker.promtool_invalid_config"))] {
        let fake = Fake::new();
        let order = validator_order(&fake);
        fake.state.lock().expect("state").validation_exit = exit;

        assert_eq!(promtool_validate(&order, "42:validate").map_err(|error| error.code), want);
        assert!(fake.status("candidate-validator").is_none());
        let state = fake.state.lock().expect("state");
        let sent: Value = serde_json::from_str(&state.create_bodies[0]).expect("create spec");
        assert_eq!(sent["Image"], order["image"]);
        assert_eq!(sent["Entrypoint"], json!(["/bin/promtool"]));
        assert_eq!(sent["Cmd"], json!(["check", "config", "/etc/prometheus/prometheus.yml"]));
        assert_eq!(sent["HostConfig"]["NetworkMode"], "none");
        assert_eq!(sent["HostConfig"]["CapDrop"], json!(["ALL"]));
        assert_eq!(sent["HostConfig"]["ReadonlyRootfs"], true);
        assert_eq!(sent["HostConfig"]["Mounts"], json!([{
            "Type": "bind", "Source": order["path"],
            "Target": "/etc/prometheus/prometheus.yml", "ReadOnly": true
        }]));
        assert_eq!(sent["Labels"]["com.prometheus.validation.order"], "42:validate");
        let id = format!("{:064x}", 1);
        assert_eq!(state.requests, [
            "GET /containers/candidate-validator/json".to_owned(),
            "POST /containers/create?name=candidate-validator".to_owned(),
            format!("POST /containers/{id}/start"),
            format!("POST /containers/{id}/wait"),
            format!("DELETE /containers/{id}?v=true&force=true"),
        ]);
    }
}

#[test]
fn promtool_mounts_pool_rules_at_the_fixed_read_only_path() {
    let fake = Fake::new();
    let mut order = validator_order(&fake);
    let rules = fake.directory.path().join("pool-rules.yml");
    std::fs::write(&rules, "groups: []\n").expect("stage rules");
    order["rules_path"] = json!(rules);

    assert_eq!(promtool_validate(&order, "42:validate").expect("validate with rules"), 0);
    let state = fake.state.lock().expect("state");
    let sent: Value = serde_json::from_str(&state.create_bodies[0]).expect("create spec");
    assert_eq!(sent["HostConfig"]["Mounts"][1], json!({
        "Type": "bind", "Source": rules,
        "Target": "/etc/prometheus/rules.yml", "ReadOnly": true
    }));
}

#[test]
fn promtool_reclaims_its_own_stale_container_and_preserves_a_foreign_one() {
    let fake = Fake::new();
    let order = validator_order(&fake);
    let stale = "c".repeat(64);
    fake.with("candidate-validator", &stale, "running");
    assert_eq!(
        promtool_validate(&order, "42:validate").expect_err("foreign container").code,
        "docker.promtool_name_in_use"
    );
    assert_eq!(fake.changing().len(), 0);
    fake.change("candidate-validator", |found| {
        found.labels.insert("com.prometheus.validation.order".to_owned(), "42:validate".to_owned());
    });
    assert_eq!(promtool_validate(&order, "42:validate").expect("retry"), 0);
    assert_eq!(fake.changing()[0], format!("DELETE /containers/{stale}?v=true&force=true"));
    assert!(fake.status("candidate-validator").is_none());
}

#[test]
fn promtool_rejects_unpinned_images_unsafe_paths_and_custom_commands() {
    let fake = Fake::new();
    let order = validator_order(&fake);
    let link = fake.directory.path().join("linked.yml");
    std::os::unix::fs::symlink(order["path"].as_str().expect("path"), &link).expect("symlink");
    for (key, value) in [
        ("image", json!("prom/prometheus:latest")),
        ("path", json!(link)),
        ("path", json!(fake.directory.path())),
        ("argv", json!(["/bin/sh"])),
        ("timeout_seconds", json!(5)),
    ] {
        let mut malformed = order.clone();
        malformed[key] = value;
        assert_eq!(
            promtool_validate(&malformed, "42:validate").expect_err("malformed validator order").code,
            "docker.input_invalid"
        );
    }
    assert_eq!(fake.requests().len(), 0);
}

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER_DIGEST: &str = "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
/// A config digest that is not the manifest digest.
const CONFIG: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn image_code(order: &Value) -> Result<u32, &'static str> {
    image_ensure(order).map_err(|failure| failure.code)
}

fn ensure_code(order: &Value) -> Result<u32, &'static str> {
    container_ensure(order).map_err(|failure| failure.code)
}

fn image_order(fake: &Fake, state: &str) -> Value {
    json!({"socket": fake.socket, "name": "redis", "digest": DIGEST, "state": state, "timeout_seconds": 3})
}

fn pinned_image() -> String {
    format!("redis@{DIGEST}")
}

fn create_order(fake: &Fake, state: &str) -> Value {
    json!({"socket": fake.socket, "name": "web-1", "state": state, "image": pinned_image(), "timeout_seconds": 3, "create": true})
}

fn hold_image(fake: &Fake, name: &str, digest: &str, id: &str, volumes: &[&str]) {
    fake.state.lock().expect("state").images.insert(
        format!("{name}@{digest}"),
        HeldImage { name: name.to_owned(), id: id.to_owned(), volumes: volumes.iter().map(|path| (*path).to_owned()).collect() },
    );
}

fn pulls(fake: &Fake) -> Vec<String> {
    fake.changing()
        .into_iter()
        .filter(|request| request.starts_with("POST /images/create"))
        .collect()
}

fn creates(fake: &Fake) -> Vec<String> {
    fake.changing()
        .into_iter()
        .filter(|request| request.starts_with("POST /containers/create"))
        .collect()
}

#[test]
fn an_image_is_pulled_once_and_a_missing_removal_is_zero() {
    let fake = Fake::new();
    assert_eq!(image_code(&image_order(&fake, "absent")), Ok(0));
    assert_eq!(image_code(&image_order(&fake, "absent")), Ok(0));
    assert_eq!(fake.changing(), Vec::<String>::new());

    assert_eq!(image_code(&image_order(&fake, "present")), Ok(1));
    assert_eq!(pulls(&fake).len(), 1);
    assert!(pulls(&fake)[0].contains("fromImage=redis"));
    assert!(pulls(&fake)[0].contains(&format!("tag={}", DIGEST.replace(':', "%3A"))));
    assert_eq!(image_code(&image_order(&fake, "present")), Ok(0));
    assert_eq!(pulls(&fake).len(), 1);

    assert_eq!(image_code(&image_order(&fake, "absent")), Ok(1));
    assert!(fake.state.lock().expect("state").images.is_empty());
    let removed = fake.changing();
    assert_eq!(image_code(&image_order(&fake, "absent")), Ok(0));
    assert_eq!(fake.changing(), removed);
}

#[test]
fn absent_refuses_an_image_a_container_still_uses() {
    let fake = Fake::new();
    assert_eq!(image_code(&image_order(&fake, "present")), Ok(1));
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.image = DIGEST.to_owned());
    assert_eq!(
        image_code(&image_order(&fake, "absent")),
        Err("docker.image_in_use")
    );
    assert_eq!(fake.state.lock().expect("state").images.len(), 1);
}

#[test]
fn a_failed_pull_is_a_typed_error() {
    let fake = Fake::new();
    fake.state.lock().expect("state").pull_error = Some("manifest unknown".to_owned());
    assert_eq!(
        image_code(&image_order(&fake, "present")),
        Err("docker.pull_failed")
    );
    assert!(fake.state.lock().expect("state").images.is_empty());
    assert_eq!(pulls(&fake).len(), 1);
}

#[test]
fn create_makes_a_container_once_and_a_repeat_creates_nothing() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, DIGEST, &[]);
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(1));
    assert_eq!(
        fake.state.lock().expect("state").containers["web-1"].status,
        "running"
    );
    assert_eq!(
        fake.state.lock().expect("state").containers["web-1"].image,
        DIGEST
    );
    assert_eq!(creates(&fake).len(), 1);
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(0));
    assert_eq!(creates(&fake).len(), 1);

    let stopped = Fake::new();
    hold_image(&stopped, "redis", DIGEST, DIGEST, &[]);
    assert_eq!(ensure_code(&create_order(&stopped, "stopped")), Ok(1));
    assert_eq!(
        stopped.state.lock().expect("state").containers["web-1"].status,
        "created"
    );
    assert!(stopped
        .changing()
        .iter()
        .all(|request| !request.contains("/start")));
    assert_eq!(ensure_code(&create_order(&stopped, "stopped")), Ok(0));
    assert_eq!(creates(&stopped).len(), 1);
}

#[test]
fn drift_replaces_the_container_once() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, DIGEST, &[]);
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(1));
    fake.change("web-1", |container| {
        container.image = OTHER_DIGEST.to_owned();
        container.config_image = OTHER_DIGEST.to_owned();
    });
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(1));
    assert_eq!(
        fake.state.lock().expect("state").containers["web-1"].image,
        DIGEST
    );
    assert_eq!(creates(&fake).len(), 2);
    assert!(fake
        .changing()
        .iter()
        .any(|request| request.starts_with("DELETE /containers/")));
    let replaced = creates(&fake);
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(0));
    assert_eq!(creates(&fake), replaced);

    fake.change("web-1", |container| {
        container.mounts.push(HeldMount {
            kind: "volume".to_owned(),
            source: "data".to_owned(),
            target: "/data".to_owned(),
            read_only: false,
        });
    });
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(1));
    assert!(fake.state.lock().expect("state").containers["web-1"]
        .mounts
        .is_empty());
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(0));
}

#[test]
fn a_bad_mount_fails_before_a_container_is_replaced() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container.image = OTHER_DIGEST.to_owned();
    });
    let mut order = create_order(&fake, "running");
    order["mounts"] =
        json!([{"type": "bind", "source": "/no/such/orbit-mount", "target": "/data"}]);
    assert_eq!(ensure_code(&order), Err("docker.mount_invalid"));
    assert_eq!(fake.requests(), Vec::<String>::new());
    assert_eq!(
        fake.state.lock().expect("state").containers["web-1"].image,
        OTHER_DIGEST
    );
    assert_eq!(
        fake.state.lock().expect("state").containers["web-1"].id,
        "abc123"
    );
}

#[test]
fn an_env_file_of_the_wrong_mode_fails_without_copying_its_bytes() {
    let fake = Fake::new();
    let dir = tempfile::tempdir().expect("a scratch folder");
    let path = dir.path().join("env");
    std::fs::write(&path, "TOKEN=super-secret-value\n").expect("env");
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644))
        .expect("mode");
    let mut order = create_order(&fake, "running");
    order["env"] = json!(path.display().to_string());
    let failure = container_ensure(&order).expect_err("a loose env file");
    assert_eq!(failure.code, "docker.input_invalid");
    assert_eq!(failure.detail, "env");
    assert!(!failure.detail.contains("super-secret-value"));
    assert_eq!(fake.requests(), Vec::<String>::new());
}

#[test]
fn env_values_reach_docker_and_stay_out_of_the_result() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, DIGEST, &[]);
    let dir = tempfile::tempdir().expect("a scratch folder");
    let path = dir.path().join("env");
    std::fs::write(&path, "# kept\n\nTOKEN=super-secret-value\n").expect("env");
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .expect("mode");
    let mut order = create_order(&fake, "running");
    order["env"] = json!(path.display().to_string());
    let result = container_ensure(&order);
    assert_eq!(result.as_ref().map_err(|failure| failure.code), Ok(&1));
    assert!(!format!("{result:?}").contains("super-secret-value"));
    assert!(fake
        .state
        .lock()
        .expect("state")
        .create_bodies
        .iter()
        .any(|body| body.contains("super-secret-value")));
    assert_eq!(ensure_code(&order), Ok(0));
    assert_eq!(creates(&fake).len(), 1);

    fake.change("web-1", |container| {
        container.env = vec!["TOKEN=other".to_owned()];
    });
    let mut again = create_order(&fake, "running");
    again["env"] = json!(path.display().to_string());
    assert_eq!(ensure_code(&again), Ok(1));
    assert_eq!(
        fake.state.lock().expect("state").containers["web-1"].env,
        ["TOKEN=super-secret-value"]
    );
}

#[test]
fn absent_refuses_an_in_use_image_with_two_repository_references() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, CONFIG, &[]);
    hold_image(&fake, "cache", DIGEST, CONFIG, &[]);
    fake.with("web-1", "abc123", "exited");
    fake.change("web-1", |container| container.image = CONFIG.to_owned());
    assert_eq!(image_code(&image_order(&fake, "absent")), Err("docker.image_in_use"));
    let state = fake.state.lock().expect("state");
    assert!(state.images.contains_key(&format!("redis@{DIGEST}")));
    assert!(state.images.contains_key(&format!("cache@{DIGEST}")));
    assert!(state.requests.iter().all(|request| !request.starts_with("DELETE /images/")));
    assert_eq!(state.containers["web-1"].status, "exited");
}

#[test]
fn create_sends_the_repository_digest_when_the_config_digest_differs() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, CONFIG, &[]);
    let reference = pinned_image();
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(1));
    let id = {
        let state = fake.state.lock().expect("state");
        let container = &state.containers["web-1"];
        assert_eq!(container.image, CONFIG);
        assert_eq!(container.config_image, reference);
        let body = &state.create_bodies[0];
        assert!(body.contains(&format!("\"Image\":\"{reference}\"")), "{body}");
        assert!(!body.contains(&format!("\"Image\":\"{DIGEST}\"")), "{body}");
        assert!(!body.contains(&format!("\"Image\":\"{CONFIG}\"")), "{body}");
        container.id.clone()
    };
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(0));
    assert_eq!(creates(&fake).len(), 1);
    assert_eq!(fake.state.lock().expect("state").containers["web-1"].id, id);
}

#[test]
fn a_volume_image_keeps_its_container_and_its_data() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, DIGEST, &["/var/lib/pg"]);
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(1));
    let (id, volume) = {
        let state = fake.state.lock().expect("state");
        let container = &state.containers["web-1"];
        let volume = container.mounts.iter().find(|mount| mount.target == "/var/lib/pg").expect("the anonymous volume").source.clone();
        (container.id.clone(), volume)
    };
    fake.state.lock().expect("state").named_volumes.get_mut(&volume).expect("volume").data = "kept-rows".to_owned();
    assert_eq!(ensure_code(&create_order(&fake, "running")), Ok(0));
    let state = fake.state.lock().expect("state");
    let container = &state.containers["web-1"];
    assert_eq!(container.id, id);
    assert_eq!(container.mounts.iter().find(|mount| mount.target == "/var/lib/pg").expect("mount").source, volume);
    assert_eq!(state.named_volumes[&volume].data, "kept-rows");
    assert_eq!(state.create_bodies.len(), 1);
}

#[test]
fn a_pull_error_keeps_a_secret_out_of_the_log_and_the_receipt() {
    let fake = Fake::new();
    let secret = "synthetic-secret-token";
    fake.state.lock().expect("state").pull_error = Some(format!("https://user:{secret}@registry.example/v2/redis/manifests/{DIGEST}"));
    let failure = image_ensure(&image_order(&fake, "present")).expect_err("a pull error");
    let log_line = format!("docker.image.ensure op failed: {} {}", failure.code, failure.detail);
    let receipt = format!("{{\"code\":\"{}\"}}", failure.code);
    assert_eq!(failure.code, "docker.pull_failed");
    assert_eq!(failure.detail, "the pull failed");
    assert!(!log_line.contains(secret), "{log_line}");
    assert!(!receipt.contains(secret), "{receipt}");
    assert!(!format!("{failure:?}").contains(secret));
    assert!(fake.state.lock().expect("state").images.is_empty());
}

fn rotate_env_file(path: &str) {
    // A different inode: writing the open file would change the descriptor's bytes too.
    let replacement = format!("{path}.next");
    std::fs::write(&replacement, "TOKEN=rotated-secret\n").expect("rotate");
    std::fs::set_permissions(&replacement, std::os::unix::fs::PermissionsExt::from_mode(0o644)).expect("mode");
    std::fs::rename(&replacement, path).expect("replace");
}

#[test]
fn an_env_file_rotated_after_validation_is_not_the_file_that_is_sent() {
    let fake = Fake::new();
    hold_image(&fake, "redis", DIGEST, DIGEST, &[]);
    let dir = tempfile::tempdir().expect("a scratch folder");
    let path = dir.path().join("env");
    std::fs::write(&path, "TOKEN=kept-value\n").expect("env");
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).expect("mode");
    super::create::on_env_validated(rotate_env_file);
    let mut order = create_order(&fake, "stopped");
    order["env"] = json!(path.display().to_string());
    assert_eq!(ensure_code(&order), Ok(1));
    assert!(super::create::env_was_rotated());
    let body = fake.state.lock().expect("state").create_bodies[0].clone();
    assert!(body.contains("TOKEN=kept-value"), "{body}");
    assert!(!body.contains("rotated-secret"), "{body}");
    assert_eq!(fake.state.lock().expect("state").containers["web-1"].env, ["TOKEN=kept-value"]);
}

fn running_with_layer(fake: &Fake) {
    hold_image(fake, "redis", DIGEST, DIGEST, &[]);
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| {
        container.image = OTHER_DIGEST.to_owned();
        container.layer = "existing-state".to_owned();
    });
}

#[test]
fn a_failed_create_keeps_the_running_container_and_its_layer() {
    let fake = Fake::new();
    running_with_layer(&fake);
    fake.state.lock().expect("state").fail_creates = 1;
    assert_eq!(ensure_code(&create_order(&fake, "running")), Err("docker.api_failed"));
    let state = fake.state.lock().expect("state");
    assert_eq!(state.containers.len(), 1);
    assert_eq!(state.containers["web-1"].id, "abc123");
    assert_eq!(state.containers["web-1"].status, "running");
    assert_eq!(state.containers["web-1"].layer, "existing-state");
    assert!(state.requests.iter().all(|request| !request.starts_with("DELETE")));
}

#[test]
fn a_failed_start_keeps_the_running_container_and_its_layer() {
    let fake = Fake::new();
    running_with_layer(&fake);
    fake.state.lock().expect("state").fail_starts = 1;
    assert_eq!(ensure_code(&create_order(&fake, "running")), Err("docker.api_failed"));
    let state = fake.state.lock().expect("state");
    assert_eq!(state.containers.len(), 1);
    assert_eq!(state.containers["web-1"].id, "abc123");
    assert_eq!(state.containers["web-1"].status, "running");
    assert_eq!(state.containers["web-1"].layer, "existing-state");
    assert!(state.requests.iter().all(|request| !request.contains("DELETE /containers/abc123")));
}

#[test]
fn an_accepted_start_that_exits_before_read_back_restores_the_original_container() {
    let fake = Fake::new();
    running_with_layer(&fake);
    // The first inspect still finds the running container. Docker accepts the replacement's start, and the read-back
    // then finds that process exited.
    fake.state.lock().expect("state").statuses = vec!["running", "exited"];
    let failure = container_ensure(&create_order(&fake, "running")).expect_err("exited read-back");
    assert_eq!(failure.code, "docker.readback_mismatch");
    assert_eq!(failure.detail, "web-1 is exited");
    let state = fake.state.lock().expect("state");
    assert_eq!(state.containers.len(), 1);
    let container = &state.containers["web-1"];
    assert_eq!(container.id, "abc123");
    assert_eq!(container.status, "running");
    assert_eq!(container.layer, "existing-state");
    assert!(state.requests.iter().any(|request| request == "POST /containers/made0001/start"));
    assert!(state.requests.iter().all(|request| !request.contains("DELETE /containers/abc123")));
}

#[test]
fn an_image_without_create_or_parity_is_still_refused() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let order = json!({"socket": fake.socket, "name": "web-1", "state": "running", "timeout_seconds": 3, "image": DIGEST});
    assert_eq!(ensure_code(&order), Err("docker.input_invalid"));
    assert_eq!(fake.requests(), Vec::<String>::new());
}

fn pull_order(fake: &Fake, image: &str) -> Value {
    json!({"socket": fake.socket, "image": image, "timeout_seconds": 3})
}

/// A pull with no Docker config file, so an anonymous one: the tests never read the host's own `/root/.docker`.
fn image_pull(order: &Value) -> Result<Value, crate::Failure> {
    let folder = tempfile::tempdir().expect("temp dir");
    crate::pull::pull_with_config(order, &folder.path().join("config.json"))
}

fn publish_tag(fake: &Fake, tag: &str, digest: &str) {
    fake.state.lock().expect("state").registry.insert(tag.to_owned(), digest.to_owned());
}

#[test]
fn a_tag_pull_answers_the_pinned_digest_and_a_moved_tag_pulls_again() {
    let fake = Fake::new();
    publish_tag(&fake, "redis:7", DIGEST);
    assert_eq!(image_pull(&pull_order(&fake, "redis:7")).unwrap(), json!({"changes": 1, "reference": format!("redis@{DIGEST}")}));
    assert_eq!(image_pull(&pull_order(&fake, "redis:7")).unwrap(), json!({"changes": 0, "reference": format!("redis@{DIGEST}")}));
    publish_tag(&fake, "redis:7", OTHER_DIGEST);
    assert_eq!(image_pull(&pull_order(&fake, "redis:7")).unwrap(), json!({"changes": 1, "reference": format!("redis@{OTHER_DIGEST}")}));
    assert_eq!(pulls(&fake).len(), 3, "every order asks the registry");
}

#[test]
fn a_digest_pull_answers_that_digest() {
    let fake = Fake::new();
    let pinned = format!("redis@{DIGEST}");
    assert_eq!(image_pull(&pull_order(&fake, &pinned)).unwrap(), json!({"changes": 1, "reference": pinned}));
}

#[test]
fn a_refused_pull_or_a_bad_reference_is_a_typed_error() {
    let fake = Fake::new();
    let code = |image: &str| image_pull(&pull_order(&fake, image)).map_err(|failure| failure.code);
    assert_eq!(code("redis:missing"), Err("docker.pull_failed"));
    for bad in ["redis:", "Redis:1", "redis@sha256:00", "../redis:1"] {
        assert_eq!(code(bad), Err("docker.input_invalid"), "{bad}");
    }
    assert!(image_pull(&json!({"socket": fake.socket, "image": "redis:7", "timeout_seconds": 3, "extra": 1})).is_err());
    assert!(fake.state.lock().expect("state").images.is_empty());
}

fn pull_with(fake: &Fake, image: &str, config: &str) -> Result<Value, &'static str> {
    let folder = tempfile::tempdir().expect("temp dir");
    let path = folder.path().join("config.json");
    std::fs::write(&path, config).expect("config");
    crate::pull::pull_with_config(&pull_order(fake, image), &path).map_err(|failure| failure.code)
}

fn registry_auth_of(header: &str) -> Value {
    use base64::Engine as _;
    serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE.decode(header).expect("base64")).expect("json")
}

#[test]
fn a_pull_sends_roots_stored_credential_for_the_image_registry_and_none_for_another() {
    use base64::Engine as _;
    let fake = Fake::new();
    publish_tag(&fake, "ghcr.io/acme/app:1", DIGEST);
    publish_tag(&fake, "redis:7", OTHER_DIGEST);
    let secret = base64::engine::general_purpose::STANDARD.encode("robot:synthetic-secret");
    let config = format!(r#"{{"auths": {{"ghcr.io": {{"auth": "{secret}"}}}}}}"#);
    assert!(pull_with(&fake, "ghcr.io/acme/app:1", &config).is_ok());
    assert!(pull_with(&fake, "redis:7", &config).is_ok());
    let sent = fake.state.lock().expect("state").pull_auth.clone();
    assert_eq!(registry_auth_of(sent[0].as_deref().expect("a credential")),
               json!({"username": "robot", "password": "synthetic-secret", "serveraddress": "ghcr.io"}));
    assert_eq!(sent[1], None, "Docker Hub has no stored credential");
}

#[test]
fn a_docker_hub_identity_token_is_sent_and_a_missing_config_pulls_anonymously() {
    let fake = Fake::new();
    publish_tag(&fake, "acme/app:1", DIGEST);
    let config = r#"{"auths": {"https://index.docker.io/v1/": {"identitytoken": "synthetic-token"}}}"#;
    assert!(pull_with(&fake, "acme/app:1", config).is_ok());
    let folder = tempfile::tempdir().expect("temp dir");
    assert!(crate::pull::pull_with_config(&pull_order(&fake, "acme/app:1"), &folder.path().join("missing.json")).is_ok());
    let sent = fake.state.lock().expect("state").pull_auth.clone();
    assert_eq!(registry_auth_of(sent[0].as_deref().expect("a token"))["identitytoken"], "synthetic-token");
    assert_eq!(sent[1], None);
}

#[test]
fn a_credential_kept_by_a_helper_or_store_or_unreadable_refuses_the_pull_without_leaking() {
    let fake = Fake::new();
    publish_tag(&fake, "ghcr.io/acme/app:1", DIGEST);
    let helper = r#"{"credHelpers": {"ghcr.io": "gcr"}}"#;
    let store = r#"{"auths": {"ghcr.io": {}}, "credsStore": "desktop"}"#;
    assert_eq!(pull_with(&fake, "ghcr.io/acme/app:1", helper), Err("docker.registry_auth_unsupported"));
    assert_eq!(pull_with(&fake, "ghcr.io/acme/app:1", store), Err("docker.registry_auth_unsupported"));
    assert_eq!(pull_with(&fake, "ghcr.io/acme/app:1", "not json"), Err("docker.registry_auth_invalid"));
    assert_eq!(pull_with(&fake, "ghcr.io/acme/app:1", r#"{"auths": {"ghcr.io": {"auth": "%%%"}}}"#), Err("docker.registry_auth_invalid"));
    assert!(fake.state.lock().expect("state").pull_auth.is_empty(), "no pull was sent");
    // A store with no entry for this registry leaves a public pull anonymous, as docker pull does.
    assert!(pull_with(&fake, "ghcr.io/acme/app:1", r#"{"credsStore": "desktop"}"#).is_ok());
    let folder = tempfile::tempdir().expect("temp dir");
    let path = folder.path().join("config.json");
    std::fs::write(&path, r#"{"auths": {"ghcr.io": {"auth": "cm9ib3Q6c3ludGhldGljLXNlY3JldA=="}}}"#).expect("config");
    fake.state.lock().expect("state").pull_error = Some("denied".to_owned());
    let failure = crate::pull::pull_with_config(&pull_order(&fake, "ghcr.io/acme/app:1"), &path).expect_err("refused");
    assert!(!format!("{failure:?}").contains("synthetic-secret") && !format!("{failure:?}").contains("cm9ib3Q6"));
}

#[test]
fn a_docker_hub_host_in_the_name_uses_the_hub_credential_and_its_helper_refusal() {
    let fake = Fake::new();
    publish_tag(&fake, "docker.io/acme/app:1", DIGEST);
    let token = r#"{"auths": {"https://index.docker.io/v1/": {"identitytoken": "synthetic-token"}}}"#;
    assert!(pull_with(&fake, "docker.io/acme/app:1", token).is_ok());
    let sent = fake.state.lock().expect("state").pull_auth.clone();
    let credential = registry_auth_of(sent[0].as_deref().expect("the Hub credential"));
    assert_eq!(credential["identitytoken"], "synthetic-token");
    assert_eq!(credential["serveraddress"], "https://index.docker.io/v1/");
    for name in ["index.docker.io/acme/app:1", "registry-1.docker.io/acme/app:1"] {
        assert_eq!(pull_with(&fake, name, r#"{"credHelpers": {"index.docker.io": "desktop"}}"#), Err("docker.registry_auth_unsupported"), "{name}");
    }
    assert_eq!(fake.state.lock().expect("state").pull_auth.len(), 1, "no refused pull was sent");
}

#[test]
fn unlabelled_absent_takes_an_older_orbit_volume_and_keeps_another_owners() {
    // No labels at all, or labels outside the order's keys: Orbit's older volume of the exact name goes.
    for labels in [Value::Null, json!({"owner": "else"})] {
        let fake = Fake::new();
        fake.keep_sentinel("data", "sentinel", "older", &labels);
        let mut order = fake.volume_order("absent");
        order["unlabelled"] = json!(true);
        assert_eq!(volume_code(&order), Ok(1), "{labels}");
        assert_eq!(fake.volume_data("data"), None, "{labels}");
        assert_eq!(volume_code(&order), Ok(0), "a repeat");
    }
    // One of the order's keys names another owner: it stays.
    for labels in [
        json!({"com.orbit.managed": "metrics"}),
        json!({"com.orbit.managed": "metrics", "com.orbit.metrics.volume": "other"}),
    ] {
        let fake = Fake::new();
        fake.keep_sentinel("data", "sentinel", "survives", &labels);
        let mut order = fake.volume_order("absent");
        order["unlabelled"] = json!(true);
        assert_eq!(volume_code(&order), Err("docker.volume_label_mismatch"), "{labels}");
        assert_eq!(fake.file("data", "sentinel").as_deref(), Some("survives"), "{labels}");
    }
    let fake = Fake::new();
    let mut order = fake.volume_order("present");
    order["unlabelled"] = json!(true);
    assert_eq!(volume_code(&order), Err("docker.input_invalid"));
}
