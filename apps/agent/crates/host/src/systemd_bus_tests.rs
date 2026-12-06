//! The host's systemd reads over D-Bus ([`crate::systemd_bus`]): the argv shapes it answers, the formatting layer, and whole
//! reads against a fake systemd on a scratch socket that answers `LoadUnit`, `GetAll` (empty interface name) and
//! `ListUnitsFiltered` from a table of units: a timer, a socket, a template instance, a failed service, a unit with no
//! invocation and a not-found stub. No process runs.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::systemd_bus::{format_property, list, show, timestamp, JobMode, Print, Request, SystemdBus, Verb};
use crate::{strings, UnitBus as _};

fn owned(value: &Value<'_>) -> OwnedValue {
    value.try_to_owned().expect("an owned value")
}

fn props(entries: Vec<(&str, Value<'_>)>) -> HashMap<String, OwnedValue> {
    entries.into_iter().map(|(name, value)| (name.to_owned(), owned(&value))).collect()
}

/// One row of `ListUnitsFiltered`: name, description, load, active, sub, following, path, job id, job type and job path.
type ListedUnit = (String, String, String, String, String, String, OwnedObjectPath, u32, String, OwnedObjectPath);

fn job(id: u32) -> Value<'static> {
    Value::from((id, ObjectPath::try_from("/org/freedesktop/systemd1/job/7").expect("path")))
}

const INVOCATION: [u8; 16] = [0x0f, 0x1e, 0x2d, 0x3c, 0x4b, 0x5a, 0x69, 0x78, 0x87, 0x96, 0xa5, 0xb4, 0xc3, 0xd2, 0xe1, 0xf0];

/// The fake systemd's units, by name, each with the properties `GetAll` answers.
fn units() -> HashMap<String, HashMap<String, OwnedValue>> {
    let mut units = HashMap::new();
    units.insert("web.service".to_owned(), props(vec![
        ("Id", Value::from("web.service")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("active")),
        ("SubState", Value::from("running")), ("UnitFileState", Value::from("enabled")),
        ("InvocationID", Value::from(INVOCATION.to_vec())), ("Job", job(0)), ("Result", Value::from("success")),
        ("FragmentPath", Value::from("/etc/systemd/system/web.service")),
        ("DropInPaths", Value::from(vec!["/etc/systemd/system/web.service.d/a.conf", "/run/systemd/system/web.service.d/b.conf"])),
        ("NRestarts", Value::from(3_u32)), ("MainPID", Value::from(4242_u32)), ("ControlPID", Value::from(0_u32)),
        ("ControlGroup", Value::from("/system.slice/web.service")), ("ExecMainCode", Value::from(0_i32)),
        ("ActiveEnterTimestampMonotonic", Value::from(123_456_789_u64)),
        ("ExecMainStatus", Value::from(0_i32)), ("Transient", Value::from(false)), ("Description", Value::from("Web")),
    ]));
    units.insert("backup.timer".to_owned(), props(vec![
        ("Id", Value::from("backup.timer")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("active")),
        ("SubState", Value::from("waiting")), ("UnitFileState", Value::from("enabled")),
        ("NextElapseUSecRealtime", Value::from(1_765_000_000_000_000_u64)), ("InvocationID", Value::from(Vec::<u8>::new())),
    ]));
    units.insert("app.socket".to_owned(), props(vec![
        ("Id", Value::from("app.socket")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("active")),
        ("SubState", Value::from("listening")), ("UnitFileState", Value::from("enabled")), ("Job", job(0)),
        ("InvocationID", Value::from(Vec::<u8>::new())), ("Result", Value::from("success")),
        ("FragmentPath", Value::from("/etc/systemd/system/app.socket")), ("DropInPaths", Value::from(Vec::<&str>::new())),
        ("Listen", Value::from(vec![("Stream".to_owned(), "/run/app.sock".to_owned()), ("Stream".to_owned(), "127.0.0.1:8080".to_owned())])),
    ]));
    units.insert("getty@tty1.service".to_owned(), props(vec![
        ("Id", Value::from("getty@tty1.service")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("activating")),
        ("SubState", Value::from("start")), ("UnitFileState", Value::from("enabled")),
        ("InvocationID", Value::from(INVOCATION.to_vec())), ("Job", job(12)),
    ]));
    units.insert("broken.service".to_owned(), props(vec![
        ("Id", Value::from("broken.service")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("failed")),
        ("SubState", Value::from("failed")), ("UnitFileState", Value::from("disabled")), ("Result", Value::from("exit-code")),
        ("NRestarts", Value::from(5_u32)), ("ExecMainCode", Value::from(1_i32)), ("ExecMainStatus", Value::from(2_i32)),
        ("InvocationID", Value::from(INVOCATION.to_vec())), ("Description", Value::from("Broken thing")),
    ]));
    units.insert("zz-broken.service".to_owned(), props(vec![
        ("Id", Value::from("zz-broken.service")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("failed")),
        ("SubState", Value::from("failed")), ("Description", Value::from("Also broken")),
    ]));
    units.insert("alias-broken.service".to_owned(), props(vec![
        ("Id", Value::from("alias-broken.service")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("failed")),
        ("SubState", Value::from("failed")), ("Description", Value::from("Broken thing")), ("Following", Value::from("broken.service")),
    ]));

    units.insert("idle.service".to_owned(), props(vec![
        ("Id", Value::from("idle.service")), ("LoadState", Value::from("loaded")), ("ActiveState", Value::from("inactive")),
        ("SubState", Value::from("dead")), ("UnitFileState", Value::from("static")), ("InvocationID", Value::from(Vec::<u8>::new())),
        ("Job", job(0)), ("NRestarts", Value::from(0_u32)), ("ExecMainExitTimestampMonotonic", Value::from(0_u64)),
    ]));
    units
}

/// A not-found stub, as `LoadUnit` of an unknown name gives one.
fn stub(name: &str) -> HashMap<String, OwnedValue> {
    props(vec![
        ("Id", Value::from(name.to_owned())), ("LoadState", Value::from("not-found")), ("ActiveState", Value::from("inactive")),
        ("SubState", Value::from("dead")), ("UnitFileState", Value::from("")), ("InvocationID", Value::from(Vec::<u8>::new())),
        ("Job", job(0)), ("Result", Value::from("success")), ("NRestarts", Value::from(0_u32)),
    ])
}

fn unit_path(name: &str) -> String {
    let escaped: String = name.bytes().map(|byte| if byte.is_ascii_alphanumeric() { char::from(byte).to_string() } else { format!("_{byte:02x}") }).collect();
    format!("/org/freedesktop/systemd1/unit/{escaped}")
}

/// How the fake answers.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Answer,
    Silent,
}

/// A fake systemd on a scratch socket. Each connection is served on its own task until it closes.
struct Fake {
    _dir: tempfile::TempDir,
    address: String,
    /// The manager calls each connection made, in order.
    calls: Arc<std::sync::Mutex<Vec<String>>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Fake {
    fn start(mode: Mode) -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("private");
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
        let listener = runtime.block_on(async { tokio::net::UnixListener::bind(&socket) }).expect("bind");
        let table = Arc::new(units());
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&calls);
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let table = Arc::clone(&table);
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let _ = serve(stream, table, mode, log).await;
                });
            }
        });
        Self { address: format!("unix:path={}", socket.display()), _dir: dir, calls, runtime: Some(runtime) }
    }

    fn bus(&self) -> SystemdBus {
        SystemdBus::at(&self.address)
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[expect(clippy::too_many_lines, reason = "one match answers every manager call the fake serves, each arm a few lines")]
async fn serve(
    stream: tokio::net::UnixStream,
    table: Arc<HashMap<String, HashMap<String, OwnedValue>>>,
    mode: Mode,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
) -> zbus::Result<()> {
    let connection = zbus::connection::Builder::unix_stream(stream).server(zbus::Guid::generate())?.p2p().build().await?;
    let mut messages = zbus::MessageStream::from(&connection);
    let mut jobs = 0_u32;
    while let Some(Ok(message)) = messages.next().await {
        let header = message.header();
        if header.message_type() != zbus::message::Type::MethodCall || mode == Mode::Silent {
            continue;
        }
        let path = header.path().map(|path| path.as_str().to_owned()).unwrap_or_default();
        let member = header.member().map(|member| member.as_str().to_owned()).unwrap_or_default();
        match (path.as_str(), member.as_str()) {
            // The bus's own greeting: the reads connect to the system bus as a client.
            ("/org/freedesktop/DBus", "Hello") => connection.reply(&header, &":1.42").await?,
            ("/org/freedesktop/systemd1", "LoadUnit") => {
                let (name,): (String,) = message.body().deserialize()?;
                if name.contains('/') || !name.contains('.') {
                    connection.reply_dbus_error(&header, zbus::fdo::Error::InvalidArgs(format!("Unit name {name} is not valid."))).await?;
                } else {
                    let path = OwnedObjectPath::try_from(unit_path(&name)).expect("path");
                    connection.reply(&header, &path).await?;
                }
            }
            ("/org/freedesktop/systemd1", "ListUnitsFiltered") => {
                let (states,): (Vec<String>,) = message.body().deserialize()?;
                let none = OwnedObjectPath::try_from("/").expect("path");
                let mut listed: Vec<ListedUnit> = Vec::new();
                let mut names: Vec<&String> = table.keys().collect();
                names.sort(); // Listed in reverse name order, so the read must sort.
                names.reverse();
                for name in names {
                    let get = |key: &str| table[name].get(key).and_then(|value| <&str>::try_from(&**value).ok().map(str::to_owned)).unwrap_or_default();
                    if states.contains(&get("ActiveState")) {
                        listed.push((name.clone(), get("Description"), get("LoadState"), get("ActiveState"), get("SubState"), get("Following"),
                            OwnedObjectPath::try_from(unit_path(name)).expect("path"), 0, String::new(), none.clone()));
                    }
                }
                connection.reply(&header, &listed).await?;
            }
            (unit, "GetAll") => {
                let (interface,): (String,) = message.body().deserialize()?;
                assert!(interface.is_empty(), "GetAll reads every interface, so its interface name is empty");
                let name = table.keys().find(|name| unit_path(name) == unit).cloned();
                let all = match name {
                    Some(name) => table[&name].iter().map(|(key, value)| (key.clone(), value.try_clone().expect("clone"))).collect(),
                    None => stub("unknown.service"),
                };
                connection.reply(&header, &all).await?;
            }
            ("/org/freedesktop/DBus", "AddMatch" | "RemoveMatch") | ("/org/freedesktop/systemd1", "Subscribe") => {
                calls.lock().expect("calls").push(member.clone());
                connection.reply(&header, &()).await?;
            }
            ("/org/freedesktop/systemd1", "StartUnit" | "StopUnit" | "RestartUnit" | "TryRestartUnit" | "ReloadUnit") => {
                let (name, mode): (String, String) = message.body().deserialize()?;
                calls.lock().expect("calls").push(format!("{member} {name} {mode}"));
                jobs += 1;
                let job = OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/job/{jobs}")).expect("path");
                let result = match name.as_str() {
                    "broken.service" => "failed",
                    "dependent.service" => "dependency",
                    "idle.service" if member == "TryRestartUnit" => "skipped",
                    _ => "done",
                };
                // A flood of signals the call does not wait for: other jobs' ends and unit property changes.
                for other in 0..300_u32 {
                    let elsewhere = OwnedObjectPath::try_from(format!("/org/freedesktop/systemd1/job/{}", 100_000 + other)).expect("path");
                    connection.emit_signal(None::<&str>, "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "JobRemoved",
                        &(100_000 + other, &elsewhere, "other.service", "done")).await?;
                    connection.emit_signal(None::<&str>, unit_path(&name).as_str(), "org.freedesktop.DBus.Properties", "PropertiesChanged",
                        &("org.freedesktop.systemd1.Unit", HashMap::<String, OwnedValue>::new(), Vec::<String>::new())).await?;
                }
                // A job may end before the call answers: the signal must already be read, not lost.
                if name == "early.service" {
                    connection.emit_signal(None::<&str>, "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "JobRemoved",
                        &(jobs, &job, name.as_str(), result)).await?;
                    connection.reply(&header, &job).await?;
                } else {
                    connection.reply(&header, &job).await?;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    connection.emit_signal(None::<&str>, "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "JobRemoved",
                        &(jobs, &job, name.as_str(), result)).await?;
                }
            }
            ("/org/freedesktop/systemd1", "ResetFailedUnit" | "Reload" | "KillUnit" | "EnableUnitFiles" | "DisableUnitFiles") => {
                let detail = match member.as_str() {
                    "ResetFailedUnit" => format!("ResetFailedUnit {}", message.body().deserialize::<(String,)>()?.0),
                    "KillUnit" => {
                        let (name, who, signal): (String, String, i32) = message.body().deserialize()?;
                        format!("KillUnit {name} {who} {signal}")
                    }
                    "EnableUnitFiles" => {
                        let (names, runtime, force): (Vec<String>, bool, bool) = message.body().deserialize()?;
                        format!("EnableUnitFiles {} {runtime} {force}", names.join(","))
                    }
                    "DisableUnitFiles" => {
                        let (names, runtime): (Vec<String>, bool) = message.body().deserialize()?;
                        format!("DisableUnitFiles {} {runtime}", names.join(","))
                    }
                    _ => member.clone(),
                };
                calls.lock().expect("calls").push(detail);
                match member.as_str() {
                    "EnableUnitFiles" => connection.reply(&header, &(true, Vec::<(String, String, String)>::new())).await?,
                    "DisableUnitFiles" => connection.reply(&header, &Vec::<(String, String, String)>::new()).await?,
                    _ => connection.reply(&header, &()).await?,
                }
            }
            ("/org/freedesktop/systemd1", "ListUnits") => {
                let none = OwnedObjectPath::try_from("/").expect("path");
                let mut listed: Vec<ListedUnit> = Vec::new();
                for name in table.keys() {
                    let path = OwnedObjectPath::try_from(unit_path(name)).expect("path");
                    let active = table[name].get("ActiveState").and_then(|value| <&str>::try_from(&**value).ok()).unwrap_or("inactive").to_owned();
                    listed.push((name.clone(), String::new(), "loaded".into(), active.clone(), "running".into(), String::new(), path.clone(), 0, String::new(), none.clone()));
                    // An alias row of the same unit: the same object path.
                    listed.push((format!("alias-of-{name}"), String::new(), "loaded".into(), active, "running".into(), String::new(), path, 0, String::new(), none.clone()));
                }
                // An inactive unit with a pending job still shows, as in `systemctl list-units`.
                let queued = OwnedObjectPath::try_from(unit_path("queued.service")).expect("path");
                listed.push(("queued.service".into(), String::new(), "loaded".into(), "inactive".into(), "dead".into(), String::new(), queued, 7, "start".into(), none.clone()));
                // A follower: an active device unit with its own path that follows another unit. `systemctl show '*'` hides it.
                let follower = OwnedObjectPath::try_from(unit_path("dev-follower.device")).expect("path");
                listed.push(("dev-follower.device".into(), String::new(), "loaded".into(), "active".into(), "plugged".into(), "sys-devices-follower.device".into(), follower, 0, String::new(), none.clone()));
                connection.reply(&header, &listed).await?;
            }
            (unit, "Get") => {
                let (_, property): (String, String) = message.body().deserialize()?;
                let name = table.keys().find(|name| unit_path(name) == unit).cloned()
                    .or_else(|| ["queued.service", "dev-follower.device"].into_iter().find(|name| unit_path(name) == unit).map(str::to_owned))
                    .unwrap_or_default();
                let value = match property.as_str() {
                    "Id" => owned(&Value::from(name.clone())),
                    "NeedDaemonReload" => owned(&Value::from(name == "web.service")),
                    _ => owned(&Value::from("")),
                };
                connection.reply(&header, &value).await?;
            }
            _ => connection.reply_dbus_error(&header, zbus::fdo::Error::UnknownMethod(member)).await?,
        }
    }
    Ok(())
}

fn show_argv(properties: &[&str], unit: &str) -> Vec<String> {
    let mut argv = strings(&["/usr/bin/systemctl", "show"]);
    argv.extend(properties.iter().map(|property| (*property).to_owned()));
    argv.extend(strings(&["--", unit]));
    argv
}

fn text(fake: &Fake, argv: &[String]) -> (Option<i32>, String, String) {
    let exit = fake.bus().systemctl(argv, Duration::from_secs(5)).expect("a known read");
    (exit.code, String::from_utf8(exit.stdout).expect("utf-8"), String::from_utf8(exit.stderr).expect("utf-8"))
}

#[test]
fn the_read_shapes_the_host_names_parse_and_any_other_argv_is_refused() {
    let shown = Request::parse(&show_argv(&["--property=LoadState", "--property=ActiveState,SubState"], "web.service")).expect("show");
    assert_eq!(shown, Request::Show { unit: "web.service".into(), properties: strings(&["LoadState", "ActiveState", "SubState"]), value: false });
    let value = Request::parse(&show_argv(&["--property=InvocationID", "--value"], "web.service")).expect("value");
    assert_eq!(value, Request::Show { unit: "web.service".into(), properties: strings(&["InvocationID"]), value: true });
    assert!(Request::parse(&show_argv(&["--all", "--property=LoadState"], "x.service")).is_ok());
    let listed = strings(&["/usr/bin/systemctl", "--system", "list-units", "--state=failed", "--plain", "--full", "--no-legend", "--no-pager"]);
    assert_eq!(Request::parse(&listed).expect("list"), Request::ListUnits { state: "failed".into() });
    let plain = Request::parse(&strings(&["/usr/bin/systemctl", "show", "--property=LoadState", "web.service"])).expect("no --");
    assert_eq!(plain, Request::Show { unit: "web.service".into(), properties: strings(&["LoadState"]), value: false });
    let loaded = strings(&["/usr/bin/systemctl", "show", "--property=Id", "--property=NeedDaemonReload", "--", "*"]);
    assert_eq!(Request::parse(&loaded).expect("loaded"), Request::ShowLoaded);
    assert_eq!(Request::parse(&strings(&["/usr/bin/systemctl", "daemon-reload"])).expect("reload"), Request::DaemonReload);
    let unit = |verb, wait, mode| Request::Unit { unit: "web.service".into(), verb, wait, mode };
    for (argv, wanted) in [
        (vec!["start", "--", "web.service"], unit(Verb::Start, true, JobMode::Replace)),
        (vec!["start", "--no-block", "web.service"], unit(Verb::Start, false, JobMode::Replace)),
        (vec!["stop", "--job-mode=fail", "--", "web.service"], unit(Verb::Stop, true, JobMode::Fail)),
        (vec!["try-restart", "--", "web.service"], unit(Verb::TryRestart, true, JobMode::Replace)),
        (vec!["restart", "--no-block", "--", "web.service"], unit(Verb::Restart, false, JobMode::Replace)),
        (vec!["reload", "web.service"], unit(Verb::Reload, true, JobMode::Replace)),
        (vec!["reset-failed", "web.service"], unit(Verb::ResetFailed, true, JobMode::Replace)),
        (vec!["enable", "--", "web.service"], unit(Verb::Enable, true, JobMode::Replace)),
        (vec!["disable", "web.service"], unit(Verb::Disable, true, JobMode::Replace)),
    ] {
        let argv = [vec!["/usr/bin/systemctl"], argv].concat();
        assert_eq!(Request::parse(&strings(&argv)).expect("a write"), wanted, "{argv:?}");
    }
    let kill = strings(&["/usr/bin/systemctl", "kill", "--kill-who=main", "--signal=SIGHUP", "--", "web.service"]);
    assert_eq!(Request::parse(&kill).expect("kill"), Request::Kill { unit: "web.service".into(), signal: libc::SIGHUP });
    for argv in [
        strings(&["/usr/bin/systemctl", "show", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "show", "--property=LoadState", "--plain", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "show", "--property=LoadState", "--", "*"]),
        strings(&["/usr/bin/systemctl", "enable", "--no-block", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "start", "--now", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "start", "--", "-web.service"]),
        strings(&["/usr/bin/systemctl", "kill", "--signal=SIGHUP", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "kill", "--kill-who=main", "--signal=SIGWINCH", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "reboot"]),
        strings(&["/usr/bin/systemctl", "mask", "--", "web.service"]),
        strings(&["/usr/bin/systemctl", "--system", "list-units", "--state=", "--plain", "--full", "--no-legend", "--no-pager"]),
        strings(&["systemctl", "show", "--property=LoadState", "--", "web.service"]),
    ] {
        assert!(Request::parse(&argv).is_err(), "{argv:?}");
    }
}

#[test]
fn each_value_prints_as_systemctl_prints_it() {
    let cases: Vec<(&str, Value<'_>, Vec<&str>)> = vec![
        ("LoadState", Value::from("loaded"), vec!["loaded"]),
        ("Transient", Value::from(true), vec!["yes"]),
        ("NeedDaemonReload", Value::from(false), vec!["no"]),
        ("NRestarts", Value::from(7_u32), vec!["7"]),
        ("ExecMainStatus", Value::from(-1_i32), vec!["-1"]),
        ("ExecMainExitTimestampMonotonic", Value::from(123_456_u64), vec!["123456"]),
        ("InvocationID", Value::from(INVOCATION.to_vec()), vec!["0f1e2d3c4b5a69788796a5b4c3d2e1f0"]),
        ("InvocationID", Value::from(Vec::<u8>::new()), vec![""]),
        ("Job", job(0), vec![""]),
        ("Job", job(42), vec!["42"]),
        ("DropInPaths", Value::from(vec!["/a.conf", "/b.conf"]), vec!["/a.conf /b.conf"]),
        ("DropInPaths", Value::from(Vec::<&str>::new()), vec![""]),
        ("Listen", Value::from(vec![("Stream".to_owned(), "/run/a.sock".to_owned()), ("Datagram".to_owned(), "[::]:53".to_owned())]), vec!["/run/a.sock (Stream)", "[::]:53 (Datagram)"]),
        ("Listen", Value::from(Vec::<(String, String)>::new()), vec![]),
        ("NextElapseUSecRealtime", Value::from(0_u64), vec![""]),
        ("NextElapseUSecRealtime", Value::from(u64::MAX), vec![""]),
    ];
    for (name, value, wanted) in cases {
        assert_eq!(format_property(name, &value).expect(name), wanted, "{name}");
    }
    let stamped = format_property("NextElapseUSecRealtime", &Value::from(1_765_000_000_000_000_u64)).expect("stamp");
    assert_eq!(stamped, [timestamp(1_765_000_000_000_000)]);
    assert!(stamped[0].contains("2025-12-06"), "{stamped:?}");
    assert!(format_property("ExecStart", &Value::from("x")).is_err(), "a property outside the list is refused");
    assert!(format_property("LoadState", &Value::from(1_u32)).is_err(), "a wrong type is refused");
    assert!(format_property("Job", &Value::from("1")).is_err());
}

#[test]
fn show_keeps_the_asked_order_leaves_out_missing_properties_and_prints_values_alone() {
    let all = &units()["web.service"];
    let asked = strings(&["ActiveState", "Listen", "LoadState", "InvocationID"]);
    assert_eq!(show(all, &asked, Print::Lines).expect("show"), "ActiveState=active\nLoadState=loaded\nInvocationID=0f1e2d3c4b5a69788796a5b4c3d2e1f0\n");
    assert_eq!(show(all, &strings(&["InvocationID"]), Print::Values).expect("value"), "0f1e2d3c4b5a69788796a5b4c3d2e1f0\n");
    assert_eq!(list([["a.service", "loaded", "failed", "failed", "A thing"]].into_iter()), "a.service loaded failed failed A thing\n");
}

#[test]
fn whole_reads_answer_from_the_bus_for_every_unit_shape() {
    let fake = Fake::start(Mode::Answer);
    let effective = "--property=LoadState,ActiveState,SubState,UnitFileState,InvocationID,Job,Result,FragmentPath,DropInPaths,Listen";
    let (code, out, _) = text(&fake, &show_argv(&[effective], "web.service"));
    assert_eq!(code, Some(0));
    assert_eq!(out, "LoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\nInvocationID=0f1e2d3c4b5a69788796a5b4c3d2e1f0\nJob=\nResult=success\nFragmentPath=/etc/systemd/system/web.service\nDropInPaths=/etc/systemd/system/web.service.d/a.conf /run/systemd/system/web.service.d/b.conf\n");
    let (_, socket, _) = text(&fake, &show_argv(&[effective], "app.socket"));
    assert!(socket.contains("Listen=/run/app.sock (Stream)\nListen=127.0.0.1:8080 (Stream)\n"), "{socket}");
    assert!(socket.contains("DropInPaths=\n"), "{socket}");
    let (_, timer, _) = text(&fake, &show_argv(&["--property=LoadState", "--property=NextElapseUSecRealtime"], "backup.timer"));
    assert_eq!(timer, format!("LoadState=loaded\nNextElapseUSecRealtime={}\n", timestamp(1_765_000_000_000_000)));
    let (_, template, _) = text(&fake, &show_argv(&["--property=ActiveState,Job,InvocationID"], "getty@tty1.service"));
    assert_eq!(template, "ActiveState=activating\nJob=12\nInvocationID=0f1e2d3c4b5a69788796a5b4c3d2e1f0\n");
    let (_, stability, _) = text(&fake, &show_argv(&["--property=LoadState,ActiveState,NRestarts"], "broken.service"));
    assert_eq!(stability, "LoadState=loaded\nActiveState=failed\nNRestarts=5\n");
    let (_, idle, _) = text(&fake, &show_argv(&["--property=InvocationID", "--value"], "idle.service"));
    assert_eq!(idle, "\n", "no invocation reads empty");
    let (_, missing, _) = text(&fake, &show_argv(&["--property=LoadState,ActiveState,NRestarts"], "nowhere.service"));
    assert_eq!(missing, "LoadState=not-found\nActiveState=inactive\nNRestarts=0\n");
    let listed = strings(&["/usr/bin/systemctl", "--system", "list-units", "--state=failed", "--plain", "--full", "--no-legend", "--no-pager"]);
    let (_, failed, _) = text(&fake, &listed);
    assert_eq!(failed, "broken.service loaded failed failed Broken thing\nzz-broken.service loaded failed failed Also broken\n", "sorted by name; a unit following another is not its own row");
}

#[test]
fn a_refused_name_an_unreachable_bus_and_a_silent_one_fail_as_a_failed_systemctl_would() {
    let fake = Fake::start(Mode::Answer);
    let (code, out, err) = text(&fake, &show_argv(&["--property=LoadState"], "no-dot"));
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("org.freedesktop.DBus.Error.InvalidArgs"), "{err}");

    let gone = SystemdBus::at("unix:path=/nonexistent/orbit/private");
    let exit = gone.systemctl(&show_argv(&["--property=LoadState"], "web.service"), Duration::from_secs(2)).expect("known read");
    assert_eq!(exit.code, Some(1));
    assert!(String::from_utf8_lossy(&exit.stderr).contains("unreachable"), "{:?}", String::from_utf8_lossy(&exit.stderr));

    let silent = Fake::start(Mode::Silent);
    let started = std::time::Instant::now();
    let exit = silent.bus().systemctl(&show_argv(&["--property=LoadState"], "web.service"), Duration::from_millis(400)).expect("known read");
    assert_eq!(exit.code, Some(124), "a call that outlasts its limit reads as timeout's exit");
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());

    assert!(fake.bus().systemctl(&strings(&["/usr/bin/systemctl", "reboot"]), Duration::from_secs(1)).is_err(),
        "a reboot stays with systemctl");
}

/// Every read argv the host primitives send, as `systemd.unit.read` (plain, stability, effective, runtime), the transient read
/// and the failed-unit list name them.
fn read_argvs(unit: &str) -> Vec<Vec<String>> {
    vec![
        show_argv(&["--property=LoadState", "--property=ActiveState", "--property=SubState", "--property=UnitFileState", "--property=NextElapseUSecRealtime"], unit),
        show_argv(&["--property=InvocationID", "--value"], unit),
        show_argv(&["--property=LoadState,ActiveState,NRestarts"], unit),
        show_argv(&["--property=LoadState,ActiveState,SubState,UnitFileState,InvocationID,Job,Result,FragmentPath,DropInPaths,Listen"], unit),
        show_argv(&["--property=LoadState,ActiveState,SubState,UnitFileState,MainPID,ControlPID,ControlGroup,Job"], unit),
        show_argv(&["--property=ActiveState", "--property=InvocationID", "--property=MainPID"], unit),
        show_argv(&["--all", "--property=LoadState,ActiveState,SubState,Transient,Description,InvocationID,Job,Result,ExecMainCode,ExecMainStatus,ExecMainExitTimestampMonotonic"], unit),
    ]
}

fn sorted_lines(bytes: &[u8]) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(bytes).lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

/// The first unit `systemctl list-units --all` shows for `args` (a `--type=…`, a `--state=…`, or a pattern).
fn first_unit(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/systemctl")
        .args(["list-units", "--all", "--plain", "--full", "--no-legend", "--no-pager"])
        .args(args)
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|line| line.split_whitespace().next().map(str::to_owned))
}

/// The committed equivalence proof: on a real systemd, as root, the bus prints what `systemctl` prints for every read argv,
/// line for line (compared as sorted lines: `systemctl` orders by interface, the bus by the asked list), for a timer, a socket,
/// a template instance, a failed service, a unit with no invocation, a running service and a unit that is not there, and the
/// failed-unit list column for column. Run in a migration clone:
/// `sudo <host test binary> --ignored the_bus_prints_what_systemctl_prints_for_real_units`.
#[test]
#[ignore = "needs root and a real systemd; run it with --ignored in a migration clone"]
fn the_bus_prints_what_systemctl_prints_for_real_units() {
    let failed = format!("orbit-bus-equivalence-{}.service", std::process::id());
    let ran = std::process::Command::new("/usr/bin/systemd-run")
        .args(["--unit", &failed, "--no-block", "--quiet", "/bin/false"])
        .status()
        .expect("systemd-run");
    assert!(ran.success(), "a failing transient service");
    std::thread::sleep(Duration::from_secs(2));
    let mut units = vec![
        ("failed service", failed.clone()),
        ("not found", "orbit-bus-equivalence-nowhere.service".to_owned()),
        ("no invocation", "systemd-halt.service".to_owned()),
    ];
    for (label, args) in [
        ("timer", &["--type=timer"][..]),
        ("socket", &["--type=socket"][..]),
        ("template instance", &["*@*.service"][..]),
        ("running service", &["--type=service", "--state=running"][..]),
    ] {
        if let Some(unit) = first_unit(args) {
            units.push((label, unit));
        }
    }
    let bus = SystemdBus::default();
    let mut compared = 0;
    for (label, unit) in &units {
        for argv in read_argvs(unit) {
            let cli = std::process::Command::new(&argv[0]).args(&argv[1..]).output().expect("systemctl");
            let native = bus.systemctl(&argv, Duration::from_secs(10)).expect("a known read");
            assert_eq!(native.code, cli.status.code(), "{label} {unit}: exit of {argv:?}");
            assert_eq!(sorted_lines(&native.stdout), sorted_lines(&cli.stdout), "{label} {unit}: {argv:?}");
            compared += 1;
        }
    }
    let listed = strings(&["/usr/bin/systemctl", "--system", "list-units", "--state=failed", "--plain", "--full", "--no-legend", "--no-pager"]);
    let cli = std::process::Command::new(&listed[0]).args(&listed[1..]).output().expect("systemctl");
    let native = bus.systemctl(&listed, Duration::from_secs(10)).expect("a known read");
    let rows = |bytes: &[u8]| -> Vec<Vec<String>> {
        let mut rows: Vec<Vec<String>> =
            String::from_utf8_lossy(bytes).lines().map(|line| line.split_whitespace().map(str::to_owned).collect()).collect();
        rows.sort();
        rows
    };
    assert_eq!(rows(&native.stdout), rows(&cli.stdout), "the failed list, column for column");
    let _ = std::process::Command::new("/usr/bin/systemctl").args(["reset-failed", "--", &failed]).status();
    eprintln!("compared {compared} reads over {} units: {units:?}", units.len());
    assert!(units.len() >= 6, "a timer, a socket or a template instance was not found: {units:?}");
}

fn call(fake: &Fake, words: &[&str]) -> (Option<i32>, String, String) {
    let argv = [vec!["/usr/bin/systemctl"], words.to_vec()].concat();
    text(fake, &strings(&argv))
}

fn logged(fake: &Fake) -> Vec<String> {
    std::mem::take(&mut *fake.calls.lock().expect("calls"))
}

#[test]
fn a_blocking_job_waits_for_its_own_end_through_a_flood_of_other_signals() {
    let fake = Fake::start(Mode::Answer);
    let started = std::time::Instant::now();
    assert_eq!(call(&fake, &["start", "--", "web.service"]).0, Some(0));
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    let calls = logged(&fake);
    let subscribe = calls.iter().position(|call| call == "Subscribe").expect("subscribed");
    let added = calls.iter().position(|call| call == "AddMatch").expect("a match rule");
    let start = calls.iter().position(|call| call == "StartUnit web.service replace").expect("started");
    assert!(added < start && subscribe < start, "the job stream opens before the call: {calls:?}");

    // A job that ends before its call answers is not lost.
    assert_eq!(call(&fake, &["start", "--", "early.service"]).0, Some(0));
    assert_eq!(call(&fake, &["stop", "--job-mode=fail", "--", "web.service"]).0, Some(0));
    assert!(logged(&fake).contains(&"StopUnit web.service fail".to_owned()));
    assert_eq!(call(&fake, &["restart", "--", "web.service"]).0, Some(0));
    assert_eq!(call(&fake, &["reload", "web.service"]).0, Some(0));
    // A try-restart of an inactive unit skips its job, which is success, as for systemctl.
    assert_eq!(call(&fake, &["try-restart", "--", "idle.service"]).0, Some(0));
}

#[test]
fn a_job_that_ends_other_than_done_or_skipped_fails_with_its_result() {
    let fake = Fake::start(Mode::Answer);
    let (code, _, detail) = call(&fake, &["start", "--", "broken.service"]);
    assert_eq!(code, Some(1));
    assert!(detail.contains("broken.service") && detail.contains("'failed'"), "{detail}");
    let (code, _, detail) = call(&fake, &["start", "--", "dependent.service"]);
    assert_eq!(code, Some(1));
    assert!(detail.contains("'dependency'"), "{detail}");
}

#[test]
fn a_no_block_job_and_the_other_verbs_call_their_method_and_do_not_wait() {
    let fake = Fake::start(Mode::Answer);
    assert_eq!(call(&fake, &["start", "--no-block", "web.service"]).0, Some(0));
    assert_eq!(call(&fake, &["restart", "--no-block", "--", "web.service"]).0, Some(0));
    let calls = logged(&fake);
    assert_eq!(calls, ["StartUnit web.service replace", "RestartUnit web.service replace"], "no subscription, no wait");
    for (words, wanted) in [
        (vec!["reset-failed", "web.service"], vec!["ResetFailedUnit web.service"]),
        (vec!["enable", "web.service"], vec!["EnableUnitFiles web.service false false", "Reload"]),
        (vec!["disable", "--", "web.service"], vec!["DisableUnitFiles web.service false", "Reload"]),
        (vec!["kill", "--kill-who=main", "--signal=SIGUSR1", "--", "web.service"], vec!["KillUnit web.service main 10"]),
        (vec!["daemon-reload"], vec!["Reload"]),
    ] {
        assert_eq!(call(&fake, &words).0, Some(0), "{words:?}");
        assert_eq!(logged(&fake), wanted, "{words:?}");
    }
}

#[test]
fn show_of_every_loaded_unit_gives_one_block_per_primary_id() {
    let fake = Fake::start(Mode::Answer);
    let (code, out, _) = call(&fake, &["show", "--property=Id", "--property=NeedDaemonReload", "--", "*"]);
    assert_eq!(code, Some(0));
    let blocks: Vec<&str> = out.split("\n\n").filter(|block| !block.is_empty()).collect();
    let shown = units().values().filter(|unit| unit.get("ActiveState").and_then(|value| <&str>::try_from(&**value).ok()) != Some("inactive")).count();
    assert_eq!(blocks.len(), shown + 1, "the units not inactive, and the queued one; aliases share their path: {out}");
    assert!(blocks.contains(&"Id=web.service\nNeedDaemonReload=yes"), "{out}");
    assert!(blocks.contains(&"Id=queued.service\nNeedDaemonReload=no"), "an inactive unit with a pending job shows: {out}");
    assert!(!out.contains("Id=idle.service"), "an inactive unit with no job does not show, as in systemctl: {out}");
    assert!(!out.contains("Id=dev-follower.device"), "a unit that follows another does not show, as in systemctl: {out}");
    assert!(!out.contains("alias-of-"), "{out}");
}

/// What one write leaves on the unit: its `ActiveState` and `UnitFileState` (read with `systemctl`).
fn left_state(unit: &str) -> (String, String) {
    let shown = std::process::Command::new("/usr/bin/systemctl")
        .args(["show", "--property=ActiveState", "--property=UnitFileState", "--", unit])
        .output()
        .expect("systemctl show");
    let text = String::from_utf8_lossy(&shown.stdout).into_owned();
    let get = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)).unwrap_or_default().to_owned();
    (get("ActiveState="), get("UnitFileState="))
}

/// One write case: its label, the `systemctl` steps that set the unit up, the write itself, and the unit to read back.
type WriteCase<'a> = (&'a str, Vec<Vec<String>>, Vec<String>, String);

fn systemctl_quiet(args: &[&str]) {
    let _ = std::process::Command::new("/usr/bin/systemctl").args(args).output();
}

/// The committed write-equivalence proof: on a real systemd, as root, each write the host primitives send leaves the same
/// result through the bus as through `systemctl`, from the same starting state: success or failure, then `ActiveState` and
/// `UnitFileState`. It covers start, reload, restart and try-restart of a running service, a signal to its main process, stop,
/// try-restart of an inactive unit, a failing start, a dependency failure, reset-failed, enable and disable, daemon-reload, and
/// the loaded units' `NeedDaemonReload`. It installs its own units under `/etc/systemd/system` and removes them.
/// Run in a migration clone: `sudo <host test binary> --ignored the_bus_writes_as_systemctl_writes`.
#[test]
#[ignore = "needs root and a real systemd; run it with --ignored in a migration clone"]
fn the_bus_writes_as_systemctl_writes_for_real_units() {
    let tag = std::process::id();
    let ok = format!("orbit-eqw-ok-{tag}.service");
    let fail = format!("orbit-eqw-fail-{tag}.service");
    let dep = format!("orbit-eqw-dep-{tag}.service");
    let files = [
        (&ok, "[Service]\nExecStart=/bin/sleep 600\nExecReload=/bin/true\n[Install]\nWantedBy=multi-user.target\n".to_owned()),
        (&fail, "[Service]\nType=oneshot\nExecStart=/bin/false\n".to_owned()),
        (&dep, format!("[Unit]\nRequires={fail}\nAfter={fail}\n[Service]\nExecStart=/bin/sleep 600\n")),
    ];
    for (name, body) in &files {
        std::fs::write(format!("/etc/systemd/system/{name}"), body).expect("unit file");
    }
    systemctl_quiet(&["daemon-reload"]);
    let bus = SystemdBus::default();
    let limit = Duration::from_secs(30);
    let through_bus = |words: &[&str]| -> (bool, String) {
        let argv = strings(&[vec!["/usr/bin/systemctl"], words.to_vec()].concat());
        let exit = bus.systemctl(&argv, limit).expect("a known call");
        (exit.code == Some(0), String::from_utf8_lossy(&exit.stderr).into_owned())
    };
    let through_cli = |words: &[&str]| -> bool {
        std::process::Command::new("/usr/bin/systemctl").args(words).status().expect("systemctl").success()
    };
    // Each case: how to set the unit up, then the write, then which unit to read back.
    let cases: Vec<WriteCase<'_>> = vec![
        ("start", vec![vec!["stop".into(), "--".into(), ok.clone()]], vec!["start".into(), "--".into(), ok.clone()], ok.clone()),
        ("reload", vec![vec!["start".into(), "--".into(), ok.clone()]], vec!["reload".into(), ok.clone()], ok.clone()),
        ("restart", vec![vec!["start".into(), "--".into(), ok.clone()]], vec!["restart".into(), "--".into(), ok.clone()], ok.clone()),
        ("try-restart running", vec![vec!["start".into(), "--".into(), ok.clone()]], vec!["try-restart".into(), "--".into(), ok.clone()], ok.clone()),
        ("signal", vec![vec!["start".into(), "--".into(), ok.clone()]], vec!["kill".into(), "--kill-who=main".into(), "--signal=SIGUSR1".into(), "--".into(), ok.clone()], ok.clone()),
        ("stop", vec![vec!["start".into(), "--".into(), ok.clone()]], vec!["stop".into(), "--job-mode=fail".into(), "--".into(), ok.clone()], ok.clone()),
        ("try-restart inactive", vec![vec!["stop".into(), "--".into(), ok.clone()], vec!["reset-failed".into(), ok.clone()]], vec!["try-restart".into(), "--".into(), ok.clone()], ok.clone()),
        ("failing start", vec![vec!["reset-failed".into(), fail.clone()]], vec!["start".into(), "--".into(), fail.clone()], fail.clone()),
        ("reset-failed", vec![vec!["start".into(), fail.clone()]], vec!["reset-failed".into(), fail.clone()], fail.clone()),
        ("dependency", vec![vec!["reset-failed".into(), fail.clone()], vec!["reset-failed".into(), dep.clone()]], vec!["start".into(), "--".into(), dep.clone()], dep.clone()),
        ("enable", vec![vec!["disable".into(), ok.clone()]], vec!["enable".into(), ok.clone()], ok.clone()),
        ("disable", vec![vec!["enable".into(), ok.clone()]], vec!["disable".into(), "--".into(), ok.clone()], ok.clone()),
        ("no-block start", vec![vec!["stop".into(), "--".into(), ok.clone()]], vec!["start".into(), "--no-block".into(), ok.clone()], ok.clone()),
    ];
    for (label, setup, write, unit) in &cases {
        let words: Vec<&str> = write.iter().map(String::as_str).collect();
        // Every setup starts clean: `reset-failed` also clears the start-limit counter, which repeated starts of the same unit
        // inside its rate window would otherwise hit, leaving the unit failed with no process for either side to act on.
        let prepare = || {
            systemctl_quiet(&["reset-failed", ok.as_str(), fail.as_str(), dep.as_str()]);
            for step in setup {
                let step: Vec<&str> = step.iter().map(String::as_str).collect();
                systemctl_quiet(&step);
            }
            std::thread::sleep(Duration::from_millis(300));
        };
        prepare();
        let cli = through_cli(&words);
        std::thread::sleep(Duration::from_millis(500));
        let cli = (cli, left_state(unit));
        prepare();
        let (native, detail) = through_bus(&words);
        std::thread::sleep(Duration::from_millis(500));
        let native = (native, left_state(unit));
        assert_eq!(native, cli, "{label}: {words:?}: the bus said {detail:?}");
        eprintln!("{label}: {cli:?}");
    }
    assert!(through_bus(&["daemon-reload"]).0, "daemon-reload");
    let shown = |out: &[u8]| -> std::collections::BTreeSet<String> {
        String::from_utf8_lossy(out).split("\n\n").map(|block| block.trim().to_owned()).filter(|block| block.starts_with("Id=")).collect()
    };
    let argv = ["show", "--property=Id", "--property=NeedDaemonReload", "--", "*"];
    let cli = shown(&std::process::Command::new("/usr/bin/systemctl").args(argv).output().expect("systemctl").stdout);
    let native = shown(&bus.systemctl(&strings(&[vec!["/usr/bin/systemctl"], argv.to_vec()].concat()), limit).expect("known").stdout);
    let differ: Vec<&String> = cli.symmetric_difference(&native).collect();
    assert!(differ.len() <= 2, "the loaded units and their NeedDaemonReload agree but for a unit loading meanwhile: {differ:?}");
    eprintln!("show '*': {} units, {} differ", cli.len(), differ.len());
    for (name, _) in &files {
        systemctl_quiet(&["stop", name]);
        systemctl_quiet(&["disable", name]);
        systemctl_quiet(&["reset-failed", name]);
        let _ = std::fs::remove_file(format!("/etc/systemd/system/{name}"));
    }
    systemctl_quiet(&["daemon-reload"]);
}

/// `systemd.unit.restart` and `systemd.unit.signal` read the unit's run before they act (`unit_once.rs`): that read must answer
/// over the bus, `ActiveEnterTimestampMonotonic` as the raw decimal `systemctl` prints.
#[test]
fn the_restart_and_signal_read_answers_over_the_bus() {
    let fake = Fake::start(Mode::Answer);
    let argv = show_argv(&["--property=LoadState,ActiveState,InvocationID,ActiveEnterTimestampMonotonic,MainPID"], "web.service");
    let (code, out, detail) = text(&fake, &argv);
    assert_eq!(code, Some(0), "{detail}");
    assert_eq!(out, "LoadState=loaded\nActiveState=active\nInvocationID=0f1e2d3c4b5a69788796a5b4c3d2e1f0\nActiveEnterTimestampMonotonic=123456789\nMainPID=4242\n");
}

/// Every property a host read asks for, anywhere in the host primitives, has a format: a read that asked for one without would
/// fail on real systemd, which always answers it.
#[test]
fn every_property_a_host_read_asks_for_has_a_format() {
    let typed: Vec<(&str, Value<'_>)> = vec![
        ("ActiveEnterTimestampMonotonic", Value::from(1_u64)), ("ActiveState", Value::from("active")),
        ("ControlGroup", Value::from("/x")), ("ControlPID", Value::from(0_u32)), ("Description", Value::from("d")),
        ("DropInPaths", Value::from(vec!["/a"])), ("ExecMainCode", Value::from(1_i32)), ("ExecMainExitTimestampMonotonic", Value::from(1_u64)),
        ("ExecMainStatus", Value::from(0_i32)), ("FragmentPath", Value::from("/f")), ("Id", Value::from("x.service")),
        ("InvocationID", Value::from(INVOCATION.to_vec())), ("Job", job(0)), ("Listen", Value::from(vec![("Stream".to_owned(), "/s".to_owned())])),
        ("LoadState", Value::from("loaded")), ("MainPID", Value::from(1_u32)), ("NRestarts", Value::from(0_u32)),
        ("NeedDaemonReload", Value::from(false)), ("NextElapseUSecRealtime", Value::from(0_u64)), ("Result", Value::from("success")),
        ("SubState", Value::from("running")), ("Transient", Value::from(false)), ("UnitFileState", Value::from("enabled")),
    ];
    let sources = [
        include_str!("unit.rs"), include_str!("unit_once.rs"), include_str!("unit_parity.rs"), include_str!("unit_failed.rs"),
        include_str!("unit_transient.rs"), include_str!("unit_executable.rs"),
    ];
    let mut asked = std::collections::BTreeSet::new();
    for source in sources {
        for list in source.split("--property=").skip(1) {
            let list = list.split(|c: char| !(c.is_ascii_alphanumeric() || c == ',')).next().unwrap_or_default();
            asked.extend(list.split(',').filter(|name| !name.is_empty()).map(str::to_owned));
        }
        if let Some(constant) = source.split("const PROPERTIES: &str = \"").nth(1) {
            asked.extend(constant.split('"').next().unwrap_or_default().split(',').map(str::to_owned));
        }
    }
    assert!(asked.len() > 15, "the sweep found the property lists: {asked:?}");
    for name in &asked {
        let (_, value) = typed.iter().find(|(known, _)| known == name).unwrap_or_else(|| panic!("{name}: no typed value in this table"));
        assert!(format_property(name, value).is_ok(), "{name}: a host read asks for it, and the bus cannot print it");
    }
}
