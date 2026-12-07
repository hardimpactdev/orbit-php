//! Clear one Laravel application's configuration cache through its unprivileged account.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::at::{self, At};
use crate::{bounded, invalid, parse, strings, Failure, System, NAME};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    application: String,
    php: String,
    user: String,
    timeout_seconds: u32,
}

/// Attempt the application's fixed `artisan config:clear` command as its guest account, including supplemental groups.
/// A missing PHP executable or artisan entry leaves the cache alone. A failing Artisan command is best effort.
///
/// # Errors
///
/// Invalid input, a root or missing account, an unavailable guest, or failure to inspect the two command paths.
pub fn laravel_config_clear(system: &impl System, raw: &Value) -> Result<u32, Failure> {
    config_cache(system, raw, false)
}

/// Refreshes one existing Laravel configuration cache as the guest's application account.
///
/// # Errors
///
/// Refuses invalid input, unverified paths or account, or an unsuccessful cache refresh.
pub fn laravel_config_cache(system: &impl System, raw: &Value) -> Result<u32, Failure> {
    config_cache(system, raw, true)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
fn config_cache(system: &impl System, raw: &Value, refresh: bool) -> Result<u32, Failure> {
    let (body, at) = at::take(raw)?;
    let Some(at) = at else {
        return if refresh { node_config_cache(system, &body) } else { Err(invalid("a guest is required")) };
    };
    let input: Input = parse(&body)?;
    if !bounded(&input.application) || !bounded(&input.php) || !NAME.is_match(&input.user)
        || !(1..=120).contains(&input.timeout_seconds)
        || Path::new(&input.php).file_name().is_none_or(|name| name != "php")
    {
        return Err(invalid("application, php, user and timeout_seconds"));
    }

    let code = if refresh { "laravel.config_cache_failed" } else { "laravel.config_clear_failed" };
    let failed = || Failure::new(code, "cannot inspect the named guest application");
    let limit = Duration::from_secs(u64::from(input.timeout_seconds));
    if !refresh && at.pinned() {
        return clear_pinned(system, &at, &input, limit).map_err(|_| failed());
    }
    at.running(&At::query_local(system, limit, &at.state()).map_err(|_| failed())?)
        .map_err(|_| failed())?;
    let user = crate::account::user_in(system, &at, &input.user)
        .map_err(|_| failed())?
        .filter(|user| user.uid != 0)
        .ok_or_else(failed)?;
    let run = |program: &[&str]| {
        let account = [strings(&["/usr/sbin/runuser", "-u", &user.user, "--"]), strings(program)].concat();
        let mut argv = at.exec_local(limit, &account);
        argv.splice(4..4, strings(&["--cwd", &input.application]));
        system.exec_bounded(input.timeout_seconds, &argv, 8192)
    };
    if refresh {
        match run(&["/usr/bin/test", "-f", "bootstrap/cache/config.php"]).map_err(|_| failed())?.code {
            Some(0) => {}
            Some(1) => return Ok(0),
            _ => return Err(failed()),
        }
        let cached = run(&[&input.php, "artisan", "config:cache", "--no-interaction"])
            .map_err(|_| Failure::new(code, "the guest configuration cache could not be refreshed"))?;
        if cached.code != Some(0) {
            return Err(Failure::new(code, "the guest configuration cache could not be refreshed"));
        }
        return Ok(1);
    }
    for (flag, path) in [("-x", input.php.as_str()), ("-f", "artisan")] {
        match run(&["/usr/bin/test", flag, path]).map_err(|_| failed())?.code {
            Some(0) => {}
            Some(1) => return Ok(0),
            _ => return Err(failed()),
        }
    }
    let _ = run(&[&input.php, "artisan", "config:clear"]);
    Ok(0)
}

fn clear_pinned(
    system: &impl System,
    at: &At,
    input: &Input,
    limit: Duration,
) -> Result<u32, String> {
    use rustix::fs::{FileType, Mode, OFlags, ResolveFlags};

    let (account, _) = crate::account::guest_account(system, at, &input.user)?;
    let account = account
        .filter(|account| account.uid != 0)
        .ok_or("no non-root guest account")?;
    let guest = at.guest(system)?;
    let check = |path: &str, executable: bool| -> Result<bool, String> {
        // Runtime PHP can be a symlink into the published runtime directory. Resolve inside the pinned root.
        let file = match rustix::fs::openat2(
            guest.root(),
            path,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        ) {
            Ok(file) => file,
            Err(rustix::io::Errno::NOENT) => return Ok(false),
            Err(error) => return Err(error.to_string()),
        };
        let stat = rustix::fs::fstat(&file).map_err(|error| error.to_string())?;
        Ok(
            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                && (!executable || stat.st_mode & 0o111 != 0),
        )
    };
    if check(&input.php, true)? && check(&format!("{}/artisan", input.application), false)? {
        at.still(system, &guest)?;
        let argv = strings(&[
            "/usr/sbin/runuser",
            "-u",
            &account.user,
            "--",
            &input.php,
            "artisan",
            "config:clear",
        ]);
        // Artisan can fail without blocking the unit refresh. The checked account and guest are mandatory.
        let _ = at.run_rest(system, limit, &argv, &input.application, 8192);
    }
    Ok(0)
}

/// The PHP executable of a host release runtime: `/usr/bin/php` or `/usr/bin/php<major>.<minor>`.
fn host_php(path: &str) -> bool {
    path.strip_prefix("/usr/bin/php").is_some_and(|version| {
        version.is_empty()
            || version.split_once('.').is_some_and(|(major, minor)| {
                [major, minor].iter().all(|part| (1..=3).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit()))
            })
    })
}

/// Exit status of the Node refresh when the application has no configuration cache, or no folder: nothing changes.
const NO_CACHE: i32 = 3;

/// Without `at` (feature `laravel.config.cache_node`): refreshes one existing configuration cache of a host release on the
/// Node, as its non-root account, in the application folder, with that release's PHP. A missing folder or cache returns
/// zero changes, as the production environment sync did over SSH.
fn node_config_cache(system: &impl System, body: &Value) -> Result<u32, Failure> {
    let input: Input = parse(body)?;
    if !bounded(&input.application) || !host_php(&input.php) || !NAME.is_match(&input.user) || !(1..=120).contains(&input.timeout_seconds) {
        return Err(invalid("application, php, user and timeout_seconds"));
    }
    let code = "laravel.config_cache_failed";
    let uid = system.user(&input.user).map_err(|_| Failure::new(code, "the application account is unavailable"))?;
    if uid == 0 {
        return Err(invalid("user: a non-root account"));
    }
    let script = format!(
        "cd -- \"$1\" 2>/dev/null || exit {NO_CACHE}; [ -f bootstrap/cache/config.php ] || exit {NO_CACHE}; exec \"$2\" artisan config:cache --no-interaction"
    );
    let argv = strings(&["/usr/sbin/runuser", "-u", &input.user, "--", "/bin/sh", "-c", &script, "sh", &input.application, &input.php]);
    let done = system.exec_bounded(input.timeout_seconds, &argv, 8192)
        .map_err(|_| Failure::new(code, "the configuration cache could not be refreshed"))?;
    match done.code {
        Some(0) => Ok(1),
        Some(NO_CACHE) => Ok(0),
        _ => Err(Failure::new(code, "the configuration cache could not be refreshed")),
    }
}

#[cfg(test)]
mod node_tests {
    use std::cell::RefCell;
    use std::path::Path;

    use serde_json::json;

    use crate::{Exit, System};

    struct Node {
        root: tempfile::TempDir,
        code: Option<i32>,
        uid: u32,
        ran: RefCell<Vec<Vec<String>>>,
    }

    impl Node {
        fn new(code: Option<i32>, uid: u32) -> Self {
            Self { root: tempfile::tempdir().expect("a root"), code, uid, ran: RefCell::new(Vec::new()) }
        }
    }

    impl System for Node {
        fn root(&self) -> &Path {
            self.root.path()
        }
        fn run(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
            Err("unused".to_owned())
        }
        fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
            Err("unused".to_owned())
        }
        fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
            Err("unused".to_owned())
        }
        fn run_clean(&self, _limit: std::time::Duration, _argv: &[String]) -> Result<String, String> {
            Err("unused".to_owned())
        }
        fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
            Err("unused".to_owned())
        }
        fn user(&self, _name: &str) -> Result<u32, String> {
            Ok(self.uid)
        }
        fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
            self.ran.borrow_mut().push(argv.to_vec());
            Ok(Exit { code: self.code, stdout: Vec::new(), stderr: Vec::new() })
        }
    }

    fn order() -> serde_json::Value {
        json!({"application": "/home/orbit-app-16/current", "php": "/usr/bin/php8.4", "user": "orbit-app-16", "timeout_seconds": 120})
    }

    #[test]
    fn refreshes_a_host_release_cache_as_its_account_and_skips_a_missing_one() {
        let node = Node::new(Some(0), 1016);
        assert_eq!(crate::laravel_config_cache(&node, &order()), Ok(1));
        let argv = node.ran.borrow()[0].clone();
        assert_eq!(argv[..6], ["/usr/sbin/runuser", "-u", "orbit-app-16", "--", "/bin/sh", "-c"]);
        assert_eq!(argv[7..], ["sh", "/home/orbit-app-16/current", "/usr/bin/php8.4"]);
        assert!(argv[6].contains("artisan config:cache --no-interaction") && argv[6].contains("bootstrap/cache/config.php"));
        assert_eq!(crate::laravel_config_cache(&Node::new(Some(super::NO_CACHE), 1016), &order()), Ok(0));
        let failed = crate::laravel_config_cache(&Node::new(Some(1), 1016), &order()).unwrap_err();
        assert_eq!(failed.code, "laravel.config_cache_failed");
    }

    #[test]
    fn refuses_root_a_foreign_php_and_a_clear_without_a_guest() {
        assert_eq!(crate::laravel_config_cache(&Node::new(Some(0), 0), &order()).unwrap_err().code, "host.input_invalid");
        for php in ["/tmp/php", "/usr/bin/php8", "/usr/bin/php8.4x", "/usr/bin/python3"] {
            let mut input = order();
            input["php"] = json!(php);
            assert_eq!(crate::laravel_config_cache(&Node::new(Some(0), 1016), &input).unwrap_err().code, "host.input_invalid", "{php}");
        }
        let mut long = order();
        long["timeout_seconds"] = json!(121);
        assert_eq!(crate::laravel_config_cache(&Node::new(Some(0), 1016), &long).unwrap_err().code, "host.input_invalid");
        assert_eq!(crate::laravel_config_clear(&Node::new(Some(0), 1016), &order()).unwrap_err().code, "host.input_invalid");
    }
}

