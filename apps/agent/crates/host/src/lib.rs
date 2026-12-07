//! Host-resource primitives of the executor (ADR 0271 N3; docs/reference/executor.md#primitives). Each acts on one resource
//! that any Linux host can have, and the Gateway sends every path, name, owner, mode, lock, unit and digest.
//!
//! - [`file_ensure`] (`file.ensure`): one file, folder or link, or its absence, on the Node or inside one Incus instance on it.
//! - [`line_ensure`] (`file.line.ensure`): one line or one marked block of lines in one file, present or absent.
//! - [`file_read`] (`file.read`): the digest, type, owner and mode of one path, and one range of a plain file's bytes when
//!   asked, read only, on the Node or inside one Incus instance on it.
//! - [`link_ensure`] (`resolved.link.ensure`): the DNS servers, routing domains and default-route flag of one link.
//! - [`session_issue`], [`project_ensure`], [`pairing_issue`] (`conn.session.issue`, `conn.project.ensure`,
//!   `conn.pairing.issue`): one session, one project and one pairing link of a Conn Server.
//! - [`account_read`] (`account.read`): the uid, primary group and home of one account, read only through the host's NSS, or
//!   from the account files of one Incus instance on it.
//! - [`account_ensure`] (`account.ensure`): one local user account and its primary group, or their absence.
//! - [`dotenv_ensure`] (`dotenv.ensure`): keys of one dotenv file.
//! - [`json_ensure`] (`json.ensure`): keys of one JSON file, each present with a value or absent.
//! - [`boot_read`] (`machine.boot.read`): the kernel boot id, read only.
//! - [`machine_reboot`] (`machine.reboot`): one reboot of this machine, once for the step reference the order carries,
//!   recorded in the marker file the order names.
//! - [`mysql_dump`] (`mysql.dump`) and [`mysql_restore`] (`mysql.restore`): one snapshot of one `MySQL` database, written
//!   or loaded back through sqlx.
//! - [`package_ensure`] (`package.ensure`): one Debian package at one exact version, or absent.
//! - [`acl_ensure`] (`posix.acl.ensure`): one entry of the access or default list of one path, or of one folder tree.
//! - [`trust_ensure`] (`ca.trust.ensure`): one certificate in the system trust store.
//! - [`hostname_ensure`] (`hostname.ensure`): the host name of this machine, in the kernel and in `/etc/hostname`.
//! - [`manager_ensure`] (`systemd.manager.ensure`): the systemd manager has loaded its unit files. `files` asks for one reload
//!   of unit names `show '*'` omits, recorded by nonce so the same nonce does not reload again.
//! - [`unit_ensure`] (`systemd.unit.ensure`): one unit, enabled and running or stopped. `reset_failed` clears a failed unit
//!   and does not start it. `try_restart` restarts a run when the read just before the command is still that invocation.
//! - [`unit_read`] (`systemd.unit.read`): the load, active and boot state of one unit and its run's `InvocationID`, read only,
//!   on the Node or inside one running Incus instance on it.
//! - [`unit_restart`] (`systemd.unit.restart`) and [`unit_signal`] (`systemd.unit.signal`): one run of one unit, restarted
//!   or signalled at most once per order; a parity restart once per order with its journaled note. A restart may act inside
//!   one running Incus instance, and reset a failed unit first.
//! - [`config_apply`] (`config.apply`): one set of configuration files that share a lock, validated by a fixed validator,
//!   loaded by a reload or restart, and put back on failure.
//! - [`probe`] (`http.probe`): one HTTP answer, read with a bounded wait and a typed expectation, on the Node or in the network
//!   namespace of one Incus instance on it.
//! - [`cgroup_busy_read`] (`cgroup.busy.read`): whether one cgroup has a live member process, read only.
//! - [`postgres_dump`] (`postgres.dump`) and [`postgres_restore`] (`postgres.restore`): one snapshot of one `PostgreSQL`
//!   database, written or loaded back through sqlx.
//! - [`tcp_connect_read`] (`tcp.connect.read`): one TCP handshake from an explicit local source.
//! - [`tcp_listen_read`] (`tcp.listen.read`): the listeners on one address or one port, read only.
//! - [`user_tty_read`] (`user.tty.read`): whether one session or one tty is active, read only.
//!
//! Every command is fixed here; none comes from the order. Content arrives as a blob the executor has already read and
//! checked by its SHA-256.

mod account;
mod account_ensure;
mod account_file;
mod acl;
mod archive;
mod bridge;
mod at;
mod guest;
mod guest_conn;
mod guest_conn_message;
mod guest_conn_project;
mod guest_conn_transport;
mod guest_file_move;
mod guest_check;
mod guest_stage;
pub use guest_stage::{guest_dir_stage, guest_file_write};
pub use guest_check::{guest_output_read, guest_path_clear, guest_receipt_read};
mod guest_dotenv_merge;
mod guest_task;
mod busy;
mod tcp_connect;
mod bridge_endpoint;
mod conn;
mod conn_access;
mod caddy_publish;
mod config;
mod mysql;
mod dotenv;
mod apt;
mod conditional;
mod directory;
mod leaf_retire;
mod observe;
mod private_dns;
mod private_file;
mod process_unit;
mod phpactor_index;
pub use phpactor_index::{phpactor_index_ensure, PhpactorIndex};
mod php_version;
pub use php_version::{php_version_read, PhpVersion};
mod vite_node;
pub use vite_node::{vite_node_install, vite_node_select, ViteNodeSelection};
mod wireguard;
mod download;
mod file_version;
mod executable;
mod file;
mod file_revision;
mod process_environment;
mod file_stat;
mod guest_metadata;
mod guest_directory;
mod fs;
mod package;
mod hostname;
mod json;
mod laravel_cache;
mod machine;
mod netns;
mod veth;
mod ipv4_address;
mod ipv4_link;
mod ipv4_route;
mod line;
mod lock;
mod nft;
mod local_bearer;
mod overwrite;
mod grafana;
mod probe;
mod program_version;
mod read;
mod resolved;
mod statfs;
mod trust;
mod unit;
mod unit_active;
mod unit_failed;
mod unit_guarded_stop;
mod unit_once;
mod unit_executable;
mod unit_parity;
mod unit_transient;
mod unit_transient_launch;
mod database_run;
mod postgres;
mod postgres_load;
mod postgres_managed;
mod postgres_plain;
mod postgres_acl;
mod postgres_create;
mod postgres_login;
mod postgres_availability;
mod postgres_removal;
mod sql_create;
mod sql_dump;
mod sql_load;
mod sql_read;
mod sql_write;
mod sqlite_read;
mod valkey;
mod snapshot;
mod systemd_bus;

#[cfg(test)]
mod machine_tests;
#[cfg(test)]
mod conn_tests;
#[cfg(test)]
mod line_tests;
#[cfg(test)]
mod package_tests;
#[cfg(test)]
mod resolved_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod at_tests;
#[cfg(test)]
mod guest_tests;
#[cfg(test)]
mod line_json_at_tests;
#[cfg(test)]
mod dotenv_at_tests;
#[cfg(test)]
mod probe_tests;
#[cfg(test)]
mod probe_curl_tests;
#[cfg(test)]
mod unit_tests;
#[cfg(test)]
mod unit_parity_tests;
#[cfg(test)]
mod unit_at_tests;
#[cfg(test)]
mod unit_ensure_at_tests;
#[cfg(test)]
mod row2_tests;
#[cfg(test)]
mod test_units;
#[cfg(test)]
mod systemd_bus_tests;
#[cfg(test)]
mod test_incus;
#[cfg(test)]
mod at_native_tests;
#[cfg(test)]
mod snapshot_tests;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;

pub use account::{account_read, Account};
pub use database_run::sealed_environment;
pub use nft::{nft_chain_read, nft_counter_read, nft_table_ensure, Counter, Counters};
pub use account_ensure::account_ensure;
pub use acl::{acl_ensure, Acl, Reason, Skipped};
pub use archive::{archive_checkout_read, archive_member_read, archive_pack, archive_unpack, archive_unpack_new, CheckoutLayout, Packed, Unpacked};
pub use directory::{directory_create_private, directory_discard, directory_read, directory_retire, DirectoryIdentity, DirectoryRead};
pub use conn_access::revoke_access;
pub use conn::{guest_session_issue, pairing_issue, project_ensure, session_issue, IssuedPairing, IssuedSession};
pub use busy::{cgroup_busy_read, tcp_listen_read, tcp_send_queue_read, user_tty_read};
pub use bridge_endpoint::bridge_endpoint_ensure;
pub use tcp_connect::{tcp_connect_read, TcpConnect};
pub use bridge::{bridge_link_read, BridgeIdentity};
pub use netns::{netns_ensure, Namespace};
pub use systemd_bus::{SystemdBus, UnitBus};
pub use veth::{veth_pair_ensure, PairIdentity, VethPair};
pub use ipv4_address::{ipv4_address_ensure, Ipv4Address};
pub use ipv4_route::{ipv4_route_ensure, Ipv4Route};
pub use config::config_apply;
pub use private_dns::private_dns_query;
pub use mysql::{mysql_dump, mysql_restore};
pub use dotenv::{dotenv_ensure, dotenv_ensure_report};
pub use download::download_ensure;
pub use file_version::file_version_check;
pub use guest_dotenv_merge::guest_dotenv_merge;
pub use file::file_ensure;
pub use file_stat::{file_stat, FileStat, GuestMetadata, GuestPermissions, GuestRevision};
pub use apt::{apt_apply, apt_candidates_install, apt_index_refresh, apt_manager_version, apt_plan, ManagerVersion, Plan};
pub use conditional::{file_create_if_absent, file_delete_if_digest, symlink_publish_if_absent};
mod directory_publish;
pub use directory_publish::publish_directory;
pub use leaf_retire::tls_leaf_retire;
pub use observe::{platform_read, symlink_digest_read};
pub use guest_conn_message::{guest_thread_read, guest_thread_recipient, guest_thread_send};
pub use guest_conn_project::guest_project_inspect;
pub use private_file::{authorized_key_ensure, private_file_match, process_container_definition, process_environment_ensure, process_environment_read, sealed_file_ensure};
pub use process_unit::process_unit_converge;
pub use wireguard::{wireguard_dns_hook_ensure, wireguard_key_read, wireguard_link_read, wireguard_peers_ensure, wireguard_peers_read};
pub use package::{package_ensure, package_read, PackageRead};
pub use hostname::hostname_ensure;
pub use json::json_ensure;
pub use laravel_cache::{laravel_config_cache, laravel_config_clear};
pub use machine::{boot_read, kernel_read, machine_reboot, BootId, KernelRelease, Reboot};
pub use line::line_ensure;
pub use local_bearer::{local_bearer_read, LocalBearerStatus};
pub use overwrite::file_overwrite_in_place;
pub use grafana::grafana_admin_password_rotate;
pub use probe::{body_output, probe, Probed, MAX_BODY as PROBE_MAX_BODY};
pub use executable::{executable_inspect, Inspection};
pub use read::{file_read, Content, Read};
pub use process_environment::{process_environment_prune, PrunedEnvironment};
pub use program_version::{php_extensions_read, program_version_read};
pub use resolved::{link_ensure, query_read as resolved_query_read};
pub use trust::trust_ensure;
pub use unit::{manager_ensure, unit_ensure, unit_ensure_answer, Ensured};
pub use unit_active::{unit_active_list, ActiveUnits};
pub use unit_failed::{unit_failed_list, FailedUnits};
pub use unit_once::{unit_restart, unit_signal};
pub use unit_executable::{unit_exec_start_read, unit_executable_read};
pub use unit_parity::{unit_read, Attempt};
pub use postgres_availability::{postgres_database_availability_read, postgres_database_journal_clear};
pub use unit_transient::{transient_exec_read, transient_exec_stop};
pub use unit_transient_launch::{transient_exec_identity, transient_exec_start};
pub use postgres_acl::{
    postgres_acl_ensure, postgres_acl_read, postgres_acl_restrict, postgres_schema_acl_read,
};
pub use postgres_login::postgres_login_read;
pub use postgres_create::{
    postgres_database_create, postgres_database_read, postgres_role_create,
    postgres_role_credential_ensure,
};
pub use postgres_load::postgres_plain_load;
pub use sql_create::{
    database_admin_login_read, database_login_read, database_owner_create, database_owner_read, database_removal_drop, database_removal_read,
    database_role_ensure, database_role_read,
    database_schema_create,
};
pub use sql_load::{database_dump_load_read, database_dump_load_start};
pub use sql_read::database_sql_read;
pub use sql_write::{database_sql_write, database_sql_write_drain};
pub use sqlite_read::{helper as sqlite_read_helper, SUBCOMMAND as SQLITE_READ_SUBCOMMAND};
pub use postgres_managed::{postgres_catalog_read, postgres_row_update};
pub use postgres_removal::{postgres_database_drop, postgres_database_guard, postgres_role_drop, postgres_role_read};
pub use valkey::{valkey_acl_file_create, valkey_acl_file_ensure, valkey_acl_user_ensure, valkey_config_read, valkey_endpoint_authenticate, valkey_endpoint_read};
pub use postgres::{postgres_dump, postgres_restore};

const TIMEOUT: &str = "/usr/bin/timeout";
/// The only variable a change command's environment holds.
const CLEAN_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// A user or group name.
pub(crate) static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").expect("a valid pattern"));
/// A SHA-256 in lower-case hex.
pub(crate) static DIGEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").expect("a valid pattern"));

/// Why a primitive failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs. Never sent to the Gateway: it can name paths, never content.
    pub detail: String,
    /// The public runtime state read by the primitive, if available.
    pub runtime_state: Option<String>,
}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self { code, detail: detail.into(), runtime_state: None }
    }

    pub(crate) fn with_runtime_state(mut self, state: Option<&str>) -> Self {
        self.runtime_state = state.map(str::to_owned);
        self
    }
}

/// What the primitives need from the host. The Node itself in production; a double in the tests.
pub trait System {
    /// Where `/` is: the real root on a Node, a scratch folder in the tests.
    fn root(&self) -> &Path;

    /// Runs a command with a time limit and returns its standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String>;

    /// Runs `visudo -c -f file`. Each overlay is applied in that process's mount namespace, so a managed path shows the
    /// staged bytes there and the host's own files stay as they are. A double records the command and does not mount.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start, including a mount that the namespace refused.
    fn run_visudo(&self, seconds: u32, file: &Path, overlays: &[config::SudoersOverlay]) -> Result<String, String> {
        let _ = overlays;
        self.run(seconds, &config::visudo_command(file))
    }

    /// Runs a command with a time limit and returns its exit code, `None` when a signal ended it, and its standard output as
    /// the exact bytes, whatever the code.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String>;

    /// Runs a command with a time limit, a clean environment that holds only a fixed `PATH` (no `HOME`, `CURL_HOME` or proxy
    /// variable reaches it), and `stdin` on its standard input when given; returns its exit code, `None` when a signal ended
    /// it, and its standard output as the exact bytes.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn status_input(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<(Option<i32>, Vec<u8>), String> {
        use std::io::Write as _;
        let mut command = Command::new(TIMEOUT);
        command.arg(seconds.to_string()).args(argv);
        clean(&mut command);
        let mut child = command
            .stdin(if stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        if let (Some(mut input), Some(stdin)) = (child.stdin.take(), stdin) {
            // A command that exits before it reads its input is judged by its exit, not by the broken pipe.
            let _ = input.write_all(stdin);
        }
        let output = child.wait_with_output().map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }

    /// Runs a command that changes the host, with a time limit and a clean environment that holds only a fixed `PATH`, and
    /// returns its standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String>;

    /// Runs a command as [`System::run`] does, with an empty environment, so nothing the executor inherited reaches it, and a
    /// time limit in milliseconds. A zero limit is the caller's to refuse: `timeout 0` would wait forever.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String>;

    /// Runs a command as [`System::run`] does, in the executor's own environment, with a time limit in milliseconds, and
    /// returns how `timeout` exited, so a caller tells a timeout from an answer by the exit status alone. A zero limit is the
    /// caller's to refuse: `timeout 0` would wait forever.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        let millis = limit.as_millis();
        let output = Command::new(TIMEOUT).arg(format!("{}.{:03}", millis / 1000, millis % 1000)).args(argv).output().map_err(|error| error.to_string())?;
        Ok(Exit { code: output.status.code(), stdout: output.stdout, stderr: output.stderr })
    }

    /// Runs a command with a time limit, an empty environment and `stdin` on its standard input, and returns how it exited.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn exec(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        use std::io::Write as _;
        let mut child = Command::new(TIMEOUT)
            .arg(seconds.to_string())
            .args(argv)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        if let Some(mut input) = child.stdin.take() {
            // A command that exits before it reads its input is judged by its exit, not by the broken pipe.
            let _ = input.write_all(stdin.unwrap_or_default());
        }
        let output = child.wait_with_output().map_err(|error| error.to_string())?;
        Ok(Exit { code: output.status.code(), stdout: output.stdout, stderr: output.stderr })
    }

    /// Runs a fixed command with bounded stdout and discards stderr.
    ///
    /// # Errors
    ///
    /// The command could not be captured within the output limit.
    fn exec_bounded(&self, seconds: u32, argv: &[String], limit: usize) -> Result<Exit, String> {
        let mut answer = self.exec(seconds, argv, None)?;
        if answer.stdout.len() > limit {
            return Err("stdout limit exceeded".to_owned());
        }
        answer.stderr.clear();
        Ok(answer)
    }

    /// Captures a fixed command with an independent byte limit on each output stream.
    ///
    /// # Errors
    ///
    /// The command could not be captured within either limit.
    fn exec_bounded_diagnostics(&self, seconds: u32, argv: &[String], limit: usize) -> Result<Exit, String> {
        let answer = self.exec(seconds, argv, None)?;
        if answer.stdout.len() > limit || answer.stderr.len() > limit {
            return Err("command output limit exceeded".to_owned());
        }
        Ok(answer)
    }

    /// The owner a Conn Server binary and every folder above it must have: root on a Node.
    fn binary_owner(&self) -> u32 {
        0
    }

    /// A user's id by name.
    ///
    /// # Errors
    ///
    /// A message when the user does not exist.
    fn user(&self, name: &str) -> Result<u32, String> {
        let line = self.run(10, &strings(&["/usr/bin/getent", "passwd", name]))?;
        line.trim().split(':').nth(2).and_then(|uid| uid.parse().ok()).ok_or_else(|| format!("no user {name}"))
    }

    /// A group's id by name.
    ///
    /// # Errors
    ///
    /// A message when the group does not exist.
    fn group(&self, name: &str) -> Result<u32, String> {
        let line = self.run(10, &strings(&["/usr/bin/getent", "group", name]))?;
        line.trim().split(':').nth(2).and_then(|gid| gid.parse().ok()).ok_or_else(|| format!("no group {name}"))
    }

    /// The uid, gid and permission bits of a path, without following a final link.
    ///
    /// # Errors
    ///
    /// The system error.
    fn owner_of(&self, path: &Path) -> Result<(u32, u32, u32), String> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        Ok((meta.uid(), meta.gid(), meta.mode() & 0o7777))
    }

    /// The uid, gid and permission bits of an open file, in the caller's user namespace. The descriptor names the inode, so
    /// a replaced directory entry is not consulted.
    ///
    /// # Errors
    ///
    /// The system error.
    fn owner_of_fd(&self, file: std::os::fd::BorrowedFd<'_>) -> Result<(u32, u32, u32), String> {
        let stat = rustix::fs::fstat(file).map_err(|error| error.to_string())?;
        Ok((stat.st_uid, stat.st_gid, stat.st_mode & 0o7777))
    }

    /// Every group id a user is in: its primary group and each supplementary group.
    ///
    /// # Errors
    ///
    /// A message when the user does not exist.
    fn groups(&self, name: &str) -> Result<Vec<u32>, String> {
        let line = self.run(10, &strings(&["/usr/bin/getent", "passwd", name]))?;
        let primary = line.trim().split(':').nth(3).and_then(|gid| gid.parse().ok()).ok_or_else(|| format!("no user {name}"))?;
        let listed = self.run(10, &strings(&["/usr/bin/getent", "initgroups", name]))?;
        let mut groups: Vec<u32> = listed.split_whitespace().skip(1).map(str::parse).collect::<Result<_, _>>().map_err(|_| format!("no groups for {name}"))?;
        groups.push(primary);
        Ok(groups)
    }

    /// Changes the owner of a path without following a final link.
    ///
    /// # Errors
    ///
    /// The system error.
    fn lchown(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String> {
        std::os::unix::fs::lchown(path, Some(uid), Some(gid)).map_err(|error| error.to_string())
    }

    /// A descriptor's extended attribute, such as its access list; `None` when it has none.
    ///
    /// # Errors
    ///
    /// The system error.
    fn xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        acl::read_xattr(fd, name)
    }

    /// Sets a descriptor's extended attribute, or removes it for `None`.
    ///
    /// # Errors
    ///
    /// The system error.
    fn set_xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
        acl::write_xattr(fd, name, value)
    }

    /// The content of a blob the executor read for this order, by its SHA-256.
    ///
    /// # Errors
    ///
    /// A message when the blob is not in the local cache.
    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String>;

    /// Reads an order-local blob. Test systems may supply it directly.
    /// # Errors
    /// The order has no private in-memory content with this digest.
    fn private_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.blob(sha256)
    }

    /// The kernel's host name (`uname`).
    ///
    /// # Errors
    ///
    /// A message when the name is not UTF-8.
    fn hostname(&self) -> Result<String, String> {
        rustix::system::uname().nodename().to_str().map(str::to_owned).map_err(|error| error.to_string())
    }

    /// Sets the kernel's host name (`sethostname`).
    ///
    /// # Errors
    ///
    /// The system error.
    fn set_hostname(&self, name: &str) -> Result<(), String> {
        rustix::system::sethostname(name.as_bytes()).map_err(|error| error.to_string())
    }

    /// The host name in the UTS namespace `namespace`, set to `name` first when it is given. The namespace is a descriptor
    /// the caller holds, opened through a pinned process handle and never by a pid number. A thread of its own refuses the
    /// executor's own namespace (the inode of `/proc/self/ns/uts`), joins that one with `setns`, reads it with `uname` and
    /// ends, so no other thread leaves the executor's own namespace.
    ///
    /// # Errors
    ///
    /// The executor's own namespace, or the system error of the `setns`, the `sethostname`, or a name that is not UTF-8.
    fn uts_hostname(&self, namespace: std::os::fd::BorrowedFd<'_>, name: Option<&str>) -> Result<String, String> {
        let namespace = namespace.try_clone_to_owned().map_err(|error| format!("the namespace: {error}"))?;
        let own = self.path("/proc/self/ns/uts");
        let name = name.map(str::to_owned);
        std::thread::spawn(move || -> Result<String, String> {
            crate::guest::foreign_uts(&namespace, &own)?;
            rustix::thread::move_into_link_name_space(std::os::fd::AsFd::as_fd(&namespace), Some(rustix::thread::LinkNameSpaceType::HostNameAndNISDomainName))
                .map_err(|error| format!("setns: {error}"))?;
            if let Some(name) = name {
                rustix::system::sethostname(name.as_bytes()).map_err(|error| error.to_string())?;
            }
            rustix::system::uname().nodename().to_str().map(str::to_owned).map_err(|error| error.to_string())
        })
        .join()
        .map_err(|_| "the namespace thread panicked".to_owned())?
    }

    /// The inner Incus behind `socket`, resolved under the Node folder `socket_root`: the root is opened once, without following
    /// its final component, and kept for every request.
    ///
    /// # Errors
    ///
    /// Why the root or the paths are refused.
    fn inner_incus(&self, socket_root: &str, socket: &str) -> Result<Box<dyn InnerIncus>, String> {
        orbit_executor_incus::Inner::open(socket_root, socket).map(|inner| -> Box<dyn InnerIncus> { Box::new(inner) }).map_err(|failure| failure.detail)
    }

    /// The Node's own Incus through its REST API over its default socket: reads and exec without the `incus` CLI.
    fn local_incus(&self) -> Box<dyn LocalIncus + '_> {
        Box::new(orbit_executor_incus::Local::default())
    }

    /// Look up the uid a config validator or file needs.
    ///
    /// # Errors
    ///
    /// The account does not exist.
    fn config_user(&self, name: &str) -> Result<u32, String> {
        self.user(name)
    }

    /// Look up the gid a config file needs.
    ///
    /// # Errors
    ///
    /// The group does not exist.
    fn config_group(&self, name: &str) -> Result<u32, String> {
        self.group(name)
    }

    /// Run one service-owned configuration validator within its deadline.
    ///
    /// # Errors
    ///
    /// The validator refused the configuration or its deadline elapsed.
    fn run_config_validation(&self, argv: &[String]) -> Result<String, String> {
        self.run(60, argv)
    }

    /// The host's systemd for the read primitives, through its D-Bus API on the system bus: no `systemctl` process.
    fn unit_bus(&self) -> Box<dyn UnitBus + '_> {
        Box::new(systemd_bus::SystemdBus::default())
    }

    /// The ids of `root`, which every Linux host fixes at 0:0, so no name lookup runs.
    fn root_ids(&self) -> (u32, u32) {
        (0, 0)
    }

    /// Writes a folder's entries to disk (`fsync` on the folder), so a rename in it survives a crash.
    ///
    /// # Errors
    ///
    /// The system error.
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        std::fs::File::open(path)?.sync_all()
    }

    /// One plain-HTTP `GET` read natively, with no proxy, no redirect and no shell, for an `http.probe` in main's shape.
    /// Answers the final status and the body, or `None` when this system has no native read for the URL, so the probe runs
    /// curl as before. Only [`NodeSystem`] reads natively, and only `http://` URLs.
    fn http_get(&self, url: &str, limit: Duration) -> Option<Result<(u16, Vec<u8>), String>> {
        let _ = (url, limit);
        None
    }

    /// The monotonic time a probe's budget is measured on.
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Waits before a probe or a lock is tried again.
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// The path of `value` under [`System::root`].
    fn path(&self, value: &str) -> PathBuf {
        self.root().join(value.trim_start_matches('/'))
    }
}

/// Clears a command's environment but for the fixed `PATH`.
pub(crate) fn clean(command: &mut Command) -> &mut Command {
    command.env_clear().env("PATH", CLEAN_PATH)
}

/// The Node's own system: real paths, `timeout`-bounded commands and the executor's blob cache.
#[derive(Debug, Clone)]
pub struct NodeSystem {
    blobs: PathBuf,
}

impl NodeSystem {
    /// A system that reads blobs from `blobs`, the executor's content cache.
    pub fn new(blobs: impl Into<PathBuf>) -> Self {
        Self { blobs: blobs.into() }
    }

    /// Reads the private content provided for the current blocking order.
    pub fn private_order_blob(digest: &str) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        PRIVATE_BLOB.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|(held, _)| held == digest)
                .map(|(_, bytes)| bytes.clone())
        })
    }

    /// Make one private blob available to this blocking order without writing it to the content cache.
    pub fn with_private_blob<T>(digest: String, bytes: Vec<u8>, run: impl FnOnce() -> T) -> T {
        struct Clear;

        impl Drop for Clear {
            fn drop(&mut self) {
                PRIVATE_BLOB.with(|slot| {
                    slot.take();
                });
            }
        }

        PRIVATE_BLOB.with(|slot| slot.replace(Some((digest, zeroize::Zeroizing::new(bytes)))));
        let _clear = Clear;
        run()
    }
}

thread_local! {
    static PRIVATE_BLOB: std::cell::RefCell<Option<(String, zeroize::Zeroizing<Vec<u8>>)>> = const { std::cell::RefCell::new(None) };
}

impl System for NodeSystem {
    fn root(&self) -> &Path {
        Path::new("/")
    }

    fn config_user(&self, name: &str) -> Result<u32, String> {
        account::native_passwd(name).map_err(|error| error.to_string())?
            .map(|entry| entry.uid).ok_or_else(|| format!("no user {name}"))
    }

    fn config_group(&self, name: &str) -> Result<u32, String> {
        account::native_gid(name).map_err(|error| error.to_string())?
            .ok_or_else(|| format!("no group {name}"))
    }

    fn run_config_validation(&self, argv: &[String]) -> Result<String, String> {
        config::run_validator(argv)
    }

    fn http_get(&self, url: &str, limit: Duration) -> Option<Result<(u16, Vec<u8>), String>> {
        url.starts_with("http://").then(|| probe::native_get(url, limit))
    }

    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        let output = Command::new(TIMEOUT).arg(seconds.to_string()).args(argv).output().map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn run_visudo(&self, seconds: u32, file: &Path, overlays: &[config::SudoersOverlay]) -> Result<String, String> {
        config::run_visudo_mounted(seconds, file, overlays)
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        let output = Command::new(TIMEOUT).arg(seconds.to_string()).args(argv).env_clear().env("PATH", CLEAN_PATH).output().map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        let output = Command::new(TIMEOUT).arg(seconds.to_string()).args(argv).output().map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }

    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        let millis = limit.as_millis();
        let limit = format!("{}.{:03}", millis / 1000, millis % 1000);
        let output = Command::new(TIMEOUT).env_clear().arg(limit).args(argv).output().map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn exec_bounded(&self, seconds: u32, argv: &[String], limit: usize) -> Result<Exit, String> {
        use std::io::Read as _;
        use std::process::Stdio;

        let mut child = Command::new(TIMEOUT)
            .args(["--kill-after=1", &seconds.to_string()])
            .args(argv)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        let captured = child.stdout.take().ok_or_else(|| "stdout unavailable".to_owned()).and_then(|pipe| {
            pipe.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1)).read_to_end(&mut bytes).map_err(|error| error.to_string())
        });
        let status = child.wait().map_err(|error| error.to_string())?;
        captured?;
        if bytes.len() > limit {
            return Err("stdout limit exceeded".to_owned());
        }
        Ok(Exit { code: status.code(), stdout: bytes, stderr: Vec::new() })
    }

    fn exec_bounded_diagnostics(&self, seconds: u32, argv: &[String], limit: usize) -> Result<Exit, String> {
        use std::io::Read as _;
        use std::process::Stdio;

        let mut child = Command::new(TIMEOUT)
            .args(["--kill-after=1", &seconds.to_string()])
            .args(argv)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        let read = |pipe: &mut dyn std::io::Read| -> Result<Vec<u8>, String> {
            let mut bytes = Vec::new();
            pipe.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|error| error.to_string())?;
            if bytes.len() > limit {
                return Err("command output limit exceeded".to_owned());
            }
            Ok(bytes)
        };
        let mut stdout = child.stdout.take().ok_or("stdout unavailable")?;
        let mut stderr = child.stderr.take().ok_or("stderr unavailable")?;
        let (stdout, stderr) = std::thread::scope(|scope| {
            let stderr = scope.spawn(move || read(&mut stderr));
            let captured = read(&mut stdout);
            drop(stdout);
            (captured, stderr.join())
        });
        let status = child.wait().map_err(|error| error.to_string())?;
        Ok(Exit { code: status.code(), stdout: stdout?, stderr: stderr.map_err(|_| "stderr capture failed")?? })
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        std::fs::read(self.blobs.join(sha256)).map_err(|error| error.to_string())
    }

    fn private_blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        PRIVATE_BLOB.with(|slot| {
            slot.borrow().as_ref().filter(|(digest, _)| digest == sha256).map(|(_, bytes)| bytes.to_vec())
        }).ok_or_else(|| "the order has no matching private blob".to_owned())
    }
}

/// How a command run by [`System::exec`] ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exit {
    /// The exit code, `None` when a signal ended it.
    pub code: Option<i32>,
    /// Its standard output.
    pub stdout: Vec<u8>,
    /// Its standard error.
    pub stderr: Vec<u8>,
}

/// A blob reference in an order: `{"blob": {"sha256": "…"}}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobRef {
    pub(crate) blob: BlobDigest,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobDigest {
    pub(crate) sha256: String,
}

impl BlobRef {
    /// The blob's bytes, only when the reference is a SHA-256 and the bytes read hash to it.
    pub(crate) fn bytes(&self, system: &impl System) -> Result<Vec<u8>, Failure> {
        self.checked_bytes(|digest| system.blob(digest))
    }

    pub(crate) fn private_bytes(&self, system: &impl System) -> Result<Vec<u8>, Failure> {
        self.checked_bytes(|digest| system.private_blob(digest))
    }

    fn checked_bytes(&self, read: impl FnOnce(&str) -> Result<Vec<u8>, String>) -> Result<Vec<u8>, Failure> {
        if !DIGEST.is_match(&self.blob.sha256) {
            return Err(invalid("blob reference"));
        }
        let bytes = read(&self.blob.sha256).map_err(|detail| Failure::new("host.content_missing", detail))?;
        if sha256(&bytes) != self.blob.sha256 {
            return Err(Failure::new("host.content_missing", "the blob does not hash to its reference"));
        }
        Ok(bytes)
    }
}

/// The owner and mode the Gateway names for a placed file or folder.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Owner {
    pub(crate) user: String,
    pub(crate) group: String,
    /// Octal, such as `0644`.
    pub(crate) mode: String,
}

/// An owner resolved to ids, with its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ids {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

impl Owner {
    pub(crate) fn valid(&self) -> bool {
        NAME.is_match(&self.user) && NAME.is_match(&self.group) && mode(&self.mode).is_some()
    }

    pub(crate) fn ids(&self, system: &impl System, code: &'static str) -> Result<Ids, Failure> {
        Ok(Ids {
            uid: system.user(&self.user).map_err(|detail| Failure::new(code, detail))?,
            gid: system.group(&self.group).map_err(|detail| Failure::new(code, detail))?,
            mode: mode(&self.mode).ok_or_else(|| Failure::new("host.input_invalid", "mode"))?,
        })
    }
}

/// `0644` or `644` as permission bits, at most `07777`.
pub(crate) fn mode(value: &str) -> Option<u32> {
    (value.len() <= 4 && !value.is_empty()).then(|| u32::from_str_radix(value, 8).ok()).flatten().filter(|bits| *bits <= 0o7777)
}

/// The Node's own Incus through its REST API ([`System::local_incus`]).
pub trait LocalIncus {
    /// What `incus query <path>` prints: the metadata of `GET <path>` as JSON, within `limit`.
    ///
    /// # Errors
    ///
    /// Why the request failed or came too late.
    fn query(&self, path: &str, limit: Duration) -> Result<String, String>;

    /// Runs `command` inside the local instance `name` of `project` through the exec API with websockets, its output kept in
    /// memory and never recorded to a file, within `limit`; a command still running then is killed.
    ///
    /// # Errors
    ///
    /// Why the request failed, the output went over its bound or the command still ran at the limit.
    fn exec(&self, project: &str, name: &str, command: &orbit_executor_incus::LocalCommand<'_>, limit: Duration) -> Result<Exit, String>;
}

impl LocalIncus for orbit_executor_incus::Local {
    fn query(&self, path: &str, limit: Duration) -> Result<String, String> {
        orbit_executor_incus::Local::query(self, path, Instant::now() + limit).map(|metadata| metadata.to_string()).map_err(|failure| failure.detail)
    }

    fn exec(&self, project: &str, name: &str, command: &orbit_executor_incus::LocalCommand<'_>, limit: Duration) -> Result<Exit, String> {
        let executed = orbit_executor_incus::Local::exec(self, project, name, command, Instant::now() + limit).map_err(|failure| failure.detail)?;
        Ok(Exit { code: i32::try_from(executed.code).ok(), stdout: executed.stdout, stderr: executed.stderr })
    }
}

/// One inner Incus, reached at a socket under a Node folder ([`System::inner_incus`]).
pub trait InnerIncus {
    /// The instance's status, such as `Running`, within `limit`; `None` when that Incus has no such instance.
    ///
    /// # Errors
    ///
    /// Why the request failed or came too late.
    fn status(&self, project: &str, name: &str, limit: Duration) -> Result<Option<String>, String>;

    /// Runs `argv` inside the instance through the exec API within `limit`, and answers its standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it exits other than 0, or why the request failed or came too late.
    fn exec(&self, project: &str, name: &str, limit: Duration, argv: &[String]) -> Result<String, String>;
}

impl InnerIncus for orbit_executor_incus::Inner {
    fn status(&self, project: &str, name: &str, limit: Duration) -> Result<Option<String>, String> {
        orbit_executor_incus::Inner::status(self, project, name, Instant::now() + limit).map_err(|failure| failure.detail)
    }

    fn exec(&self, project: &str, name: &str, limit: Duration, argv: &[String]) -> Result<String, String> {
        let executed = orbit_executor_incus::Inner::exec(self, project, name, argv, Instant::now() + limit).map_err(|failure| failure.detail)?;
        if executed.code == 0 {
            Ok(String::from_utf8_lossy(&executed.stdout).into_owned())
        } else {
            Err(format!("exit {}: {}", executed.code, String::from_utf8_lossy(&executed.stderr).trim()))
        }
    }
}

/// [`absolute`], with each component at most 255 bytes and at most 4096 bytes in all, as a Linux file system admits.
pub(crate) fn bounded(value: &str) -> bool {
    orbit_executor_incus::plain_path(value) && absolute(value)
}

/// An absolute path in its one spelling: below `/`, with no empty, `.` or `..` part, no trailing `/`, no line break and no
/// NUL. Two such paths name the same place only when they are equal, apart from links, so the root and its aliases fail.
pub(crate) fn absolute(value: &str) -> bool {
    value.strip_prefix('/').is_some_and(|rest| !rest.is_empty() && rest.split('/').all(|part| !part.is_empty() && part != "." && part != ".."))
        && !value.contains(['\n', '\0'])
}

/// The lower-case hex SHA-256 of `bytes`.
pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The order's input in its typed shape, or `host.input_invalid`.
pub(crate) fn parse<T: serde::de::DeserializeOwned>(input: &serde_json::Value) -> Result<T, Failure> {
    serde_json::from_value(input.clone()).map_err(|error| Failure::new("host.input_invalid", error.to_string()))
}

pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("host.input_invalid", detail.to_owned())
}

pub(crate) fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// The table that [`features`] answers. A static, so a new feature adds a line here and never lengthens the function.
static FEATURES: &[(u8, &str, &[&str])] = &[
    (5, "database.sql.write", &["database.sql.write_receipt"]),
    // `account.ensure` takes `assign` when a uid or gid is omitted, and `state: group` for one standalone group.
    (5, "account.ensure", &["account.ensure_assigned"]),
    (5, "account.ensure", &["account.ensure_guest_member"]),
    (5, "account.read", &["account.read_group"]),
    (5, "account.read", &["account.read_guest_memberships"]),
    (5, "valkey.acl_user.ensure", &["valkey.acl_user.ensure_verify_closed"]),
    // `laravel.config.cache` without `at`: one host release's existing cache on the Node, as its non-root account.
    (5, "laravel.config.cache", &["laravel.config.cache_node"]),
    (5, "archive.pack", &["archive.pack.checkout", "archive.pack.source_identity"]),
    (5, "archive.unpack.new", &["archive.unpack.new.at", "archive.unpack.new.replace_empty"]),
    // `posix.acl.ensure` takes `scope: tree`, one entry over one folder tree (docs/reference/executor.md#primitives).
    (5, "posix.acl.ensure", &["posix.acl.tree"]),
    // `posix.acl.ensure` takes the tree options `mask`, `owner` and `walk` and answers the typed skip counts.
    (5, "posix.acl.ensure", &["posix.acl.tree_options"]),
    // `posix.acl.ensure` takes `hard_links: change`: the tree walk changes a plain file of more than one name, as `setfacl -R`.
    (5, "posix.acl.ensure", &["posix.acl.tree_hard_links"]),
    // `config.apply` takes a `sudoers` validator: `visudo -c -f` on the candidate set, before any live write, with no command from the order.
    (5, "config.apply", &["config.apply_sudoers", "config.caddy_staged_publication", "config.apply_guarded_link", "config.apply_native_reload"]),
    // `systemd.unit.ensure` takes `strict` and its fields `report` and `final_stop`, and an absent `state` with it. A strict
    // order runs the process family's calls, each with its own limit (`strict_parity`), which an executor without it does not.
    (5, "systemd.unit.ensure", &["systemd.unit.strict", "systemd.unit.strict_parity"]),
    // `systemd.unit.restart` takes `parity` and its fields `enabled`, `expect_invocation`, `call_ms`, `polls` and `poll_ms`: the
    // unit branch of `process.restart`, once per order with its journaled note.
    (5, "systemd.unit.restart", &["systemd.unit.restart_parity", "systemd.unit.restart_guest_guard", "systemd.unit.restart_guest_members"]),
    // `systemd.unit.read` takes `replay: "first"`: the journal answers its first answer to every later delivery of its order.
    (5, "systemd.unit.read", &["systemd.unit.read_replay"]),
    (5, "systemd.unit.read", &["systemd.unit.read_runtime", "systemd.unit.read_guest_processes", "systemd.unit.read_template"]),
    (5, "systemd.unit.read", &["systemd.unit.read_stability"]),
    // `stability: true` with `at`: the same observation of one service inside a running guest.
    (5, "systemd.unit.read", &["systemd.unit.read_stability_at"]),
    (5, "file.download.ensure", &["file.download.ensure_expected_digest"]),
    (5, "systemd.unit.read", &["systemd.unit.read_guest_diagnostics"]),
    (5, "systemd.unit.read", &["systemd.unit.read_effective", "systemd.unit.read_unit_drop_ins"]),
    (5, "systemd.unit.read", &["systemd.unit.read_effective_timer", "systemd.unit.wait_idle"]),
    (5, "tcp.listen.read", &["tcp.listen.read_at"]),
    (5, "tcp.listen.read", &["tcp.listen.read_guest_init"]),
    (5, "systemd.unit.read", &["systemd.unit.read_guest_runtime"]),
    (5, "systemd.unit.read", &["systemd.unit.read_guest_active_services"]),
    // `file.read` takes `content: {offset, length}`: one range of a plain file's bytes, beside the whole file's digest.
    (5, "file.read", &["file.read_content", "file.read_link_revision"]),
    (5, "file.read", &["file.read_root"]),
    (5, "dns.private.query", &["dns.private.query_native"]),
    // `file.read` takes `dotenv_keys` with `at`: one plain guest file's owner, mode and dotenv names, never a value.
    (5, "file.read", &["file.read.guest_dotenv_keys"]),
    // `http.probe` takes `at`: the Node's curl reads the answer in one Incus instance's network namespace, without a proxy.
    (5, "http.probe", &["http.probe.at", "http.probe.namespace"]),
    (5, "tcp.connect.read", &["tcp.connect.read_at", "tcp.connect.read_namespace"]),
    (5, "http.probe", &["http.probe.guest_exec"]),
    (5, "http.probe", &["http.probe.guest_account"]),
    // `http.probe` takes `method`, `body`, `headers` and `insecure`: a `GET` or `POST` with its body on curl's standard input,
    // and a 2xx final status.
    (5, "http.probe", &["http.probe.request"]),
    // `http.probe` takes `prefix`: text the body must start with.
    (5, "http.probe", &["http.probe.prefix"]),
    // `http.probe` takes `answer: "body"`: the answer that met the expectation returns `{"body"}`, fitted to one reply.
    (5, "http.probe", &["http.probe.body"]),
    (5, "http.probe", &["http.probe.expect"]),
    (5, "http.probe", &["http.probe.status_mode"]),
    // `file.read` takes `at`: the path inside one Incus instance on the Node, read through `incus file` alone.
    (5, "file.read", &["file.read_at"]),
    (5, "file.read", &["file.read_guest_prefix"]),
    (5, "file.ensure", &["file.ensure_metadata"]),
    // `file.ensure` takes `expect_absent` for publication and `from_revision` for removal.
    (5, "file.ensure", &["file.ensure.path_guard", "file.ensure.absent_link_revision"]),
    (5, "file.read", &["file.read.owner_line"]),
    // `file.ensure` takes `owner_line`: a live file must hold that line (the order's own marker), a missing one is written.
    (5, "file.ensure", &["file.ensure.owner_line", "file.ensure.expected_revision"]),
    (5, "file.read", &["file.read.owned_revision"]),
    (5, "file.sealed.ensure", &["file.sealed.ensure_numeric_owner"]),
    // `file.sealed.ensure` opens a recipient file in base64 text, as converge writes it, beside the raw 32 bytes.
    (5, "file.sealed.ensure", &["file.sealed.ensure_recipient_base64"]),
    (5, "file.private.match", &["file.private.match_numeric_owner"]),
    (5, "postgres.role.create", &["postgres.role.create_attempt"]),
    (5, "postgres.database.create", &["postgres.database.create_attempt"]),
    // database.create (sqlx): the owner and its databases are tagged with the create attempt, so a repeat answers its own.
    (5, "database.owner.create", &["database.owner.create_attempt"]),
    (5, "database.role.ensure", &["database.role.ensure_attempt", "database.role.ensure_restore_grants"]),
    (5, "database.schema.create", &["database.schema.create_attempt"]),
    (5, "postgres.database.guard", &["postgres.database.guard_create_binding"]),
    (5, "postgres.role.drop", &["postgres.role.drop_create_binding"]),
    (5, "file.ensure", &["file.ensure.guest_move"]),
    (5, "file.ensure", &["file.ensure.guest_metadata"]),
    (5, "file.ensure", &["file.ensure.guest_directory_publish_account"]),
    (5, "file.ensure", &["file.ensure.guest_directory_copy"]),
    (5, "file.ensure", &["file.ensure.link_guard"]),
    (5, "file.ensure", &["file.ensure.guest_path_guard"]),
    (5, "file.ensure", &["file.ensure.guest_stopped", "file.ensure.guest_link"]),
    (5, "file.ensure", &["file.ensure.account"]),
    // `systemd.unit.read` takes `at`: the unit inside one running Incus instance, read as root through `incus exec`.
    (5, "systemd.unit.read", &["systemd.unit.read_at"]),
    // `systemd.unit.restart` takes `at`: the unit inside one running Incus instance, restarted as root through `incus exec`.
    (5, "systemd.unit.restart", &["systemd.unit.restart_at"]),
    // `systemd.unit.restart` takes `reset_failed: true`: a unit the first read finds `failed` is reset before its restart.
    (5, "systemd.unit.restart", &["systemd.unit.restart_reset_failed"]),
    // `systemd.unit.signal` takes `at`: the unit inside one running Incus instance, signalled as root through `incus exec`.
    (5, "systemd.unit.signal", &["systemd.unit.signal_at"]),
    // `file.line.ensure` takes `at`: one file inside one Incus instance, through `incus file` alone.
    (5, "file.line.ensure", &["file.line.ensure_at", "file.line.ensure_existing", "file.line.ensure_first_key"]),
    (5, "file.line.ensure", &["file.line.ensure_section_insert"]),
    (5, "wireguard.dns_hook.ensure", &["wireguard.dns_hook.insert"]),
    // `json.ensure` takes `at`: one JSON file inside one Incus instance, through `incus file` alone.
    (5, "json.ensure", &["json.ensure_at", "json.ensure_stopped"]),
    // `systemd.unit.ensure` takes `at` with `strict`: the unit inside one running Incus instance, through `incus exec`, with
    // `daemon-reload` there when systemd reports `NeedDaemonReload=yes` for it.
    (5, "systemd.unit.ensure", &["systemd.unit.ensure_at", "systemd.unit.ensure_uuid"]),
    (5, "systemd.unit.ensure", &["systemd.unit.ensure_activity_at"]),
    (5, "systemd.unit.ensure", &["systemd.unit.ensure_preserve_enabled"]),
    // `systemd.unit.ensure` takes `reset_failed`: a failed unit is cleared and not started, including one systemd has not loaded.
    (5, "systemd.unit.ensure", &["systemd.unit.ensure_reset_failed", "systemd.unit.ensure_expected_identity", "systemd.unit.ensure_guarded_stop"]),
    // `systemd.unit.ensure` takes `try_restart` and `from_invocation`: the read immediately before `try-restart` must still be
    // that invocation. The command itself is not conditional on it, and a stopped unit stays stopped.
    (5, "systemd.unit.ensure", &["systemd.unit.ensure_try_restart", "systemd.unit.ensure_try_restart_at"]),
    // `file.read` takes `filesystem: true`: the type of the file system that holds the path (`fstatfs`), also inside one
    // running Incus instance under its init's root.
    (5, "file.read", &["file.read_filesystem"]),
    // `file.read` takes `seal_to` with `content`: the range comes back sealed to that X25519 key, never in clear.
    (5, "file.read", &["file.read_sealed"]),
    (5, "file.read", &["file.read_sealed_guard"]),
    // `file.read` takes `entries`: the stored symlink target or a directory's names, bounded, without following the path.
    (5, "file.read", &["file.read_entries", "file.read_guest_entries"]),
    (5, "file.read", &["file.read_resolve"]),
    (5, "file.executable.version", &["file.executable.version_typed_probe"]),
    (5, "archive.unpack", &["archive.unpack_owner"]),
    (5, "file.ensure", &["file.ensure_expected_link"]),
    (5, "file.read", &["file.read.guest_entries"]),
    (5, "file.read", &["file.read.guest_line_prefix"]),
    (5, "vite.node.install", &["vite.node.guest_proxy"]),
    (5, "conn.project.ensure", &["conn.project.guest"]),
    (5, "conn.guest_session.issue", &["conn.guest_session.verify"]),
    (5, "ca.trust.ensure", &["ca.trust.ensure_guest_bundle", "ca.trust.ensure_guest_nss"]),
    (5, "file.ensure", &["file.ensure.link_at", "file.ensure.private_at"]),
    (5, "file.read", &["file.read_entries_at"]),
    (5, "file.stat", &["file.stat.guest_revision"]),
    (5, "file.stat", &["file.stat.guest_permissions"]),
    (5, "file.stat", &["file.stat.guest_metadata"]),
    // A refresh can require a package index, and a package ensure can verify its pin without writing.
    (5, "apt.index_refresh", &["apt.index_refresh_require_packages", "apt.index_refresh_all_sources"]),
    (5, "apt.apply", &["apt.apply_local_archive"]),
    (5, "package.ensure", &["package.ensure_verify_only"]),
    // `hostname.ensure` takes `at`: one running Incus instance's `/etc/hostname` through `incus file`, and its kernel name in
    // its init's UTS namespace.
    (5, "hostname.ensure", &["hostname.ensure_at"]),
    // `dotenv.ensure` takes `at`: one regular file inside one local container. The user's id is that instance's own.
    (5, "dotenv.ensure", &["dotenv.ensure_at"]),
    (5, "dotenv.ensure", &["dotenv.ensure_guest_report", "dotenv.ensure_guest_literal"]),
    (5, "dotenv.ensure", &["dotenv.ensure_guest_revision"]),
    // `systemd.unit.restart` takes `at: {instance, socket_root, socket}`: the unit inside an instance of an inner Incus,
    // restarted through that Incus's exec API.
    (5, "systemd.unit.restart", &["systemd.unit.restart_at_nested"]),
    // `systemd.manager.ensure` takes `files`: one nonce for unit files `show '*'` omits, reloaded once and recorded.
    (5, "systemd.manager.ensure", &["systemd.manager.ensure_files"]),
    (5, "systemd.manager.ensure", &["systemd.manager.ensure_force", "systemd.manager.ensure_force_at", "systemd.manager.ensure_environment_at"]),
    // `resolved.link.ensure` takes `state: "reverted"`: `resolvectl revert` of one link behind its two guards.
    (5, "resolved.link.ensure", &["resolved.link.ensure_revert"]),
    // `ssh.authorized_key.ensure` takes `state: "absent"`: every line holding the key goes, every other byte stays.
    (5, "ssh.authorized_key.ensure", &["ssh.authorized_key.ensure_absent"]),
];

/// The optional inputs that this family's actions take, each with its block of the capability report and the wire name of the action that takes
/// it: the report (`features`) names those of the enabled actions, block by block, and the Gateway sends an input only to a
/// Node that names it.
#[must_use]
pub fn features() -> &'static [(u8, &'static str, &'static [&'static str])] {
    FEATURES
}
