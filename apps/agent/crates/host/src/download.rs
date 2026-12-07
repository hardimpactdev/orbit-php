//! Installs one immutable, digest-pinned HTTPS artifact at an absent or digest-pinned destination.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{absolute, fs, invalid, parse, Failure, Ids, Owner, System, DIGEST};

const FAILED: &str = "file.download_failed";
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_URL: usize = 4096;
const USER_AGENT: &str = "executor-download";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    url: String,
    #[serde(default)]
    redirect_hosts: Vec<String>,
    sha256: String,
    max_bytes: u64,
    budget_ms: u64,
    owner: Owner,
    expected: Expected,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Expected {
    Absent(Absent),
    Revision(Revision),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Absent {
    Absent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    sha256: String,
}

/// A published file and the verified metadata at its name.
#[derive(Debug, Serialize)]
pub struct Download {
    changes: u32,
    sha256: String,
    uid: u32,
    gid: u32,
    mode: u32,
}

fn failed() -> Failure {
    Failure::new(FAILED, "artifact transfer or read-back failed")
}

fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "artifact destination already holds a different entry",
    )
}

/// Downloads one HTTPS file within a byte and time budget, publishing it atomically if its destination matches the expected revision.
///
/// # Errors
///
/// Invalid input, a disallowed redirect, a failed or oversized download, digest mismatch, or a destination conflict.
pub fn download_ensure(
    system: &impl System,
    value: &serde_json::Value,
) -> Result<Download, Failure> {
    ensure(system, value, fetch)
}

#[expect(clippy::too_many_lines, reason = "Keep the digest guard and publication sequence in one place")]
fn ensure(
    system: &impl System,
    value: &serde_json::Value,
    fetch: impl Fn(&str, Duration, u64, &mut File) -> Result<Option<String>, Failure>,
) -> Result<Download, Failure> {
    let input: Input = parse(value)?;
    if !absolute(&input.path)
        || url_host(&input.url).is_none()
        || !DIGEST.is_match(&input.sha256)
        || matches!(&input.expected, Expected::Revision(revision) if !DIGEST.is_match(&revision.sha256))
        || !input.owner.valid()
        || input.redirect_hosts.len() > 5
        || !input.redirect_hosts.iter().all(|host| hostname(host))
        || !(1..=MAX_BYTES).contains(&input.max_bytes)
        || !(1..=90_000).contains(&input.budget_ms)
    {
        return Err(invalid("download"));
    }
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    let ids = input.owner.ids(system, FAILED)?;
    let executor_uid = rustix::process::geteuid().as_raw();
    if ids.uid != executor_uid || ids.mode & 0o7022 != 0 {
        return Err(invalid("download owner or mode"));
    }
    let destination = system.path(&input.path);
    let leaf = destination
        .file_name()
        .ok_or_else(|| invalid("download path"))?;
    let folder = rustix::fs::open(
        destination
            .parent()
            .ok_or_else(|| invalid("download path"))?,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| failed())?;
    let metadata = rustix::fs::fstat(&folder).map_err(|_| failed())?;
    if metadata.st_uid != executor_uid || metadata.st_mode & 0o022 != 0 {
        return Err(Failure::new(
            FAILED,
            "destination directory must be owned by the executor and protected from other writers",
        ));
    }
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd())).join(leaf);
    let result = |changes| Download {
        changes,
        sha256: input.sha256.clone(),
        uid: ids.uid,
        gid: ids.gid,
        mode: ids.mode,
    };

    if ready(&pinned, &input, ids)? {
        return Ok(result(0));
    }
    let (temporary, mut file) = fs::scratch(&pinned, "download", |name| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(name)
    })
    .map_err(|_| failed())?;
    let publish = (|| {
        let mut url = input.url.clone();
        let initial_host = url_host(&input.url).ok_or_else(failed)?;
        let mut remaining = input.max_bytes;
        for hop in 0..=3 {
            file.set_len(0).map_err(|_| failed())?;
            file.rewind().map_err(|_| failed())?;
            let left = deadline.saturating_duration_since(system.now());
            let next = fetch(&url, left, remaining, &mut file)?;
            let bytes = file.metadata().map_err(|_| failed())?.len();
            remaining = remaining.checked_sub(bytes).ok_or_else(failed)?;
            let Some(next) = next else { break };
            if hop == 3
                || remaining == 0
                || !url_host(&next).is_some_and(|host| {
                    host.eq_ignore_ascii_case(initial_host)
                        || input
                            .redirect_hosts
                            .iter()
                            .any(|allowed| host.eq_ignore_ascii_case(allowed))
                })
            {
                return Err(Failure::new(
                    FAILED,
                    "artifact redirect is outside the signed policy",
                ));
            }
            url = next;
        }
        if file_digest(&mut file, input.max_bytes)? != input.sha256 {
            return Err(Failure::new(
                "file.download_digest_mismatch",
                "download did not match the signed digest",
            ));
        }
        fchown(&file, Some(ids.uid), Some(ids.gid)).map_err(|_| failed())?;
        file.set_permissions(Permissions::from_mode(ids.mode))
            .map_err(|_| failed())?;
        file.sync_all().map_err(|_| failed())?;
        let scratch = temporary.file_name().ok_or_else(failed)?;
        let current = ready(&pinned, &input, ids)?;
        if system.now() >= deadline {
            return Err(failed());
        }
        let changes = if current {
            0
        } else {
            match &input.expected {
                Expected::Absent(_) => match rustix::fs::renameat_with(
                    &folder,
                    scratch,
                    &folder,
                    leaf,
                    RenameFlags::NOREPLACE,
                ) {
                    Ok(()) => 1,
                    Err(rustix::io::Errno::EXIST) if ready(&pinned, &input, ids)? => 0,
                    Err(rustix::io::Errno::EXIST) => return Err(conflict()),
                    Err(_) => return Err(failed()),
                },
                Expected::Revision(_) => {
                    rustix::fs::renameat(&folder, scratch, &folder, leaf).map_err(|_| failed())?;
                    1
                }
            }
        };
        File::from(folder.try_clone().map_err(|_| failed())?)
            .sync_all()
            .map_err(|_| failed())?;
        if !ready(&pinned, &input, ids)? {
            return Err(failed());
        }
        Ok(result(changes))
    })();
    match std::fs::remove_file(temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(failed()),
    }
    publish
}

fn ready(path: &Path, input: &Input, ids: Ids) -> Result<bool, Failure> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(fs::NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match &input.expected {
                Expected::Absent(_) => Ok(false),
                Expected::Revision(_) => Err(conflict()),
            };
        }
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Err(conflict()),
        Err(_) => return Err(failed()),
    };
    let meta = file.metadata().map_err(|_| failed())?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.len() > input.max_bytes
        || (meta.uid(), meta.gid(), meta.mode() & 0o7777) != (ids.uid, ids.gid, ids.mode)
    {
        return Err(conflict());
    }
    let digest = file_digest(&mut file, input.max_bytes)?;
    if digest == input.sha256 {
        return Ok(true);
    }
    match &input.expected {
        Expected::Revision(revision) if digest == revision.sha256 => Ok(false),
        _ => Err(conflict()),
    }
}

fn file_digest(file: &mut File, max: u64) -> Result<String, Failure> {
    file.rewind().map_err(|_| failed())?;
    let mut hasher = Sha256::new();
    if io::copy(&mut file.take(max + 1), &mut hasher).map_err(|_| failed())? > max {
        return Err(failed());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn hostname(host: &str) -> bool {
    host.contains('.')
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_alphabetic()))
}

fn url_host(url: &str) -> Option<&str> {
    if url.len() > MAX_URL
        || !url.bytes().all(|byte| byte.is_ascii_graphic())
        || url.contains(['"', '\\', '#'])
    {
        return None;
    }
    let (host, _) = url.strip_prefix("https://")?.split_once('/')?;
    hostname(host).then_some(host)
}

/// The longest proxy setting used; a longer one is ignored rather than truncated.
const MAX_PROXY_SETTING: usize = 4096;

/// The HTTPS proxy the executor's environment names, with its exclusions, read as curl reads them: `https_proxy`, then
/// `HTTPS_PROXY`; `no_proxy`, then `NO_PROXY`. A Node whose service unit sets a proxy (the nested fleet's
/// `50-inner-fleet-proxy.conf`) reaches artifacts only through it. The URL is always HTTPS, so `HTTP_PROXY` plays no part.
/// The proxy must be a plain `http://host:port` relay with no credentials, as the Git fetch path takes it; any other value
/// is ignored. `None` without a usable proxy setting: the client then connects directly.
fn proxy(lookup: impl Fn(&str) -> Option<String>) -> Option<reqwest::Proxy> {
    let first = |names: [&str; 2], usable: fn(&str) -> bool| {
        names
            .into_iter()
            .filter_map(&lookup)
            .find(|value| !value.is_empty() && value.len() <= MAX_PROXY_SETTING && usable(value))
    };
    let target = first(["https_proxy", "HTTPS_PROXY"], plain_proxy)?;
    let excluded = first(["no_proxy", "NO_PROXY"], |_| true).unwrap_or_default();
    Some(reqwest::Proxy::https(target).ok()?.no_proxy(reqwest::NoProxy::from_string(&excluded)))
}

/// `http://host:port`, optionally with a final `/`: a host name or IPv4 address, a port from 1 to 65535, and no credentials,
/// path or query.
fn plain_proxy(value: &str) -> bool {
    let Some((host, port)) = value
        .strip_prefix("http://")
        .map(|authority| authority.strip_suffix('/').unwrap_or(authority))
        .and_then(|authority| authority.rsplit_once(':'))
    else {
        return false;
    };
    !host.is_empty()
        && host.len() <= 253
        && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}

/// One request of at most `max` body bytes within `left`, with no redirect followed: the next URL, made absolute against
/// this one as curl's `redirect_url` was, goes back to the caller, which checks it against the signed policy first.
/// Only HTTPS, the executor's HTTPS proxy unless excluded ([`proxy`]), the host's own trust store, and no content encoding.
fn fetch(url: &str, left: Duration, max: u64, dest: &mut File) -> Result<Option<String>, Failure> {
    if left.as_millis() == 0 {
        return Err(failed());
    }
    let current = reqwest::Url::parse(url).map_err(|_| failed())?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| failed())?;
    let client = client(left, proxy(|name| std::env::var(name).ok())).https_only(true).build().map_err(|_| failed())?;
    runtime.block_on(async {
        tokio::time::timeout(left, transfer(&client, current, max, dest)).await.map_err(|_| failed())?
    })
}

/// The fixed client: no redirect, no proxy but `proxy` (the system proxy lookup stays off), the host's trust store.
fn client(left: Duration, proxy: Option<reqwest::Proxy>) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .tls_built_in_native_certs(true)
        .user_agent(USER_AGENT)
        .timeout(left);
    match proxy {
        Some(proxy) => builder.proxy(proxy),
        None => builder,
    }
}

async fn transfer(client: &reqwest::Client, url: reqwest::Url, max: u64, dest: &mut File) -> Result<Option<String>, Failure> {
    let mut response = client.get(url.clone()).send().await.map_err(|_| failed())?;
    let next = match response.status().as_u16() {
        200 => None,
        301 | 302 | 303 | 307 | 308 => {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(failed)?;
            let next = url.join(location).map_err(|_| failed())?;
            if next.as_str().len() > MAX_URL || url_host(next.as_str()).is_none() {
                return Err(failed());
            }
            Some(next.to_string())
        }
        _ => return Err(failed()),
    };
    if response.content_length().is_some_and(|length| length > max) {
        return Err(failed());
    }
    let mut length = 0_u64;
    while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
        length = length
            .checked_add(u64::try_from(chunk.len()).map_err(|_| failed())?)
            .filter(|total| *total <= max)
            .ok_or_else(failed)?;
        dest.write_all(&chunk).map_err(|_| failed())?;
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeSystem;
    use std::process::Command;

    fn scratch() -> File {
        File::from(rustix::fs::memfd_create("download-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap())
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// Answers one connection with `reply` (the raw HTTP response), after `delay`; hands back the first bytes it read.
    async fn serve(reply: &'static [u8], delay: Duration) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<u8>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 2048];
            let read = socket.read(&mut request).await.unwrap_or(0);
            request.truncate(read);
            tokio::time::sleep(delay).await;
            let _ = socket.write_all(reply).await;
            let _ = socket.shutdown().await;
            request
        });
        (address, task)
    }

    #[test]
    fn transfer_follows_no_redirect_and_bounds_status_size_and_time() {
        type Case = (&'static str, &'static [u8], u64, u64, Result<Option<&'static str>, ()>, &'static [u8]);
        let cases: [Case; 9] = [
            ("200 body", b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nrelease", 64, 0, Ok(None), b"release"),
            ("200 at the limit", b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nrelease", 7, 0, Ok(None), b"release"),
            ("declared too large", b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nrelease", 6, 0, Err(()), b""),
            (
                "chunked too large",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nrele\r\n3\r\nase\r\n0\r\n\r\n",
                6,
                0,
                Err(()),
                b"rele",
            ),
            (
                "absolute redirect",
                b"HTTP/1.1 302 Found\r\nLocation: https://assets.example.org/a?s=1\r\nContent-Length: 0\r\n\r\n",
                64,
                0,
                Ok(Some("https://assets.example.org/a?s=1")),
                b"",
            ),
            (
                "307 redirect with body",
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: https://assets.example.org/b\r\nContent-Length: 4\r\n\r\nmove",
                64,
                0,
                Ok(Some("https://assets.example.org/b")),
                b"move",
            ),
            (
                "plain HTTP redirect",
                b"HTTP/1.1 301 Moved\r\nLocation: http://assets.example.org/a\r\nContent-Length: 0\r\n\r\n",
                64,
                0,
                Err(()),
                b"",
            ),
            ("not found", b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\n\r\nnope", 64, 0, Err(()), b""),
            ("too slow", b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nrelease", 64, 600, Err(()), b""),
        ];
        let runtime = runtime();
        for (name, reply, max, delay, expected, body) in cases {
            let mut file = scratch();
            let left = Duration::from_millis(300);
            let outcome = runtime.block_on(async {
                let (address, _) = serve(reply, Duration::from_millis(delay)).await;
                let url = reqwest::Url::parse(&format!("http://{address}/dir/file")).unwrap();
                let client = client(left, None).build().unwrap();
                tokio::time::timeout(left, transfer(&client, url, max, &mut file))
                    .await
                    .map_err(|_| failed())
                    .and_then(|result| result)
            });
            assert_eq!(outcome.map_err(|_| ()), expected.map(|next| next.map(str::to_owned)), "{name}");
            let mut written = Vec::new();
            file.rewind().unwrap();
            file.read_to_end(&mut written).unwrap();
            assert_eq!(written, body, "{name}");
        }
    }

    #[test]
    fn relative_redirect_becomes_absolute_against_the_request() {
        let mut file = scratch();
        // A relative Location joins the request URL, as curl's redirect_url did; a plain-HTTP origin then fails the HTTPS check.
        let outcome = runtime().block_on(async {
            let (address, _) = serve(b"HTTP/1.1 302 Found\r\nLocation: other\r\nContent-Length: 0\r\n\r\n", Duration::ZERO).await;
            let url = reqwest::Url::parse(&format!("http://{address}/dir/file")).unwrap();
            transfer(&client(Duration::from_secs(1), None).build().unwrap(), url, 64, &mut file).await
        });
        assert!(outcome.is_err());
        let base = reqwest::Url::parse("https://release.example.org/dir/file").unwrap();
        assert_eq!(base.join("other").unwrap().as_str(), "https://release.example.org/dir/other");
    }

    #[test]
    fn fetch_refuses_plain_http_and_an_empty_budget() {
        let mut file = scratch();
        assert!(fetch("http://127.0.0.1:9/file", Duration::from_secs(1), 64, &mut file).is_err());
        assert!(fetch("https://release.example.org/file", Duration::from_micros(500), 64, &mut file).is_err());
    }

    #[test]
    fn proxy_reads_the_https_settings_as_curl_does() {
        let service = |name: &str| match name {
            "https_proxy" => Some(String::new()),
            "HTTPS_PROXY" => Some("http://10.232.2.1:3128".to_owned()),
            "no_proxy" => Some("x".repeat(MAX_PROXY_SETTING + 1)),
            "NO_PROXY" => Some("localhost,.orbit,10.45.0.0/24".to_owned()),
            "HTTP_PROXY" | "http_proxy" | "ALL_PROXY" => Some("http://10.0.0.9:1".to_owned()),
            _ => None,
        };
        let debug = format!("{:?}", proxy(service).unwrap());
        assert!(debug.contains("Ipv4(10.232.2.1)") && debug.contains("Some(3128)") && debug.contains(".orbit"), "{debug}");
        assert!(proxy(|name| (name == "https_proxy").then(|| "http://lower:1".to_owned())).is_some());
        // Neither HTTP_PROXY nor ALL_PROXY applies to an HTTPS URL; an unparsable value names no proxy.
        let other = |name: &str| matches!(name, "HTTP_PROXY" | "http_proxy" | "ALL_PROXY").then(|| "http://p:1".to_owned());
        assert!(proxy(other).is_none());
        assert!(proxy(|_| None).is_none());
        assert!(proxy(|name| (name == "HTTPS_PROXY").then(|| "::not a url::".to_owned())).is_none());
        // Only a plain relay: no credentials, path, other scheme or missing port; an unusable https_proxy falls to HTTPS_PROXY.
        let unusable = [
            "http://user:secret@10.0.0.1:3128",
            "http://10.0.0.1:3128/path",
            "https://10.0.0.1:3128",
            "http://10.0.0.1",
            "http://10.0.0.1:0",
            "http://[::1]:3128",
        ];
        for value in unusable {
            assert!(proxy(|name| (name == "HTTPS_PROXY").then(|| value.to_owned())).is_none(), "{value}");
        }
        assert!(proxy(|name| (name == "HTTPS_PROXY").then(|| "http://proxy.orbit:3128/".to_owned())).is_some());
        let fallback = |name: &str| match name {
            "https_proxy" => Some("http://user:secret@10.0.0.1:3128".to_owned()),
            "HTTPS_PROXY" => Some("http://10.232.2.1:3128".to_owned()),
            _ => None,
        };
        assert!(format!("{:?}", proxy(fallback).unwrap()).contains("Ipv4(10.232.2.1)"));
    }

    #[test]
    fn https_goes_through_the_proxy_unless_no_proxy_excludes_the_host() {
        let runtime = runtime();
        let attempt = |no_proxy: &'static str| {
            runtime.block_on(async {
                let (proxy_at, proxied) = serve(b"HTTP/1.1 502 Bad Gateway\r\n\r\n", Duration::ZERO).await;
                let (origin_at, direct) = serve(b"", Duration::ZERO).await;
                let settings = move |name: &str| match name {
                    "HTTPS_PROXY" => Some(format!("http://{proxy_at}")),
                    "NO_PROXY" => Some(no_proxy.to_owned()),
                    _ => None,
                };
                let client = client(Duration::from_secs(2), proxy(settings)).https_only(true).build().unwrap();
                let url = reqwest::Url::parse(&format!("https://{origin_at}/file")).unwrap();
                assert!(transfer(&client, url, 64, &mut scratch()).await.is_err());
                let first = |task: tokio::task::JoinHandle<Vec<u8>>| async move {
                    match tokio::time::timeout(Duration::from_millis(200), task).await {
                        Ok(read) => read.unwrap(),
                        Err(_) => Vec::new(),
                    }
                };
                (origin_at, first(proxied).await, first(direct).await)
            })
        };
        let (origin, proxied, direct) = attempt("localhost");
        assert!(proxied.starts_with(format!("CONNECT {origin} HTTP/1.1").as_bytes()), "{}", String::from_utf8_lossy(&proxied));
        assert_eq!(direct, b"");
        // Excluded: the client opens TLS to the origin itself (a handshake record, 0x16), and the proxy sees nothing.
        let (_, proxied, direct) = attempt("127.0.0.1");
        assert_eq!(proxied, b"");
        assert_eq!(direct.first(), Some(&0x16));
    }


    #[test]
    fn download_checks_redirects_and_digest_before_publishing_and_replays_locally() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::set_permissions(scratch.path(), Permissions::from_mode(0o700)).unwrap();
        let system = NodeSystem::new(scratch.path());
        let target = scratch.path().join("asset");
        let ids = scratch.path().metadata().unwrap();
        let user = Command::new("/usr/bin/id").arg("-un").output().unwrap();
        let group = Command::new("/usr/bin/id").arg("-gn").output().unwrap();
        let mut input = serde_json::json!({
            "path": target,
            "url": "https://release.example.org/file",
            "redirect_hosts": ["assets.example.org"],
            "sha256": format!("{:x}", Sha256::digest(b"release")),
            "max_bytes": 64,
            "budget_ms": 1000,
            "expected": "absent",
            "owner": {
                "user": String::from_utf8(user.stdout).unwrap().trim(),
                "group": String::from_utf8(group.stdout).unwrap().trim(),
                "mode": "0755"
            }
        });
        let result = ensure(&system, &input, |url, _, _, _| {
            assert_eq!(url, "https://release.example.org/file");
            Ok(Some("https://unlisted.example.org/file".to_owned()))
        });
        assert!(result.is_err());
        assert_eq!(scratch.path().read_dir().unwrap().count(), 0);

        let result = ensure(&system, &input, |_, _, _, output| {
            output.write_all(b"wrong").unwrap();
            Ok(None)
        });
        assert_eq!(result.err().unwrap().code, "file.download_digest_mismatch");
        assert_eq!(scratch.path().read_dir().unwrap().count(), 0);

        let result = ensure(&system, &input, |url, _, _, output| {
            if url == "https://release.example.org/file" {
                output.write_all(b"redirect body").unwrap();
                return Ok(Some(
                    "https://assets.example.org/file?signature=example".to_owned(),
                ));
            }
            assert_eq!(url, "https://assets.example.org/file?signature=example");
            output.write_all(b"release").unwrap();
            Ok(None)
        })
        .unwrap();
        assert_eq!(
            (result.changes, result.uid, result.gid, result.mode),
            (1, ids.uid(), ids.gid(), 0o755)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"release");
        assert_eq!(scratch.path().read_dir().unwrap().count(), 1);
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("already installed"))
                .unwrap()
                .changes,
            0
        );

        let previous = input["sha256"].clone();
        input["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"next release")));
        input["expected"] = serde_json::json!({"sha256": previous});
        assert_eq!(
            ensure(&system, &input, |_, _, _, output| {
                output.write_all(b"next release").unwrap();
                Ok(None)
            })
            .unwrap()
            .changes,
            1
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"next release");
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("already installed"))
                .unwrap()
                .changes,
            0
        );
        input["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"another release")));
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("wrong old digest"))
                .err()
                .unwrap()
                .code,
            "owned_revision_conflict"
        );

        input["expected"] =
            serde_json::json!({"sha256": format!("{:x}", Sha256::digest(b"next release"))});
        let result = ensure(&system, &input, |_, _, _, output| {
            output.write_all(b"another release").unwrap();
            std::fs::write(&target, b"concurrent revision").unwrap();
            Ok(None)
        });
        assert_eq!(result.err().unwrap().code, "owned_revision_conflict");
        assert_eq!(std::fs::read(&target).unwrap(), b"concurrent revision");
        assert_eq!(scratch.path().read_dir().unwrap().count(), 1);

        input["owner"]["mode"] = serde_json::json!("0600");
        let result = ensure(&system, &input, |_, _, _, _| {
            panic!("conflict before transfer")
        });
        assert_eq!(result.err().unwrap().code, "owned_revision_conflict");
    }
}
