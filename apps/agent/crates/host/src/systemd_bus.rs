//! The host's systemd reads through its D-Bus API, in the executor's own process: no `systemctl` starts.
//!
//! [`UnitBus::systemctl`] answers the fixed read argv the host primitives name, `systemctl show` and `systemctl list-units`,
//! with the bytes `systemctl` prints for them, so every parser and failure code downstream stays as it is. Each call opens one
//! connection to the system bus (`/run/dbus/system_bus_socket`, as `systemd.unit.exec_start.read` already reads it), runs within
//! its limit, and drops the connection. systemd's private socket is not used for replies: systemd sends them with a sender
//! field zbus 5.19 refuses to parse, which would stall the call. An unreachable bus fails the call like a failed `systemctl`;
//! there is no CLI fallback.
//!
//! The formatting layer ([`format_property`]) turns each D-Bus value into `systemctl`'s text: booleans `yes`/`no`, numbers in
//! decimal, `InvocationID` (`ay`) as 32 lowercase hex digits or empty, `Job` (`uo`) as its id or empty, `DropInPaths` space
//! joined, `Listen` (`a(ss)`) one `path (type)` line each, and realtime timestamps as `systemctl` prints them, empty when unset.
//! A property outside that list is refused rather than guessed. `GetAll` reads every interface of the unit (empty interface
//! name), as `systemctl show` does.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Duration;

use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::Exit;

/// The host's systemd, read as `systemctl` would print it ([`crate::System::unit_bus`]).
pub trait UnitBus {
    /// What `argv` (`/usr/bin/systemctl show …` or `… list-units …`, one of the read shapes this module knows) prints, as an
    /// exit: 0 with its standard output, 124 when `limit` ended it, 1 with a detail when systemd refused it.
    ///
    /// # Errors
    ///
    /// An argv outside the known read shapes.
    fn systemctl(&self, argv: &[String], limit: Duration) -> Result<Exit, String>;
}

/// What a read prints on standard error when no connection to the system bus opens, as when a Node has no running dbus.
pub(crate) const UNREACHABLE: &str = "systemd bus unreachable";

/// Whether `exit` is a read that failed because the system bus was unreachable ([`UNREACHABLE`]).
pub(crate) fn unreachable(exit: &Exit) -> bool {
    exit.code == Some(1) && exit.stderr == UNREACHABLE.as_bytes()
}

/// The system bus, where systemd answers as `org.freedesktop.systemd1`.
const SYSTEM_BUS: &str = "unix:path=/run/dbus/system_bus_socket";
const DESTINATION: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";

/// The host's own systemd over the system bus.
#[derive(Debug, Clone)]
pub struct SystemdBus {
    address: String,
}

impl Default for SystemdBus {
    fn default() -> Self {
        Self { address: SYSTEM_BUS.to_owned() }
    }
}

impl SystemdBus {
    /// The systemd behind `address` (a D-Bus address such as `unix:path=…`), for tests and the equivalence proof.
    #[must_use]
    pub fn at(address: &str) -> Self {
        Self { address: address.to_owned() }
    }
}

/// One call the host primitives name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Request {
    /// `systemctl show [--all] [--value] --property=… [--] <unit>`.
    Show { unit: String, properties: Vec<String>, value: bool },
    /// `systemctl show --property=Id --property=NeedDaemonReload -- '*'`: every loaded unit's primary `Id` and whether it needs a
    /// reload.
    ShowLoaded,
    /// `systemctl --system list-units --state=<state> --plain --full --no-legend --no-pager`.
    ListUnits { state: String },
    /// `systemctl daemon-reload`.
    DaemonReload,
    /// One verb on one unit: `systemctl <verb> [--no-block] [--job-mode=fail] [--] <unit>`. A job verb without `--no-block`
    /// waits for its job, as `systemctl` does.
    Unit { unit: String, verb: Verb, wait: bool, mode: JobMode },
    /// `systemctl kill --kill-who=main --signal=<name> -- <unit>`.
    Kill { unit: String, signal: i32 },
}

/// A verb on one unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    ResetFailed,
    Enable,
    Disable,
    Start,
    Stop,
    Restart,
    TryRestart,
    Reload,
}

impl Verb {
    fn named(word: &str) -> Option<Self> {
        Some(match word {
            "reset-failed" => Self::ResetFailed,
            "enable" => Self::Enable,
            "disable" => Self::Disable,
            "start" => Self::Start,
            "stop" => Self::Stop,
            "restart" => Self::Restart,
            "try-restart" => Self::TryRestart,
            "reload" => Self::Reload,
            _ => return None,
        })
    }

    /// The manager method that queues this verb's job, for the verbs that make one.
    fn job_method(self) -> Option<&'static str> {
        Some(match self {
            Self::Start => "StartUnit",
            Self::Stop => "StopUnit",
            Self::Restart => "RestartUnit",
            Self::TryRestart => "TryRestartUnit",
            Self::Reload => "ReloadUnit",
            Self::ResetFailed | Self::Enable | Self::Disable => return None,
        })
    }
}

/// The job mode a job verb asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobMode {
    Replace,
    Fail,
}

impl JobMode {
    fn name(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Fail => "fail",
        }
    }
}

/// The signals `systemd.unit.signal` names, by `systemctl kill --signal=` name.
fn signal_number(name: &str) -> Option<i32> {
    Some(match name {
        "SIGHUP" => libc::SIGHUP,
        "SIGINT" => libc::SIGINT,
        "SIGQUIT" => libc::SIGQUIT,
        "SIGTERM" => libc::SIGTERM,
        "SIGKILL" => libc::SIGKILL,
        "SIGUSR1" => libc::SIGUSR1,
        "SIGUSR2" => libc::SIGUSR2,
        _ => return None,
    })
}

/// The options and the one unit of `<verb> [options] [--] <unit>`: the unit is the last word, after `--` or not an option.
fn options_and_unit<'a, 'b>(rest: &'a [&'b str]) -> Option<(&'a [&'b str], &'b str)> {
    match rest {
        [options @ .., "--", unit] => Some((options, *unit)),
        [options @ .., unit] if !unit.starts_with('-') && !options.contains(&"--") => Some((options, *unit)),
        _ => None,
    }
    .filter(|(_, unit)| !unit.is_empty() && !unit.starts_with('-'))
}

impl Request {
    /// The call `argv` names, or why it is not one this module answers.
    pub(crate) fn parse(argv: &[String]) -> Result<Self, String> {
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        let refused = || format!("not a known systemctl call: {words:?}");
        match words.as_slice() {
            ["/usr/bin/systemctl", "daemon-reload"] => Ok(Self::DaemonReload),
            ["/usr/bin/systemctl", "show", rest @ ..] => {
                let (options, unit) = options_and_unit(rest).ok_or_else(refused)?;
                let mut properties = Vec::new();
                let mut value = false;
                for option in options {
                    if let Some(list) = option.strip_prefix("--property=") {
                        properties.extend(list.split(',').filter(|name| !name.is_empty()).map(str::to_owned));
                    } else if *option == "--value" {
                        value = true;
                    } else if *option != "--all" {
                        return Err(refused());
                    }
                }
                if unit == "*" {
                    return if properties == ["Id", "NeedDaemonReload"] && !value { Ok(Self::ShowLoaded) } else { Err(refused()) };
                }
                if properties.is_empty() {
                    return Err(refused());
                }
                Ok(Self::Show { unit: unit.to_owned(), properties, value })
            }
            ["/usr/bin/systemctl", "--system", "list-units", state, "--plain", "--full", "--no-legend", "--no-pager"] => {
                let state = state.strip_prefix("--state=").filter(|state| !state.is_empty()).ok_or_else(refused)?;
                Ok(Self::ListUnits { state: state.to_owned() })
            }
            ["/usr/bin/systemctl", "kill", rest @ ..] => {
                let (options, unit) = options_and_unit(rest).ok_or_else(refused)?;
                let [who, signal] = options else { return Err(refused()) };
                let signal = signal.strip_prefix("--signal=").and_then(signal_number);
                match (*who, signal) {
                    ("--kill-who=main", Some(signal)) => Ok(Self::Kill { unit: unit.to_owned(), signal }),
                    _ => Err(refused()),
                }
            }
            ["/usr/bin/systemctl", verb, rest @ ..] => {
                let verb = Verb::named(verb).ok_or_else(refused)?;
                let (options, unit) = options_and_unit(rest).ok_or_else(refused)?;
                let mut wait = true;
                let mut mode = JobMode::Replace;
                for option in options {
                    match *option {
                        "--no-block" if verb.job_method().is_some() => wait = false,
                        "--job-mode=fail" if verb.job_method().is_some() => mode = JobMode::Fail,
                        _ => return Err(refused()),
                    }
                }
                Ok(Self::Unit { unit: unit.to_owned(), verb, wait, mode })
            }
            _ => Err(refused()),
        }
    }
}

impl UnitBus for SystemdBus {
    fn systemctl(&self, argv: &[String], limit: Duration) -> Result<Exit, String> {
        let request = Request::parse(argv)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("systemd bus runtime: {error}"))?;
        let answered = runtime.block_on(async {
            tokio::time::timeout(limit, async {
                let connection = async { zbus::connection::Builder::address(self.address.as_str())?.build().await }
                    .await
                    .map_err(|_: zbus::Error| Read::Unreachable)?;
                read(&connection, &request).await
            })
            .await
        });
        Ok(match answered {
            Ok(Ok(stdout)) => Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() },
            Ok(Err(Read::Bus(error))) => Exit { code: Some(1), stdout: Vec::new(), stderr: bus_detail(&error).into_bytes() },
            Ok(Err(Read::Unreachable)) => Exit { code: Some(1), stdout: Vec::new(), stderr: UNREACHABLE.as_bytes().to_vec() },
            Ok(Err(Read::Format(detail))) => Exit { code: Some(1), stdout: Vec::new(), stderr: detail.into_bytes() },
            Err(_) => Exit { code: Some(124), stdout: Vec::new(), stderr: b"the systemd bus call outlasted its limit".to_vec() },
        })
    }
}

/// Why a read failed: systemd or the bus, or a value this module cannot print.
enum Read {
    /// No connection to systemd's socket.
    Unreachable,
    Bus(zbus::Error),
    Format(String),
}

impl From<zbus::Error> for Read {
    fn from(error: zbus::Error) -> Self {
        Self::Bus(error)
    }
}

/// A bus failure as a detail: the D-Bus error name when systemd answered one, never a value.
fn bus_detail(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, _, _) => format!("systemd refused the call: {}", name.as_str()),
        _ => "systemd bus call failed".to_owned(),
    }
}

async fn read(connection: &zbus::Connection, request: &Request) -> Result<String, Read> {
    match request {
        Request::Show { unit, properties, value } => {
            let path: OwnedObjectPath = connection
                .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "LoadUnit", &(unit.as_str(),))
                .await?
                .body()
                .deserialize()?;
            let all: HashMap<String, OwnedValue> = connection
                .call_method(Some(DESTINATION), path.as_str(), Some("org.freedesktop.DBus.Properties"), "GetAll", &("",))
                .await?
                .body()
                .deserialize()?;
            show(&all, properties, if *value { Print::Values } else { Print::Lines }).map_err(Read::Format)
        }
        Request::ListUnits { state } => {
            type Listed = (String, String, String, String, String, String, OwnedObjectPath, u32, String, OwnedObjectPath);
            let units: Vec<Listed> = connection
                .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "ListUnitsFiltered", &(vec![state.as_str()],))
                .await?
                .body()
                .deserialize()?;
            // As `systemctl list-units`: a unit that follows another (an alias) is not its own row, and rows sort by name.
            let mut rows: Vec<[&str; 5]> = units
                .iter()
                .filter(|unit| unit.5.is_empty())
                .map(|unit| [unit.0.as_str(), unit.2.as_str(), unit.3.as_str(), unit.4.as_str(), unit.1.as_str()])
                .collect();
            rows.sort_unstable_by(|a, b| a[0].cmp(b[0]));
            Ok(list(rows.into_iter()))
        }
        Request::ShowLoaded => show_loaded(connection).await,
        Request::DaemonReload => {
            connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "Reload", &()).await?;
            Ok(String::new())
        }
        Request::Kill { unit, signal } => {
            connection
                .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "KillUnit", &(unit.as_str(), "main", *signal))
                .await?;
            Ok(String::new())
        }
        Request::Unit { unit, verb, wait, mode } => {
            let unit = unit.as_str();
            match (verb.job_method(), wait) {
                (Some(method), true) => job(connection, method, unit, *mode).await?,
                (Some(method), false) => {
                    connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), method, &(unit, mode.name())).await?;
                }
                (None, _) => match verb {
                    Verb::ResetFailed => {
                        connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "ResetFailedUnit", &(unit,)).await?;
                    }
                    // `systemctl enable` and `disable` change the unit files, then reload the manager, as here.
                    Verb::Enable => {
                        connection
                            .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "EnableUnitFiles", &(vec![unit], false, false))
                            .await?;
                        connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "Reload", &()).await?;
                    }
                    Verb::Disable => {
                        connection
                            .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "DisableUnitFiles", &(vec![unit], false))
                            .await?;
                        connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "Reload", &()).await?;
                    }
                    _ => return Err(Read::Format(format!("{unit}: not a verb this bus runs"))),
                },
            }
            Ok(String::new())
        }
    }
}

/// `systemctl show --property=Id --property=NeedDaemonReload -- '*'`: one block per unit `systemctl list-units` shows, by its primary `Id` (an alias
/// shares its unit's object path and is not its own block), as `systemctl` prints it.
async fn show_loaded(connection: &zbus::Connection) -> Result<String, Read> {
    type Listed = (String, String, String, String, String, String, OwnedObjectPath, u32, String, OwnedObjectPath);
    let units: Vec<Listed> = connection
        .call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "ListUnits", &())
        .await?
        .body()
        .deserialize()?;
    // As `systemctl show` expands `*`: the units `list-units` shows without `--all`, those not inactive or with a pending job, and
    // not a unit that follows another (systemd hides a follower device or swap unit behind the unit it follows).
    let mut paths: Vec<&OwnedObjectPath> = units.iter().filter(|unit| unit.5.is_empty() && (unit.3 != "inactive" || unit.7 != 0)).map(|unit| &unit.6).collect();
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    paths.dedup();
    let mut out = String::new();
    for path in paths {
        let id = unit_property(connection, path.as_str(), "Id").await?;
        let need = unit_property(connection, path.as_str(), "NeedDaemonReload").await?;
        for (name, value) in [("Id", &id), ("NeedDaemonReload", &need)] {
            for text in format_property(name, value).map_err(Read::Format)? {
                out.push_str(name);
                out.push('=');
                out.push_str(&text);
                out.push('\n');
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// One property of the unit interface at `path`.
async fn unit_property(connection: &zbus::Connection, path: &str, name: &str) -> Result<OwnedValue, Read> {
    let body = ("org.freedesktop.systemd1.Unit", name);
    Ok(connection
        .call_method(Some(DESTINATION), path, Some("org.freedesktop.DBus.Properties"), "Get", &body)
        .await?
        .body()
        .deserialize()?)
}

/// The manager's `JobRemoved` signals only: systemd sends every signal to every subscriber, and an unread stream would stall
/// the connection, so the match rule filters on the bus and the stream is read while the call is pending.
fn job_removed_rule() -> Result<zbus::MatchRule<'static>, zbus::Error> {
    Ok(zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(DESTINATION)?
        .interface(MANAGER)?
        .member("JobRemoved")?
        .path(MANAGER_PATH)?
        .build())
}

/// Queues one job (`method` on `unit` in `mode`) and waits for it to end, as `systemctl` does without `--no-block`: the job
/// stream opens before the call, its signals are read while the call is pending, and the job the reply names must end `done` or
/// `skipped`. Any other result fails the call with that result.
async fn job(connection: &zbus::Connection, method: &str, unit: &str, mode: JobMode) -> Result<(), Read> {
    use futures_util::StreamExt as _;
    let mut removed = zbus::MessageStream::for_match_rule(job_removed_rule()?, connection, Some(1024)).await?;
    // systemd sends job signals only to clients that subscribed; the subscription ends with this connection.
    connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), "Subscribe", &()).await?;
    let arguments = (unit, mode.name());
    let call = connection.call_method(Some(DESTINATION), MANAGER_PATH, Some(MANAGER), method, &arguments);
    futures_util::pin_mut!(call);
    let mut ended: Vec<(OwnedObjectPath, String)> = Vec::new();
    let job: OwnedObjectPath = loop {
        tokio::select! {
            reply = &mut call => break reply?.body().deserialize()?,
            signal = removed.next() => {
                if let Some(Ok(signal)) = signal {
                    if let Ok((_, path, _, result)) = signal.body().deserialize::<(u32, OwnedObjectPath, String, String)>() {
                        ended.push((path, result));
                    }
                }
            }
        }
    };
    let result = match ended.into_iter().find(|(path, _)| *path == job) {
        Some((_, result)) => result,
        None => loop {
            match removed.next().await {
                Some(Ok(signal)) => {
                    if let Ok((_, path, _, result)) = signal.body().deserialize::<(u32, OwnedObjectPath, String, String)>() {
                        if path == job {
                            break result;
                        }
                    }
                }
                Some(Err(error)) => return Err(Read::Bus(error)),
                None => return Err(Read::Format(format!("{unit}: the job stream ended before the job"))),
            }
        },
    };
    if matches!(result.as_str(), "done" | "skipped") {
        Ok(())
    } else {
        Err(Read::Format(format!("Job for {unit} failed with result '{result}'.")))
    }
}

/// How `systemctl show` prints each property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Print {
    /// `Name=value` lines.
    Lines,
    /// The values alone (`--value`).
    Values,
}

/// `systemctl show` of `properties` from one unit's `GetAll`. A property the unit does not have is left out, as `systemctl`
/// leaves it out.
pub(crate) fn show(all: &HashMap<String, OwnedValue>, properties: &[String], print: Print) -> Result<String, String> {
    let mut out = String::new();
    for name in properties {
        let Some(value) = all.get(name) else { continue };
        for text in format_property(name, value)? {
            if print == Print::Lines {
                out.push_str(name);
                out.push('=');
            }
            out.push_str(&text);
            out.push('\n');
        }
    }
    Ok(out)
}

/// `systemctl list-units --plain --full --no-legend` lines: unit, load, active, sub and description, one space apart.
pub(crate) fn list<'a>(units: impl Iterator<Item = [&'a str; 5]>) -> String {
    let mut out = String::new();
    for fields in units {
        out.push_str(&fields.join(" "));
        out.push('\n');
    }
    out
}

/// One property as `systemctl show` prints it; `Listen` may give several lines, and every other property one.
///
/// # Errors
///
/// A property outside the printed list, or a value of a type its name does not have.
pub(crate) fn format_property(name: &str, value: &Value<'_>) -> Result<Vec<String>, String> {
    let wrong = || format!("{name}: an unexpected D-Bus type");
    let one = |text: String| Ok(vec![text]);
    match name {
        "LoadState" | "ActiveState" | "SubState" | "UnitFileState" | "Result" | "FragmentPath" | "ControlGroup"
        | "Description" | "Id" => match value {
            Value::Str(text) => one(text.as_str().to_owned()),
            _ => Err(wrong()),
        },
        "Transient" | "NeedDaemonReload" => match value {
            Value::Bool(flag) => one(if *flag { "yes" } else { "no" }.to_owned()),
            _ => Err(wrong()),
        },
        "NRestarts" | "MainPID" | "ControlPID" | "ExecMainCode" | "ExecMainStatus" | "ExecMainExitTimestampMonotonic"
        | "ActiveEnterTimestampMonotonic" => {
            number(value).map(|text| vec![text]).ok_or_else(wrong)
        }
        "InvocationID" => match value {
            Value::Array(bytes) => {
                let mut text = String::with_capacity(32);
                for byte in bytes.iter() {
                    let Value::U8(byte) = byte else { return Err(wrong()) };
                    let _ = write!(text, "{byte:02x}");
                }
                one(text)
            }
            _ => Err(wrong()),
        },
        "Job" => match value {
            Value::Structure(job) => match job.fields() {
                [Value::U32(0), _] => one(String::new()),
                [Value::U32(id), _] => one(id.to_string()),
                _ => Err(wrong()),
            },
            _ => Err(wrong()),
        },
        "DropInPaths" => match value {
            Value::Array(paths) => {
                let mut joined = Vec::new();
                for path in paths.iter() {
                    let Value::Str(path) = path else { return Err(wrong()) };
                    joined.push(path.as_str().to_owned());
                }
                one(joined.join(" "))
            }
            _ => Err(wrong()),
        },
        "Listen" => match value {
            Value::Array(listens) => {
                let mut lines = Vec::new();
                for listen in listens.iter() {
                    let Value::Structure(listen) = listen else { return Err(wrong()) };
                    let [Value::Str(kind), Value::Str(path)] = listen.fields() else { return Err(wrong()) };
                    lines.push(format!("{} ({})", path.as_str(), kind.as_str()));
                }
                Ok(lines)
            }
            _ => Err(wrong()),
        },
        "NextElapseUSecRealtime" => match value {
            Value::U64(usec) => one(timestamp(*usec)),
            _ => Err(wrong()),
        },
        _ => Err(format!("{name}: not a property this read prints")),
    }
}

fn number(value: &Value<'_>) -> Option<String> {
    Some(match value {
        Value::U8(n) => n.to_string(),
        Value::U16(n) => n.to_string(),
        Value::U32(n) => n.to_string(),
        Value::U64(n) => n.to_string(),
        Value::I16(n) => n.to_string(),
        Value::I32(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        _ => return None,
    })
}

/// A realtime timestamp as `systemctl` prints it (`format_timestamp`): `Sat 2026-12-06 05:00:00 UTC` in the host's time zone,
/// and empty for 0 or infinity.
pub(crate) fn timestamp(usec: u64) -> String {
    if usec == 0 || usec == u64::MAX {
        return String::new();
    }
    let Ok(seconds) = libc::time_t::try_from(usec / 1_000_000) else { return String::new() };
    // SAFETY: `libc::tm` is plain integers and a pointer, so all zero bytes are a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` reads `seconds` and writes only `tm`; both live on this frame for the call.
    if unsafe { libc::localtime_r(&raw const seconds, &raw mut tm) }.is_null() {
        return String::new();
    }
    let mut buffer = [0_u8; 64];
    // SAFETY: `strftime` writes at most `buffer.len()` bytes into `buffer` from a NUL-terminated format and the `tm` above, all
    // of which outlive the call.
    let written = unsafe { libc::strftime(buffer.as_mut_ptr().cast(), buffer.len(), c"%a %Y-%m-%d %H:%M:%S %Z".as_ptr(), &raw const tm) };
    String::from_utf8_lossy(&buffer[..written]).into_owned()
}

/// One host `systemctl` call through the bus, answered as `System::run` and `run_clean` answer: the standard output on exit 0,
/// else the failure's detail (a timeout as the limit it outlasted).
pub(crate) fn text(system: &(impl crate::System + ?Sized), argv: &[String], limit: Duration) -> Result<String, String> {
    let exit = system.unit_bus().systemctl(argv, limit)?;
    match exit.code {
        Some(0) => String::from_utf8(exit.stdout).map_err(|_| "systemd answered bytes that are not UTF-8".to_owned()),
        Some(124) => Err(format!("the systemd call outlasted {} ms", limit.as_millis())),
        _ => Err(String::from_utf8_lossy(&exit.stderr).trim().to_owned()),
    }
}
