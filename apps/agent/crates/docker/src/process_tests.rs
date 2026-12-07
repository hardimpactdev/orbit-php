//! The Process replacement primitives against a small fake Docker Engine on a unix socket in a scratch folder.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{
    container_oneshot, container_owned_read, container_process_create, container_process_replace,
    container_rename, container_sweep,
};

const IMAGE: &str =
    "ghcr.io/plausible/community-edition@sha256:33e60bfb40f2df5da00f8753b76fad04f67dba3abe6d73eb516e440e3fb62985";

#[derive(Clone, Debug)]
struct Held {
    id: String,
    status: String,
    image: String,
    labels: BTreeMap<String, String>,
    exit_code: i64,
    /// How many reads find a started one-shot still running.
    runs_left: u32,
    body: Value,
}

#[derive(Default)]
struct State {
    containers: BTreeMap<String, Held>,
    requests: Vec<String>,
    next: u32,
    /// How many reads a one-shot stays running after its start.
    run_reads: u32,
    exit_code: i64,
    fail_start: bool,
    /// The repository digests an image inspect answers.
    digests: Vec<String>,
    pull_missing: bool,
}

struct Fake {
    _directory: tempfile::TempDir,
    socket: String,
    state: Arc<Mutex<State>>,
}

fn id(n: u32) -> String {
    format!("{n:064x}")
}

impl Fake {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("a scratch folder");
        let socket = directory.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).expect("the fake socket");
        let state = Arc::new(Mutex::new(State {
            next: 1,
            ..State::default()
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                serve(stream, &shared);
            }
        });
        Self {
            _directory: directory,
            socket: socket.display().to_string(),
            state,
        }
    }

    fn hold(&self, name: &str, status: &str, labels: &[(&str, &str)]) -> String {
        let mut state = self.state.lock().expect("state");
        let n = state.next;
        state.next += 1;
        let held = Held {
            id: id(n),
            status: status.to_owned(),
            image: IMAGE.to_owned(),
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            exit_code: 0,
            runs_left: 0,
            body: Value::Null,
        };
        state.containers.insert(name.to_owned(), held);
        id(n)
    }

    fn get(&self, name: &str) -> Option<Held> {
        self.state
            .lock()
            .expect("state")
            .containers
            .get(name)
            .cloned()
    }

    fn writes(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("state")
            .requests
            .iter()
            .filter(|r| !r.starts_with("GET"))
            .cloned()
            .collect()
    }

    fn process(&self) -> Value {
        json!({
            "socket": self.socket, "name": "orbit-process-12-plausible", "image": IMAGE,
            "command": ["/entrypoint.sh", "run"], "restart": "unless-stopped",
            "ports": ["10.6.0.7:8000:8000/tcp"], "mounts": [],
            "labels": {"orbit.managed": "true", "orbit.container.kind": "process", "orbit.process.id": "12", "orbit.process.spec": "abc"},
            "timeout_seconds": 5,
        })
    }

    fn oneshot(&self) -> Value {
        json!({
            "socket": self.socket, "name": "orbit-analytics-9-migrate", "image": IMAGE,
            "command": ["/entrypoint.sh", "db", "migrate"],
            "labels": {"orbit.analytics.operation": "9"}, "timeout_seconds": 2,
        })
    }
}

fn serve(stream: UnixStream, state: &Arc<Mutex<State>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("a clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header == "\r\n" || header.is_empty() {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let mut parts = line.split_whitespace();
    let (method, target) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or("").to_owned(),
    );
    let (status, answer) = route(state, method, &target, &body);
    let mut stream = stream;
    let text = answer.to_string();
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        )
        .as_bytes(),
    );
}

fn decode(text: &str) -> String {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap_or(b'?'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

fn query(target: &str, key: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{key}=")).map(decode))
}

#[expect(clippy::too_many_lines, reason = "one fake Docker Engine route table")]
fn route(state: &Arc<Mutex<State>>, method: &str, target: &str, body: &[u8]) -> (u16, Value) {
    let mut state = state.lock().expect("state");
    state.requests.push(format!("{method} {target}"));
    let path = target.split('?').next().unwrap_or("");
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["containers", "json"]) => {
            let list: Vec<Value> = state
                .containers
                .iter()
                .map(|(name, held)| json!({"Id": held.id, "Names": [format!("/{name}")], "State": held.status, "Labels": held.labels}))
                .collect();
            (200, json!(list))
        }
        ("GET", ["containers", selector, "json"]) => {
            let name = state
                .containers
                .get_key_value(*selector)
                .or_else(|| {
                    state
                        .containers
                        .iter()
                        .find(|(_, held)| held.id == *selector)
                })
                .map(|(name, _)| name.clone())
                .unwrap_or_default();
            let run_reads = state.run_reads;
            let exit_code = state.exit_code;
            let Some(held) = state.containers.get_mut(&name) else {
                return (404, json!({"message": "no such container"}));
            };
            if held.status == "running"
                && held.labels.contains_key("orbit.analytics.operation")
                && run_reads != u32::MAX
            {
                if held.runs_left == 0 || held.runs_left == u32::MAX {
                    held.status = "exited".into();
                    held.exit_code = exit_code;
                } else {
                    held.runs_left -= 1;
                }
            }
            (
                200,
                json!({
                    "Id": held.id, "Name": format!("/{name}"),
                    "State": {"Status": held.status, "StartedAt": "2026-12-06T00:00:00.1Z", "ExitCode": held.exit_code},
                    "Image": format!("sha256:{}", id(1)),
                    "HostConfig": held.body["HostConfig"],
                    "Config": {"Image": held.image, "Labels": held.labels, "Env": held.body["Env"],
                        "Cmd": held.body["Cmd"], "WorkingDir": held.body["WorkingDir"]},
                }),
            )
        }
        ("POST", ["containers", "create"]) => {
            let name = query(target, "name").unwrap_or_default();
            if state.containers.contains_key(&name) {
                return (409, json!({"message": "conflict"}));
            }
            let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let n = state.next;
            state.next += 1;
            let labels = request["Labels"]
                .as_object()
                .map(|l| {
                    l.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            let runs_left = state.run_reads;
            state.containers.insert(
                name,
                Held {
                    id: id(n),
                    status: "created".into(),
                    image: request["Image"].as_str().unwrap_or("").into(),
                    labels,
                    exit_code: 0,
                    runs_left,
                    body: request,
                },
            );
            (201, json!({"Id": id(n)}))
        }
        ("POST", ["containers", wanted, verb]) => {
            let fail_start = state.fail_start;
            let Some((name, held)) = state
                .containers
                .iter_mut()
                .find(|(_, held)| held.id == *wanted)
            else {
                return (404, json!({"message": "no such container"}));
            };
            match *verb {
                "start" if fail_start => (500, json!({"message": "refused"})),
                "start" => {
                    held.status = "running".into();
                    (204, Value::Null)
                }
                "stop" => {
                    held.status = "exited".into();
                    (204, Value::Null)
                }
                "rename" => {
                    let name = name.clone();
                    let to = query(target, "name").unwrap_or_default();
                    let held = state.containers.remove(&name).expect("held");
                    state.containers.insert(to, held);
                    (204, Value::Null)
                }
                _ => (404, Value::Null),
            }
        }
        ("DELETE", ["containers", wanted]) => {
            let found = state
                .containers
                .iter()
                .find(|(_, held)| held.id == *wanted)
                .map(|(name, _)| name.clone());
            match found {
                Some(name) => {
                    state.containers.remove(&name);
                    (204, Value::Null)
                }
                None => (404, Value::Null),
            }
        }
        ("POST", ["images", "create"]) => {
            if state.pull_missing {
                (
                    200,
                    json!({"error": "manifest unknown", "errorDetail": {"message": "manifest unknown"}}),
                )
            } else {
                (200, json!({"status": "Downloaded"}))
            }
        }
        ("GET", ["images", _, "json"]) => (
            200,
            json!({"Id": format!("sha256:{}", id(1)), "RepoDigests": state.digests}),
        ),
        _ => (404, Value::Null),
    }
}

#[test]
fn process_create_makes_and_starts_one_labelled_container_and_answers_its_run() {
    let fake = Fake::new();
    let env = vec!["SECRET_KEY_BASE=never-in-an-answer".to_owned()];
    let answer = container_process_create(&fake.process(), &env).expect("created");
    let held = fake.get("orbit-process-12-plausible").expect("present");
    assert_eq!(held.status, "running");
    assert_eq!(
        answer,
        json!({"id": held.id, "started_at": "2026-12-06T00:00:00.1Z", "status": "running"})
    );
    assert_eq!(held.body["Env"], json!(env));
    assert_eq!(held.body["Cmd"], json!(["/entrypoint.sh", "run"]));
    assert_eq!(
        held.body["HostConfig"]["PortBindings"],
        json!({"8000/tcp": [{"HostIp": "10.6.0.7", "HostPort": "8000"}]})
    );
    assert_eq!(
        held.body["HostConfig"]["RestartPolicy"]["Name"],
        "unless-stopped"
    );
    assert!(!answer.to_string().contains("never"));
    // A repeat adopts its own container and makes no second one.
    let again = container_process_create(&fake.process(), &env).expect("adopted");
    assert_eq!(again, answer);
    assert_eq!(
        fake.writes()
            .iter()
            .filter(|w| w.contains("/containers/create"))
            .count(),
        1
    );
}

#[test]
fn process_update_replaces_the_legacy_label_once_without_removing_named_volumes() {
    let fake = Fake::new();
    let mut order = fake.process();
    let name = order["name"].as_str().unwrap().to_owned();
    let old = fake.hold(
        &name,
        "running",
        &[
            ("orbit.process.id", "12"),
            ("orbit.process.spec", "legacy-sha"),
        ],
    );
    order["running"] = json!(true);
    order["owner_label"] = json!("orbit.process.id");
    order["mounts"] = json!([{"source": "retained-data", "target": "/srv"}]);
    let env = vec!["PRIVATE=fixture".to_owned()];
    let answer = container_process_replace(&order, &env).expect("replacement");
    let new = answer["id"].as_str().unwrap();
    assert_ne!(new, old);
    assert_eq!(fake.get(&name).unwrap().labels["orbit.process.spec"], "abc");
    assert_eq!(
        fake.get(&name).unwrap().body["HostConfig"]["Mounts"][0]["Source"],
        "retained-data"
    );
    assert!(!answer.to_string().contains("PRIVATE"));
    assert!(fake
        .writes()
        .iter()
        .any(|request| request.starts_with(&format!("DELETE /containers/{old}?v=false"))));
    let writes = fake.writes();
    assert_eq!(container_process_replace(&order, &env).unwrap(), answer);
    assert_eq!(fake.writes(), writes);
}

#[test]
fn process_update_preserves_a_foreign_container_and_does_not_start_a_stopped_definition() {
    let fake = Fake::new();
    let mut order = fake.process();
    order["running"] = json!(false);
    order["owner_label"] = json!("orbit.process.id");
    let name = order["name"].as_str().unwrap().to_owned();
    let answer = container_process_replace(&order, &[]).expect("stopped definition");
    assert_eq!(fake.get(&name).unwrap().status, "created");
    assert!(!fake
        .writes()
        .iter()
        .any(|request| request.ends_with("/start")));

    let foreign = fake.hold(&name, "running", &[("orbit.process.id", "5")]);
    let writes = fake.writes();
    assert_eq!(
        container_process_replace(&order, &[]).unwrap_err().code,
        "docker.container_exists"
    );
    assert_eq!(fake.get(&name).unwrap().id, foreign);
    assert_ne!(answer["id"], foreign);
    assert_eq!(fake.writes(), writes);
}

#[test]
fn process_create_refuses_a_foreign_container_and_removes_its_own_failed_start() {
    let fake = Fake::new();
    fake.hold(
        "orbit-process-12-plausible",
        "running",
        &[("orbit.managed", "true")],
    );
    let refused = container_process_create(&fake.process(), &[]).expect_err("foreign");
    assert_eq!(refused.code, "docker.container_exists");
    let fake = Fake::new();
    fake.state.lock().expect("state").fail_start = true;
    let failed = container_process_create(&fake.process(), &[]).expect_err("start refused");
    assert_eq!(failed.code, "docker.api_failed");
    assert!(
        fake.get("orbit-process-12-plausible").is_none(),
        "its own container is removed again"
    );
}

#[test]
fn process_create_refuses_bad_shapes() {
    let fake = Fake::new();
    for (key, value) in [
        ("image", json!("ghcr.io/plausible/community-edition:v3.2.2")),
        ("ports", json!(["8000"])),
        ("restart", json!("sometimes")),
        ("labels", json!({})),
        ("name", json!("a/b")),
    ] {
        let mut order = fake.process();
        order[key] = value;
        assert_eq!(
            container_process_create(&order, &[]).expect_err(key).code,
            "docker.input_invalid",
            "{key}"
        );
    }
    let bad_env = vec!["1BAD=x".to_owned()];
    assert_eq!(
        container_process_create(&fake.process(), &bad_env)
            .expect_err("env")
            .code,
        "docker.input_invalid"
    );
}

#[test]
fn oneshot_answers_only_the_exit_code_and_removes_its_run() {
    let fake = Fake::new();
    fake.state.lock().expect("state").run_reads = 2;
    let answer = container_oneshot(
        &fake.oneshot(),
        &["DATABASE_URL=postgres://secret".to_owned()],
    )
    .expect("ran");
    assert_eq!(answer, json!({"exit_code": 0}));
    assert!(fake.get("orbit-analytics-9-migrate").is_none());
    let fake = Fake::new();
    fake.state.lock().expect("state").exit_code = 3;
    assert_eq!(
        container_oneshot(&fake.oneshot(), &[]).expect("ran"),
        json!({"exit_code": 3})
    );
}

#[test]
fn oneshot_leaves_a_run_that_outlives_its_budget_and_a_repeat_adopts_it() {
    let fake = Fake::new();
    fake.state.lock().expect("state").run_reads = u32::MAX;
    let late = container_oneshot(&fake.oneshot(), &[]).expect_err("still running");
    assert_eq!(late.code, "docker.oneshot_running");
    let held = fake.get("orbit-analytics-9-migrate").expect("left running");
    assert_eq!(held.status, "running");
    assert!(
        !fake
            .writes()
            .iter()
            .any(|w| w.contains("/stop") || w.starts_with("DELETE")),
        "never stopped"
    );
    // The resend adopts the same run by name and label, and waits for it.
    fake.state.lock().expect("state").run_reads = 0;
    assert_eq!(
        container_oneshot(&fake.oneshot(), &[]).expect("adopted"),
        json!({"exit_code": 0})
    );
    assert_eq!(
        fake.writes()
            .iter()
            .filter(|w| w.contains("/containers/create"))
            .count(),
        1
    );
}

#[test]
fn oneshot_refuses_a_container_of_that_name_without_its_labels() {
    let fake = Fake::new();
    fake.hold(
        "orbit-analytics-9-migrate",
        "exited",
        &[("orbit.analytics.operation", "8")],
    );
    assert_eq!(
        container_oneshot(&fake.oneshot(), &[])
            .expect_err("foreign")
            .code,
        "docker.container_exists"
    );
}

#[test]
fn rename_moves_by_id_and_a_repeat_or_a_restore_that_never_moved_changes_nothing() {
    let fake = Fake::new();
    let main = fake.hold("orbit-process-12-plausible", "running", &[]);
    let aside = json!({"socket": fake.socket, "from": "orbit-process-12-plausible", "to": "orbit-process-12-plausible-previous",
        "expected_id": main, "stop": true, "timeout_seconds": 5});
    assert_eq!(container_rename(&aside).expect("moved"), 2);
    assert_eq!(
        fake.get("orbit-process-12-plausible-previous")
            .expect("aside")
            .status,
        "exited"
    );
    assert_eq!(container_rename(&aside).expect("repeat"), 0);
    let back = json!({"socket": fake.socket, "from": "orbit-process-12-plausible-previous", "to": "orbit-process-12-plausible",
        "expected_id": main, "start": true, "timeout_seconds": 5});
    assert_eq!(container_rename(&back).expect("restored"), 2);
    assert_eq!(
        fake.get("orbit-process-12-plausible").expect("back").status,
        "running"
    );
    // A restore after a stop-aside that never happened finds the container where it is and only checks its state.
    assert_eq!(container_rename(&back).expect("nothing to do"), 0);
}

#[test]
fn rename_refuses_another_container_on_either_name() {
    let fake = Fake::new();
    let main = fake.hold("orbit-process-12-plausible", "running", &[]);
    let other = fake.hold("orbit-process-12-plausible-previous", "exited", &[]);
    let order = json!({"socket": fake.socket, "from": "orbit-process-12-plausible", "to": "orbit-process-12-plausible-previous",
        "expected_id": main, "timeout_seconds": 5});
    assert_eq!(
        container_rename(&order).expect_err("taken").code,
        "docker.container_exists"
    );
    let mut wrong = order;
    wrong["expected_id"] = json!(id(99));
    assert_eq!(
        container_rename(&wrong).expect_err("mismatch").code,
        "docker.container_id_mismatch"
    );
    let _ = other;
}

#[test]
fn sweep_removes_only_stopped_runs_of_other_operations() {
    let fake = Fake::new();
    fake.hold(
        "orbit-analytics-7-migrate",
        "exited",
        &[("orbit.analytics.operation", "7")],
    );
    fake.hold(
        "orbit-analytics-8-migrate",
        "running",
        &[("orbit.analytics.operation", "8")],
    );
    fake.hold(
        "orbit-analytics-9-createdb",
        "exited",
        &[("orbit.analytics.operation", "9")],
    );
    fake.hold("unrelated", "exited", &[("orbit.analytics.operation", "7")]);
    let order = json!({"socket": fake.socket, "prefix": "orbit-analytics-", "label": "orbit.analytics.operation", "keep": "9",
        "timeout_seconds": 5});
    assert_eq!(container_sweep(&order).expect("swept"), 1);
    assert!(fake.get("orbit-analytics-7-migrate").is_none());
    assert!(
        fake.get("orbit-analytics-8-migrate").is_some(),
        "a running one stays"
    );
    assert!(
        fake.get("orbit-analytics-9-createdb").is_some(),
        "the current Operation's stays"
    );
    assert!(fake.get("unrelated").is_some(), "another name stays");
}

#[test]
fn owned_read_lists_the_one_shots_with_their_owner_and_state_and_changes_nothing() {
    let fake = Fake::new();
    fake.hold(
        "orbit-analytics-7-migrate",
        "running",
        &[("orbit.analytics.operation", "7")],
    );
    fake.hold(
        "orbit-analytics-8-createdb",
        "exited",
        &[("orbit.analytics.operation", "8")],
    );
    fake.hold(
        "unrelated",
        "running",
        &[("orbit.analytics.operation", "9")],
    );
    let order = json!({"socket": fake.socket, "prefix": "orbit-analytics-", "label": "orbit.analytics.operation",
        "timeout_seconds": 5});
    assert_eq!(
        container_owned_read(&order).expect("read"),
        json!({"containers": [
            {"name": "orbit-analytics-7-migrate", "owner": "7", "status": "running"},
            {"name": "orbit-analytics-8-createdb", "owner": "8", "status": "exited"},
        ]})
    );
    assert!(fake.writes().is_empty(), "a read changes nothing");
}

#[test]
fn ports_parse_as_docker_run_publish_reads_them() {
    assert_eq!(
        super::port("10.6.0.7:8000:8000/tcp").map(|p| p.0),
        Some("8000/tcp".to_owned())
    );
    assert_eq!(
        super::port("8080:80").map(|p| p.0),
        Some("80/tcp".to_owned())
    );
    for bad in ["8000", "a:8000:8000", "1:2:3:4", "0:80", "80:80/sctp"] {
        assert!(super::port(bad).is_none(), "{bad}");
    }
}
