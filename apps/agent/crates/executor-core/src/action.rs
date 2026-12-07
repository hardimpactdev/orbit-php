//! The allowlist: every action the executor knows, its family, and the families a Node enables.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Declares every action in one table: one sorted line per action gives its variant, wire name, family and target kind,
/// and its flags among `fenced` ([`Action::receipt_fenced`]), `read_only` ([`Action::read_only`]), `issues_once`
/// ([`Action::issues_once`]), `at_most_once` ([`Action::at_most_once`]) and `once_per_order` ([`Action::once_per_order`]). The enum, [`Action::ALL`], its names, their parse and each property come from it, so an added
/// action is one inserted line here (docs/reference/executor.md#where-a-new-action-goes).
macro_rules! actions {
    ($($(#[$doc:meta])* $variant:ident = $name:literal, $family:ident, $target:ident $(, $flag:ident)*;)*) => {
        /// Every action the executor can run. Nothing else is accepted.
        ///
        /// Slice 1 of ADR 0266 has one no-op action, `proof.noop`, that proves the order path end to end.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        #[expect(
            clippy::exhaustive_enums,
            reason = "the binary's dispatcher must fail to build when an action is added"
        )]
        pub enum Action {
            $($(#[$doc])* $variant,)*
        }

        impl Action {
            /// Every action this executor knows, for the list a Node reports to the Gateway (ADR 0271).
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The family whose crate holds this action, and which a role enables.
            pub fn family(self) -> Family {
                match self {
                    $(Self::$variant => Family::$family,)*
                }
            }

            /// Whether the action changes nothing: it runs outside the journal and the target lock, and a repeat is a fresh read.
            pub fn read_only(self) -> bool {
                match self {
                    $(Self::$variant => flag!(read_only; $($flag)*),)*
                }
            }

            /// Whether the action may act at most once per order, because a repeat would act again: a restart or a signal is no
            /// desired state. Its open journal record marks it as spent, so start-up recovery never runs it again and answers
            /// [`crate::executor::RUN_INTERRUPTED`]; a resend after its `done` record gets the recorded result.
            pub fn at_most_once(self) -> bool {
                match self {
                    $(Self::$variant => flag!(at_most_once; $($flag)*),)*
                }
            }

            /// Whether the action runs at most once per order: its open record and its note are synced to disk before it acts, and
            /// a result whose `done` record failed stays in memory, so neither a recovery nor a resend acts twice.
            pub const fn once_per_order(self) -> bool {
                match self {
                    $(Self::$variant => flag!(once_per_order; $($flag)*),)*
                }
            }

            /// How the journal keeps one order of this action from acting twice: the table's flag, except that a
            /// parity or invocation-guarded `systemd.unit.restart` journals its note before it restarts, so it is once per
            /// order and recovery reads the note (docs/reference/executor.md#the-host-family). A `systemd.unit.read` or a
            /// `docker.container.read` with `replay: "first"` journals its first answer (docs/reference/executor.md#journaled-reads).
            pub fn replay(self, input: &serde_json::Value) -> Replay {
                if self == Self::SystemdUnitRestart && (input.get("parity") == Some(&serde_json::Value::Bool(true)) || input.get("expect_invocation").is_some()) {
                    Replay::OncePerOrder
                } else if (matches!(self, Self::SystemdUnitRead | Self::DockerContainerRead)
                    && input.get("replay").and_then(serde_json::Value::as_str) == Some("first"))
                    || (self == Self::FileRead && input.get("owned_revision").is_some()) {
                    Replay::First
                } else if self.at_most_once() {
                    Replay::AtMostOnce
                } else if self.once_per_order() {
                    Replay::OncePerOrder
                } else {
                    Replay::Repeatable
                }
            }

            /// Whether an order runs outside the journal and the target lock, so a repeat is a fresh read: a read, unless it
            /// journals its first answer ([`Replay::First`]).
            pub fn outside_journal(self, input: &serde_json::Value) -> bool {
                self.read_only() && self.replay(input) != Replay::First
            }

            /// Whether the action makes one new item per order, such as a session: crash recovery never runs it again.
            pub fn issues_once(self) -> bool {
                match self {
                    $(Self::$variant => flag!(issues_once; $($flag)*),)*
                }
            }

            /// What the action's target names.
            pub fn target_kind(self) -> TargetKind {
                match self {
                    $(Self::$variant => TargetKind::$target,)*
                }
            }

            /// Whether a lost receipt keeps the Gateway's target fenced (ADR 0271): only a terminal result settles the step, so an
            /// expiry before the target lock is not journaled as one, and a result goes back only once its `done` record is durable.
            /// A Route withdrawal's DNS and site steps are fenced too: they run inside a receipt-bound removal. The Route actions are
            /// fenced for an engine-run Route update (route.update), whose target stays fenced until each receipt. The host primitives
            /// that change a resource replace them in the Route flows (ADR 0271, Actions that predate the rule), so they are fenced too. The
            /// incus writes are fenced because they replace `instance.destroy`'s steps in its receipt-bound removal.
            pub fn receipt_fenced(self) -> bool {
                match self {
                    $(Self::$variant => flag!(fenced; $($flag)*),)*
                }
            }

            /// The action's name on the wire.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }
        }

        impl FromStr for Action {
            type Err = UnknownActionError;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                match raw {
                    $($name => Ok(Self::$variant),)*
                    _ => Err(UnknownActionError),
                }
            }
        }
    };
}

/// How the journal keeps one order from acting twice ([`Action::replay`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Replay {
    /// A recovery or a resend may run it again.
    Repeatable,
    /// [`Action::at_most_once`].
    AtMostOnce,
    /// [`Action::once_per_order`].
    OncePerOrder,
    /// A read whose first answer, success or failure, is journaled under its order and answers every later delivery of
    /// that order, across executor restarts. The answer goes back only once its `done` record is written.
    First,
}

/// Whether an action's flags in the [`actions!`] table hold the one asked for. Any other word fails the build.
macro_rules! flag {
    ($asked:ident;) => { false };
    (fenced; fenced $($rest:ident)*) => { true };
    (read_only; read_only $($rest:ident)*) => { true };
    (issues_once; issues_once $($rest:ident)*) => { true };
    (at_most_once; at_most_once $($rest:ident)*) => { true };
    (once_per_order; once_per_order $($rest:ident)*) => { true };
    ($asked:ident; fenced $($rest:ident)*) => { flag!($asked; $($rest)*) };
    ($asked:ident; read_only $($rest:ident)*) => { flag!($asked; $($rest)*) };
    ($asked:ident; issues_once $($rest:ident)*) => { flag!($asked; $($rest)*) };
    ($asked:ident; at_most_once $($rest:ident)*) => { flag!($asked; $($rest)*) };
    ($asked:ident; once_per_order $($rest:ident)*) => { flag!($asked; $($rest)*) };
}

actions! {
    /// Converge one user account and its primary group, present with its uid, gid, home and shell or absent (ADR 0271 N3).
    /// Its target is the Node.
    AccountEnsure = "account.ensure", Host, Node, fenced;
    /// Read the uid, primary group and home of one account through the host's NSS (ADR 0271 N3). Read-only. Its target is the Node.
    AccountRead = "account.read", Host, Node, read_only;
    /// Apply one exact Debian package change under the frontend lock. Its target is the Node.
    AptApply = "apt.apply", Host, Node, fenced, at_most_once;
    /// Install default candidates in one APT transaction with removals forbidden.
    AptCandidatesInstall = "apt.candidates_install", Host, Node, fenced, at_most_once;
    /// Refresh configured APT sources or one system source list. Its target is the Node.
    AptIndexRefresh = "apt.index_refresh", Host, Node, fenced;
    /// Read the host APT version. Its target is the Node.
    AptManagerVersion = "apt.manager_version", Host, Node, read_only;
    /// Read the APT candidate and simulated transaction for one Debian package. Its target is the Node.
    AptPlan = "apt.plan", Host, Node, read_only;
    /// Read one checkout's physical Git layout and directory identity. Its target is the Node.
    ArchiveCheckoutRead = "archive.checkout.read", Host, Node, read_only;
    /// Read one exact regular member of a digest-pinned gzip tar archive.
    ArchiveMemberRead = "archive.member.read", Host, Node, read_only;
    /// Pack one directory into one archive file (ADR 0271 N3). Its target is the Node.
    ArchivePack = "archive.pack", Host, Node, fenced;
    /// Unpack one local archive into one directory after its digest matches (ADR 0271 N3). Its target is the Node.
    ArchiveUnpack = "archive.unpack", Host, Node, fenced;
    /// Publish a local archive into a vacant directory and answer the installed inode. Its target is the Node.
    ArchiveUnpackNew = "archive.unpack.new", Host, Node, fenced, at_most_once;
    /// Read one Linux bridge qualified by its local IPv4 and optional interface index.
    BridgeLinkRead = "bridge.link.read", Host, Node, read_only;
    /// Converge one certificate in the host's trust store (ADR 0271 N3). Its target is the Node.
    CaTrustEnsure = "ca.trust.ensure", Host, Node, fenced;
    /// Read whether one cgroup has a live member process (ADR 0271 N3). Read-only. Its target is the Node.
    CgroupBusyRead = "cgroup.busy.read", Host, Node, read_only;
    /// Apply one set of configuration files that share a lock: guard, write, validate, load, and roll back on failure
    /// (ADR 0271 N3). Its target is the Node, so the Node's sets apply one at a time.
    ConfigApply = "config.apply", Host, Node, fenced;
    /// Revoke selected access on one registered Conn provider without touching the authenticating session.
    ConnAccessRevoke = "conn.access.revoke", Host, Node, fenced, at_most_once;
    /// Inspect one existing Conn project, recording a witness for its server state and sealing its provider catalogue.
    ConnGuestProjectInspect = "conn.guest_project.inspect", Host, Node, fenced, at_most_once, issues_once;
    /// Issue one session in a local guest, with the credential sealed to the order's recipient. Its target is the Node.
    ConnGuestSessionIssue = "conn.guest_session.issue", Host, Node, issues_once;
    /// Read the acceptance of an exact first-message identity in one verified guest Conn thread.
    ConnGuestThreadRead = "conn.guest_thread.read", Host, Node, fenced, at_most_once, issues_once;
    /// Submit one signed first message to a verified guest Conn thread.
    ConnGuestThreadSend = "conn.guest_thread.send", Host, Node, fenced, at_most_once, issues_once;
    /// Issue one pairing link of a Conn Server, its code sealed to the Gateway (ADR 0271 N3). Its target is the Node.
    ConnPairingIssue = "conn.pairing.issue", Host, Node, issues_once;
    /// Make one folder a project of a Conn Server (ADR 0271 N3). Its target is the Node.
    ConnProjectEnsure = "conn.project.ensure", Host, Node;
    /// Issue one session of a Conn Server, its token sealed to the Gateway (ADR 0271 N3). Its target is the Node.
    ConnSessionIssue = "conn.session.issue", Host, Node, issues_once;
    /// Verify the built-in administrator login over TCP on one exact database server run.
    DatabaseAdminLoginRead = "database.admin.login.read", Host, Node, fenced, once_per_order;
    /// Read one dump load that `database.dump.load.start` began: running, its final counts, or lost (database.import).
    DatabaseDumpLoadRead = "database.dump.load.read", Host, Node, read_only;
    /// Open a caller's dump as the Node's SSH user and start loading it as the owner into one empty managed PostgreSQL or
    /// MySQL database on its exact run (database.import). The load runs on its own; the read answers it.
    DatabaseDumpLoadStart = "database.dump.load.start", Host, Node, fenced, at_most_once;
    /// Prove the new owner's password login over TCP on one exact PostgreSQL or MySQL run (database.create).
    DatabaseLoginRead = "database.login.read", Host, Node, fenced, once_per_order;
    /// Create the owner locked, install its credential and open it, on one exact PostgreSQL or MySQL run (database.create).
    DatabaseOwnerCreate = "database.owner.create", Host, Node, fenced, at_most_once;
    /// Read the server identity and whether the owner and planned databases are free on one exact PostgreSQL or MySQL run.
    DatabaseOwnerRead = "database.owner.read", Host, Node, fenced, once_per_order;
    /// Drop the databases and users a removal read found Orbit's, bound by OID or re-read, on one exact PostgreSQL or MySQL
    /// run (database.destroy).
    DatabaseRemovalDrop = "database.removal.drop", Host, Node, fenced, at_most_once;
    /// Classify a connection's owner, users and databases and read what still uses them, on one exact PostgreSQL or MySQL run.
    DatabaseRemovalRead = "database.removal.read", Host, Node, fenced, once_per_order;
    /// Ensure and independently attest an attempt-tagged SQL user on its exact run (`database_user.create`).
    DatabaseRoleEnsure = "database.role.ensure", Host, Node, fenced, at_most_once;
    /// Read live user ownership and replication qualification before accepting a write (`database_user.create`).
    DatabaseRoleRead = "database.role.read", Host, Node, read_only;
    /// Create the planned databases for their owner and restrict their grants on one exact PostgreSQL or MySQL run.
    DatabaseSchemaCreate = "database.schema.create", Host, Node, fenced, at_most_once;
    /// Run one bounded read (a caller's query, the table names, the schema or one table's columns) as the connection's user
    /// inside a READ ONLY transaction on one exact PostgreSQL or MySQL run, and answer its rows as text (database.read). It
    /// runs outside the journal and the target lock, so no answer is kept on the Node and a resend is a fresh read.
    DatabaseSqlRead = "database.sql.read", Host, Node, read_only;
    /// Execute one sealed SQL statement and journal its typed count.
    DatabaseSqlWrite = "database.sql.write", Host, Node, fenced, at_most_once;
    /// Check whether an earlier MySQL write's exact session has stopped.
    DatabaseSqlWriteDrain = "database.sql.write_drain", Host, Node, read_only;
    /// Create a vacant private directory and return its filesystem identity. Its target is the Node.
    DirectoryCreatePrivate = "directory.create.private", Host, Node, fenced, at_most_once;
    /// Remove one directory after matching its filesystem identity. Its target is the Node.
    DirectoryDiscard = "directory.discard", Host, Node, fenced;
    /// Publish one prepared directory at a vacant name and journal its inode before the rename.
    DirectoryPublishIfAbsent = "directory.publish_if_absent", Host, Node, fenced, once_per_order;
    /// Read one directory's filesystem identity, or its absence. Its target is the Node.
    DirectoryRead = "directory.read", Host, Node, read_only;
    /// Rename one directory to an absent sibling after matching its filesystem identity. Its target is the Node.
    DirectoryRetire = "directory.retire", Host, Node, fenced;
    /// Drop a stopped or replaced Instance's prepared state; with `legacy`, the legacy power helper's state first. Fenced: it
    /// runs inside a receipt-bound removal.
    Discard = "discard", Power, Instance, fenced;
    /// Check one A or AAAA answer from an explicit private resolver.
    DnsPrivateQuery = "dns.private.query", Host, Node, read_only;
    /// Create a configured container at a vacant name.
    DockerContainerConfiguredCreate = "docker.container.configured.create", Docker, Node, fenced, once_per_order;
    /// Wait for health of an exact configured container run.
    DockerContainerConfiguredHealth = "docker.container.configured.health", Docker, Node, fenced, once_per_order;
    /// Converge one existing Docker container: running, stopped or absent, through the Docker Engine API over its unix socket
    /// (ADR 0271 N3). Its target is the Node, because `absent` leaves no container.
    DockerContainerEnsure = "docker.container.ensure", Docker, Node, fenced;
    /// Run one container from a pinned image to completion and answer only its exit code; a repeat adopts its own run by name
    /// and labels, and a run past the budget is left running. Its target is the Node.
    DockerContainerOneshot = "docker.container.oneshot", Docker, Node, fenced;
    /// List the containers of one name prefix and owner label with their state. Read-only. Its target is the Node.
    DockerContainerOwnedRead = "docker.container.owned.read", Docker, Node, read_only;
    /// Create and start one Process container at a vacant name from a pinned image, its environment from the sealed box.
    /// Its target is the Node.
    DockerContainerProcessCreate = "docker.container.process.create", Docker, Node, fenced;
    /// Remove an owned Process container by its full ID, preserving its volumes.
    DockerContainerProcessRemove = "docker.container.process.remove", Docker, Node, fenced;
    /// Replace an owned Process container or reuse the verified desired definition from a pinned image.
    DockerContainerProcessReplace = "docker.container.process.replace", Docker, Node, fenced;
    /// Read one Docker container's run, status and image through the Docker Engine API (ADR 0271 N3). Read-only. Its target
    /// is the Node, because the container may not exist.
    DockerContainerRead = "docker.container.read", Docker, Node, read_only;
    /// Move one container, matched by its full ID, to another name, stopping or starting it. Its target is the Node.
    DockerContainerRename = "docker.container.rename", Docker, Node, fenced;
    /// Restart one Docker container at most once per order, through the Docker Engine API (ADR 0271 N3). Its target is the Node.
    DockerContainerRestart = "docker.container.restart", Docker, Node, fenced, once_per_order;
    /// Send one reload signal (HUP, USR1 or USR2) to one running container and prove its run is unchanged. Its target is the Node.
    DockerContainerSignal = "docker.container.signal", Docker, Node, fenced;
    /// Remove the stopped one-shot containers of other Operations by ID. Its target is the Node.
    DockerContainerSweep = "docker.container.sweep", Docker, Node, fenced;
    /// Converge one Docker image to a digest the order names, or remove it (ADR 0271 N3). Its target is the Node.
    DockerImageEnsure = "docker.image.ensure", Docker, Node, fenced;
    /// Pull one Docker image by tag or digest and answer its pinned repository digest. Its target is the Node.
    DockerImagePull = "docker.image.pull", Docker, Node, fenced;
    /// Validate one staged Prometheus configuration in a container from a pinned image. Its target is the Node.
    DockerPromtoolValidate = "docker.promtool.validate", Docker, Node, fenced;
    /// Ensure one dedicated unused local Docker volume with exact ownership labels.
    DockerVolumeDedicated = "docker.volume.dedicated", Docker, Node, fenced;
    /// Converge one named Docker volume: present, or absent when it is unused (ADR 0271 N3). Its target is the Node.
    DockerVolumeEnsure = "docker.volume.ensure", Docker, Node, fenced;
    /// Observe one named Docker volume and verify its ownership labels. Read-only. Its target is the Node.
    DockerVolumeRead = "docker.volume.read", Docker, Node, read_only;
    /// Converge keys of one dotenv file (ADR 0271 N3). Its target is the Node.
    DotenvEnsure = "dotenv.ensure", Host, Node, fenced;
    /// Merge one private render into one verified running guest dotenv file.
    DotenvGuestMerge = "dotenv.guest.merge", Host, Node, fenced;
    /// Inspect a named executable using fixed version and self-update help probes.
    ExecutableInspect = "executable.inspect", Host, Node, read_only;
    /// Read one published order from this Node's executor journal without taking its target lock.
    ExecutorJournalRead = "executor.journal.read", Host, Node, read_only;
    /// Publish one file at a vacant name. Its target is the Node.
    FileCreateIfAbsent = "file.create_if_absent", Host, Node, fenced;
    /// Delete one plain file matching a digest. Its target is the Node.
    FileDeleteIfDigest = "file.delete_if_digest", Host, Node, fenced;
    /// Install one absent file from a digest-pinned HTTPS artifact. Its target is the Node.
    FileDownloadEnsure = "file.download.ensure", Host, Node, fenced;
    /// Converge one file, folder or link, or its absence (ADR 0271 N3). Its target is the Node.
    FileEnsure = "file.ensure", Host, Node, fenced;
    /// Ask one checked non-root executable to confirm its version in a bounded service.
    FileExecutableVersion = "file.executable.version", Host, Node, fenced, at_most_once;
    /// Converge one line or one marked block of lines in one file, present or absent (ADR 0271 N3). Its target is the Node.
    FileLineEnsure = "file.line.ensure", Host, Node, fenced;
    /// Rewrite one existing regular file through its own inode, guarded by its current digest. Its target is the Node.
    FileOverwriteInPlace = "file.overwrite_in_place", Host, Node, fenced;
    /// Compare one private file to a digest and answer only a boolean.
    FilePrivateMatch = "file.private.match", Host, Node, read_only;
    /// Read the digest, type, owner and mode of one path without following a final link (ADR 0271 N3). Read-only. Its
    /// target is the Node.
    FileRead = "file.read", Host, Node, read_only;
    /// Publish an immutable private file from signed ciphertext.
    ProcessEnvironmentEnsure = "file.sealed.digest.ensure", Host, Node, fenced;
    /// Ensure one private file from a sealed order.
    FileSealedEnsure = "file.sealed.ensure", Host, Node, fenced;
    /// Read one regular file’s modification time or authoritative absence.
    FileStat = "file.stat", Host, Node, read_only;
    /// Load a Node's whole firewall policy as Orbit's `inet orbit_firewall` nftables table, in one atomic netlink batch
    /// (docs/reference/executor.md#the-firewall-family). Its target is the Node, so the Node's firewall changes run one at a
    /// time. With `confirm_seconds` it stays pending until `firewall.policy.confirm`, else the executor restores the
    /// previous one.
    FirewallPolicyApply = "firewall.policy.apply", Firewall, Node, fenced;
    /// Promote a pending firewall policy generation to applied. Its target is the Node.
    FirewallPolicyConfirm = "firewall.policy.confirm", Firewall, Node, fenced;
    /// Read Orbit's nftables table back: its identity, rule comments, would-drop flows and lifecycle state. Read-only.
    /// Its target is the Node.
    FirewallPolicyRead = "firewall.policy.read", Firewall, Node, read_only;
    /// Read one regular text blob at a full commit ID in a local repository. Its target is the Node.
    GitBlobRead = "git.blob.read", Git, Node, read_only;
    /// Write one bundle file of one ref from one repository, renamed into place only when its bytes differ (ADR 0271 N3).
    /// Its target is the Node.
    GitBundleEnsure = "git.bundle.ensure", Git, Node, fenced;
    /// Put one work tree on its branch: checked out, renamed, reset or cleaned (ADR 0271 N3). Its target is the Node.
    GitCheckout = "git.checkout", Git, Node, fenced;
    /// One untracked worktree entry: remove it or make its directory writable while holding the worktree lock.
    GitCleanupEntry = "git.cleanup_entry", Git, Node, fenced;
    /// Record one guest work tree as one commit with the order's identity and message, as its non-root user, and answer the
    /// facts that carry an approval to it. Its target is the Node.
    GitCommit = "git.commit", Git, Node, fenced, at_most_once;
    /// Converge one key of one Git configuration file, present with its values or absent (ADR 0271 N3). Its target is the
    /// Node.
    GitConfigEnsure = "git.config.ensure", Git, Node, fenced;
    /// Check whether one global Git identity key is configured for a guest account.
    GitConfigRead = "git.config.read", Git, Node, read_only;
    /// Read whether one repository's outgoing objects hold a named source value or a private key (ADR 0271 N3). Read-only.
    /// Its target is the Node.
    GitExportScan = "git.export.scan", Git, Node, read_only;
    /// Fetch one ref of an https remote or a bundle file into one ref of one repository (ADR 0271 N3). Its target is the Node.
    GitFetch = "git.fetch", Git, Node, fenced;
    /// Answer a closed list of questions about one repository's commit graph (ADR 0271 N3). Read-only. Its target is the
    /// Node.
    GitHistoryRead = "git.history.read", Git, Node, read_only;
    /// Merge one fetched default head into one guest work tree when Git merges it cleanly, through a private index, as its
    /// non-root user; a conflict or refusal changes nothing. Its target is the Node.
    GitMerge = "git.merge", Git, Node, fenced;
    /// Set one ref only from its expected old value, or delete it (ADR 0271 N3). Its target is the Node.
    GitRefEnsure = "git.ref.ensure", Git, Node, fenced;
    /// Fast-forward one remote Git branch under an expected-head lease.
    GitRefPush = "git.ref.push", Git, Node, fenced;
    /// Extract one tree of a guest repository into a new folder as the instance's non-root user: `git archive --output`, then
    /// `tar -x`, with nothing streamed through the executor. Its target is the Node.
    GitTreeExport = "git.tree.export", Git, Node, fenced;
    /// Read bounded pages of the original directory path bytes of one Git commit.
    GitTreeRead = "git.tree.read", Git, Node, read_only;
    /// Read the HEAD, branch and change counts of one work tree (ADR 0271 N3). Read-only. Its target is the Node.
    GitWorktreeRead = "git.worktree.read", Git, Node, read_only;
    /// Read the tree of one guest work tree as it stands, untracked paths included, through a private copy of its index,
    /// as the instance's non-root user. It writes only Git objects and that private index. Its target is the Node.
    GitWorktreeSnapshot = "git.worktree.snapshot", Git, Node, read_only;
    /// Rotate one Grafana administrator password on this machine over loopback, both generations sealed to its recipient key:
    /// a change only after a definite refusal of the pending one, then a confirming login. Its target is the Node.
    GrafanaAdminPasswordRotate = "grafana.admin_password.rotate", Host, Node, fenced, at_most_once;
    /// Stage one folder of a task check inside a verified guest as the check's account: a reflink copy of a base, the copy's
    /// installed dependency closure and an overlay. Its target is the Node.
    GuestDirStage = "guest.dir.stage", Host, Node, fenced;
    /// Write one file of a task check from a content-store blob inside a verified guest as the check's account, with `dd`.
    /// Its target is the Node.
    GuestFileWrite = "guest.file.write", Host, Node, fenced;
    /// Read the redacted tail of one task check command's output file, owned by the check's guest account. Its target is the
    /// Node.
    GuestOutputRead = "guest.output.read", Host, Node, read_only;
    /// Clear one path of a task check inside a verified guest, as the check's account, never following a link, optionally
    /// leaving a new private folder there. Its target is the Node.
    GuestPathClear = "guest.path.clear", Host, Node, fenced;
    /// Read the validated part table of one task check's delivery receipt, owned by the check's guest account. Its target is
    /// the Node.
    GuestReceiptRead = "guest.receipt.read", Host, Node, read_only;
    /// Read one guest thread and the run attributed to a selected message.
    T3ThreadRead = "guest.thread.read", Incus, Node, read_only;
    /// Interrupt the run attributed to one exact guest thread message.
    T3RunStop = "guest.thread.run.stop", Incus, Node, fenced, once_per_order;
    /// Dispatch one message to an idle guest thread with matching admitted settings.
    T3ThreadSend = "guest.thread.send", Incus, Node, fenced, once_per_order;
    /// Converge the host name of the machine the executor runs on: the kernel's and `/etc/hostname` (ADR 0271 N3). Its target is
    /// the Node.
    HostnameEnsure = "hostname.ensure", Host, Node, fenced;
    /// Read one local HTTP status with a protected bearer credential.
    HttpLocalBearerRead = "http.local_bearer.read", Host, Node, read_only;
    /// Read one HTTP answer with a bounded wait and a typed expectation (ADR 0271 N3). Read-only. Its target is the Node.
    HttpProbe = "http.probe", Host, Node, read_only;
    /// One network ACL in one Incus project, with its rules, or absent, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusAclEnsure = "incus.acl.ensure", Incus, Node, fenced;
    /// Read one network ACL's description, configuration, rules and users through the Incus API (ADR 0271 N3). Read-only.
    /// Its target is the Node, because the ACL may not exist.
    IncusAclRead = "incus.acl.read", Incus, Node, read_only;
    /// Converge one translated endpoint of a network ACL under its writer lock.
    IncusBridgeEndpointEnsure = "incus.bridge_endpoint.ensure", Host, Node, fenced;
    /// Selected configuration keys of one existing Incus instance, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusConfigEnsure = "incus.config.ensure", Incus, Node, fenced;
    /// One device key of one Incus instance, or absent, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusDeviceEnsure = "incus.device.ensure", Incus, Node, fenced;
    /// Resolve one local container image alias to the full fingerprint for fresh initialization. Its target is the Node.
    IncusImageRead = "incus.image.read", Incus, Node, read_only;
    /// Converge one Incus instance: copied from a snapshot, running, stopped or absent, through the Incus API over its unix
    /// socket (ADR 0271 N3). Its target is the Node, because the instance may not exist yet.
    IncusInstanceEnsure = "incus.instance.ensure", Incus, Node, fenced;
    /// Initialize one stopped container from a pinned local image. Its target is the Node.
    IncusInstanceLaunch = "incus.instance.launch", Incus, Node, fenced;
    /// Push and refresh one instance on a pinned remote Incus server. Its target is the source Node.
    IncusInstancePush = "incus.instance.push", Incus, Node, fenced, at_most_once;
    /// Read the state, configuration and snapshots of one Incus instance through the Incus API over its unix socket (ADR 0271
    /// N3). Read-only. Its target is the Node, because the instance may not exist.
    IncusInstanceRead = "incus.instance.read", Incus, Node, read_only;
    /// Retire one proof seed listener: unset `core.https_address` only while it is the admitted address, and remove only the
    /// trust entries of the admitted name. Its target is the Node.
    IncusListenerEnsure = "incus.listener.ensure", Incus, Node, fenced;
    /// One Incus listener's configured address and public TLS identity. Its target is the Node.
    IncusListenerRead = "incus.listener.read", Incus, Node, read_only;
    /// One managed bridge in one Incus project, or its absence, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusNetworkEnsure = "incus.network.ensure", Incus, Node, fenced;
    /// Read the driver and configuration of one Incus storage pool through the Incus API (ADR 0271 N3). Read-only. Its target
    /// is the Node.
    IncusPoolRead = "incus.pool.read", Incus, Node, read_only;
    /// One Incus profile's description, configuration and devices, or its absence, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusProfileEnsure = "incus.profile.ensure", Incus, Node, fenced;
    /// Read one Incus profile's description, configuration, devices and users through the Incus API (ADR 0271 N3). Read-only. Its target is the Node.
    IncusProfileRead = "incus.profile.read", Incus, Node, read_only;
    /// Selected configuration of one Incus project, or its absence, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusProjectEnsure = "incus.project.ensure", Incus, Node, fenced;
    /// Read one Incus project's description, configuration and users through the Incus API (ADR 0271 N3). Read-only. Its target is the Node.
    IncusProjectRead = "incus.project.read", Incus, Node, read_only;
    /// Verify the TLS identity and client trust for one remote Incus connection. Its target is the source Node.
    IncusRemoteRead = "incus.remote.read", Incus, Node, read_only;
    /// One snapshot of one Incus instance, or its absence, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusSnapshotEnsure = "incus.snapshot.ensure", Incus, Node, fenced;
    /// Rename one Incus instance snapshot after checking its creation time; the target is the Node.
    IncusSnapshotRename = "incus.snapshot.rename", Incus, Node, fenced;
    /// One custom Incus storage volume copied from a source volume or snapshot, or absent, through the Incus API (ADR 0271 N3).
    /// Its target is the Node.
    IncusVolumeEnsure = "incus.volume.ensure", Incus, Node, fenced;
    /// Read the type and name of each storage volume of one Incus pool in one project through the Incus API (ADR 0271 N3).
    /// Read-only. Its target is the Node.
    IncusVolumeList = "incus.volume.list", Incus, Node, read_only;
    /// Push and refresh one custom volume on a pinned remote Incus server. Its target is the source Node.
    IncusVolumePush = "incus.volume.push", Incus, Node, fenced, at_most_once;
    /// Read the state, description, configuration, users and snapshots of one Incus storage volume through the Incus API (ADR
    /// 0271 N3). Read-only. Its target is the Node, because the volume may not exist.
    IncusVolumeRead = "incus.volume.read", Incus, Node, read_only;
    /// One snapshot of one custom Incus storage volume, or its absence, through the Incus API (ADR 0271 N3). Its target is the Node.
    IncusVolumeSnapshotEnsure = "incus.volume.snapshot.ensure", Incus, Node, fenced;
    /// Rename one custom Incus volume snapshot after checking its creation time. Its target is the Node.
    IncusVolumeSnapshotRename = "incus.volume.snapshot.rename", Incus, Node, fenced;
    /// Check the copy's workspace out on its branch and merge its `.env` (ADR 0271). Its target is the copy.
    InstanceCheckout = "instance.checkout", Instance, Instance;
    /// Make an Instance container from its default's seed: its ACL, the seed copy and the T3 proxy (ADR 0271). Its target
    /// is the Node, because the container does not exist yet.
    InstanceClone = "instance.clone", Instance, Node;
    /// Write a nested-fleet copy's Club key into its `/run` and tell the nested Gateway's serve (ADR 0271). Its target is
    /// the Node's part for that copy, so it runs beside checkout and T3.
    InstanceClubKey = "instance.club_key", Instance, Node;
    /// Copy a nested-fleet copy's own inner volume from its default's volume seed (ADR 0271). Its target is the Node.
    InstanceCopyVolume = "instance.copy_volume", Instance, Node;
    /// Fetch an Instance's branch into the Node's mirror of its repository (ADR 0271). Its target is the Node.
    InstanceFetchBranch = "instance.fetch_branch", Instance, Node, fenced;
    /// Wait until a nested-fleet copy's inner fleet runs and is ready, beside its checkout (ADR 0271). Its target is the
    /// Node's part for that copy.
    InstanceFleetReady = "instance.fleet_ready", Instance, Node;
    /// Give a reserved copy its final name and branch, and restart its T3 for its label (docs/reference/conn.md#reserve-a-clone).
    /// Its target is the copy.
    InstanceNames = "instance.names", Instance, Instance;
    /// Place a stopped copy's files before its first start (ADR 0271). Its target is the copy.
    InstancePrepare = "instance.prepare", Instance, Instance;
    /// Make the one spare of a default's inner volume from its current seed, beside a create (ADR 0271). Its target is the
    /// Node's part for that default.
    InstanceSpareVolume = "instance.spare_volume", Instance, Node;
    /// Start a prepared copy and give it its names (ADR 0271). Its target is the copy.
    InstanceStart = "instance.start", Instance, Instance;
    /// Stop a copy whose create failed, and keep it (ADR 0271). Its target is the copy.
    InstanceStop = "instance.stop", Instance, Instance;
    /// Start the copy's T3, issue its two sessions sealed to the Gateway, and add its workspace as a project (ADR 0271).
    /// Its target is the copy.
    InstanceT3 = "instance.t3", Instance, Instance;
    /// Read a copy's workspace Git state beyond its baseline (docs/reference/development-containers.md#workspace-work-state).
    /// Read-only: no journal record and no target lock. Its target is the copy.
    InstanceWorkRead = "instance.work_read", Instance, Instance, read_only;
    /// Converge one IPv4 host address on an owned namespace veth.
    Ipv4AddressEnsure = "ipv4.address.ensure", Host, Node, fenced;
    /// Converge one IPv4 main-table route on a qualified bridge or namespace veth.
    Ipv4RouteEnsure = "ipv4.route.ensure", Host, Node, fenced;
    /// Converge keys of one JSON file, each present with a value or absent (ADR 0271 N3). Its target is the Node.
    JsonEnsure = "json.ensure", Host, Node, fenced;
    /// One existing Laravel configuration cache inside a guest, refreshed as its application account.
    LaravelConfigCache = "laravel.config.cache", Host, Node, fenced;
    /// Attempt to clear one Laravel application's configuration cache under its guest account.
    LaravelConfigClear = "laravel.config.clear", Host, Node, fenced;
    /// Read the kernel boot id (ADR 0271 N3). Read-only. Its target is the Node.
    MachineBootRead = "machine.boot.read", Host, Node, read_only;
    /// Read the running kernel release.
    MachineKernelRead = "machine.kernel.read", Host, Node, read_only;
    /// Request one reboot of this machine, at most once for the step reference the order carries (ADR 0271 N3).
    /// Its target is the Node.
    MachineReboot = "machine.reboot", Host, Node, fenced, once_per_order;
    /// Write one snapshot file of one `MySQL` database. Its target is the Node.
    MysqlDump = "mysql.dump", Host, Node, fenced;
    /// Replace one `MySQL` database with a snapshot file. Its target is the Node.
    MysqlRestore = "mysql.restore", Host, Node, fenced;
    /// Converge one privately owned network namespace pin, with optional identity guarding.
    NetnsEnsure = "netns.ensure", Host, Node, fenced;
    /// Read one link's kind, MTU, state, addresses and routes over rtnetlink. Read-only. Its target is the Node.
    NetworkLinkRead = "network.link.read", Host, Node, read_only;
    /// Compare one guest inet chain's base policy and first rule. Its target is the Node.
    NftChainRead = "nft.chain.read", Host, Node, read_only;
    /// Read the anonymous counters of one inet nftables table (ADR 0271 N3). Read-only. Its target is the Node.
    NftCounterRead = "nft.counter.read", Host, Node, read_only;
    /// Digest the whole `nf_tables` ruleset of every family over netlink. Read-only. Its target is the Node.
    NftRulesetRead = "nft.ruleset.read", Host, Node, read_only;
    /// Converge one inet nftables table, or delete it (ADR 0271 N3). Its target is the Node.
    NftTableEnsure = "nft.table.ensure", Host, Node, fenced;
    /// Converge one Debian package to one exact version, or to absent (ADR 0271 N3). Its target is the Node.
    PackageEnsure = "package.ensure", Host, Node, fenced;
    /// Read one Debian package coordinate and hold state. Its target is the Node.
    PackageRead = "package.read", Host, Node, read_only;
    /// One pinned PHP interpreter's loaded extensions in a verified guest.
    PhpExtensionsRead = "php.extensions.read", Host, Node, read_only;
    /// Read one guest PHP CLI version under a non-root account.
    PhpVersionRead = "php.version.read", Host, Node, read_only;
    /// Build one Phpactor index in a verified local guest under a non-root account.
    PhpactorIndexEnsure = "phpactor.index.ensure", Host, Node, fenced, at_most_once;
    /// Read host OS release and machine architecture.
    PlatformRead = "platform.read", Host, Node, read_only;
    /// Converge one entry of the access list of one path (ADR 0271 N3). Its target is the Node.
    PosixAclEnsure = "posix.acl.ensure", Host, Node, fenced;
    /// Direct privilege of one identified PostgreSQL resource.
    PostgresAclEnsure = "postgres.acl.ensure", Host, Node, fenced, once_per_order;
    /// Direct privilege read of one identified PostgreSQL resource.
    PostgresAclRead = "postgres.acl.read", Host, Node, fenced, once_per_order;
    /// Converge one typed PUBLIC or owner privilege on an identified PostgreSQL resource.
    PostgresAclRestrict = "postgres.acl.restrict", Host, Node, fenced, once_per_order;
    /// Read the fixed current-schema catalogue of one exact PostgreSQL run.
    PostgresCatalogRead = "postgres.catalog.read", Host, Node, fenced, once_per_order;
    /// Read the OID and connection policy of admitted names on one exact PostgreSQL run.
    PostgresDatabaseAvailabilityRead = "postgres.database.availability.read", Host, Node, fenced, once_per_order;
    /// Create a fresh database for the identified PostgreSQL owner.
    PostgresDatabaseCreate = "postgres.database.create", Host, Node, fenced, at_most_once;
    /// Drop one PostgreSQL database with a previously attested identity.
    PostgresDatabaseDrop = "postgres.database.drop", Host, Node, fenced, once_per_order;
    /// Read live identity and blockers for one PostgreSQL database and its owner.
    PostgresDatabaseGuard = "postgres.database.guard", Host, Node, fenced, once_per_order;
    /// Check database availability and clear matching database identities in one journal.
    PostgresDatabaseJournalClear = "postgres.database.journal.clear", Host, Node, fenced, at_most_once;
    /// Read a named PostgreSQL database's OID or verify its absence.
    PostgresDatabaseRead = "postgres.database.read", Host, Node, fenced, once_per_order;
    /// Write one snapshot file of one `PostgreSQL` database. Its target is the Node.
    PostgresDump = "postgres.dump", Host, Node, fenced;
    /// Fresh SCRAM login on one identified PostgreSQL database.
    PostgresLoginRead = "postgres.login.read", Host, Node, fenced, once_per_order;
    /// Load a guarded plain dump into one empty PostgreSQL database.
    PostgresPlainLoad = "postgres.plain.load", Host, Node, fenced, once_per_order;
    /// Replace one `PostgreSQL` database with a snapshot file. Its target is the Node.
    PostgresRestore = "postgres.restore", Host, Node, fenced;
    /// Guards the fresh role and its issued OID in one PostgreSQL cluster.
    PostgresRoleCreate = "postgres.role.create", Host, Node, fenced, once_per_order;
    /// Guards the SCRAM credential of one identified role in one PostgreSQL cluster.
    PostgresRoleCredentialEnsure = "postgres.role.credential.ensure", Host, Node, fenced, once_per_order;
    /// Drop one PostgreSQL role with a previously attested identity.
    PostgresRoleDrop = "postgres.role.drop", Host, Node, fenced, once_per_order;
    /// Read one PostgreSQL role identity on an exact container run.
    PostgresRoleRead = "postgres.role.read", Host, Node, fenced, once_per_order;
    /// Assign one integer column of one PostgreSQL row with durable commit evidence.
    PostgresRowUpdate = "postgres.row.update", Host, Node, fenced, once_per_order;
    /// One PostgreSQL schema and its bounded relation inventory.
    PostgresSchemaAclRead = "postgres.schema_acl.read", Host, Node, fenced, once_per_order;
    /// Prune historical environment files for a Process, with an optional digest to keep.
    ProcessEnvironmentPrune = "process.environment.prune", Process, Node, fenced;
    /// One shipped executable version as an admitted guest account.
    ProgramVersionRead = "program.version.read", Host, Node, read_only;
    /// Does nothing and reports `done`. Its target is the Node itself.
    ProofNoop = "proof.noop", Proof, Node;
    /// Converge the DNS servers, routing domains and default-route flag of one link (ADR 0271 N3). Its target is the Node.
    ResolvedLinkEnsure = "resolved.link.ensure", Host, Node, fenced;
    /// Observe the link used by an uncached DNS lookup.
    ResolvedQueryRead = "resolved.query.read", Host, Node, read_only;
    /// Hibernate the entire Instance container.
    Sleep = "sleep", Power, Instance;
    /// Ensure one entry in an SSH authorized keys file.
    SshAuthorizedKeyEnsure = "ssh.authorized_key.ensure", Host, Node, fenced;
    /// Verify a link against the digest of its admitted target file.
    SymlinkDigestRead = "symlink.digest.read", Host, Node, read_only;
    /// Publish one symlink at a vacant name. Its target is the Node.
    SymlinkPublishIfAbsent = "symlink.publish_if_absent", Host, Node, fenced;
    /// Observe the state and exit facts of one transient guest service, read only, so a plan can observe it again while it
    /// runs (feature `systemd.guest_service.observe`).
    SystemdGuestServiceObserve = "systemd.guest_service.observe", Incus, Node, read_only;
    /// Read the exit facts of one transient guest service.
    SystemdGuestServiceRead = "systemd.guest_service.read", Incus, Node, fenced, once_per_order;
    /// Start one bounded transient guest service as a non-privileged user.
    SystemdGuestServiceStart = "systemd.guest_service.start", Incus, Node, fenced, at_most_once;
    /// Stop the identified invocation of one transient guest service.
    SystemdGuestServiceStop = "systemd.guest_service.stop", Incus, Node, fenced, once_per_order;
    /// Converge the systemd manager so it has loaded its unit files (ADR 0271 N3). Its target is the Node.
    SystemdManagerEnsure = "systemd.manager.ensure", Host, Node, fenced;
    /// Read one exact transient service, including its main process result from the manager.
    SystemdTransientExecRead = "systemd.transient.exec.read", Host, Node, read_only;
    /// Submit one transient service using a local profile and protected stdin, once per signed step.
    SystemdTransientExecStart = "systemd.transient.exec.start", Host, Node, fenced, once_per_order;
    /// Stop one previously identified transient service invocation and verify it stopped.
    SystemdTransientExecStop = "systemd.transient.exec.stop", Host, Node, fenced;
    /// List the active services that match one to eight service globs, within a time and size budget.
    SystemdUnitActiveList = "systemd.unit.active_list", Host, Node, read_only;
    /// Converge one systemd unit to enabled or disabled, running or stopped (ADR 0271 N3). Its target is the Node.
    SystemdUnitEnsure = "systemd.unit.ensure", Host, Node, fenced;
    /// Read the loaded service program and one numeric address argument.
    SystemdUnitExecStartRead = "systemd.unit.exec_start.read", Host, Node, read_only;
    /// Read the digest of one active service's `MainPID` executable, bound to its invocation.
    SystemdUnitExecutableRead = "systemd.unit.executable.read", Host, Node, read_only;
    /// List failed units from the local system manager within a time and size budget.
    SystemdUnitFailedList = "systemd.unit.failed_list", Host, Node, read_only;
    /// Guard and converge an owned systemd unit by revision and live invocation, or retire it.
    ProcessUnitConverge = "systemd.unit.file.converge", Host, Node, fenced;
    /// Read one systemd unit's load, active and boot state and its run's `InvocationID` (ADR 0271 N3). Read-only. Its target
    /// is the Node.
    SystemdUnitRead = "systemd.unit.read", Host, Node, read_only;
    /// Restart one run of one systemd unit at most once per order and read a new active run back (ADR 0271 N3). Its target
    /// is the Node.
    SystemdUnitRestart = "systemd.unit.restart", Host, Node, fenced, at_most_once;
    /// Send one signal from a fixed set to one systemd unit's main process at most once per order (ADR 0271 N3). Its target
    /// is the Node.
    SystemdUnitSignal = "systemd.unit.signal", Host, Node, fenced, at_most_once;
    /// Observe one TCP handshake from a local source. Its target is the Node.
    TcpConnectRead = "tcp.connect.read", Host, Node, read_only;
    /// Read the listeners on one address or one port (ADR 0271 N3). Read-only. Its target is the Node.
    TcpListenRead = "tcp.listen.read", Host, Node, read_only;
    /// Whether a local guest TCP port has queued send bytes on connected or closing sockets.
    TcpSendQueueRead = "tcp.send_queue.read", Host, Node, read_only;
    /// Make a Route leaf's key once and answer a certificate request for it (ADR 0271). Its target is the Node.
    TlsEnsureCsr = "tls.ensure_csr", Route, Node, fenced;
    /// Retire an owned TLS leaf scope after its guarded configuration has been withdrawn.
    TlsLeafRetire = "tls.leaf.retire", Host, Node, fenced;
    /// Converge one ufw rule to its desired state (ADR 0271). Its target is the Node itself, so the Node's firewall
    /// changes run one at a time.
    UfwEnsureRule = "ufw.ensure_rule", Firewall, Node, fenced;
    /// Read the added ufw rules whose comment starts with one prefix, as typed rules (ADR 0271 N3). Read-only. Its target is
    /// the Node.
    UfwRuleList = "ufw.rule.list", Firewall, Node, read_only;
    /// Read whether one session or one tty is active (ADR 0271 N3). Read-only. Its target is the Node.
    UserTtyRead = "user.tty.read", Host, Node, read_only;
    /// Exclusively publish a sealed initial Valkey ACL in one dedicated volume.
    ValkeyAclFileCreate = "valkey.acl_file.create", Host, Node, fenced, once_per_order;
    /// Publish the recorded ACL of one managed Valkey server and reconcile its exact live run.
    ValkeyAclFileEnsure = "valkey.acl_file.ensure", Host, Node, fenced, once_per_order;
    /// Close and verify passwordless login for the default ACL user of one exact Valkey run.
    ValkeyAclUserEnsure = "valkey.acl_user.ensure", Host, Node, fenced, once_per_order;
    /// Read the database count of one exact Valkey run.
    ValkeyConfigRead = "valkey.config.read", Host, Node, fenced, once_per_order;
    /// Attest authenticated PING on one exact published Valkey endpoint.
    ValkeyEndpointAuthenticate = "valkey.endpoint.authenticate", Host, Node, fenced, once_per_order;
    /// Probe passwordless access to one exact run on its published Valkey endpoint.
    ValkeyEndpointRead = "valkey.endpoint.read", Host, Node, fenced, once_per_order;
    /// Converge one owned veth pair across a qualified bridge and pinned namespace.
    VethPairEnsure = "veth.pair.ensure", Host, Node, fenced;
    /// Converge one resolved Node version in a guest account's private Vite+ store.
    ViteNodeInstall = "vite.node.install", Host, Node, fenced;
    /// Resolve one Vite+ Node selection as a guest account in one working directory.
    ViteNodeSelect = "vite.node.select", Host, Node, read_only;
    /// Restore and resume a sleeping Instance container.
    Wake = "wake", Power, Instance;
    /// Read one `WireGuard` device's public key, port, mark and peers over generic netlink; never a private key.
    WireguardDeviceRead = "wireguard.device.read", Host, Node, read_only;
    /// Replace the managed split-DNS hook of a local peer under the peer writer lock.
    WireguardDnsHookEnsure = "wireguard.dns_hook.ensure", Host, Node, fenced;
    /// Derive the public key of one `WireGuard` private key file.
    WireguardKeyRead = "wireguard.key.read", Host, Node, read_only;
    /// Read the administrative state and public key of one live `WireGuard` interface.
    WireguardLinkRead = "wireguard.link.read", Host, Node, read_only;
    /// Converge one `WireGuard` interface public peer set.
    WireguardPeersEnsure = "wireguard.peers.ensure", Host, Node, fenced;
    /// Read one `WireGuard` interface public peer set.
    WireguardPeersRead = "wireguard.peers.read", Host, Node, read_only;
}

/// How the executor proves that an action's target exists on this Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TargetKind {
    /// The target is this Node: its id must equal the Node's id.
    Node,
    /// An Instance in the local Incus.
    Instance,
}

/// The action name is not on the allowlist.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown action")]
pub struct UnknownActionError;

impl TryFrom<String> for Action {
    type Error = UnknownActionError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<Action> for String {
    fn from(action: Action) -> Self {
        action.name().to_owned()
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A group of actions that one crate holds and that a role enables as a whole (ADR 0267 P10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Family {
    /// The no-op proof action.
    Proof,
    /// Whole-container sleep, wake and discard.
    Power,
    /// Desired-state firewall rules (ADR 0271).
    Firewall,
    /// Route certificates and site publication (ADR 0271).
    Route,
    /// A VPN Node's private DNS records (ADR 0271).
    Dns,
    /// Instance containers made from a seed (ADR 0271).
    Instance,
    /// Process environment files on app-dev Nodes.
    Process,
    /// Host-resource primitives: files, lines of a file, dotenv and JSON keys, access lists, trust, units and their restarts and signals, configuration sets, HTTP probes, file and account reads, accounts, Conn Server sessions, projects and pairing links (ADR 0271 N3).
    Host,
    /// Git primitives: one ref fetched, one work tree's branch, one ref compared and set, one work tree read, one bundle
    /// written, one commit graph read (ADR 0271 N3).
    Git,
    /// Incus primitives through the Incus API over its unix socket: instances, network ACLs, instance devices and storage volumes
    /// (ADR 0271 N3).
    Incus,
    /// Docker primitives through the Docker Engine API over its unix socket: one container (ADR 0271 N3).
    Docker,
}

/// The family name is unknown to this executor.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown action family on line {line}")]
pub struct UnknownFamilyError {
    /// The 1-based line of the enabled file.
    pub line: usize,
}

impl Family {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "proof" => Some(Self::Proof),
            "power" => Some(Self::Power),
            "firewall" => Some(Self::Firewall),
            "route" => Some(Self::Route),
            "dns" => Some(Self::Dns),
            "instance" => Some(Self::Instance),
            "process" => Some(Self::Process),
            "host" => Some(Self::Host),
            "git" => Some(Self::Git),
            "incus" => Some(Self::Incus),
            "docker" => Some(Self::Docker),
            _ => None,
        }
    }
}

/// The families this Node's roles enable, read from `/etc/orbit/executor/enabled`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Enabled(BTreeSet<Family>);

impl Enabled {
    /// Parses the enabled file: one family per line. Blank lines and `#` comments are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownFamilyError`] for a line that names no known family, so a role that enables a family
    /// this binary lacks fails the converge instead of being silently narrowed.
    pub fn parse(text: &str) -> Result<Self, UnknownFamilyError> {
        let mut families = BTreeSet::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let family = Family::parse(line).ok_or(UnknownFamilyError { line: index + 1 })?;
            families.insert(family);
        }
        Ok(Self(families))
    }

    /// Whether this Node enables the action's family.
    pub fn allows(&self, action: Action) -> bool {
        self.0.contains(&action.family())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_database_actions_take_the_durable_order_stream() {
        let input = serde_json::json!({});
        for action in [
            Action::DatabaseLoginRead,
            Action::DatabaseOwnerRead,
            Action::DatabaseRemovalRead,
            Action::PostgresAclEnsure,
            Action::PostgresAclRead,
            Action::PostgresAclRestrict,
            Action::PostgresCatalogRead,
            Action::PostgresDatabaseAvailabilityRead,
            Action::PostgresDatabaseDrop,
            Action::PostgresDatabaseGuard,
            Action::PostgresDatabaseRead,
            Action::PostgresLoginRead,
            Action::PostgresPlainLoad,
            Action::PostgresRoleCreate,
            Action::PostgresRoleCredentialEnsure,
            Action::PostgresRoleDrop,
            Action::PostgresRoleRead,
            Action::PostgresRowUpdate,
            Action::PostgresSchemaAclRead,
            Action::ValkeyAclUserEnsure,
            Action::ValkeyConfigRead,
            Action::ValkeyEndpointRead,
        ] {
            assert_eq!(action.replay(&input), Replay::OncePerOrder, "{action}");
            assert!(!action.outside_journal(&input), "{action}");
        }
        assert!(Action::DatabaseDumpLoadRead.outside_journal(&input));
        for action in [
            Action::DatabaseDumpLoadStart,
            Action::DatabaseOwnerCreate,
            Action::DatabaseRemovalDrop,
            Action::DatabaseRoleEnsure,
            Action::DatabaseSchemaCreate,
        ] {
            assert_eq!(action.replay(&input), Replay::AtMostOnce, "{action}");
            assert!(!action.outside_journal(&input), "{action}");
        }
        assert_eq!(Action::PostgresDatabaseCreate.replay(&input), Replay::AtMostOnce);
        assert!(!Action::PostgresDatabaseCreate.outside_journal(&input));
        let clear = Action::PostgresDatabaseJournalClear;
        assert_eq!(clear.replay(&input), Replay::AtMostOnce);
        assert!(!clear.outside_journal(&input));
    }

    #[test]
    fn only_allowlisted_names_parse() {
        assert_eq!("proof.noop".parse(), Ok(Action::ProofNoop));
        assert_eq!("sleep".parse::<Action>(), Ok(Action::Sleep));
        assert_eq!("wake".parse::<Action>(), Ok(Action::Wake));
        assert_eq!(Action::Wake.family(), Family::Power);
        assert!("dns.publish_records".parse::<Action>().is_err(), "a deleted action no longer parses");
        for deleted in ["process.ensure_state", "process.read_instance", "process.restart", "schedule.ensure_timer"] {
            assert!(deleted.parse::<Action>().is_err(), "{deleted} is deleted");
        }
        // The process family holds no action, as the dns family; a Node whose enabled file still names it starts.
        assert!(Enabled::parse("process\n").is_ok(), "the process family stays a known name");
        assert_eq!("instance.clone".parse(), Ok(Action::InstanceClone));
        assert!(Enabled::parse("instance\n").expect("valid file").allows(Action::InstanceClone));
        assert_eq!("systemd.unit.restart".parse(), Ok(Action::SystemdUnitRestart));
        assert_eq!("systemd.unit.signal".parse(), Ok(Action::SystemdUnitSignal));
        assert!(Enabled::parse("host\n").expect("valid file").allows(Action::SystemdUnitSignal));
        assert!(Action::SystemdUnitRestart.at_most_once() && !Action::SystemdUnitEnsure.at_most_once());
        let parity = serde_json::json!({"unit": "web.service", "parity": true});
        assert_eq!(Action::SystemdUnitRestart.replay(&parity), Replay::OncePerOrder);
        let guarded = serde_json::json!({"unit": "web.service", "expect_invocation": "9d77ff10660644f4b5c3927934dc8301"});
        assert_eq!(Action::SystemdUnitRestart.replay(&guarded), Replay::OncePerOrder);
        assert_eq!(Action::SystemdUnitRestart.replay(&serde_json::json!({"unit": "web.service", "parity": false})), Replay::AtMostOnce);
        assert_eq!(Action::SystemdUnitSignal.replay(&parity), Replay::AtMostOnce);
        assert_eq!(Action::DockerContainerRestart.replay(&serde_json::json!({})), Replay::OncePerOrder);
        // A docker restart journals its note in both modes, so a parity one is once per order too.
        assert_eq!(Action::DockerContainerRestart.replay(&serde_json::json!({"name": "web-1", "parity": true})), Replay::OncePerOrder);
        assert_eq!(Action::SystemdUnitEnsure.replay(&parity), Replay::Repeatable);
        assert_eq!("systemd.unit.read".parse(), Ok(Action::SystemdUnitRead));
        assert!(Action::SystemdUnitRead.read_only());
        // Only the two reads of a restart take `replay: "first"`; any other value, or another read, stays outside the journal.
        let first = serde_json::json!({"unit": "web.service", "replay": "first"});
        for read in [Action::SystemdUnitRead, Action::DockerContainerRead] {
            assert_eq!(read.replay(&first), Replay::First, "{read}");
            assert!(!read.outside_journal(&first), "{read}");
            assert!(read.outside_journal(&serde_json::json!({"unit": "web.service"})), "{read}");
            // Only the string "first" opts in, as the families' typed inputs read it; they refuse every other value.
            for other in [serde_json::json!("last"), serde_json::json!("First"), serde_json::Value::Null, serde_json::json!({"first": null}), serde_json::json!(["first"]), serde_json::json!(["first", 1])] {
                assert!(read.outside_journal(&serde_json::json!({"replay": other})), "{read} {other}");
            }
        }
        // A positional input has no `replay` slot: it classifies as a plain read, and both families refuse an added slot.
        assert!(Action::SystemdUnitRead.outside_journal(&serde_json::json!(["web.service", 2000, "first"])));
        assert!(Action::DockerContainerRead.outside_journal(&serde_json::json!(["/run/docker.sock", "web-1", 2, "first"])));
        assert!(Action::FileRead.outside_journal(&first));
        assert_eq!("incus.volume.ensure".parse(), Ok(Action::IncusVolumeEnsure));
        assert!(Enabled::parse("incus\n").expect("valid file").allows(Action::IncusAclEnsure));
        assert!(!Enabled::parse("host\n").expect("valid file").allows(Action::IncusDeviceEnsure));
        assert_eq!("hostname.ensure".parse(), Ok(Action::HostnameEnsure));
        assert!(Enabled::parse("host\n").expect("valid file").allows(Action::HostnameEnsure));
        assert_eq!("ufw.rule.list".parse(), Ok(Action::UfwRuleList));
        assert!(Enabled::parse("firewall\n").expect("valid file").allows(Action::UfwRuleList));
        assert!(Action::UfwEnsureRule.receipt_fenced() && Action::UfwRuleList.read_only());
        assert_eq!("firewall.policy.apply".parse(), Ok(Action::FirewallPolicyApply));
        assert!(Enabled::parse("firewall\n").expect("valid file").allows(Action::FirewallPolicyConfirm));
        assert!(Action::FirewallPolicyApply.receipt_fenced() && Action::FirewallPolicyRead.read_only());
        assert_eq!("PROOF.NOOP".parse::<Action>(), Err(UnknownActionError));
        // The proof's `unknown_action` order (tools/swamp-proof-guest/executor-order.php) relies on this name staying unknown.
        assert_eq!("proof.unknown".parse::<Action>(), Err(UnknownActionError));
    }

    /// The `actions!` table's rows as this file spells them: (variant, name, family, target, flags separated by spaces).
    fn table_rows() -> Vec<[String; 5]> {
        let source = include_str!("action.rs");
        let start = source.find("\nactions! {\n").expect("the actions! table");
        let table = &source[start + "\nactions! {\n".len()..];
        let table = &table[..table.find("\n}\n").expect("the table's end")];
        table
            .lines()
            .filter(|line| !line.trim_start().starts_with("///"))
            .map(|line| {
                let (variant, rest) = line.strip_prefix("    ").and_then(|line| line.split_once(" = \"")).expect(line);
                let (name, rest) = rest.split_once("\", ").expect(line);
                let mut cells = rest.strip_suffix(';').expect(line).split(", ");
                let family = cells.next().expect(line);
                let target = cells.next().expect(line);
                let flags = cells.collect::<Vec<_>>().join(" ");
                [variant.to_owned(), name.to_owned(), family.to_owned(), target.to_owned(), flags]
            })
            .collect()
    }

    #[test]
    fn every_generated_list_matches_the_table_rows() {
        let rows = table_rows();
        // `ALL` holds each row's action once, in the table's order, which is wire-name order.
        let all: Vec<String> = Action::ALL.iter().map(|action| format!("{action:?}")).collect();
        let variants: Vec<String> = rows.iter().map(|row| row[0].clone()).collect();
        assert_eq!(all, variants, "ALL lists the table's rows");
        assert!(rows.windows(2).all(|pair| pair[0][1] < pair[1][1]), "the table is in wire-name order");
        for [variant, name, family, target, flags] in &rows {
            let flag = |asked: &str| flags.split(' ').any(|flag| flag == asked);
            let action: Action = name.parse().expect(name);
            assert_eq!(format!("{action:?}"), *variant, "{name} parses to its row's action");
            assert_eq!(action.name(), name, "{variant}");
            assert_eq!(action.to_string(), *name, "{variant}");
            assert_eq!(format!("{:?}", action.family()), *family, "{variant}");
            assert_eq!(format!("{:?}", action.target_kind()), *target, "{variant}");
            assert_eq!(action.receipt_fenced(), flag("fenced"), "{variant}");
            assert_eq!(action.read_only(), flag("read_only"), "{variant}");
            assert_eq!(action.issues_once(), flag("issues_once"), "{variant}");
            assert_eq!(action.at_most_once(), flag("at_most_once"), "{variant}");
            assert_eq!(action.once_per_order(), flag("once_per_order"), "{variant}");
        }
    }

    #[test]
    fn enabled_file_enables_listed_families_only() {
        let enabled = Enabled::parse("# app-dev\n\nproof\n").expect("valid file");
        assert!(enabled.allows(Action::ProofNoop));
        assert!(!Enabled::default().allows(Action::ProofNoop));
    }

    #[test]
    fn enabled_file_refuses_an_unknown_family() {
        assert_eq!(
            Enabled::parse("proof\nunknown\n"),
            Err(UnknownFamilyError { line: 2 })
        );
    }
}
