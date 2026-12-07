//! The executor: runs Gateway-signed orders on this Node (ADR 0266, ADR 0267, ADR 0271).
//!
//! It is a mode of the one `orbit-agent` binary (ADR 0271 N7):
//!
//! - `orbit-agent execute serve` is the long-running executor that `orbit-executor.service` starts at boot.
//! - `orbit-agent execute relay` is the one relay command, run as `orbit-executor-relay`.

pub mod bus;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use orbit_executor_core::action::{Action, Enabled};
use orbit_executor_core::caller::Policy;
use orbit_executor_core::executor::{Executor, Run};
use orbit_executor_core::journal::Outcome;
use orbit_executor_core::order::{PinnedKeys, PowerCheck, VerifiedOrder};
use orbit_executor_core::server::{self, Settings, SOCKET_PATH};
use orbit_executor_core::{ids::NodeId, relay};

const KEYS_PATH: &str = "/etc/orbit/executor/gateway.pub";
const ENABLED_PATH: &str = "/etc/orbit/executor/enabled";
const NODE_PATH: &str = "/etc/orbit/executor/node";
const JOURNAL_PATH: &str = "/var/lib/orbit/executor/journal";
const RELAY_USER: &str = "orbit-executor-relay";
/// The restore pool's size, which the role writes (ADR 0266: one pool per Node, sized by the swap device, floor 16).
const POOL_PATH: &str = "/etc/orbit/executor/restore-threads";
/// The wake input's `web.ready_seconds`, within 1..=120 s. An order without it gets the power family's default (30 s).
fn ready_bound(input: &serde_json::Value) -> Option<std::time::Duration> {
    input["web"]["ready_seconds"]
        .as_u64()
        .map(|seconds| std::time::Duration::from_secs(seconds.clamp(1, 120)))
}
/// The wake failures the Gateway can act on; any other error reports `instance.container_start_failed`.
const WAKE_CODES: [&str; 4] = [
    "instance.container_frozen_unmanaged",
    "instance.container_stopped",
    "instance.container_start_failed",
    "instance.web_unready",
];

/// Joins the action families to the core. Every action is matched here, so a new one fails the build until
/// its family runs it.
#[derive(Debug)]
struct Families(orbit_executor_power::Power);

impl Run for Families {
    fn target_exists(&self, action: Action, target: &orbit_executor_core::ids::TargetId) -> bool {
        // A discard after the container's removal must still be possible when Incus no longer has the container.
        if matches!(action, Action::Discard) {
            return target
                .as_str()
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == target.as_str());
        }
        self.0.target_exists(target.as_str())
    }
    // Restarts and guarded database effects record evidence through the journal callback before they act.
    fn run_noted(&self, order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
        match order.action() {
            Action::DatabaseSqlWrite => database(order, |key| orbit_executor_host::database_sql_write(order, key, note)),
            Action::DirectoryPublishIfAbsent => directory_publish(order, note),
            Action::DockerContainerEnsure => docker_ensure(order),
            Action::DockerContainerRestart => docker_restart(order, note),
            Action::SystemdUnitRestart => unit_restart(order, note),
            Action::SystemdTransientExecStart => transient_start(order, note),
            Action::PostgresDatabaseDrop => database(order, |key| orbit_executor_host::postgres_database_drop(order, key, note)),
            Action::PostgresPlainLoad => database(order, |key| orbit_executor_host::postgres_plain_load(order, key, note)),
            Action::PostgresRoleDrop => database(order, |key| orbit_executor_host::postgres_role_drop(order, key, note)),
            Action::PostgresRowUpdate => database(order, |key| orbit_executor_host::postgres_row_update(order, key, note)),
            Action::ValkeyAclUserEnsure => database(order, |key| orbit_executor_host::valkey_acl_user_ensure(order, key, note)),
            _ => self.run(order),
        }
    }
    #[expect(clippy::too_many_lines, reason = "the action catalogue uses one dispatch arm per action")]
    fn run(&self, order: &VerifiedOrder) -> Outcome {
        // One line per action in wire-name order, each to its own primitive (docs/reference/executor.md#where-a-new-action-goes).
        match order.action() {
            Action::AccountEnsure => host(order, orbit_executor_host::account_ensure, applied),
            Action::AccountRead => host(order, orbit_executor_host::account_read, json),
            Action::AptApply => host(order, orbit_executor_host::apt_apply, applied),
            Action::AptCandidatesInstall => host(order, orbit_executor_host::apt_candidates_install, applied),
            Action::AptIndexRefresh => host(order, orbit_executor_host::apt_index_refresh, applied),
            Action::AptManagerVersion => host(order, orbit_executor_host::apt_manager_version, json),
            Action::AptPlan => host(order, orbit_executor_host::apt_plan, apt_plan_output),
            Action::ArchiveCheckoutRead => host(order, orbit_executor_host::archive_checkout_read, json),
            Action::ArchivePack => host(order, orbit_executor_host::archive_pack, json),
            Action::ArchiveUnpack => host(order, orbit_executor_host::archive_unpack, applied),
            Action::ArchiveUnpackNew => host(order, orbit_executor_host::archive_unpack_new, json),
            Action::ArchiveMemberRead => host(order, orbit_executor_host::archive_member_read, output),
            Action::BridgeLinkRead => host(order, orbit_executor_host::bridge_link_read, json),
            Action::CaTrustEnsure => host(order, orbit_executor_host::trust_ensure, applied),
            Action::CgroupBusyRead => host(order, orbit_executor_host::cgroup_busy_read, json),
            Action::ConfigApply => host(order, orbit_executor_host::config_apply, applied),
            Action::ConnAccessRevoke => database(order, |key| orbit_executor_host::revoke_access(order, key)),
            Action::ConnGuestProjectInspect => host(order, orbit_executor_host::guest_project_inspect, json),
            Action::ConnGuestSessionIssue => host(order, orbit_executor_host::guest_session_issue, json),
            Action::ConnGuestThreadRead => conn_message(order, orbit_executor_host::guest_thread_read),
            Action::ConnGuestThreadSend => conn_message(order, orbit_executor_host::guest_thread_send),
            Action::ConnPairingIssue => host(order, orbit_executor_host::pairing_issue, json),
            Action::ConnProjectEnsure => host(order, orbit_executor_host::project_ensure, applied),
            Action::ConnSessionIssue => host(order, orbit_executor_host::session_issue, json),
            Action::DirectoryPublishIfAbsent => directory_publish(order, &|_| Err("no journal".to_owned())),
            Action::DirectoryDiscard => host(order, orbit_executor_host::directory_discard, applied),
            Action::DirectoryCreatePrivate => host(order, orbit_executor_host::directory_create_private, json),
            Action::DirectoryRead => host(order, orbit_executor_host::directory_read, json),
            Action::DirectoryRetire => host(order, orbit_executor_host::directory_retire, applied),
            Action::Discard => self.discard(order),
            Action::DnsPrivateQuery => host(order, |_, input| orbit_executor_host::private_dns_query(input), json),
            Action::DockerContainerConfiguredCreate => docker_sealed(order, orbit_executor_docker::container_configured_create),
            Action::DockerContainerConfiguredHealth => orbit_executor_docker::container_configured_health(order.input()).map_or_else(|failure| docker_failed(order, &failure), json),
            Action::DockerContainerEnsure => docker_ensure(order),
            Action::DockerContainerOneshot => docker_sealed(order, orbit_executor_docker::container_oneshot),
            Action::DockerContainerOwnedRead => orbit_executor_docker::container_owned_read(order.input()).map_or_else(|failure| docker_failed(order, &failure), json),
            Action::DockerContainerProcessCreate => docker_sealed(order, orbit_executor_docker::container_process_create),
            Action::DockerContainerProcessRemove => orbit_executor_docker::container_process_remove(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied),
            Action::DockerContainerProcessReplace => docker_process_replace(order),
            Action::DockerContainerRead => docker_read(order),
            Action::DockerContainerRename => orbit_executor_docker::container_rename(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied),
            Action::DockerContainerRestart => docker_restart(order, &|_| Err("no journal".to_owned())),
            Action::DockerContainerSignal => orbit_executor_docker::container_signal(order.input()).map_or_else(|failure| docker_failed(order, &failure), json),
            Action::DockerContainerSweep => orbit_executor_docker::container_sweep(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied),
            Action::DockerImageEnsure => docker_image(order),
            Action::DockerImagePull => orbit_executor_docker::image_pull(order.input()).map_or_else(|failure| docker_failed(order, &failure), json),
            Action::DockerPromtoolValidate => orbit_executor_docker::promtool_validate(order.input(), order.operation().as_str())
                .map_or_else(|failure| docker_failed(order, &failure), applied),
            Action::DockerVolumeDedicated => orbit_executor_docker::volume_dedicated(order.input()).map_or_else(|failure| docker_failed(order, &failure), json),
            Action::DockerVolumeEnsure => docker_volume(order),
            Action::DockerVolumeRead => orbit_executor_docker::volume_read(order.input())
                .map_or_else(|failure| docker_failed(order, &failure), json),
            Action::DotenvEnsure if order.input().get("content").is_some() || order.input().get("literal_exchange").is_some() => {
                host(order, orbit_executor_host::dotenv_ensure_report, json)
            }
            Action::DotenvEnsure => host(order, orbit_executor_host::dotenv_ensure, applied),
            Action::DotenvGuestMerge => host(order, orbit_executor_host::guest_dotenv_merge, json),
            Action::ExecutableInspect => host(order, orbit_executor_host::executable_inspect, json),
            // The core serves this from the same journal that accepts and completes orders.
            Action::ExecutorJournalRead => Outcome::failed("executor.journal_unavailable"),
            Action::FileCreateIfAbsent => host(order, orbit_executor_host::file_create_if_absent, applied),
            Action::FileDeleteIfDigest => host(order, orbit_executor_host::file_delete_if_digest, applied),
            Action::FileDownloadEnsure => host(order, orbit_executor_host::download_ensure, json),
            Action::FileExecutableVersion => host(order, orbit_executor_host::file_version_check, applied),
            Action::FileEnsure => host(order, orbit_executor_host::file_ensure, applied),
            Action::FileLineEnsure => host(order, orbit_executor_host::line_ensure, applied),
            Action::FileOverwriteInPlace => host(order, orbit_executor_host::file_overwrite_in_place, applied),
            Action::FilePrivateMatch => host(order, orbit_executor_host::private_file_match, json),
            Action::FileRead => host(order, orbit_executor_host::file_read, json),
            Action::FileSealedEnsure => host(order, orbit_executor_host::sealed_file_ensure, applied),
            Action::ProcessEnvironmentEnsure => host(order, orbit_executor_host::process_environment_ensure, applied),
            Action::ProcessUnitConverge => host(order, orbit_executor_host::process_unit_converge, json),
            Action::FileStat => host(order, orbit_executor_host::file_stat, json),
            Action::FirewallPolicyApply => firewall(order, |store, input| store.apply(&policy_input(input, bus::read_blob)?).map(applied)),
            Action::FirewallPolicyConfirm => firewall(order, |store, input| store.confirm(input).map(applied)),
            Action::FirewallPolicyRead => firewall(order, |store, _| {
                store.read().map(|answer| bounded_output(answer.to_string()).unwrap_or_else(|_| Outcome::failed("firewall.output_too_large")))
            }),
            Action::GitBlobRead => git(order, orbit_executor_git::blob_read),
            Action::GitBundleEnsure => git(order, orbit_executor_git::bundle_ensure),
            Action::GitCheckout => git(order, orbit_executor_git::checkout),
            Action::GitCleanupEntry => git(order, orbit_executor_git::cleanup_entry),
            Action::GitCommit => git(order, orbit_executor_git::worktree_commit),
            Action::GitConfigEnsure => git(order, orbit_executor_git::config_ensure),
            Action::GitConfigRead => git(order, orbit_executor_git::config_read),
            // Not the common git arm: that arm logs `failure.detail`, and a scan failure must stay a fixed sentence.
            Action::GitExportScan => scan_export(order),
            Action::GitFetch => git(order, |system, input| {
                orbit_executor_git::fetch_with_private(system, input, orbit_executor_host::NodeSystem::private_order_blob)
            }),
            Action::GitHistoryRead => git(order, orbit_executor_git::history_read),
            Action::GitTreeExport => git(order, orbit_executor_git::tree_export),
            Action::GitMerge => git(order, orbit_executor_git::worktree_merge),
            Action::GitRefEnsure => git(order, orbit_executor_git::ref_ensure),
            Action::GitRefPush => git(order, orbit_executor_git::ref_push),
            Action::GitTreeRead => git(order, orbit_executor_git::tree_read),
            Action::GitWorktreeRead => git(order, orbit_executor_git::worktree_read),
            Action::GitWorktreeSnapshot => git(order, orbit_executor_git::worktree_snapshot),
            Action::GrafanaAdminPasswordRotate => database(order, |key| orbit_executor_host::grafana_admin_password_rotate(order, key)),
            Action::HostnameEnsure => host(order, orbit_executor_host::hostname_ensure, applied),
            Action::HttpLocalBearerRead => host(order, orbit_executor_host::local_bearer_read, json),
            Action::HttpProbe => host(order, orbit_executor_host::probe, probed),
            Action::IncusAclEnsure => incus(order, orbit_executor_incus::acl_ensure),
            Action::IncusAclRead => incus_read(order, orbit_executor_incus::acl_read),
            Action::IncusBridgeEndpointEnsure => host(order, orbit_executor_host::bridge_endpoint_ensure, json),
            Action::IncusConfigEnsure => incus(order, orbit_executor_incus::config_ensure),
            Action::IncusDeviceEnsure => incus(order, orbit_executor_incus::device_ensure),
            Action::IncusImageRead => incus_read(order, orbit_executor_incus::image_read),
            Action::IncusInstanceEnsure => incus(order, orbit_executor_incus::instance_ensure),
            Action::IncusInstanceLaunch => incus(order, orbit_executor_incus::instance_launch),
            Action::IncusInstancePush => incus(order, orbit_executor_incus::instance_push),
            Action::IncusInstanceRead => incus_read(order, orbit_executor_incus::instance_read),
            Action::IncusListenerEnsure => incus(order, orbit_executor_incus::listener_ensure),
            Action::IncusListenerRead => incus_read(order, orbit_executor_incus::listener_read),
            Action::IncusNetworkEnsure => incus(order, orbit_executor_incus::network_ensure),
            Action::IncusPoolRead => incus_read(order, orbit_executor_incus::pool_read),
            Action::IncusProfileEnsure => incus(order, orbit_executor_incus::profile_ensure),
            Action::IncusProfileRead => incus_read(order, orbit_executor_incus::profile_read),
            Action::IncusProjectEnsure => incus(order, orbit_executor_incus::project_ensure),
            Action::IncusProjectRead => incus_read(order, orbit_executor_incus::project_read),
            Action::IncusRemoteRead => incus_read(order, orbit_executor_incus::remote_read),
            Action::IncusSnapshotEnsure => incus(order, orbit_executor_incus::snapshot_ensure),
            Action::IncusSnapshotRename => incus(order, orbit_executor_incus::snapshot_rename),
            Action::IncusVolumeEnsure => incus(order, orbit_executor_incus::volume_ensure),
            Action::IncusVolumeList => incus_read(order, orbit_executor_incus::volume_list),
            Action::IncusVolumePush => incus(order, orbit_executor_incus::volume_push),
            Action::IncusVolumeRead => incus_read(order, orbit_executor_incus::volume_read),
            Action::IncusVolumeSnapshotEnsure => {
                incus(order, orbit_executor_incus::volume_snapshot_ensure)
            }
            Action::IncusVolumeSnapshotRename => {
                incus(order, orbit_executor_incus::volume_snapshot_rename)
            }
            Action::InstanceCheckout => instance(order, orbit_executor_instance::checkout, output),
            Action::InstanceClone => instance(order, orbit_executor_instance::clone, output),
            Action::InstanceClubKey => instance(order, orbit_executor_instance::club_key, output),
            Action::InstanceCopyVolume => instance(order, orbit_executor_instance::copy_volume, output),
            Action::InstanceFetchBranch => instance(order, orbit_executor_instance::fetch_branch, output),
            Action::InstanceFleetReady => instance(order, orbit_executor_instance::fleet_ready, output),
            Action::InstanceNames => instance(order, orbit_executor_instance::names, output),
            Action::InstancePrepare => instance(order, orbit_executor_instance::prepare, output),
            Action::InstanceSpareVolume => instance(order, orbit_executor_instance::spare_volume, output),
            Action::InstanceStart => instance(order, orbit_executor_instance::start, applied),
            Action::InstanceStop => instance(order, orbit_executor_instance::stop, applied),
            Action::InstanceT3 => instance(order, orbit_executor_instance::t3, output),
            Action::InstanceWorkRead => work_read(order),
            Action::Ipv4AddressEnsure => host(order, orbit_executor_host::ipv4_address_ensure, json),
            Action::Ipv4RouteEnsure => host(order, orbit_executor_host::ipv4_route_ensure, json),
            Action::JsonEnsure => host(order, orbit_executor_host::json_ensure, applied),
            Action::LaravelConfigCache => host(order, orbit_executor_host::laravel_config_cache, applied),
            Action::LaravelConfigClear => host(order, orbit_executor_host::laravel_config_clear, applied),
            Action::MachineBootRead => host(order, orbit_executor_host::boot_read, json),
            Action::MachineKernelRead => host(order, orbit_executor_host::kernel_read, json),
            Action::MachineReboot => machine_reboot(order),
            Action::MysqlDump => host(order, orbit_executor_host::mysql_dump, json),
            Action::MysqlRestore => host(order, orbit_executor_host::mysql_restore, applied),
            Action::NetnsEnsure => host(order, orbit_executor_host::netns_ensure, json),
            Action::NetworkLinkRead => netread(order, orbit_executor_firewall::netread::link_read),
            Action::NftChainRead => host(order, orbit_executor_host::nft_chain_read, json),
            Action::NftCounterRead => host(order, orbit_executor_host::nft_counter_read, json),
            Action::NftRulesetRead => netread(order, orbit_executor_firewall::netread::ruleset_read),
            Action::NftTableEnsure => host(order, orbit_executor_host::nft_table_ensure, applied),
            Action::PackageEnsure => host(order, orbit_executor_host::package_ensure, applied),
            Action::PackageRead => host(order, orbit_executor_host::package_read, json),
            Action::PhpExtensionsRead => host(order, orbit_executor_host::php_extensions_read, json),
            Action::PhpVersionRead => host(order, orbit_executor_host::php_version_read, json),
            Action::PhpactorIndexEnsure => host(order, orbit_executor_host::phpactor_index_ensure, json),
            Action::PlatformRead => host(order, orbit_executor_host::platform_read, json),
            Action::PosixAclEnsure => host(order, orbit_executor_host::acl_ensure, json),
            Action::DatabaseAdminLoginRead => database(order, |key| orbit_executor_host::database_admin_login_read(order, key)),
            Action::DatabaseDumpLoadRead => database(order, |_| orbit_executor_host::database_dump_load_read(&dump_loads(), order.input())),
            Action::DatabaseDumpLoadStart => database(order, |key| orbit_executor_host::database_dump_load_start(order, key, &dump_loads())),
            Action::DatabaseLoginRead => database(order, |key| orbit_executor_host::database_login_read(order, key)),
            Action::DatabaseOwnerCreate => database(order, |key| orbit_executor_host::database_owner_create(order, key)),
            Action::DatabaseSqlRead => database(order, |key| orbit_executor_host::database_sql_read(order, key)),
            Action::DatabaseSqlWrite => Outcome::failed("database.write_journal_required"),
            Action::DatabaseSqlWriteDrain => database(order, |key| orbit_executor_host::database_sql_write_drain(order, key, Path::new(JOURNAL_PATH))),
            Action::DatabaseOwnerRead => database(order, |key| orbit_executor_host::database_owner_read(order, key)),
            Action::DatabaseRemovalDrop => database(order, |key| orbit_executor_host::database_removal_drop(order, key)),
            Action::DatabaseRemovalRead => database(order, |key| orbit_executor_host::database_removal_read(order, key)),
            Action::DatabaseRoleEnsure => database(order, |key| orbit_executor_host::database_role_ensure(order, key)),
            Action::DatabaseRoleRead => database(order, |key| orbit_executor_host::database_role_read(order, key)),
            Action::DatabaseSchemaCreate => database(order, |key| orbit_executor_host::database_schema_create(order, key)),
            Action::PostgresAclEnsure => database(order, |key| orbit_executor_host::postgres_acl_ensure(order, key)),
            Action::PostgresAclRead => database(order, |key| orbit_executor_host::postgres_acl_read(order, key)),
            Action::PostgresCatalogRead => database(order, |key| orbit_executor_host::postgres_catalog_read(order, key)),
            Action::PostgresDatabaseAvailabilityRead => database(order, |key| orbit_executor_host::postgres_database_availability_read(order, key)),
            Action::PostgresDatabaseDrop => database(order, |key| orbit_executor_host::postgres_database_drop(order, key, &|_| Err("no journal".to_owned()))),
            Action::PostgresDatabaseGuard => database(order, |key| orbit_executor_host::postgres_database_guard(order, key)),
            Action::PostgresDatabaseJournalClear => database(order, |key| orbit_executor_host::postgres_database_journal_clear(order, key)),
            Action::PostgresDump => host(order, orbit_executor_host::postgres_dump, json),
            Action::PostgresLoginRead => database(order, |key| orbit_executor_host::postgres_login_read(order, key)),
            Action::PostgresPlainLoad => database(order, |key| orbit_executor_host::postgres_plain_load(order, key, &|_| Err("no journal".to_owned()))),
            Action::PostgresRestore => host(order, orbit_executor_host::postgres_restore, applied),
            Action::PostgresRoleCreate => database(order, |key| orbit_executor_host::postgres_role_create(order, key)),
            Action::PostgresDatabaseCreate => database(order, |key| orbit_executor_host::postgres_database_create(order, key)),
            Action::PostgresDatabaseRead => database(order, |key| orbit_executor_host::postgres_database_read(order, key)),
            Action::PostgresAclRestrict => database(order, |key| orbit_executor_host::postgres_acl_restrict(order, key)),
            Action::PostgresRoleCredentialEnsure => database(order, |key| orbit_executor_host::postgres_role_credential_ensure(order, key)),
            Action::PostgresRoleDrop => database(order, |key| orbit_executor_host::postgres_role_drop(order, key, &|_| Err("no journal".to_owned()))),
            Action::PostgresRoleRead => database(order, |key| orbit_executor_host::postgres_role_read(order, key)),
            Action::PostgresRowUpdate => database(order, |key| orbit_executor_host::postgres_row_update(order, key, &|_| Err("no journal".to_owned()))),
            Action::PostgresSchemaAclRead => database(order, |key| orbit_executor_host::postgres_schema_acl_read(order, key)),
            Action::ProcessEnvironmentPrune => host(order, orbit_executor_host::process_environment_prune, json),
            Action::ProgramVersionRead => host(order, orbit_executor_host::program_version_read, json),
            Action::ProofNoop => Outcome::Done,
            Action::ResolvedQueryRead => host(order, orbit_executor_host::resolved_query_read, json),
            Action::ResolvedLinkEnsure => host(order, orbit_executor_host::link_ensure, applied),
            Action::Sleep => self.sleep(order),
            Action::SshAuthorizedKeyEnsure => host(order, orbit_executor_host::authorized_key_ensure, applied),
            Action::SymlinkDigestRead => host(order, orbit_executor_host::symlink_digest_read, json),
            Action::SymlinkPublishIfAbsent => host(order, orbit_executor_host::symlink_publish_if_absent, applied),
            Action::SystemdGuestServiceRead | Action::SystemdGuestServiceObserve => {
                instance(order, orbit_executor_instance::guest_process_read, json)
            }
            Action::SystemdGuestServiceStart => instance(order, orbit_executor_instance::guest_process_start, json),
            Action::SystemdGuestServiceStop => instance(order, orbit_executor_instance::guest_process_stop, json),
            Action::SystemdManagerEnsure => host(order, orbit_executor_host::manager_ensure, applied),
            Action::SystemdTransientExecRead => host(order, orbit_executor_host::transient_exec_read, json),
            Action::SystemdTransientExecStart => transient_start(order, &|_| Err("no journal".to_owned())),
            Action::SystemdTransientExecStop => host(order, orbit_executor_host::transient_exec_stop, json),
            Action::SystemdUnitEnsure => host(order, orbit_executor_host::unit_ensure_answer, ensured),
            Action::SystemdUnitExecStartRead => host(order, orbit_executor_host::unit_exec_start_read, output),
            Action::SystemdUnitExecutableRead => host(order, orbit_executor_host::unit_executable_read, output),
            Action::SystemdUnitActiveList => host(order, orbit_executor_host::unit_active_list, json),
            Action::SystemdUnitFailedList => host(order, orbit_executor_host::unit_failed_list, json),
            Action::SystemdUnitRead => host(order, orbit_executor_host::unit_read, output),
            Action::SystemdUnitRestart => unit_restart(order, &|_| Err("no journal".to_owned())),
            Action::SystemdUnitSignal => host(order, orbit_executor_host::unit_signal, output),
            Action::T3RunStop => instance(order, orbit_executor_instance::t3_thread_stop, json),
            Action::T3ThreadRead => instance(order, orbit_executor_instance::t3_thread_read, json),
            Action::T3ThreadSend => {
                let system = orbit_executor_instance::NodeSystem::new(bus::BLOBS_PATH);
                let (_, recipient) = transient_paths();
                orbit_executor_instance::t3_thread_send(&system, order, std::path::Path::new(&recipient))
                    .map_or_else(|failure| Outcome::failed(failure.code), json)
            }
            Action::GuestDirStage => host(order, orbit_executor_host::guest_dir_stage, json),
            Action::GuestFileWrite => host(order, orbit_executor_host::guest_file_write, json),
            Action::GuestOutputRead => host(order, orbit_executor_host::guest_output_read, json),
            Action::GuestPathClear => host(order, orbit_executor_host::guest_path_clear, json),
            Action::GuestReceiptRead => host(order, orbit_executor_host::guest_receipt_read, json),
            Action::TcpConnectRead => host(order, orbit_executor_host::tcp_connect_read, json),
            Action::TcpListenRead => host(order, orbit_executor_host::tcp_listen_read, json),
            Action::TcpSendQueueRead => host(order, orbit_executor_host::tcp_send_queue_read, json),
            Action::TlsEnsureCsr => route(order, orbit_executor_route::ensure_csr, output),
            Action::TlsLeafRetire => host(order, orbit_executor_host::tls_leaf_retire, applied),
            Action::UfwEnsureRule => ufw(order),
            Action::UfwRuleList => ufw_list(order),
            Action::UserTtyRead => host(order, orbit_executor_host::user_tty_read, json),
            Action::ValkeyAclFileCreate => database(order, |key| orbit_executor_host::valkey_acl_file_create(order, key)),
            Action::ValkeyAclFileEnsure => database(order, |key| orbit_executor_host::valkey_acl_file_ensure(order, key)),
            Action::ValkeyAclUserEnsure => database(order, |key| orbit_executor_host::valkey_acl_user_ensure(order, key, &|_| Err("no journal".to_owned()))),
            Action::ValkeyConfigRead => database(order, |key| orbit_executor_host::valkey_config_read(order, key)),
            Action::ValkeyEndpointAuthenticate => database(order, |key| orbit_executor_host::valkey_endpoint_authenticate(order, key)),
            Action::ValkeyEndpointRead => host(order, orbit_executor_host::valkey_endpoint_read, json),
            Action::VethPairEnsure => host(order, orbit_executor_host::veth_pair_ensure, json),
            Action::ViteNodeInstall => host(order, orbit_executor_host::vite_node_install, json),
            Action::ViteNodeSelect => host(order, orbit_executor_host::vite_node_select, json),
            Action::Wake => self.wake(order),
            Action::WireguardKeyRead => host(order, orbit_executor_host::wireguard_key_read, json),
            Action::WireguardLinkRead => host(order, orbit_executor_host::wireguard_link_read, json),
            Action::WireguardPeersEnsure => host(order, orbit_executor_host::wireguard_peers_ensure, applied),
            Action::WireguardDnsHookEnsure => host(order, orbit_executor_host::wireguard_dns_hook_ensure, applied),
            Action::WireguardDeviceRead => netread(order, orbit_executor_firewall::netread::device_read),
            Action::WireguardPeersRead => host(order, orbit_executor_host::wireguard_peers_read, json),
        }
    }
}

impl Families {
    /// Hibernates the whole container, after the route check an order asks for.
    fn sleep(&self, order: &VerifiedOrder) -> Outcome {
        let started = std::time::Instant::now();
        let target = order.target().as_str();
        let route = order.power_check() == PowerCheck::Route;
        let result = if order.input().is_null() {
            // Orders already issued before the cutover still reconcile through the same primitive.
            let checked = if route { self.0.require_sleep_route(target) } else { Ok(()) };
            checked.and_then(|()| self.0.sleep(target, order.operation().as_str()))
        } else {
            serde_json::from_value::<orbit_executor_power::SleepGuest>(order.input().clone())
                .map_err(|_| std::io::Error::other(orbit_executor_power::SLEEP_TARGET_CHANGED))
                .and_then(|guest| self.0.sleep_bound(target, order.operation().as_str(), &guest, order.power_check()))
        };
        match result {
            Ok(receipt) => {
                // This includes receipt and marker fsync, which cannot time their own publication.
                log(&format!(
                    "power sleep {} completed: total_us={} reclaim_us={}",
                    order.operation(),
                    started.elapsed().as_micros(),
                    receipt.reclaim_us
                ));
                Outcome::Slept {
                    receipt: serde_json::json!(receipt),
                }
            }
            Err(error) => {
                log(&format!("power sleep failed: {error}"));
                Outcome::failed(match error.to_string().as_str() {
                    code @ ("instance.container_frozen_unmanaged"
                        | orbit_executor_power::SLEEP_INCOMPLETE
                        | orbit_executor_power::SLEEP_TARGET_CHANGED
                        | orbit_executor_power::ROUTE_UNREADY
                        | orbit_executor_power::READERS_BUSY) => code,
                    _ => "instance.container_freeze_failed",
                })
            }
        }
    }

    /// Restores and resumes a sleeping container, with the web probe the order asks for.
    fn wake(&self, order: &VerifiedOrder) -> Outcome {
        let started = std::time::Instant::now();
        let probe = match order.power_check() {
            PowerCheck::NoWeb => orbit_executor_power::WebProbe::NotConfigured,
            PowerCheck::Resume => orbit_executor_power::WebProbe::Lifecycle,
            _ => orbit_executor_power::WebProbe::Required,
        };
        match self
            .0
            .wake(order.target().as_str(), probe, ready_bound(order.input()))
        {
            Ok(receipt) => {
                log(&format!(
                    "power wake {} {}: total_us={} restore_us={} pages_read={} pages_failed={}",
                    order.operation(),
                    receipt.restore,
                    started.elapsed().as_micros(),
                    receipt.restore_us,
                    receipt.pages_read,
                    receipt.pages_failed
                ));
                match receipt.reason {
                    // The container runs again either way; `partial` says its memory did not all come back first.
                    Some(reason) => Outcome::Partial {
                        code: format!("instance.restore_{reason}"),
                    },
                    None => Outcome::Done,
                }
            }
            Err(error) => {
                log(&format!("power wake failed: {error}"));
                let code = error.to_string();
                Outcome::failed(if WAKE_CODES.contains(&code.as_str()) {
                    code
                } else {
                    "instance.container_start_failed".to_owned()
                })
            }
        }
    }

    /// Drops a stopped or replaced container's prepared state. With `legacy: true` (feature `discard.legacy`) it runs the
    /// legacy power helper's discard first; an order without it, as every order before the feature, does not.
    fn discard(&self, order: &VerifiedOrder) -> Outcome {
        let Some(legacy) = discard_legacy(order.input()) else {
            return Outcome::failed(orbit_executor_power::DISCARD_FAILED);
        };
        let discarded = if legacy { self.0.discard_stopped_legacy(order.target().as_str()) } else { self.0.discard_stopped(order.target().as_str()) };
        match discarded {
            Ok(()) => Outcome::Done,
            Err(error) if error.to_string() == orbit_executor_power::READERS_BUSY => Outcome::failed(orbit_executor_power::READERS_BUSY),
            Err(error) => {
                if legacy {
                    log(&format!(
                        "{} {} failed: {}",
                        order.action(),
                        order.operation(),
                        orbit_agent_contract::redact::redact_text(&error.to_string())
                    ));
                }
                Outcome::failed(orbit_executor_power::DISCARD_FAILED)
            }
        }
    }
}

/// The discard input's `legacy`: absent is `false`, as in every order before the feature; a value other than a boolean is none.
fn discard_legacy(input: &serde_json::Value) -> Option<bool> {
    match input.get("legacy") {
        None => Some(false),
        Some(serde_json::Value::Bool(legacy)) => Some(*legacy),
        Some(_) => None,
    }
}

/// A fenced step's failure: its code, and a redacted, bounded diagnostic kept with its journaled result.
fn fenced_failure(code: &str, detail: &str) -> Outcome {
    const MAX_DETAIL_BYTES: usize = 4096;
    let detail = orbit_agent_contract::redact::redact_text(detail);
    let start = detail.len().saturating_sub(MAX_DETAIL_BYTES);
    let bytes = detail.as_bytes();
    let start = if start > 0 && bytes[start - 1] != b'\n' {
        bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(detail.len(), |newline| start + newline + 1)
    } else {
        start
    };
    let tail = detail[start..].trim();
    let diagnostic = if !tail.is_empty() {
        Some(tail.to_owned())
    } else if start > 0 {
        Some("The incomplete native diagnostic line was omitted.".to_owned())
    } else {
        None
    };
    Outcome::Failed {
        code: code.to_owned(),
        detail: diagnostic,
        runtime_state: None,
    }
}

#[cfg(test)]
thread_local! {
    static LOG_LINES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

#[expect(
    clippy::print_stderr,
    reason = "systemd sends the executor's standard error to its journal"
)]
fn log(line: &str) {
    // libtest captures `eprintln` before it reaches the descriptor, so a test that records lines reads this sink.
    #[cfg(test)]
    LOG_LINES.with(|slot| {
        if let Some(lines) = slot.borrow_mut().as_mut() {
            lines.push(line.to_owned());
        }
    });
    eprintln!("{line}");
}

/// The subcommand of the SQLite read helper, routed to [`main`] by both binaries.
pub use orbit_executor_host::SQLITE_READ_SUBCOMMAND;

/// Runs the executor service, relay, or typed guest helper and returns its exit code.
pub fn main(args: &[String]) -> i32 {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["serve"] => serve(),
        ["firewall-restore", table, interface, port] => firewall_restore(table, interface, port),
        ["git-guarded-branch-rename", input] => orbit_executor_git::guarded_branch_rename(input)
            .map_err(str::to_owned)
            .and_then(|changed| {
                writeln!(io::stdout().lock(), "{}", u32::from(changed))
                    .map_err(|error| error.to_string())
            }),
        [orbit_executor_host::SQLITE_READ_SUBCOMMAND] => orbit_executor_host::sqlite_read_helper(),
        ["relay"] => relay::relay(
            Path::new(SOCKET_PATH),
            io::stdin().lock(),
            io::stdout().lock(),
        )
        .map_err(|error| error.to_string()),
        _ => Err("usage: orbit-agent execute serve | relay | firewall-restore <table> <interface> <port> | git-guarded-branch-rename | sqlite-read".to_owned()),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            log(&format!("orbit-agent execute: {message}"));
            1
        }
    }
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("read {path}: {error}"))
}

/// The uid and gid of `user` from `/etc/passwd`, when it exists.
fn system_user(passwd: &str, user: &str) -> Option<(u32, u32)> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(user)).then_some(())?;
        let uid = fields.nth(1)?.parse().ok()?;
        let gid = fields.next()?.parse().ok()?;
        Some((uid, gid))
    })
}

fn serve() -> Result<(), String> {
    // Lock poisoning is fatal (ADR 0267 P9): any panic ends the process, so systemd restarts it and start-up
    // recovery finishes open orders, instead of one dead thread leaking a connection slot and a poisoned lock.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        std::process::abort();
    }));
    let keys =
        PinnedKeys::parse(&read(KEYS_PATH)?).map_err(|error| format!("{KEYS_PATH}: {error}"))?;
    let enabled =
        Enabled::parse(&read(ENABLED_PATH)?).map_err(|error| format!("{ENABLED_PATH}: {error}"))?;
    let node: NodeId = read(NODE_PATH)?
        .trim()
        .parse()
        .map_err(|error| format!("{NODE_PATH}: {error}"))?;
    let relay_user = system_user(&read("/etc/passwd")?, RELAY_USER);
    let binary: PathBuf =
        std::env::current_exe().map_err(|error| format!("own executable: {error}"))?;
    let settings = Arc::new(Settings {
        policy: Policy::production(relay_user.map(|(uid, _)| uid), binary),
        keys,
        enabled,
        node,
    });

    let threads: usize = read(POOL_PATH)?
        .trim()
        .parse()
        .map_err(|error| format!("{POOL_PATH}: {error}"))?;
    let power = orbit_executor_power::Power::new(threads)
        .map_err(|error| format!("{POOL_PATH}: {error}"))?;
    let journal = Path::new(JOURNAL_PATH);
    let (executor, pending) = Executor::open(journal, Families(power), server::now_ms, log)
        .map_err(|error| error.to_string())?;
    let executor = Arc::new(executor);
    // Open orders repeat in the background, under their targets' locks. A converge restarts this service while wakes and
    // sleeps go on, and the observer offers each order once: a new order must find the socket at once, not after the repeats.
    let (held, locked) = std::sync::mpsc::channel();
    let repeating = Arc::clone(&executor);
    std::thread::spawn(move || {
        match repeating.recover(pending, || {
            let _ = held.send(());
        }) {
            Ok(recovered) => {
                for done in &recovered {
                    log(&format!(
                        "recovered {} {} {}: {:?}",
                        done.key.operation, done.key.action, done.key.target, done.outcome
                    ));
                }
            }
            Err(error) => {
                // A journal that cannot record a result ends the process.
                log(&format!("recovery failed: {error}"));
                std::process::abort();
            }
        }
    });
    locked
        .recv()
        .map_err(|_| "recovery ended before it held its targets".to_owned())?;
    let listener = server::bind(Path::new(SOCKET_PATH), relay_user.map(|(_, gid)| gid))
        .map_err(|error| format!("bind {SOCKET_PATH}: {error}"))?;
    log(&format!("serving {SOCKET_PATH}"));
    // Orders also arrive over NATS when the converge wrote the bus's settings (ADR 0271).
    firewall_start();
    bus::start(Arc::clone(&settings), Arc::clone(&executor), log);
    server::serve(&listener, &settings, &executor, log);
    Ok(())
}

type FirewallStore = orbit_executor_firewall::store::Store<orbit_executor_firewall::kernel::NodeNetfilter, orbit_executor_firewall::store::SystemClock>;

/// The firewall's state directory, beside the journal, and the Node's backend flag, beside the executor's own
/// configuration directory (docs/reference/executor.md#the-nftables-policy).
fn firewall_paths() -> (PathBuf, PathBuf) {
    let state = Path::new(JOURNAL_PATH).with_file_name("firewall");
    let config = Path::new(ENABLED_PATH).parent().and_then(Path::parent).unwrap_or_else(|| Path::new("/"));
    (state, config.join("firewall-backend"))
}

/// The Node's firewall store: its table over netlink, its state files and the system clock.
fn firewall_store() -> FirewallStore {
    let (state, flag) = firewall_paths();
    orbit_executor_firewall::store::Store::new(
        state,
        flag,
        orbit_executor_firewall::kernel::NodeNetfilter,
        orbit_executor_firewall::store::SystemClock,
    )
}

/// One `firewall.policy.*` order. A failure's code goes to the Gateway, its detail only to the log.
fn firewall(
    order: &VerifiedOrder,
    run: impl FnOnce(&FirewallStore, &serde_json::Value) -> Result<Outcome, orbit_executor_firewall::Failure>,
) -> Outcome {
    run(&firewall_store(), order.input()).unwrap_or_else(|failure| {
        log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
        Outcome::failed(failure.code)
    })
}

/// A `firewall.policy.apply` input: the policy itself, or `{"blob": {"sha256": …}}` naming it in the content store.
/// A Node's whole policy outgrows an order, so the Gateway sends it as a blob; the bus fetched and checked it already.
fn policy_input(
    input: &serde_json::Value,
    read: impl FnOnce(&str) -> Result<Vec<u8>, &'static str>,
) -> Result<serde_json::Value, orbit_executor_firewall::Failure> {
    let Some(blob) = input.get("blob") else {
        return Ok(input.clone());
    };
    let invalid = || orbit_executor_firewall::Failure::from("firewall.input_invalid");
    if input.as_object().is_some_and(|o| o.len() != 1) {
        return Err(invalid());
    }
    let digest = blob.get("sha256").and_then(serde_json::Value::as_str).ok_or_else(invalid)?;
    let bytes = read(digest).map_err(orbit_executor_firewall::Failure::from)?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

/// At executor start: a pending firewall policy is rolled back and a drifted table reloaded; then one thread rolls back
/// a pending policy at its deadline (every second) and refreshes the `firewall` status file (every 30 s).
fn firewall_start() {
    let store = firewall_store();
    if let Err(failure) = store.recover() {
        log(&format!("firewall recovery failed: {} {}", failure.code, failure.detail));
    }
    std::thread::spawn(move || {
        let mut tick: u32 = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if store.expire() {
                log("firewall: a pending policy was not confirmed in time; the applied one is restored");
            }
            tick = tick.wrapping_add(1);
            if tick.is_multiple_of(30) {
                store.refresh();
            }
        }
    });
}

/// `orbit-agent execute firewall-restore <table> <interface> <port>`, run by the boot unit before the network: loads the
/// applied policy, or on an `nft` Node without one the fallback floor of that table, with SSH on that interface and that
/// `WireGuard` port open.
fn firewall_restore(table: &str, interface: &str, port: &str) -> Result<(), String> {
    let port: u16 = port.parse().map_err(|_| format!("firewall-restore: port {port:?} is not a port"))?;
    if !orbit_executor_firewall::policy::table_name(table) || !orbit_executor_firewall::policy::interface_name(interface) || port == 0 {
        return Err("firewall-restore: usage <table> <interface> <port>".to_owned());
    }
    let unit = orbit_executor_firewall::store::Floor { table: table.to_owned(), interface: interface.to_owned(), ports: vec![port] };
    let state = firewall_store().boot(&unit).map_err(|failure| format!("{} {}", failure.code, failure.detail))?;
    writeln!(io::stdout().lock(), "{state}").map_err(|error| error.to_string())
}

/// `ufw.ensure_rule`: one ufw rule converged. A failure's code goes to the Gateway, its detail only to the log.
fn ufw(order: &VerifiedOrder) -> Outcome {
        // Once Orbit's nftables table governs the Node, ufw is retired: a rule written now would never take effect.
        if firewall_store().backend_is_nft() {
            return Outcome::failed("firewall.backend_nft");
        }
        match orbit_executor_firewall::ensure_rule(&orbit_executor_firewall::NodeUfw, order.input()) {
            Ok(changes) => Outcome::Applied { changes },
            Err(failure) => {
                log(&format!("ufw.ensure_rule {} failed: {} {}", order.operation(), failure.code, failure.detail));
                Outcome::failed(failure.code)
            }
        }
}

/// One netlink read of the router inventory (`network.link.read`, `nft.ruleset.read`, `wireguard.device.read`). A failure's
/// code goes to the Gateway, its detail only to the log; an answer too large for one reply fails.
fn netread<T: serde::Serialize>(
    order: &VerifiedOrder,
    read: fn(&serde_json::Value) -> Result<T, orbit_executor_firewall::Failure>,
) -> Outcome {
    read(order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |answer| {
            bounded_output(serde_json::json!(answer).to_string()).unwrap_or_else(|bytes| {
                log(&format!("{} {} failed: network.output_too_large {bytes} bytes", order.action(), order.operation()));
                Outcome::failed("network.output_too_large")
            })
        },
    )
}

/// `ufw.rule.list`: the added rules under one comment prefix as JSON in the receipt's output. It changes nothing.
fn ufw_list(order: &VerifiedOrder) -> Outcome {
    orbit_executor_firewall::rule_list(&orbit_executor_firewall::NodeUfw, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |listed| {
            bounded_output(serde_json::json!(listed).to_string()).unwrap_or_else(|bytes| {
                log(&format!("{} {} failed: firewall.output_too_large {bytes} bytes", order.action(), order.operation()));
                Outcome::failed("firewall.output_too_large")
            })
        },
    )
}

/// A primitive's count of changes as its answer.
fn applied(changes: u32) -> Outcome {
    Outcome::Applied { changes }
}

/// `systemd.unit.ensure`'s answer: its changes, or with `report` its read-back as JSON in the receipt's output.
fn ensured(ensured: orbit_executor_host::Ensured) -> Outcome {
    ensured.report.map_or(Outcome::Applied { changes: ensured.changes }, |stdout| Outcome::Output { stdout })
}

/// `http.probe`'s answer: no change, or with `answer: "body"` its `{"body"}` in the receipt's output, which the primitive has
/// fitted to one reply with the rule [`bounded_output`] applies.
fn probed(probed: orbit_executor_host::Probed) -> Outcome {
    probed.output.map_or(Outcome::Applied { changes: 0 }, |stdout| bounded_output(stdout).unwrap_or_else(|_| Outcome::failed("http.probe_too_large")))
}

/// A primitive's text as its answer.
fn output(stdout: String) -> Outcome {
    Outcome::Output { stdout }
}

/// A primitive's typed answer as JSON in the receipt's output.
fn json<T: serde::Serialize>(answer: T) -> Outcome {
    Outcome::Output { stdout: serde_json::json!(answer).to_string() }
}

/// The complete resolver plan must fit in one executor reply.
fn apt_plan_output(plan: orbit_executor_host::Plan) -> Outcome {
    let Ok(value) = serde_json::to_value(plan) else {
        return Outcome::failed("executor.result_unencodable");
    };
    bounded_output(value.to_string()).unwrap_or_else(|_| Outcome::failed("apt.plan_too_large"))
}

/// The route family (ADR 0271): a leaf's certificate request, one Node's part of a Route, or its withdrawal. A failure's code goes to the
/// Gateway, its detail only to the log.
fn route<T>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_route::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_route::Failure>,
    answer: fn(T) -> Outcome,
) -> Outcome {
    let system = orbit_executor_route::NodeSystem::new(bus::BLOBS_PATH);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        answer,
    )
}

/// `machine.reboot`: the marker is synced, then `/usr/bin/systemctl reboot` runs, unless it already holds this order's
/// operation reference. A later send of the same step carries a new nonce and that same reference. The receipt says
/// the reboot was requested, or that this step already requested it. It is not the Operation's success.
fn machine_reboot(order: &VerifiedOrder) -> Outcome {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_host::machine_reboot(&system, order.input(), order.operation().as_str()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        json,
    )
}

/// The host family (ADR 0271 N3): one host resource per order, every path, name, lock and digest from the input. A failure's
/// code goes to the Gateway, its detail only to the log. A Conn Server issue's token or code is sealed to the Gateway, and its
/// failure's detail never holds a server answer's body.
fn host<T>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_host::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_host::Failure>,
    answer: fn(T) -> Outcome,
) -> Outcome {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed_with_state(failure.code, failure.runtime_state)
        },
        answer,
    )
}

/// A Conn thread order's private envelope stays scoped to its exact signed identity.
fn conn_message(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_host::NodeSystem, &VerifiedOrder, &str) -> Result<serde_json::Value, orbit_executor_host::Failure>,
) -> Outcome {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    let key = conn_recipient_path();
    primitive(&system, order, key.to_str().expect("fixed key path is UTF-8")).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {}", order.action(), order.operation(), failure.code));
            Outcome::failed(failure.code)
        },
        json,
    )
}

fn conn_recipient_path() -> std::path::PathBuf {
    std::path::Path::new(KEYS_PATH).with_file_name("conn.key")
}

fn conn_recipient_fingerprint() -> Option<String> {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_host::guest_thread_recipient(&system, conn_recipient_path().to_str()?)
}

/// Database credentials are opened only with the executor's local encryption identity.
/// Where a finished dump load's result stays for its reads, beside the journal (root only).
fn dump_loads() -> PathBuf {
    Path::new(JOURNAL_PATH).with_file_name("database-loads")
}

fn database(
    order: &VerifiedOrder,
    primitive: impl FnOnce(&std::path::Path) -> Result<serde_json::Value, orbit_executor_host::Failure>,
) -> Outcome {
    primitive(&std::path::Path::new(KEYS_PATH).with_file_name("database.key")).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {}", order.action(), order.operation(), failure.code));
            Outcome::failed(failure.code)
        },
        json,
    )
}

/// The incus family (ADR 0271 N3): one Incus resource per order through the Incus API, every name from the input. A
/// failure's code goes to the Gateway, its detail only to the log.
fn incus(order: &VerifiedOrder, primitive: fn(&serde_json::Value) -> Result<u32, orbit_executor_incus::Failure>) -> Outcome {
    primitive(order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        applied,
    )
}

/// `docker.container.ensure` of the docker family (ADR 0271 N3): one Docker container per order through the Docker Engine API,
/// its name from the input. A failure's code goes to the Gateway, its detail only to the log.
fn docker_ensure(order: &VerifiedOrder) -> Outcome {
    orbit_executor_docker::container_ensure(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied)
}

/// A docker primitive whose order may carry a sealed environment box (`docker.container.oneshot`,
/// `docker.container.process.create`): the box opens with the Node's recipient key, bound to this exact order, and its
/// values reach only the primitive. A failure to open it answers its code and nothing else.
fn docker_sealed(
    order: &VerifiedOrder,
    primitive: fn(&serde_json::Value, &[String]) -> Result<serde_json::Value, orbit_executor_docker::Failure>,
) -> Outcome {
    let env = if order.input().get("sealed").is_some() {
        match orbit_executor_host::sealed_environment(order, &std::path::Path::new(KEYS_PATH).with_file_name("database.key")) {
            Ok(env) => env,
            Err(failure) => {
                log(&format!("{} {} failed: {}", order.action(), order.operation(), failure.code));
                return Outcome::failed(failure.code);
            }
        }
    } else {
        Vec::new()
    };
    primitive(order.input(), &env).map_or_else(|failure| docker_failed(order, &failure), json)
}

fn docker_process_replace(order: &VerifiedOrder) -> Outcome {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    let mut input = match orbit_executor_host::process_container_definition(&system, &order.input()["definition"]) {
        Ok(input) if input.is_object() => input,
        Ok(_) => return Outcome::failed("host.input_invalid"),
        Err(failure) => return Outcome::failed(failure.code),
    };
    input["image"] = order.input()["image"].clone();
    let env = match order.input().get("environment_file") {
        None => Vec::new(),
        Some(path) => {
            let Some(path) = path.as_str() else { return Outcome::failed("host.input_invalid"); };
            match orbit_executor_host::process_environment_read(&system, path) {
                Ok(env) => env,
                Err(failure) => return Outcome::failed(failure.code),
            }
        }
    };
    orbit_executor_docker::container_process_replace(&input, &env)
        .map_or_else(|failure| docker_failed(order, &failure), json)
}

/// `docker.container.read` of the docker family (ADR 0271 N3): one container's run, status and image as JSON in the receipt's
/// output. It changes nothing.
fn docker_read(order: &VerifiedOrder) -> Outcome {
    if order.input().get("owner_labels").is_some() {
        return orbit_executor_docker::container_read_owned(order.input())
            .map_or_else(|failure| docker_failed(order, &failure), json);
    }

    if order.input().get("presence").is_some() {
        return orbit_executor_docker::container_read_presence(order.input())
            .map_or_else(|failure| docker_failed(order, &failure), json);
    }
    orbit_executor_docker::container_read(order.input()).map_or_else(|failure| docker_failed(order, &failure), json)
}

/// `docker.container.restart` of the docker family (ADR 0271 N3): a restart journals its record through `note`, and a repeat
/// of the order reads it back from the journal.
fn docker_restart(order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
    let attempt = if order.is_recovered() {
        orbit_executor_docker::Attempt::Recovered(order.note())
    } else {
        orbit_executor_docker::Attempt::Fresh
    };
    orbit_executor_docker::container_restart(order.input(), attempt, note).map_or_else(|failure| docker_failed(order, &failure), json)
}

/// `docker.image.ensure` of the docker family (ADR 0271 N3): one image per order through the Docker Engine API, its
/// repository and digest from the input. A failure's code goes to the Gateway, its detail only to the log.
fn docker_image(order: &VerifiedOrder) -> Outcome {
    orbit_executor_docker::image_ensure(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied)
}

/// `docker.volume.ensure` of the docker family (ADR 0271 N3): one named Docker volume per order through the Docker Engine
/// API, its name from the input. A failure's code goes to the Gateway, its detail only to the log.
fn docker_volume(order: &VerifiedOrder) -> Outcome {
    orbit_executor_docker::volume_ensure(order.input()).map_or_else(|failure| docker_failed(order, &failure), applied)
}

/// `systemd.unit.restart` of the host family: with `parity` it journals its note through `note` before it restarts, and a
/// repeat of the order reads it back from the journal; without it, it uses neither.
fn unit_restart(order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
    let attempt = if order.is_recovered() {
        orbit_executor_host::Attempt::Recovered(order.note())
    } else {
        orbit_executor_host::Attempt::Fresh
    };
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_host::unit_restart(&system, order.input(), attempt, note).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed_with_state(failure.code, failure.runtime_state)
        },
        output,
    )
}

fn directory_publish(order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_host::publish_directory(&system, order, note).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {}", order.action(), order.operation(), failure.code));
            Outcome::failed(failure.code)
        },
        applied,
    )
}

fn transient_start(order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    let (catalogue, recipient) = transient_paths();
    orbit_executor_host::transient_exec_start(&system, order, &catalogue, &recipient, note).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {}", order.action(), order.operation(), failure.code));
            Outcome::failed(failure.code)
        },
        json,
    )
}

fn transient_runtime_identity() -> Option<(String, String)> {
    let system = orbit_executor_host::NodeSystem::new(bus::BLOBS_PATH);
    let (catalogue, recipient) = transient_paths();
    orbit_executor_host::transient_exec_identity(&system, &catalogue, &recipient)
}

fn transient_paths() -> (String, String) {
    let (settings, _) = KEYS_PATH.rsplit_once('/').expect("the executor settings path is absolute");
    (format!("{settings}/transient-profiles.json"), format!("{settings}/transient.key"))
}

/// A docker primitive's failure: its code goes to the Gateway, its detail only to the log.
fn docker_failed(order: &VerifiedOrder, failure: &orbit_executor_docker::Failure) -> Outcome {
    log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
    Outcome::failed_with_state(failure.code, failure.runtime_state.clone())
}

/// A read of the incus family, `incus.acl.read`, `incus.instance.read`, `incus.pool.read`, `incus.profile.read`, `incus.project.read`, `incus.volume.list` or `incus.volume.read`: what it read as JSON in the receipt's output,
/// only when it fits one reply. It changes nothing.
fn incus_read<T: serde::Serialize>(order: &VerifiedOrder, read: fn(&serde_json::Value) -> Result<T, orbit_executor_incus::Failure>) -> Outcome {
    read(order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |read| {
            bounded_output(serde_json::json!(read).to_string()).unwrap_or_else(|bytes| {
                log(&format!("{} {} failed: {INCUS_OUTPUT_TOO_LARGE} {bytes} bytes", order.action(), order.operation()));
                Outcome::failed(INCUS_OUTPUT_TOO_LARGE)
            })
        },
    )
}

/// The code for an Incus read whose answer does not fit one reply.
const INCUS_OUTPUT_TOO_LARGE: &str = "incus.output_too_large";

/// The output as an outcome when it fits one reply under the relay's bound, or its length: it is never cut, since a cut
/// answer is not JSON.
fn bounded_output(stdout: String) -> Result<Outcome, usize> {
    if orbit_executor_core::relay::output_fits(&stdout) {
        Ok(Outcome::Output { stdout })
    } else {
        Err(stdout.len())
    }
}

/// Time the signed-read reply needs after `git.export.scan` stops, so the answer leaves before the order expires.
const READ_REPLY_MS: u64 = 500;

/// `git.export.scan` on the signed-read path. Git and the proposed body run as the account the order names, inside
/// the admitted directory the order's `root` names, and the order's expiry bounds the walk. A failure's detail is
/// already a fixed sentence; the log keeps that sentence and the code, and nothing the repository wrote.
fn scan_export(order: &VerifiedOrder) -> Outcome {
    let left = order
        .expires_ms()
        .saturating_sub(server::now_ms())
        .saturating_sub(READ_REPLY_MS);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(left);
    let system = match orbit_executor_git::bind_export(bus::BLOBS_PATH, deadline, order.input()) {
        Ok(system) => system,
        Err(failure) => {
            log(&format!(
                "git.export.scan {} failed: {} {}",
                order.operation(),
                failure.code,
                failure.detail
            ));
            return Outcome::failed(failure.code);
        }
    };
    orbit_executor_git::export_scan(&system, order.input()).map_or_else(
        |failure| {
            log(&format!(
                "git.export.scan {} failed: {} {}",
                order.operation(),
                failure.code,
                failure.detail
            ));
            Outcome::failed(failure.code)
        },
        json,
    )
}

/// The git family (ADR 0271 N3): one repository, work tree or ref per order, every path, ref and URL from the input. Each
/// answers its JSON in the receipt's output; a failure's code goes to the Gateway, its detail only to the log.
fn git<T: serde::Serialize>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_git::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_git::Failure>,
) -> Outcome {
    let system = orbit_executor_git::NodeSystem::new(bus::BLOBS_PATH).with_guest_bind(|order, guard| {
        orbit_executor_incus::device_bind_guarded(order, guard).map_err(|_| orbit_executor_git::Failure::from_guest_bind())
    });
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        json,
    )
}

/// `instance.work_read`: a copy's workspace read, answered as the reader's JSON. A refused input goes to the Gateway as its
/// code, which the Gateway reads as `unknown` `unreachable`.
fn work_read(order: &VerifiedOrder) -> Outcome {
    let system = orbit_executor_instance::NodeSystem::new(bus::BLOBS_PATH);
    orbit_executor_instance::work_read(&system, order.target().as_str(), order.input(), order.expires_ms()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            Outcome::failed(failure.code)
        },
        |stdout| Outcome::Output { stdout },
    )
}

/// The instance family (ADR 0271): an Instance container made from its default's seed, and its files before its first
/// start. A failure's code goes to the Gateway, its detail only to the log.
fn instance<T>(
    order: &VerifiedOrder,
    primitive: fn(&orbit_executor_instance::NodeSystem, &serde_json::Value) -> Result<T, orbit_executor_instance::Failure>,
    answer: fn(T) -> Outcome,
) -> Outcome {
    let system = orbit_executor_instance::NodeSystem::new(bus::BLOBS_PATH);
    primitive(&system, order.input()).map_or_else(
        |failure| {
            log(&format!("{} {} failed: {} {}", order.action(), order.operation(), failure.code, failure.detail));
            // A fenced step's failure keeps a redacted, bounded diagnostic with its journaled result, as a signed removal does.
            if order.action().receipt_fenced() { fenced_failure(failure.code, &failure.detail) } else { Outcome::failed(failure.code) }
        },
        answer,
    )
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_firewall_policy_comes_inline_or_as_a_blob_of_its_json() {
        let policy = serde_json::json!({"table": "orbit_firewall", "generation": 3});
        let never = |_: &str| -> Result<Vec<u8>, &'static str> { panic!("an inline policy reads no blob") };
        assert_eq!(super::policy_input(&policy, never).expect("inline"), policy);
        let digest = "a".repeat(64);
        let blob = serde_json::json!({"blob": {"sha256": digest}});
        let read = |d: &str| {
            assert_eq!(d, digest);
            Ok(policy.to_string().into_bytes())
        };
        assert_eq!(super::policy_input(&blob, read).expect("blob"), policy);
        let missing = |_: &str| Err("blob.missing");
        assert_eq!(super::policy_input(&blob, missing).expect_err("missing").code, "blob.missing");
        let garbage = |_: &str| Ok(b"not json".to_vec());
        assert_eq!(super::policy_input(&blob, garbage).expect_err("garbage").code, "firewall.input_invalid");
        let extra = serde_json::json!({"blob": {"sha256": digest}, "table": "orbit_firewall"});
        assert_eq!(super::policy_input(&extra, never).expect_err("extra").code, "firewall.input_invalid");
    }

    #[test]
    fn a_discard_runs_the_legacy_helper_only_for_legacy_true_and_refuses_another_value() {
        // Every order before the feature: no input slot, an empty map or the empty list the Gateway's PHP encodes.
        for input in [serde_json::json!({}), serde_json::json!([]), serde_json::Value::Null, serde_json::json!({"legacy": false})] {
            assert_eq!(discard_legacy(&input), Some(false), "{input}");
        }
        assert_eq!(discard_legacy(&serde_json::json!({"legacy": true})), Some(true));
        for input in [serde_json::json!({"legacy": "true"}), serde_json::json!({"legacy": 1}), serde_json::json!({"legacy": null})] {
            assert_eq!(discard_legacy(&input), None, "{input}");
        }
    }

    #[test]
    fn a_probe_answers_no_change_or_its_body_up_to_what_dispatch_admits() {
        use orbit_executor_core::relay::MAX_OUTPUT_BYTES;
        assert_eq!(super::probed(orbit_executor_host::Probed { output: None }), super::Outcome::Applied { changes: 0 });
        // `{"body":"…"}` encoded once more as the reply's string: the body's quotes and its wrapper count, 4 + 16 bytes.
        let wrapper = serde_json::to_string(&serde_json::json!({"body": ""}).to_string()).expect("JSON").len();
        let fits = "a".repeat(MAX_OUTPUT_BYTES - wrapper);
        let output = orbit_executor_host::body_output(fits.clone().into_bytes()).expect("fits");
        let Outcome::Output { stdout } = super::probed(orbit_executor_host::Probed { output: Some(output) }) else { panic!("an output") };
        assert_eq!(serde_json::from_str::<serde_json::Value>(&stdout).expect("JSON"), serde_json::json!({"body": fits}));
        let over = "a".repeat(MAX_OUTPUT_BYTES - wrapper + 1);
        assert_eq!(orbit_executor_host::body_output(over.into_bytes()).expect_err("too large").code, "http.probe_too_large");
        // Escapes count: one quote takes four bytes once the output is encoded as the reply's string.
        let quotes = "\"".repeat((MAX_OUTPUT_BYTES - wrapper) / 4 + 1);
        assert_eq!(orbit_executor_host::body_output(quotes.into_bytes()).expect_err("escaped").code, "http.probe_too_large");
        assert_eq!(orbit_executor_host::body_output(vec![0xff, 0xfe]).expect_err("not UTF-8").code, "http.probe_body_invalid");
    }

    #[test]
    fn an_order_with_a_1_kib_probe_body_fits_the_signed_order_wire_limit() {
        use base64::Engine as _;
        // ExecutorOrderSigner's rule: `base64(payload) . base64(signature)` is at most 4096 bytes (MaxWireBytes, the
        // executor's MAX_ORDER_BYTES), the payload `json_encode` of the order, ids of up to 128 characters.
        let id = "9".repeat(128);
        let input = serde_json::json!({
            "url": "https://255.255.255.255/api/v1/doctor",
            "budget_ms": 60_000,
            "at": {"instance": {"project": "p".repeat(64), "name": "n".repeat(63)}},
            "method": "POST",
            "body": "a".repeat(orbit_executor_host::PROBE_MAX_BODY),
            "insecure": true,
            "headers": [
                {"name": "Host", "value": "h".repeat(253)},
                {"name": "Accept", "value": "application/json"},
                {"name": "Content-Type", "value": "application/json"},
            ],
            "prefix": "{\"data\":{\"healthy\":true",
            "answer": "body",
        });
        let payload = serde_json::json!({
            "action": "http.probe", "node": id, "target": id, "operation": id, "nonce": "f".repeat(32),
            "expires_ms": 9_999_999_999_999_u64, "input": input,
        })
        .to_string();
        let engine = base64::engine::general_purpose::STANDARD;
        let wire = format!("{}.{}", engine.encode(payload.as_bytes()), engine.encode([0_u8; 64]));
        assert!(wire.len() <= orbit_executor_core::order::MAX_ORDER_BYTES, "{} bytes", wire.len());
    }

    #[test]
    fn an_output_over_the_reply_bound_is_refused_whole_never_cut() {
        use orbit_executor_core::relay::MAX_OUTPUT_BYTES;
        let fits = "a".repeat(MAX_OUTPUT_BYTES - 2);
        assert_eq!(super::bounded_output(fits.clone()), Ok(super::Outcome::Output { stdout: fits }));
        // Escapes count: this output is half the bound long but encodes to more than the bound.
        let escaped = "\"".repeat(MAX_OUTPUT_BYTES / 2);
        assert_eq!(super::bounded_output(escaped), Err(MAX_OUTPUT_BYTES / 2));
    }

    use super::*;

    #[test]
    fn destroy_failure_redacts_before_keeping_a_bounded_tail() {
        let stderr = format!("{}Error: opening https://fixture:disposable-url-sentinel@example.test/owned\nPASSWORD=disposable-password-sentinel",
            "ressource occupée\n".repeat(500));
        let line = serde_json::to_value(fenced_failure("instance.removal_stop_failed", &stderr))
            .expect("receipt");
        let detail = line["detail"].as_str().expect("diagnostic");
        assert_eq!(line["status"], "failed");
        assert_eq!(line["code"], "instance.removal_stop_failed");
        assert!(
            detail.len() <= 4096,
            "keep the public diagnostic within its byte bound"
        );
        assert!(
            detail.contains("https://[REDACTED]@example.test/owned\nPASSWORD=[REDACTED]"),
            "keep the redacted tail"
        );
        assert!(
            !detail.contains("disposable-"),
            "do not journal the original values"
        );
    }

    #[test]
    fn destroy_failure_marks_an_oversized_final_line_as_recorded_without_returning_it() {
        let oversized = format!("earlier line\n{}", "resource fixture é ".repeat(300));
        for detail in [&oversized, &format!("{oversized}\n")] {
            let receipt = serde_json::to_value(fenced_failure("instance.removal_incomplete", detail))
                .expect("receipt");
            assert_eq!(
                receipt,
                serde_json::json!({
                    "status": "failed",
                    "code": "instance.removal_incomplete",
                    "detail": "The incomplete native diagnostic line was omitted."
                })
            );
        }
        let empty = serde_json::to_value(fenced_failure("instance.removal_incomplete", ""))
            .expect("receipt without diagnostic");
        assert!(empty.get("detail").is_none());
    }

    #[test]
    fn a_wake_takes_its_readiness_bound_from_the_signed_input() {
        use std::time::Duration;
        let input = |ready: serde_json::Value| serde_json::json!({"web": {"ready_seconds": ready}});
        assert_eq!(ready_bound(&input(30.into())), Some(Duration::from_secs(30)));
        assert_eq!(ready_bound(&input(0.into())), Some(Duration::from_secs(1)));
        assert_eq!(ready_bound(&input(900.into())), Some(Duration::from_secs(120)));
        // An order from a Gateway before the field gets the power family's default.
        assert_eq!(ready_bound(&serde_json::Value::Null), None);
        assert_eq!(ready_bound(&input("30".into())), None);
    }

    /// Signs a Node order in the Gateway's wire shape.
    fn signed_node_order(key: &ed25519_dalek::SigningKey, nonce: u32, action: &str, target: &str, operation: &str, input: &serde_json::Value) -> Vec<u8> {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        let payload = serde_json::json!({"action": action, "node": "7", "target": target, "operation": operation,
            "nonce": format!("{nonce:032x}"), "expires_ms": server::now_ms() + 4_000, "input": input});
        let bytes = serde_json::to_vec(&payload).expect("json");
        let engine = base64::engine::general_purpose::STANDARD;
        format!("{}.{}", engine.encode(&bytes), engine.encode(key.sign(&bytes).to_bytes())).into_bytes()
    }

    fn read_order(key: &ed25519_dalek::SigningKey, nonce: u32, input: &serde_json::Value) -> Vec<u8> {
        signed_node_order(key, nonce, "file.read", "7", "read:7", input)
    }

    #[test]
    fn signed_host_actions_keep_the_family_gate_and_dispatch() {
        use base64::Engine as _;
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::server::Settings;
        use serde_json::json;
        let dir = tempfile::tempdir().expect("tempdir");
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let mut settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: Enabled::default(),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let (executor, _) = Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start");
        let now = server::now_ms;
        let read = signed_node_order(&key, 1, "apt.manager_version", "7", "read:7", &json!({}));
        let refusal = server::verify(&read, &settings, &executor, now(), |_| {}, "test").expect_err("host disabled");
        assert_eq!(refusal["reason"], "action_not_enabled");
        settings.enabled = Enabled::parse("host").expect("families");
        let verified = server::verify(&read, &settings, &executor, now(), |_| {}, "test").expect("host enabled");
        assert!(verified.action().outside_journal(verified.input()), "version is a read");
        let reply = server::run_line(&executor, &verified, now(), |_| {}, "test");
        let output: serde_json::Value = serde_json::from_str(reply["stdout"].as_str().expect("stdout")).expect("read output");
        assert!(output["version"].as_str().expect("banner").starts_with("apt "));
        let path = dir.path().join("file");
        std::fs::write(&path, b"").expect("empty file");
        let write = signed_node_order(&key, 2, "file.delete_if_digest", "7", "31", &json!({
            "path": path, "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        }));
        let verified = server::verify(&write, &settings, &executor, now(), |_| {}, "test").expect("authorized write");
        assert!(verified.action().receipt_fenced(), "the deletion is fenced");
        let reply = server::run_line(&executor, &verified, now(), |_| {}, "test");
        assert_eq!(reply["changes"], 1);
        assert!(!path.exists(), "file removed");
    }

    #[test]
    fn signed_host_private_file_match_requires_the_signature_node_target_and_host_family() {
        use base64::Engine as _;
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::server::Settings;
        use serde_json::json;

        let dir = tempfile::tempdir().expect("fixture");
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let mut settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: Enabled::default(),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let (executor, _) = Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start");
        let signed = |key, target| signed_node_order(key, 1, "file.private.match", target, "read:7", &json!({
            "path": dir.path().join("absent"),
            "sha256": super::bus::hex_digest(b"fixture credential"),
        }));
        let verify = |wire: &[u8], settings: &Settings| server::verify(wire, settings, &executor, server::now_ms(), |_| {}, "test");
        let wire = signed(&key, "7");
        let refusal = verify(&wire, &settings).expect_err("host disabled");
        assert_eq!(refusal["reason"], "action_not_enabled");
        settings.enabled = Enabled::parse("host").expect("host");
        settings.node = "8".parse().expect("another Node");
        assert!(verify(&wire, &settings).is_err());
        settings.node = "7".parse().expect("Node");
        let wrong_target = signed(&key, "8");
        let refusal = verify(&wrong_target, &settings).expect_err("wrong target");
        assert_eq!(refusal["reason"], "unknown_target");
        let forged = signed(&ed25519_dalek::SigningKey::from_bytes(&[4; 32]), "7");
        assert!(verify(&forged, &settings).is_err());
        let verified = verify(&wire, &settings).expect("signed for this Node");
        assert!(verified.action().outside_journal(verified.input()));
        let reply = server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test");
        assert_eq!(reply["stdout"], r#"{"matches":false}"#);
    }

    #[test]
    fn a_signed_sealed_file_read_answers_no_clear_byte_in_its_reply_or_journal() {
        use base64::Engine as _;
        use orbit_executor_core::server::Settings;
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = b"DB_PASSWORD=marker-91c2\nREDIS_PASSWORD=marker-91c3\n";
        std::fs::write(dir.path().join(".env"), secret).expect("write");
        std::fs::create_dir(dir.path().join("folder")).expect("folder");
        let path = |name: &str| dir.path().join(name).to_str().expect("utf-8").to_owned();
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let gateway = crypto_box::SecretKey::from([4; 32]);
        let seal_to = base64::engine::general_purpose::STANDARD.encode(gateway.public_key().as_bytes());
        let settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: orbit_executor_core::action::Enabled::parse("host").expect("families"),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let journal = dir.path().join("journal");
        let (executor, _) = Executor::start(&journal, families, server::now_ms, |_| {}).expect("start");
        let line = |nonce: u32, input: serde_json::Value| {
            let wire = read_order(&key, nonce, &input);
            let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
            assert!(verified.action().outside_journal(verified.input()), "the read path answers it");
            server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test").to_string()
        };
        let range = serde_json::json!({"offset": 0, "length": 32_768});
        let answered = line(1, serde_json::json!({"path": path(".env"), "content": range, "seal_to": seal_to}));
        assert!(!answered.contains("marker-91c"), "{answered}");
        assert!(!answered.contains(&base64::engine::general_purpose::STANDARD.encode(secret)), "{answered}");
        let reply: serde_json::Value = serde_json::from_str(&answered).expect("line");
        let answer: serde_json::Value = serde_json::from_str(reply["stdout"].as_str().expect("stdout")).expect("answer");
        let sealed = base64::engine::general_purpose::STANDARD.decode(answer["content"]["sealed"].as_str().expect("sealed")).expect("base64");
        assert_eq!(gateway.unseal(&sealed).expect("opens"), secret);
        // A failed sealed read answers its code alone.
        let failed: serde_json::Value = serde_json::from_str(&line(2, serde_json::json!({"path": path("folder"), "content": range, "seal_to": seal_to}))).expect("line");
        assert_eq!((failed["status"].as_str(), failed["code"].as_str()), (Some("failed"), Some("file.read_failed")));
        // Nothing of the file reached the journal.
        for entry in std::fs::read_dir(&journal).into_iter().flatten().flatten() {
            let bytes = std::fs::read(entry.path()).unwrap_or_default();
            assert!(!String::from_utf8_lossy(&bytes).contains("marker-91c"), "{}", entry.path().display());
        }
    }

    #[test]
    fn a_signed_file_read_answers_its_content_ranges_through_the_read_dispatch_within_the_reply_bound() {
        use base64::Engine as _;
        use orbit_executor_core::server::Settings;
        // The steps of the NATS read handler (`bus::Job::read`) with the executor's own families: the order is checked as
        // every order is, must stay outside the journal, and its result line is the reply. A range names no blob to fetch.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Caddyfile");
        let file: Vec<u8> = (0..164_319_u32).map(|at| u8::try_from(at % 251).expect("a byte")).collect();
        std::fs::write(&path, &file).expect("write");
        let path = path.to_str().expect("utf-8").to_owned();
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: orbit_executor_core::action::Enabled::parse("host").expect("families"),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let (executor, _) = Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start");
        let read = |nonce: u32, input: serde_json::Value| {
            let wire = read_order(&key, nonce, &input);
            let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
            assert!(verified.action().outside_journal(verified.input()), "the read path answers it");
            let line = server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test").to_string();
            assert!(line.len() < 48 * 1024, "the reply is {} bytes", line.len());
            let line: serde_json::Value = serde_json::from_str(&line).expect("line");
            assert_eq!(line["status"], "output", "{line}");
            serde_json::from_str::<serde_json::Value>(line["stdout"].as_str().expect("stdout")).expect("answer")
        };
        let mut joined = Vec::new();
        for at in 0..6_u32 {
            let answer = read(at + 1, serde_json::json!({"path": path, "content": {"offset": at * 32_768, "length": 32_768}}));
            assert_eq!(answer["sha256"], super::bus::hex_digest(&file));
            assert_eq!(answer["size"], 164_319);
            joined.extend(base64::engine::general_purpose::STANDARD.decode(answer["content"]["base64"].as_str().expect("base64")).expect("bytes"));
        }
        assert_eq!(joined, file);
        // Without content the answer holds no range, and a bad range is refused with the host family's code.
        let plain = read(7, serde_json::json!({"path": path}));
        assert!(plain.get("content").is_none() && plain.get("size").is_none(), "{plain}");
        let wire = read_order(&key, 8, &serde_json::json!({"path": path, "content": {"offset": 0, "length": 32_769}}));
        let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
        let line = server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test");
        assert_eq!((line["status"].as_str(), line["code"].as_str()), (Some("failed"), Some("host.input_invalid")));
    }

    fn effective_id(prefix: &str) -> u32 {
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        status
            .lines()
            .find(|line| line.starts_with(prefix))
            .expect(prefix)
            .split_whitespace()
            .nth(2)
            .expect("effective")
            .parse()
            .expect("number")
    }

    fn export_git(at: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("/usr/bin/git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=T", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-C"])
            .arg(at)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn a_signed_export_scan_runs_as_the_copy_user_and_logs_only_a_fixed_failure() {
        use base64::Engine as _;
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let copy = dir.path().join("copy");
        std::fs::create_dir(&copy).expect("copy");
        let tree = copy.join("work");
        std::fs::create_dir(&tree).expect("work");
        export_git(&tree, &["init", "--quiet"]);
        std::fs::write(tree.join("a.txt"), "one\n").expect("file");
        export_git(&tree, &["add", "a.txt"]);
        export_git(&tree, &["commit", "--quiet", "-m", "one"]);
        let first = export_git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").expect("file");
        export_git(&tree, &["commit", "--quiet", "-am", "two"]);
        let second = export_git(&tree, &["rev-parse", "HEAD"]);
        let uid = effective_id("Uid:");
        let gid = effective_id("Gid:");
        assert_ne!(uid, 0, "the copy user is not root");
        assert_eq!(std::fs::metadata(&tree).expect("owner").uid(), uid, "the workspace is owned by the copy user");
        let listed = export_git(
            &tree,
            &["--no-replace-objects", "rev-list", "--objects", &second, "--not", &first, "--"],
        );
        let mut object_ids: Vec<&str> = listed.lines().filter_map(|line| line.split(' ').next()).filter(|id| !id.is_empty()).collect();
        object_ids.sort_unstable();
        object_ids.dedup();
        let mut body = String::new();
        for id in object_ids {
            body.push_str(id);
            body.push('\n');
        }
        let digest = super::bus::hex_digest(body.as_bytes());
        let input = serde_json::json!({
            "root": copy,
            "repository": tree,
            "head": second,
            "start": first,
            "user": {"uid": uid, "gid": gid},
            "objects_sha256": digest,
            "sources": [],
        });
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let settings = Settings {
            policy: orbit_executor_core::caller::Policy::production(None, std::path::PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: orbit_executor_core::order::PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes()))
                .expect("key"),
            enabled: orbit_executor_core::action::Enabled::parse("git").expect("families"),
            node: "7".parse().expect("node"),
        };
        let families = Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let (executor, _) = Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start");
        let sign = |nonce: u32, input: &serde_json::Value| {
            use base64::Engine as _;
            use ed25519_dalek::Signer as _;
            let payload = serde_json::json!({"action": "git.export.scan", "node": "7", "target": "7", "operation": "read:7",
                "nonce": format!("{nonce:032x}"), "expires_ms": server::now_ms() + 4_000, "input": input});
            let bytes = serde_json::to_vec(&payload).expect("json");
            let engine = base64::engine::general_purpose::STANDARD;
            format!("{}.{}", engine.encode(&bytes), engine.encode(key.sign(&bytes).to_bytes())).into_bytes()
        };
        super::LOG_LINES.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
        let run = |nonce: u32, input: &serde_json::Value| {
            let wire = sign(nonce, input);
            let verified = server::verify(&wire, &settings, &executor, server::now_ms(), |_| {}, "test").expect("verified");
            assert!(verified.action().outside_journal(verified.input()), "the read path answers it");
            server::run_line(&executor, &verified, server::now_ms(), |_| {}, "test")
        };
        let clean = run(1, &input);
        assert_eq!(clean["status"], "output", "{clean}");
        let answer: serde_json::Value = serde_json::from_str(clean["stdout"].as_str().expect("stdout")).expect("answer");
        assert_eq!(answer, serde_json::json!({"verdict": "clean", "count": 0}));
        assert!(!clean.to_string().contains("one\n"));
        export_git(&tree, &["config", "url.http://review-marker-key/.insteadOf", "review-marker-value"]);
        let failed = run(2, &input);
        assert_eq!((failed["status"].as_str(), failed["code"].as_str()), (Some("failed"), Some("git.repository_refused")), "{failed}");
        assert!(failed.get("detail").is_none(), "the receipt carries no repository text");
        let mut other = input.clone();
        other["user"]["uid"] = serde_json::json!(if uid == 1 { 2 } else { 1 });
        let wrong = run(3, &other);
        assert_eq!(wrong["status"], "failed", "{wrong}");
        let logged = super::LOG_LINES.with(|slot| slot.borrow_mut().take().expect("log").join("\n"));
        assert!(
            logged.contains("git.export.scan read:7 failed: git.repository_refused the repository is refused"),
            "{logged}"
        );
        assert!(!logged.contains("review-marker"), "{logged}");
        assert!(!logged.contains("insteadOf") && !logged.contains("insteadof"), "{logged}");
        assert!(!logged.contains("fatal:"), "{logged}");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).expect("outside");
        let mut stray = input;
        stray["repository"] = serde_json::json!(outside);
        let blocked = run(4, &stray);
        assert_eq!(
            (blocked["status"].as_str(), blocked["code"].as_str()),
            (Some("failed"), Some("git.input_invalid")),
            "{blocked}"
        );
    }

    #[test]
    fn the_relay_user_is_read_from_passwd() {
        let passwd = "root:x:0:0::/root:/bin/bash\norbit-executor-relay:x:990:985::/nonexistent:/usr/sbin/nologin\n";
        assert_eq!(system_user(passwd, RELAY_USER), Some((990, 985)));
        assert_eq!(system_user(passwd, "orbit"), None);
    }
}
