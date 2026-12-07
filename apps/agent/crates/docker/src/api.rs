//! A minimal client of the Docker Engine API over its unix socket: one HTTP/1.0 request per connection, so the answer is
//! never chunked and ends when Docker closes the connection.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::Failure;

/// The code for a request Docker did not answer as expected.
pub(crate) const API_FAILED: &str = "docker.api_failed";
/// The code for an order that did not finish within its budget.
pub(crate) const TIMEOUT: &str = "docker.timeout";
/// The largest answer read from Docker.
const MAX_ANSWER: usize = 4 * 1024 * 1024;
/// The largest inspect [`NodeSystem::read_fields`] reads: it keeps only the fields it needs, so the limit only bounds the
/// read, well above an inspect with large labels or environment.
const MAX_INSPECT: u64 = 256 * 1024 * 1024;
/// The longest headers [`NodeSystem::read_fields`] reads.
const MAX_HEAD: usize = 64 * 1024;

/// The Docker Engine behind one unix socket, reached within one deadline.
#[derive(Debug, Clone)]
pub struct NodeSystem {
    socket: PathBuf,
    deadline: Instant,
}

/// One answer of the Docker API: its HTTP status and its JSON body, `Null` when it has none.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) body: Value,
}

impl NodeSystem {
    /// The Docker Engine behind `socket`, every request finished by `deadline`.
    pub fn new(socket: impl Into<PathBuf>, deadline: Instant) -> Self {
        Self {
            socket: socket.into(),
            deadline,
        }
    }

    pub(crate) fn remaining(&self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Sends one request and answers Docker's status and body. The connect, every write, every read and the answer itself
    /// share the one deadline: an answer that arrives in slow fragments fails once the deadline passes.
    pub(crate) fn request(&self, method: &str, path: &str) -> Result<Answer, Failure> {
        self.exchange(method, path, None, &[])
    }

    /// [`Self::request`] with a JSON body (`Content-Type: application/json`). The body is never copied into an error.
    pub(crate) fn request_json(&self, method: &str, path: &str, body: &[u8]) -> Result<Answer, Failure> {
        self.exchange(method, path, Some("application/json"), body)
    }

    fn exchange(&self, method: &str, path: &str, content_type: Option<&str>, body: &[u8]) -> Result<Answer, Failure> {
        let late = || Failure::new(TIMEOUT, format!("{method} {path}: past the deadline"));
        let io = |error: std::io::Error| io_failure(method, path, &error);
        let mut stream = self.send(method, path, content_type, body)?;
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            stream
                .set_read_timeout(Some(self.remaining().ok_or_else(late)?))
                .map_err(io)?;
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io(error)),
            }
            if raw.len() > MAX_ANSWER {
                return Err(Failure::new(
                    API_FAILED,
                    format!("{method} {path}: an answer over {MAX_ANSWER} bytes"),
                ));
            }
        }
        if self.remaining().is_none() {
            return Err(late());
        }
        parse(&raw).map_err(|detail| Failure::new(API_FAILED, format!("{method} {path}: {detail}")))
    }

    /// Sends one `GET` and reads only the fields of `T` from its body as it arrives, so an answer of any size within
    /// `MAX_INSPECT` bytes keeps only those fields in memory: a container's labels or environment can make an inspect
    /// larger than [`MAX_ANSWER`]. Answers Docker's status, and `T` for a 200.
    pub(crate) fn read_fields<T: DeserializeOwned>(&self, path: &str) -> Result<(u16, Option<T>), Failure> {
        self.read_fields_when(path, |status| status == 200)
    }

    /// [`Self::read_fields`], reading `T` from the body of every answer whose status `carries` admits.
    pub(crate) fn read_fields_when<T: DeserializeOwned>(&self, path: &str, carries: impl Fn(u16) -> bool) -> Result<(u16, Option<T>), Failure> {
        let fail = |detail: String| Failure::new(API_FAILED, format!("GET {path}: {detail}"));
        let stream = self.send("GET", path, None, &[])?;
        let mut body = std::io::BufReader::new(Within { stream, system: self }).take(MAX_INSPECT);
        let head = Self::head(&mut body, "GET", path)?;
        let status = status(&head).map_err(|detail| fail(detail.to_owned()))?;
        if !carries(status) {
            return Ok((status, None));
        }
        let mut fields = serde_json::Deserializer::from_reader(&mut body);
        let read = T::deserialize(&mut fields).and_then(|value| fields.end().map(|()| value));
        let value = read.map_err(|error| match error.io_error_kind() {
            Some(kind) => io_failure("GET", path, &std::io::Error::from(kind)),
            None if body.limit() == 0 => fail(format!("an answer over {MAX_INSPECT} bytes")),
            None => fail(format!("HTTP 200: an answer that is not the expected JSON: {error}")),
        })?;
        if self.remaining().is_none() {
            return Err(Failure::new(TIMEOUT, format!("GET {path}: past the deadline")));
        }
        Ok((status, Some(value)))
    }

    /// Sends one request and answers only Docker's status and whether the answer names a `Location`; its body is never read.
    pub(crate) fn status(&self, method: &str, path: &str) -> Result<(u16, bool), Failure> {
        let stream = self.send(method, path, None, &[])?;
        let mut answer = std::io::BufReader::new(Within { stream, system: self });
        let head = Self::head(&mut answer, method, path)?;
        let status = status(&head).map_err(|detail| Failure::new(API_FAILED, format!("{method} {path}: {detail}")))?;
        let location = String::from_utf8_lossy(&head).lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(key, value)| key.trim().eq_ignore_ascii_case("location") && !value.trim().is_empty())
        });
        if self.remaining().is_none() {
            return Err(Failure::new(TIMEOUT, format!("{method} {path}: past the deadline")));
        }
        Ok((status, location))
    }

    /// Pulls one image. Docker answers a stream of JSON objects; an object with `error` is a pull failure. The stream,
    /// including that error text, is not copied into the detail or the receipt.
    pub(crate) fn pull(&self, path: &str) -> Result<(), Failure> {
        self.pull_with_auth(path, None)
    }

    /// [`Self::pull`] with an `X-Registry-Auth` value: the registry credential, which no failure detail ever carries.
    pub(crate) fn pull_with_auth(&self, path: &str, auth: Option<&str>) -> Result<(), Failure> {
        let fail = |detail: String| Failure::new("docker.pull_failed", detail);
        let header = auth.map(|auth| format!("X-Registry-Auth: {auth}\r\n"));
        let stream = self.send_with("POST", path, None, header.as_deref().unwrap_or(""), &[])?;
        let mut body = std::io::BufReader::new(Within { stream, system: self }).take(MAX_INSPECT);
        let head = Self::head(&mut body, "POST", path).map_err(|failure| fail(failure.detail))?;
        let code = status(&head).map_err(|detail| fail(detail.to_owned()))?;
        if code != 200 {
            return Err(fail(format!("HTTP {code}")));
        }
        let mut values = serde_json::Deserializer::from_reader(&mut body).into_iter::<Value>();
        let mut saw = false;
        loop {
            match values.next() {
                Some(Ok(value)) => {
                    saw = true;
                    if streamed_pull_error(&value) {
                        return Err(fail("the pull failed".to_owned()));
                    }
                }
                Some(Err(error)) if error.is_eof() && saw => break,
                Some(Err(error)) => return Err(fail(format!("an answer that is not JSON: {error}"))),
                None => break,
            }
        }
        if !saw {
            return Err(fail("an empty pull".to_owned()));
        }
        if self.remaining().is_none() {
            return Err(Failure::new(TIMEOUT, format!("POST {path}: past the deadline")));
        }
        Ok(())
    }

    /// Reads an answer's headers, up to and including the blank line that ends them, within the deadline.
    fn head(answer: &mut impl std::io::Read, method: &str, path: &str) -> Result<Vec<u8>, Failure> {
        let fail = |detail: &str| Failure::new(API_FAILED, format!("{method} {path}: {detail}"));
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0_u8; 1];
            match answer.read(&mut byte) {
                Ok(0) => return Err(fail("an answer without headers")),
                Ok(_) if head.len() >= MAX_HEAD => return Err(fail("headers over the limit")),
                Ok(_) => head.push(byte[0]),
                Err(error) => return Err(io_failure(method, path, &error)),
            }
        }
        Ok(head)
    }

    /// Connects and sends one request, within the deadline, and answers the open connection. `body` is sent after the
    /// headers and is never copied into an error.
    fn send(&self, method: &str, path: &str, content_type: Option<&str>, body: &[u8]) -> Result<UnixStream, Failure> {
        self.send_with(method, path, content_type, "", body)
    }

    /// [`Self::send`] with `extra`, more header lines, each ending in CRLF.
    fn send_with(&self, method: &str, path: &str, content_type: Option<&str>, extra: &str, body: &[u8]) -> Result<UnixStream, Failure> {
        let late = || Failure::new(TIMEOUT, format!("{method} {path}: past the deadline"));
        let io = |error: std::io::Error| io_failure(method, path, &error);
        let mut stream = self.connect().map_err(io)?;
        let content_type = content_type.map_or_else(String::new, |kind| format!("Content-Type: {kind}\r\n"));
        let header = format!(
            "{method} {path} HTTP/1.0\r\nHost: docker\r\n{content_type}{extra}Content-Length: {}\r\n\r\n",
            body.len()
        );
        let mut request = header.into_bytes();
        request.extend_from_slice(body);
        let mut sent = 0;
        while sent < request.len() {
            stream
                .set_write_timeout(Some(self.remaining().ok_or_else(late)?))
                .map_err(io)?;
            match stream.write(&request[sent..]) {
                Ok(0) => {
                    return Err(Failure::new(
                        API_FAILED,
                        format!("{method} {path}: the socket closed"),
                    ))
                }
                Ok(written) => sent += written,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io(error)),
            }
        }
        Ok(stream)
    }

    /// Connects within the time left. A unix connect blocks while the server's backlog is full, so it runs on its own thread,
    /// which ends with the connect.
    fn connect(&self) -> std::io::Result<UnixStream> {
        let left = self.remaining().ok_or(std::io::ErrorKind::TimedOut)?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let socket = self.socket.clone();
        std::thread::spawn(move || {
            let _ = sender.send(UnixStream::connect(socket));
        });
        receiver
            .recv_timeout(left)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
    }
}

/// A connection whose every read waits only for the time left before its deadline.
struct Within<'system> {
    stream: UnixStream,
    system: &'system NodeSystem,
}

impl std::io::Read for Within<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let left = self.system.remaining().ok_or(std::io::ErrorKind::TimedOut)?;
        self.stream.set_read_timeout(Some(left))?;
        loop {
            match self.stream.read(buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }
}

fn io_failure(method: &str, path: &str, error: &std::io::Error) -> Failure {
    let code = if matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) {
        TIMEOUT
    } else {
        API_FAILED
    };
    Failure::new(code, format!("{method} {path}: {error}"))
}

/// Whether one object of a pull stream reports a failure. The text itself is never kept: registry and proxy
/// diagnostics can carry credentials.
fn streamed_pull_error(value: &Value) -> bool {
    let reported = |key: &str| matches!(value.get(key), Some(Value::String(_) | Value::Object(_)));
    reported("error") || reported("errorDetail")
}

/// The status of an answer's headers, which must not announce a chunked body.
fn status(head: &[u8]) -> Result<u16, &'static str> {
    let head = std::str::from_utf8(head).map_err(|_| "headers that are not UTF-8")?;
    let status: u16 = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("an answer without a status")?;
    if head
        .lines()
        .any(|line| line.to_ascii_lowercase().replace(' ', "") == "transfer-encoding:chunked")
    {
        return Err("a chunked answer");
    }
    Ok(status)
}

/// Parses one HTTP answer: its status, and its body as JSON when it has one.
fn parse(raw: &[u8]) -> Result<Answer, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("an answer without headers")?;
    let status = status(&raw[..split])?;
    let content = &raw[split + 4..];
    let body = if content.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(content)
            .map_err(|error| format!("HTTP {status}: an answer that is not JSON: {error}"))?
    };
    Ok(Answer { status, body })
}

/// Encodes `text` for one path segment or query value.
pub(crate) fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(char::from(byte)),
            _ => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
            }
        }
    }
    out
}

impl NodeSystem {
    /// Checks whether Docker can prove that the recorded container run has ended.
    ///
    /// # Errors
    /// Refuses a malformed identity or an inconclusive Docker response.
    pub fn exact_run_ended(&self, id: &str, started_at: &str) -> Result<bool, Failure> {
        use crate::container::started;

        let unavailable = || {
            Failure::new(
                "docker.run_unverified",
                "the recorded container run could not be checked",
            )
        };
        if !full_id(id) {
            return Err(unavailable());
        }
        let original = started(started_at).ok_or_else(unavailable)?;
        let (status, found) = self.read_fields::<ContainerRun>(&format!("/containers/{id}/json"))?;
        if status == 404 {
            return Ok(true);
        }
        let found = found
            .filter(|found| found.id == id)
            .ok_or_else(unavailable)?;
        let current = started(&found.state.started_at).ok_or_else(unavailable)?;
        Ok(current > original
            || (current == original && matches!(found.state.status.as_str(), "exited" | "dead")))
    }

    /// Returns the init PID of the exact running container, without retaining its environment or other configuration.
    ///
    /// # Errors
    ///
    /// The ID is malformed, the inspect failed, or Docker reports a different run.
    pub fn exact_running_pid(&self, id: &str, started_at: &str) -> Result<u32, Failure> {
        Ok(self.exact_running(id, started_at)?.state.pid)
    }

    /// Restart the exact running container and return the start time of its new run.
    ///
    /// # Errors
    ///
    /// The run changed, the restart failed, or Docker did not report the same ID with a new start time.
    pub fn restart_exact_running(&self, id: &str, started_at: &str) -> Result<String, Failure> {
        self.exact_running(id, started_at)?;
        let path = format!("/containers/{id}");
        let answer = self.request("POST", &format!("{path}/restart"))?;
        let (_, found) = self.read_fields::<ExactContainer>(&format!("{path}/json"))?;
        found
            .filter(|found| {
                answer.status == 204
                    && found.id == id
                    && found.state.status == "running"
                    && !found.state.started_at.is_empty()
                    && found.state.started_at != started_at
            })
            .map(|found| found.state.started_at)
            .ok_or_else(|| {
                Failure::new(
                    "docker.restart_unverified",
                    "the exact container restart could not be verified",
                )
            })
    }

    /// Returns the single IPv4 endpoint and init PID of the exact running container.
    ///
    /// # Errors
    ///
    /// The run changed or has no unambiguous IPv4 endpoint.
    pub fn exact_running_ipv4(
        &self,
        id: &str,
        started_at: &str,
    ) -> Result<(u32, std::net::Ipv4Addr), Failure> {
        let run = self.exact_running(id, started_at)?;
        let mut endpoints = run
            .network_settings
            .into_iter()
            .flat_map(|settings| settings.networks.into_iter().flatten())
            .filter_map(|(_, network)| network.ip_address?.parse::<std::net::Ipv4Addr>().ok())
            .filter(|ip| {
                !ip.is_unspecified()
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && !ip.is_broadcast()
            });
        let Some(ip) = endpoints.next().filter(|_| endpoints.next().is_none()) else {
            return Err(Failure::new(
                "docker.endpoint_unavailable",
                "the named container has no unique IPv4 endpoint",
            ));
        };
        Ok((run.state.pid, ip))
    }

    /// Verifies a TCP endpoint is published by the named running container.
    ///
    /// # Errors
    ///
    /// The run changed, the inspect failed, or the endpoint is not a matching TCP binding.
    pub fn exact_published_tcp(
        &self,
        id: &str,
        started_at: &str,
        port: u16,
        endpoint: std::net::SocketAddr,
    ) -> Result<u32, Failure> {
        let found = self.exact_running(id, started_at)?;
        let stale = || Failure::new("docker.run_changed", "the named container run is unavailable");
        let bindings = found
            .network_settings
            .and_then(|network| network.ports)
            .and_then(|mut ports| ports.remove(&format!("{port}/tcp")).flatten())
            .ok_or_else(stale)?;
        if !bindings.iter().any(|binding| {
            binding.port.parse::<u16>() == Ok(endpoint.port())
                && (binding.ip == endpoint.ip()
                    || (binding.ip.is_unspecified()
                        && endpoint.ip().is_loopback()
                        && binding.ip.is_ipv4() == endpoint.is_ipv4()))
        }) {
            return Err(stale());
        }
        Ok(found.state.pid)
    }

    fn exact_running(&self, id: &str, started_at: &str) -> Result<ExactContainer, Failure> {
        let stale = || {
            Failure::new(
                "docker.run_changed",
                "the named container run is unavailable",
            )
        };
        if !full_id(id) {
            return Err(stale());
        }
        let (_, found) = self.read_fields::<ExactContainer>(&format!("/containers/{id}/json"))?;
        let found = found.ok_or_else(stale)?;
        if found.id != id
            || found.state.status != "running"
            || found.state.started_at != started_at
            || found.state.pid == 0
            || matches!(found.host_config.network_mode.as_str(), "host" | "")
            || found.host_config.network_mode.starts_with("container:")
        {
            return Err(stale());
        }
        Ok(found)
    }
}

fn full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerRun {
    id: String,
    state: ExactState,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ExactContainer {
    id: String,
    state: ExactState,
    host_config: ExactHostConfig,
    network_settings: Option<ExactNetworkSettings>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ExactState {
    status: String,
    started_at: String,
    pid: u32,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ExactHostConfig {
    network_mode: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ExactNetworkSettings {
    ports: Option<std::collections::BTreeMap<String, Option<Vec<ExactBinding>>>>,
    networks: Option<std::collections::BTreeMap<String, ExactNetwork>>,
}

#[derive(serde::Deserialize)]
struct ExactBinding {
    #[serde(rename = "HostIp")]
    ip: std::net::IpAddr,
    #[serde(rename = "HostPort")]
    port: String,
}

#[derive(serde::Deserialize)]
struct ExactNetwork {
    #[serde(rename = "IPAddress")]
    ip_address: Option<String>,
}

#[cfg(test)]
mod exact_run_tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::NodeSystem;

    #[test]
    fn exact_attachment_requires_the_full_running_private_network_identity() {
        let id = "a".repeat(64);
        let started_at = "2026-12-02T10:00:00.900Z";
        for (returned_id, start, status, mode, accepted) in [
            (id.as_str(), started_at, "running", "bridge", true),
            (id.as_str(), started_at, "running", "host", false),
            (id.as_str(), started_at, "running", "container:other", false),
            (id.as_str(), started_at, "exited", "bridge", false),
            (
                id.as_str(),
                "2026-12-02T10:00:01Z",
                "running",
                "bridge",
                false,
            ),
            ("different", started_at, "running", "bridge", false),
        ] {
            let body = json!({
                "Id": returned_id,
                "State": {"Status": status, "StartedAt": start, "Pid": 2345},
                "HostConfig": {"NetworkMode": mode},
                "Config": {"Env": ["FIXTURE_SECRET=ignored"]},
            });
            with_inspect(&id, 200, &body, |api| {
                assert_eq!(
                    api.exact_running_pid(&id, started_at).ok(),
                    accepted.then_some(2345)
                );
            });
        }
    }
    #[test]
    fn exact_attachment_refuses_ambiguous_or_loopback_service_addresses() {
        let id = "b".repeat(64);
        let start = "2026-12-02T10:00:00Z";
        for (networks, expected) in [
            (
                json!({"backend": {"IPAddress": "172.20.0.5"}}),
                Some((3456, [172, 20, 0, 5].into())),
            ),
            (json!({"backend": {"IPAddress": "127.0.0.1"}}), None),
            (
                json!({"backend": {"IPAddress": "172.20.0.5"}, "other": {"IPAddress": "172.21.0.5"}}),
                None,
            ),
        ] {
            let body = json!({
                "Id": id,
                "State": {"Status": "running", "StartedAt": start, "Pid": 3456},
                "HostConfig": {"NetworkMode": "backend"},
                "NetworkSettings": {"Networks": networks},
            });
            with_inspect(&id, 200, &body, |api| {
                assert_eq!(api.exact_running_ipv4(&id, start).ok(), expected);
            });
        }
    }

    #[test]
    fn published_attachment_requires_the_matching_tcp_address_and_port() {
        let id = "a".repeat(64);
        let started_at = "2026-12-02T10:00:00.900Z";
        let body = json!({
            "Id": id,
            "State": {"Status": "running", "StartedAt": started_at, "Pid": 2345},
            "HostConfig": {"NetworkMode": "bridge"},
            "NetworkSettings": {"Ports": {
                "6379/tcp": [
                    {"HostIp":"10.45.0.3", "HostPort":"42731"},
                    {"HostIp":"0.0.0.0", "HostPort":"42732"}
                ],
                "6380/udp": [{"HostIp":"10.45.0.3", "HostPort":"42731"}],
                "6381/tcp": null,
            }},
        });
        for (port, endpoint, accepted) in [
            (6379, "10.45.0.3:42731", true),
            (6379, "127.0.0.1:42732", true),
            (6379, "10.45.0.3:42732", false),
            (6379, "10.45.0.4:42731", false),
            (6379, "10.45.0.3:42730", false),
            (6379, "[::1]:42732", false),
            (6380, "10.45.0.3:42731", false),
            (6381, "10.45.0.3:42731", false),
        ] {
            with_inspect(&id, 200, &body, |api| {
                assert_eq!(
                    api.exact_published_tcp(&id, started_at, port, endpoint.parse().unwrap())
                        .ok(),
                    accepted.then_some(2345)
                );
            });
        }
    }

    #[test]
    fn drain_requires_docker_evidence_that_the_exact_run_ended() {
        let id = "a".repeat(64);
        let start = "2026-12-02T10:00:00.900Z";
        for (returned_id, observed_start, state, status, expected) in [
            (id.as_str(), start, "running", 200, Some(false)),
            (id.as_str(), start, "paused", 200, Some(false)),
            (id.as_str(), start, "exited", 200, Some(true)),
            (
                id.as_str(),
                "2026-12-02T10:00:00.901Z",
                "running",
                200,
                Some(true),
            ),
            (
                id.as_str(),
                "2026-12-02T10:00:00.899Z",
                "exited",
                200,
                Some(false),
            ),
            ("different", start, "exited", 200, None),
            (id.as_str(), "invalid", "running", 200, None),
            ("", "", "", 404, Some(true)),
            ("", "", "", 500, None),
        ] {
            let body = json!({
                "Id": returned_id,
                "State": {"Status": state, "StartedAt": observed_start, "Pid": 2345},
            });
            with_inspect(&id, status, &body, |api| {
                assert_eq!(api.exact_run_ended(&id, start).ok(), expected);
            });
        }
    }

    fn with_inspect(id: &str, status: u16, body: &serde_json::Value, check: impl FnOnce(NodeSystem)) {
        let directory = tempfile::tempdir().expect("socket directory");
        let socket = directory.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).expect("mock Docker socket");
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().expect("inspect");
                let mut request = String::new();
                let mut reader = BufReader::new(&stream);
                reader.read_line(&mut request).expect("request line");
                assert_eq!(request, format!("GET /containers/{id}/json HTTP/1.0\r\n"));
                loop {
                    request.clear();
                    reader.read_line(&mut request).expect("header");
                    if request == "\r\n" || request.is_empty() {
                        break;
                    }
                }
                let response = format!("HTTP/1.0 {status} mock\r\n\r\n{body}");
                stream.write_all(response.as_bytes()).expect("inspect response");
            });
            check(NodeSystem::new(
                &socket,
                Instant::now() + Duration::from_secs(2),
            ));
            server.join().expect("inspect request");
        });
    }
}
