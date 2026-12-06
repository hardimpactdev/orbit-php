//! The origins of the outside services the Gateway reads: the GitHub REST API, Packagist and the npm registry
//! (docs/reference/gateway-environment.md#forge-and-registry-origins).
//!
//! Each is a scheme and host, with an optional port and nothing else. Plain http is allowed only on loopback (127.0.0.0/8 or
//! `[::1]`), so a token never leaves the machine unencrypted. PHP applies the same rules (`App\Domain\Forges\ForgeUrls`).
//! `php artisan gateway:forges` writes them to the Gateway env file; the worker reads that file at each use, so a change needs
//! no restart.

use std::{fs::File, io::Read, os::unix::fs::MetadataExt, path::Path};

/// The env file the worker reads, set by `orbit-gateway-rust-start.php`.
const ENVIRONMENT: &str = "ORBIT_RUST_SWAMP_ENVIRONMENT";
const MAX_ENV_BYTES: u64 = 1_048_576;

pub const GITHUB_API: &str = "ORBIT_GITHUB_API_URL";
pub const PACKAGIST: &str = "ORBIT_PACKAGIST_URL";
pub const NPM_REGISTRY: &str = "ORBIT_NPM_REGISTRY_URL";

/// The origins in use. A setting the env file does not name keeps its public default.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForgeUrls {
    pub github_api: String,
    pub packagist: String,
    pub npm_registry: String,
}

/// The env file is unreadable, writable by others, or names an invalid or repeated origin. It carries no file contents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("the forge origins in the Gateway env are unavailable or invalid")
    }
}

impl std::error::Error for Unavailable {}

impl Default for ForgeUrls {
    fn default() -> Self {
        Self {
            github_api: "https://api.github.com".into(),
            packagist: "https://packagist.org".into(),
            npm_registry: "https://registry.npmjs.org".into(),
        }
    }
}

impl ForgeUrls {
    /// The origins in the worker's env file now; the public defaults when the process names no env file (tests, tools).
    pub fn read() -> Result<Self, Unavailable> {
        match std::env::var_os(ENVIRONMENT) {
            Some(path) => Self::from_file(Path::new(&path)),
            None => Ok(Self::default()),
        }
    }

    /// The origins in `path`, an env file owned by this process's user and writable by no one else; the public defaults when
    /// it does not exist.
    pub fn from_file(path: &Path) -> Result<Self, Unavailable> {
        let source = match File::open(path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(_) => return Err(Unavailable),
        };
        let metadata = source.metadata().map_err(|_| Unavailable)?;
        // SAFETY: geteuid has no preconditions or pointer arguments.
        let owner = unsafe { libc::geteuid() };
        // The file decides where tokens go: only its owner may write it.
        if !metadata.is_file()
            || metadata.uid() != owner
            || metadata.mode() & 0o022 != 0
            || metadata.len() > MAX_ENV_BYTES
        {
            return Err(Unavailable);
        }
        Self::from_settings(
            dotenvy::from_read_iter(source.take(MAX_ENV_BYTES + 1))
                .map(|setting| setting.map_err(|_| Unavailable)),
        )
    }

    fn from_settings(
        settings: impl Iterator<Item = Result<(String, String), Unavailable>>,
    ) -> Result<Self, Unavailable> {
        let mut urls = Self::default();
        let mut seen = [false; 3];
        for setting in settings {
            let (key, value) = setting?;
            let (slot, index) = match key.as_str() {
                GITHUB_API => (&mut urls.github_api, 0),
                PACKAGIST => (&mut urls.packagist, 1),
                NPM_REGISTRY => (&mut urls.npm_registry, 2),
                _ => continue,
            };
            if seen[index] || !valid(&value) {
                return Err(Unavailable);
            }
            seen[index] = true;
            *slot = value;
        }
        Ok(urls)
    }
}

/// The non-empty value of `key` in the worker's env file, read now under the same ownership rules; the process environment
/// when the process names no env file. Laravel reads its config from the same file (`env()`), so both sides see one value.
pub fn setting(key: &str) -> Option<String> {
    let found = match std::env::var_os(ENVIRONMENT) {
        Some(path) => setting_in(Path::new(&path), key),
        None => std::env::var(key).ok(),
    };
    found.filter(|value| !value.is_empty())
}

fn setting_in(path: &Path, key: &str) -> Option<String> {
    let source = File::open(path).ok()?;
    let metadata = source.metadata().ok()?;
    // SAFETY: geteuid has no preconditions or pointer arguments.
    let owner = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o022 != 0
        || metadata.len() > MAX_ENV_BYTES
    {
        return None;
    }
    dotenvy::from_read_iter(source.take(MAX_ENV_BYTES + 1))
        .filter_map(Result::ok)
        .filter(|(name, _)| name == key)
        .last()
        .map(|(_, value)| value)
}

/// Whether `origin` is an origin these settings accept: `https://host[:port]`, or `http://` on 127.0.0.0/8 or `[::1]`.
pub fn valid(origin: &str) -> bool {
    if origin.len() > 253 {
        return false;
    }
    let (host, port) = if let Some(rest) = origin.strip_prefix("https://") {
        let (host, port) = split_port(rest);
        if host == "[::1]" || !dns_name(host) {
            return false;
        }
        (host, port)
    } else if let Some(rest) = origin.strip_prefix("http://") {
        let (host, port) = split_port(rest);
        if !loopback(host) {
            return false;
        }
        (host, port)
    } else {
        return false;
    };
    !host.is_empty() && port.is_none_or(valid_port)
}

/// The host and the text after its last `:`, outside an IPv6 literal.
fn split_port(rest: &str) -> (&str, Option<&str>) {
    let tail = rest.rfind(']').map_or(0, |end| end + 1);
    match rest[tail..].rfind(':') {
        Some(colon) => (&rest[..tail + colon], Some(&rest[tail + colon + 1..])),
        None => (rest, None),
    }
}

fn loopback(host: &str) -> bool {
    if host == "[::1]" {
        return true;
    }
    let mut octets = host.split('.');
    octets.next() == Some("127")
        && octets.clone().count() == 3
        && octets.all(|octet| {
            (1..=3).contains(&octet.len())
                && (octet == "0" || !octet.starts_with('0'))
                && octet.bytes().all(|byte| byte.is_ascii_digit())
                && octet.parse::<u16>().is_ok_and(|value| value <= 255)
        })
}

fn valid_port(port: &str) -> bool {
    (1..=5).contains(&port.len())
        && !port.starts_with('0')
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u32>().is_ok_and(|port| port <= 65_535)
}

/// Lowercase DNS labels of 1 to 63 letters, digits and inner hyphens, joined by dots.
fn dns_name(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use std::{io::Write as _, os::unix::fs::PermissionsExt as _};

    use super::*;

    #[test]
    fn accepts_only_bare_origins() {
        for (origin, expected) in [
            ("https://api.github.com", true),
            ("https://packagist.org", true),
            ("https://registry.npmjs.org:8443", true),
            ("https://127.0.0.1:9443", true),
            ("http://127.0.0.1:18080", true),
            ("http://127.10.0.254", true),
            ("http://[::1]:8080", true),
            ("http://localhost", false),
            ("http://127.0.0.256", false),
            ("http://127.0.0.01", false),
            ("http://127.0.0", false),
            ("https://[::1]", false),
            ("http://api.github.com", false),
            ("http://10.0.0.1:80", false),
            ("https://api.github.com/", false),
            ("https://api.github.com/api/v3", false),
            ("https://api.github.com?x=1", false),
            ("https://user@api.github.com", false),
            ("https://API.github.com", false),
            ("https://-api.github.com", false),
            ("https://api..github.com", false),
            ("https://api.github.com:0", false),
            ("https://api.github.com:065", false),
            ("https://api.github.com:65536", false),
            ("https://api.github.com:", false),
            ("https://", false),
            ("ftp://api.github.com", false),
            ("", false),
        ] {
            assert_eq!(valid(origin), expected, "{origin}");
        }
    }

    fn env_file(contents: &str, mode: u32) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        file
    }

    #[test]
    fn reads_named_origins_and_keeps_defaults_for_the_rest() {
        let file = env_file(
            "APP_KEY=secret\nORBIT_GITHUB_API_URL=http://127.0.0.1:18080\nexport ORBIT_NPM_REGISTRY_URL=\"https://npm.example.test\"\n",
            0o600,
        );
        assert_eq!(
            ForgeUrls::from_file(file.path()),
            Ok(ForgeUrls {
                github_api: "http://127.0.0.1:18080".into(),
                packagist: "https://packagist.org".into(),
                npm_registry: "https://npm.example.test".into(),
            })
        );
        assert_eq!(
            ForgeUrls::from_file(env_file("APP_KEY=x\n", 0o600).path()),
            Ok(ForgeUrls::default())
        );
    }

    #[test]
    fn fails_closed_on_invalid_repeated_or_shared_files() {
        for contents in [
            "ORBIT_GITHUB_API_URL=http://api.github.com\n",
            "ORBIT_PACKAGIST_URL=\n",
            "ORBIT_GITHUB_API_URL=https://a.test\nORBIT_GITHUB_API_URL=https://a.test\n",
        ] {
            assert_eq!(
                ForgeUrls::from_file(env_file(contents, 0o600).path()),
                Err(Unavailable),
                "{contents}"
            );
        }
        assert_eq!(
            ForgeUrls::from_file(env_file("", 0o620).path()),
            Err(Unavailable)
        );
        assert_eq!(
            ForgeUrls::from_file(env_file("", 0o602).path()),
            Err(Unavailable)
        );
        assert_eq!(
            ForgeUrls::from_file(env_file("", 0o644).path()),
            Ok(ForgeUrls::default())
        );
        assert_eq!(
            ForgeUrls::from_file(Path::new("/nonexistent/gateway.env")),
            Ok(ForgeUrls::default())
        );
    }
}
