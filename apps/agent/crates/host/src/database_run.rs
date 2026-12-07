//! Shared exact-run attachment and private order input for database resources.

use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use orbit_executor_core::{order::VerifiedOrder, seal};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::{invalid, Failure};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub(crate) id: String,
    pub(crate) started_at: String,
    pub(crate) port: u16,
    pub(crate) user: String,
}

pub(crate) struct Run<'a> {
    pub(crate) target: &'a Target,
    pub(crate) net: File,
    pub(crate) root: File,
    pub(crate) deadline: Instant,
    pid: u32,
}

impl<'a> Run<'a> {
    pub(crate) fn attach(target: &'a Target) -> Result<Self, Failure> {
        if target.port == 0
            || target.user.is_empty()
            || target.user.len() > 63
            || !target
                .user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(invalid("invalid database session target"));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let pid = inspect(target, deadline)?;
        let net = File::open(format!("/proc/{pid}/ns/net")).map_err(|_| stale())?;
        let root = File::open(format!("/proc/{pid}/root")).map_err(|_| stale())?;
        let run = Self {
            target,
            net,
            root,
            deadline,
            pid,
        };
        run.check()?;
        Ok(run)
    }

    pub(crate) fn connect(&self) -> Result<TcpStream, Failure> {
        self.connect_at(Ipv4Addr::LOCALHOST)
    }

    pub(crate) fn connect_service(&self) -> Result<TcpStream, Failure> {
        let (pid, ip) = orbit_executor_docker::NodeSystem::new("/var/run/docker.sock", self.deadline)
            .exact_running_ipv4(&self.target.id, &self.target.started_at)
            .map_err(|_| stale())?;
        if pid != self.pid {
            return Err(stale());
        }
        self.connect_at(ip)
    }

    fn connect_at(&self, ip: Ipv4Addr) -> Result<TcpStream, Failure> {
        let refused = || {
            Failure::new(
                "database.connect_failed",
                "the exact-run connection failed",
            )
        };
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    // Only this disposable thread enters the network namespace. The socket retains that namespace.
                    rustix::thread::move_into_link_name_space(
                        self.net.as_fd(),
                        Some(rustix::thread::LinkNameSpaceType::Network),
                    )
                    .map_err(|_| refused())?;
                    let endpoint = SocketAddr::from((ip, self.target.port));
                    let left = self
                        .deadline
                        .checked_duration_since(Instant::now())
                        .ok_or_else(refused)?;
                    TcpStream::connect_timeout(&endpoint, left).map_err(|_| refused())
                })
                .map_err(|_| refused())?
                .join()
                .map_err(|_| refused())?
        })
    }

    pub(crate) fn check(&self) -> Result<(), Failure> {
        if inspect(self.target, self.deadline)? != self.pid {
            return Err(stale());
        }
        Ok(())
    }
}

fn inspect(target: &Target, deadline: Instant) -> Result<u32, Failure> {
    orbit_executor_docker::NodeSystem::new("/var/run/docker.sock", deadline)
        .exact_running_pid(&target.id, &target.started_at)
        .map_err(|_| stale())
}

fn stale() -> Failure {
    Failure::new(
        "database.run_unavailable",
        "the named container run could not be verified",
    )
}

pub(crate) fn input<T: DeserializeOwned>(order: &VerifiedOrder) -> Result<T, Failure> {
    serde_json::from_value(order.input().clone())
        .map_err(|_| invalid("invalid database primitive input"))
}

pub(crate) fn secret<T: DeserializeOwned>(
    order: &VerifiedOrder,
    path: &Path,
) -> Result<T, Failure> {
    open_order_secret(order, path, "sealed", |value| {
        value.as_str().map(|value| zeroize::Zeroizing::new(value.as_bytes().to_vec()))
    })
}

/// Open sealed private content supplied only to the current executor action.
pub(crate) fn private_secret<T: DeserializeOwned>(
    order: &VerifiedOrder,
    path: &Path,
) -> Result<T, Failure> {
    open_order_secret(order, path, "private_secret", |value| {
        crate::NodeSystem::private_order_blob(value.pointer("/blob/sha256")?.as_str()?)
    })
}

fn open_order_secret<T: DeserializeOwned>(
    order: &VerifiedOrder,
    path: &Path,
    field: &str,
    content: impl FnOnce(&Value) -> Option<zeroize::Zeroizing<Vec<u8>>>,
) -> Result<T, Failure> {
    let unavailable = || {
        Failure::new(
            "database.recipient_unavailable",
            "the local recipient key is unavailable",
        )
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| unavailable())?;
    let meta = file.metadata().map_err(|_| unavailable())?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o777 != 0o600 {
        return Err(unavailable());
    }
    let mut encoded = String::new();
    file.take(128)
        .read_to_string(&mut encoded)
        .map_err(|_| unavailable())?;
    let key = STANDARD
        .decode(encoded.trim_end_matches('\n'))
        .map_err(|_| unavailable())?;
    let key: [u8; 32] = key.try_into().map_err(|_| unavailable())?;
    let mut bound_input = order.input().clone();
    let ciphertext = bound_input
        .as_object_mut()
        .and_then(|object| object.remove(field))
        .and_then(|value| content(&value))
        .ok_or_else(|| invalid("a sealed database input is required"))?;
    let ciphertext = std::str::from_utf8(&ciphertext)
        .map_err(|_| invalid("a sealed database input is required"))?;
    let binding = json!({
        "action": order.action().name(),
        "operation": order.operation().as_str(),
        "node": order.target().as_str(),
        "nonce": order.nonce().to_string(),
        "input": bound_input,
    });
    open_bound(key, ciphertext, &binding)
}

/// The environment of a Docker Process container from the order's sealed box, `{"environment": {"KEY": "value"}}`, opened
/// as [`secret`] opens a database credential: bound to the exact signed order, with the Node's recipient key. Answers
/// `KEY=value` lines in key order. The values never reach a log, an error or the receipt.
///
/// # Errors
///
/// `database.recipient_unavailable` when the key is unusable; `database.credential_invalid` when the box does not open for
/// this order; `host.input_invalid` when the order has no box.
pub fn sealed_environment(order: &VerifiedOrder, path: &Path) -> Result<Vec<String>, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Environment {
        environment: std::collections::BTreeMap<String, String>,
    }
    let opened: Environment = secret(order, path)?;
    Ok(opened
        .environment
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect())
}

fn open_bound<T: DeserializeOwned>(
    key: [u8; 32],
    ciphertext: &str,
    binding: &Value,
) -> Result<T, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope<T> {
        binding: Value,
        secret: T,
    }

    let refused = || {
        Failure::new(
            "database.credential_invalid",
            "the sealed database input could not be authenticated",
        )
    };
    let bytes = seal::unseal(key, ciphertext).map_err(|_| refused())?;
    let envelope: Envelope<T> = serde_json::from_slice(&bytes).map_err(|_| refused())?;
    if envelope.binding != *binding {
        return Err(refused());
    }
    Ok(envelope.secret)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Login {
    pub(crate) password: String,
}

pub(crate) fn validate_password(password: &str) -> Result<(), Failure> {
    if password.is_empty() || password.len() > 1024 || password.contains('\0') {
        return Err(invalid("invalid sealed database password"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_bound_to_recipient_and_signed_intent() {
        let key = crypto_box::SecretKey::from([9; 32]);
        let public = STANDARD.encode(key.public_key().as_bytes());
        let binding = json!({"operation":"42:update", "input":{"port":5432}});
        let ciphertext = seal::seal(
            &public,
            &serde_json::to_vec(&json!({
                "binding": binding,
                "secret": {"password":"private"}
            }))
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            open_bound::<Login>(key.to_bytes(), &ciphertext, &binding)
                .unwrap()
                .password,
            "private"
        );
        assert!(open_bound::<Login>([8; 32], &ciphertext, &binding).is_err());
        assert!(open_bound::<Login>(
            key.to_bytes(),
            &ciphertext,
            &json!({"operation":"43:update"})
        )
        .is_err());
    }
}
