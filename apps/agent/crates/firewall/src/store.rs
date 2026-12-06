//! The policy's lifecycle on one Node: generations, pending and applied, confirm and rollback, recovery and boot.
//!
//! Files in one root-only directory that the executor names:
//!
//! - `applied.json`: the last confirmed policy and the `WireGuard` ports it was rendered with. A boot loads it.
//! - `pending.json`: a policy applied with `confirm_seconds` and not confirmed yet, with its deadline. Without a confirm
//!   by then, at executor start, or at boot, the executor restores `applied.json` (or removes the table when there is
//!   none) and records `rolled-back.json`.
//! - `rolled-back.json`: the last rollback, for Doctor.
//! - `floor.json`: the table, `WireGuard` interface and ports of the last apply, for the boot fallback.
//! - `status.json`: what the agent reports as the `firewall` fact, refreshed after every change and on a timer.
//!
//! Every write goes to a temporary file that is synced and renamed. One process-wide lock serialises the executor's
//! orders and its timer.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::policy::{self, Flow, Policy};
use crate::Failure;


static LOCK: Mutex<()> = Mutex::new(());
/// The most would-drop flows a read returns, so its answer fits one receipt; `flow_count` gives the total.
const MAX_FLOWS: usize = 256;

/// How much a read returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Detail {
    /// The table's identity, rule comments and counters.
    Summary,
    /// Also the would-drop flows.
    Flows,
}

/// What the kernel holds, read back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Live {
    /// Whether Orbit's table exists.
    pub present: bool,
    /// The table comment's generation, mode and hash.
    pub identity: Option<(u64, String, String)>,
    /// The rule comments of each chain, in order.
    pub rules: Vec<(String, String)>,
    /// Packets counted by each chain's would-drop counter.
    pub would_drop_packets: u64,
    /// The recorded would-drop flows.
    pub flows: Vec<Flow>,
    /// Whether ufw's chains are loaded in `ip filter`.
    pub ufw_loaded: bool,
}

/// How the store reaches the kernel. The Node's netlink in production; a double in the tests.
pub trait Netfilter {
    /// Replaces Orbit's table with this one in one transaction.
    ///
    /// # Errors
    ///
    /// `firewall.apply_failed` when the kernel refuses the batch; nothing changed then.
    fn replace(&self, ruleset: &crate::nft::Ruleset) -> Result<(), Failure>;
    /// Removes one table when it exists.
    ///
    /// # Errors
    ///
    /// `firewall.apply_failed`.
    fn remove(&self, table: &str) -> Result<(), Failure>;
    /// Reads one table, its counters and would-drop sets, and whether ufw's chains are loaded.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    fn read(&self, table: &str, detail: Detail) -> Result<Live, Failure>;
    /// The kernel's listen port of one `WireGuard` interface, when it exists.
    fn wireguard_port(&self, interface: &str) -> Option<u16>;
}

/// The clock, in Unix seconds; a fixed one in the tests.
pub trait Clock {
    /// Now.
    fn now(&self) -> u64;
}

/// The system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    policy: Policy,
    hash: String,
    ports: Vec<u16>,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct RuleRemoval {
    before_generation: u64,
    before_hash: String,
    after: Record,
}

const RULE_REMOVAL: &str = "rule-removal.json";


/// One rollback, as Doctor reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledBack {
    /// The generation that was rolled back.
    pub generation: u64,
    /// The generation restored, or 0 when the table was removed.
    pub restored: u64,
    /// `confirm_expired`, `executor_restart` or `boot`.
    pub reason: String,
    /// When, in Unix seconds.
    pub at: u64,
}

/// What the boot fallback needs when no applied policy can be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Floor {
    /// The table's name.
    pub table: String,
    /// The `WireGuard` interface SSH is allowed on.
    pub interface: String,
    /// The `WireGuard` ports.
    pub ports: Vec<u16>,
}

/// The `firewall` fact and the read's summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// `nft` when the Node's backend flag says so, else `ufw`.
    pub backend: &'static str,
    /// `absent`, `applied`, `pending`, `rolled_back`, `fallback` or `drift`.
    pub state: &'static str,
    /// The generation the files name (pending first), 0 without one.
    pub generation: u64,
    /// That policy's mode.
    pub mode: Option<&'static str>,
    /// That policy's hash.
    pub hash: Option<String>,
    /// Whether the kernel's table carries that identity.
    pub live_matches: bool,
    /// Whether the table exists.
    pub live_present: bool,
    /// The live table's generation.
    pub live_generation: Option<u64>,
    /// Packets that shadow mode would have dropped.
    pub would_drop_packets: u64,
    /// Whether ufw's chains are loaded.
    pub ufw_loaded: bool,
    /// The last rollback.
    pub rolled_back: Option<RolledBack>,
    /// When this status was read.
    pub at: u64,
}

/// The store over a directory, a kernel and a clock.
#[derive(Debug)]
pub struct Store<N, C> {
    dir: PathBuf,
    flag: PathBuf,
    net: N,
    clock: C,
}

impl<N: Netfilter, C: Clock> Store<N, C> {
    /// A store in `dir`, with the backend flag at `flag`.
    pub fn new(dir: impl Into<PathBuf>, flag: impl Into<PathBuf>, net: N, clock: C) -> Self {
        Self { dir: dir.into(), flag: flag.into(), net, clock }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn load<T: for<'de> Deserialize<'de>>(&self, name: &str) -> Option<T> {
        let bytes = fs::read(self.path(name)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save<T: Serialize>(&self, name: &str, value: &T) -> Result<(), Failure> {
        write_atomic(&self.dir, name, &serde_json::to_vec(value).expect("state serialises"))
            .map_err(|e| Failure { code: "firewall.state_write_failed", detail: format!("{name}: {e}") })
    }

    fn drop_file(&self, name: &str) -> Result<(), Failure> {
        match fs::remove_file(self.path(name)) {
            Ok(()) => sync_dir(&self.dir).map_err(|e| Failure { code: "firewall.state_write_failed", detail: e.to_string() }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Failure { code: "firewall.state_write_failed", detail: format!("{name}: {e}") }),
        }
    }

    /// Whether the backend flag says `nft`.
    #[must_use]
    pub fn backend_is_nft(&self) -> bool {
        backend_is_nft(&self.flag)
    }

    /// The table the store reads: the current policy's, else the last floor's.
    fn table(&self) -> Option<String> {
        let current: Option<Record> = self.load("pending.json").or_else(|| self.load("applied.json"));
        current.map(|r| r.policy.table).or_else(|| self.load::<Floor>("floor.json").map(|f| f.table))
    }

    fn live(&self, detail: Detail) -> Result<Live, Failure> {
        self.table().map_or_else(|| Ok(Live::default()), |table| self.net.read(&table, detail))
    }

    /// The ports a policy is rendered with: the interface's kernel port and the policy's own, sorted.
    fn ports(&self, policy: &Policy) -> Vec<u16> {
        let mut ports = policy.wireguard_ports.clone();
        ports.extend(self.net.wireguard_port(&policy.wireguard_interface));
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    /// `firewall.policy.apply`: renders and loads the policy and answers how many changes it made (0 when the same
    /// generation and hash are already live).
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid`, `firewall.generation_stale` (older than the newest the Node holds),
    /// `firewall.generation_conflict` (the same generation with another policy), `firewall.wireguard_port_unknown` (an
    /// enforcing policy whose `WireGuard` interface has no kernel listen port: its floor would open no `WireGuard` port
    /// and allow SSH on an interface that does not exist), `firewall.apply_failed`, `firewall.verify_failed`,
    /// `firewall.state_write_failed`.
    pub fn apply(&self, input: &serde_json::Value) -> Result<u32, Failure> {
        let policy = Policy::from_input(input).map_err(Failure::from)?;
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.recover_rule_removal_locked()?;
        self.apply_locked(policy)
    }

    fn apply_locked(&self, policy: Policy) -> Result<u32, Failure> {
        let hash = policy.hash();
        let applied: Option<Record> = self.load("applied.json");
        let pending: Option<Record> = self.load("pending.json");
        let newest = [&applied, &pending].into_iter().flatten().max_by_key(|r| r.policy.generation);
        if let Some(newest) = newest {
            if newest.policy.table != policy.table {
                return Err(Failure::from("firewall.table_conflict"));
            }
            if policy.generation < newest.policy.generation {
                return Err(Failure::from("firewall.generation_stale"));
            }
            if policy.generation == newest.policy.generation && hash != newest.hash {
                return Err(Failure::from("firewall.generation_conflict"));
            }
        }
        let kernel = self.net.wireguard_port(&policy.wireguard_interface);
        let ports = self.ports(&policy);
        if policy.mode == policy::Mode::Enforce && (kernel.is_none() || ports.is_empty()) {
            return Err(Failure::from("firewall.wireguard_port_unknown"));
        }
        let same = |r: &Option<Record>| r.as_ref().is_some_and(|r| r.hash == hash && r.ports == ports);
        if same(&pending) || (pending.is_none() && same(&applied)) {
            let live = self.net.read(&policy.table, Detail::Summary)?;
            if live.identity.as_ref().is_some_and(|(g, _, h)| *g == policy.generation && *h == hash) {
                self.refresh_locked();
                return Ok(0);
            }
        }
        let record = Record { hash: hash.clone(), ports: ports.clone(), at: self.clock.now(), deadline: None, policy };
        let ruleset = policy::render(&record.policy, &ports);
        if let Some(seconds) = record.policy.confirm_seconds {
            let pending = Record { deadline: Some(record.at + u64::from(seconds)), ..record.clone() };
            self.save("pending.json", &pending)?;
            if let Err(failure) = self.net.replace(&ruleset) {
                self.drop_file("pending.json")?;
                return Err(failure);
            }
        } else {
            self.net.replace(&ruleset)?;
            self.save("applied.json", &record)?;
            self.drop_file("pending.json")?;
        }
        self.save("floor.json", &Floor {
            table: record.policy.table.clone(),
            interface: record.policy.wireguard_interface.clone(),
            ports,
        })?;
        let live = self.net.read(&record.policy.table, Detail::Summary)?;
        let verified = live.identity.as_ref().is_some_and(|(g, m, h)| {
            *g == record.policy.generation && m == record.policy.mode.as_str() && *h == hash
        });
        self.refresh_locked();
        if verified {
            Ok(1)
        } else {
            Err(Failure::from("firewall.verify_failed"))
        }
    }

    /// Withdraw exact input rules from the current native enforcement policy.
    ///
    /// # Errors
    ///
    /// Refuses a legacy or unsettled backend, a mismatched owned rule, or unconfirmed netlink readback.
    pub fn remove_input_rules(&self, input: &serde_json::Value) -> Result<u32, Failure> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Rules {
            retain: Vec<policy::Rule>,
            remove: Vec<policy::Rule>,
        }
        let rules: Rules = serde_json::from_value(input.clone())
            .map_err(|_| Failure::from("firewall.input_invalid"))?;
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.recover_rule_removal_locked()?;
        if !self.backend_is_nft() || self.load::<Record>("pending.json").is_some() {
            return Err(Failure::from("firewall.policy_unavailable"));
        }
        let live = self.live(Detail::Summary)?;
        let mut current = self.load::<Record>("applied.json")
            .filter(|record| {
                record.policy.mode == policy::Mode::Enforce && !live.ufw_loaded
                    && live.identity.as_ref().is_some_and(|(generation, mode, hash)| {
                        *generation == record.policy.generation
                            && mode == record.policy.mode.as_str() && *hash == record.hash
                    })
            })
            .ok_or_else(|| Failure::from("firewall.policy_unavailable"))?
            .policy;
        let mut names = std::collections::BTreeSet::new();
        for (requested, must_exist) in rules.retain.iter().map(|rule| (rule, true))
            .chain(rules.remove.iter().map(|rule| (rule, false)))
        {
            if !names.insert(&requested.comment) || requested.action != policy::Action::Accept {
                return Err(Failure::from("firewall.input_invalid"));
            }
            let mut matching = current.input.iter().filter(|rule| rule.comment == requested.comment);
            let found = matching.next();
            let live_count = live.rules.iter()
                .filter(|(chain, comment)| chain == "input" && comment == &requested.comment).count();
            if matching.next().is_some() || found.is_some_and(|rule| rule != requested)
                || (must_exist && found.is_none()) || live_count != usize::from(found.is_some())
            {
                return Err(Failure::from("owned_revision_conflict"));
            }
        }
        let prior = current.input.len();
        current.input.retain(|rule| !rules.remove.contains(rule));
        if prior == current.input.len() {
            return Ok(0);
        }
        current.generation = current.generation.checked_add(1)
            .ok_or_else(|| Failure::from("firewall.generation_conflict"))?;
        current.confirm_seconds = None;
        current.check().map_err(Failure::from)?;
        let table = current.table.clone();
        let Some((before_generation, _, before_hash)) = live.identity else {
            return Err(Failure::from("firewall.policy_unavailable"));
        };
        let recovery = RuleRemoval {
            before_generation,
            before_hash,
            after: Record {
                hash: current.hash(),
                ports: self.ports(&current),
                at: self.clock.now(),
                deadline: None,
                policy: current.clone(),
            },
        };
        self.save(RULE_REMOVAL, &recovery)?;
        let changes = self.apply_locked(current)?;
        self.drop_file(RULE_REMOVAL)?;
        let committed = self.net.read(&table, Detail::Summary)?;
        if committed.ufw_loaded || !rules.retain.iter().all(|rule| {
            committed.rules.iter().any(|(chain, name)| chain == "input" && name == &rule.comment)
        }) || rules.remove.iter().any(|rule| {
            committed.rules.iter().any(|(chain, name)| chain == "input" && name == &rule.comment)
        }) {
            return Err(Failure::from("firewall.verify_failed"));
        }
        Ok(changes)
    }

    fn recover_rule_removal_locked(&self) -> Result<(), Failure> {
        let Some(removal) = self.load::<RuleRemoval>(RULE_REMOVAL) else {
            return Ok(());
        };
        let live = self.net.read(&removal.after.policy.table, Detail::Summary)?;
        let Some((generation, mode, hash)) = live.identity else {
            return Err(Failure::from("firewall.policy_unavailable"));
        };
        if generation == removal.after.policy.generation
            && mode == removal.after.policy.mode.as_str()
            && hash == removal.after.hash
        {
            self.save("applied.json", &removal.after)?;
        } else if generation != removal.before_generation || hash != removal.before_hash {
            return Err(Failure::from("firewall.policy_unavailable"));
        }
        self.drop_file(RULE_REMOVAL)
    }

    /// `firewall.policy.confirm`: promotes the pending generation to applied. 0 when it is already applied.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid`, `firewall.confirm_expired` (that generation was rolled back),
    /// `firewall.confirm_unknown` (no such generation), `firewall.state_write_failed`.
    pub fn confirm(&self, input: &serde_json::Value) -> Result<u32, Failure> {
        let generation = input
            .as_object()
            .filter(|o| o.len() == 1)
            .and_then(|o| o.get("generation"))
            .and_then(serde_json::Value::as_u64)
            .filter(|g| *g > 0)
            .ok_or(Failure::from("firewall.input_invalid"))?;
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending: Option<Record> = self.load("pending.json");
        if let Some(pending) = pending.filter(|p| p.policy.generation == generation) {
            let applied = Record { deadline: None, ..pending };
            self.save("applied.json", &applied)?;
            self.drop_file("pending.json")?;
            self.refresh_locked();
            return Ok(1);
        }
        let applied: Option<Record> = self.load("applied.json");
        if applied.is_some_and(|a| a.policy.generation == generation) {
            return Ok(0);
        }
        let rolled: Option<RolledBack> = self.load("rolled-back.json");
        if rolled.is_some_and(|r| r.generation == generation) {
            return Err(Failure::from("firewall.confirm_expired"));
        }
        Err(Failure::from("firewall.confirm_unknown"))
    }

    /// The timer's tick: rolls back a pending policy past its deadline. True when it rolled back.
    pub fn expire(&self) -> bool {
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending: Option<Record> = self.load("pending.json");
        match pending {
            Some(p) if p.deadline.map_or(true, |d| self.clock.now() >= d) => self.rollback(&p, "confirm_expired").is_ok(),
            _ => false,
        }
    }

    /// At executor start: a pending policy is rolled back (its confirm can no longer be trusted to arrive at this
    /// process), and a live table that differs from the applied one is reloaded, as is one rendered without the
    /// interface's current kernel `WireGuard` port.
    ///
    /// # Errors
    ///
    /// The rollback's or reload's failure.
    pub fn recover(&self) -> Result<(), Failure> {
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.recover_rule_removal_locked()?;
        if let Some(pending) = self.load::<Record>("pending.json") {
            self.rollback(&pending, "executor_restart")?;
        } else if let Some(applied) = self.load::<Record>("applied.json") {
            let live = self.net.read(&applied.policy.table, Detail::Summary)?;
            let kernel = self.net.wireguard_port(&applied.policy.wireguard_interface);
            let moved = kernel.is_some_and(|port| !applied.ports.contains(&port));
            if moved || !live.identity.is_some_and(|(g, _, h)| g == applied.policy.generation && h == applied.hash) {
                let ports = self.ports_with_saved(&applied.policy);
                self.net.replace(&policy::render(&applied.policy, &ports))?;
                if moved {
                    self.save("applied.json", &Record { ports, ..applied })?;
                }
            }
        }
        self.refresh_locked();
        Ok(())
    }

    /// At boot: drops an unconfirmed pending policy, loads the applied one, and on an `nft` Node without a readable
    /// applied policy loads the fallback floor with both policies drop. On a ufw Node without an applied policy it
    /// changes nothing. `unit` is the floor the boot unit names, used when the last apply left none.
    ///
    /// # Errors
    ///
    /// The load's failure.
    pub fn boot(&self, unit: &Floor) -> Result<&'static str, Failure> {
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = self.load::<Record>("pending.json") {
            let restored = self.load::<Record>("applied.json").map_or(0, |a| a.policy.generation);
            self.save("rolled-back.json", &RolledBack {
                generation: pending.policy.generation,
                restored,
                reason: "boot".to_owned(),
                at: self.clock.now(),
            })?;
            self.drop_file("pending.json")?;
        }
        let state = if let Some(applied) = self.load::<Record>("applied.json") {
            let ports = self.ports_with_saved(&applied.policy);
            self.net.replace(&policy::render(&applied.policy, &ports))?;
            "applied"
        } else if self.backend_is_nft() {
            let floor: Floor = self.load("floor.json").unwrap_or_else(|| unit.clone());
            self.load_fallback(floor, &unit.ports)?;
            "fallback"
        } else {
            "absent"
        };
        self.refresh_locked();
        Ok(state)
    }

    /// At boot the `WireGuard` interface may not be up yet: the ports it was last rendered with, plus any the kernel
    /// has now.
    fn ports_with_saved(&self, policy: &Policy) -> Vec<u16> {
        let mut ports = self.ports(policy);
        if let Some(saved) = self.load::<Floor>("floor.json") {
            ports.extend(saved.ports);
        }
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    /// Loads the floor alone, enforcing, with both policies drop: its saved ports, `extra`, and the kernel's.
    fn load_fallback(&self, floor: Floor, extra: &[u16]) -> Result<(), Failure> {
        let mut ports = floor.ports.clone();
        ports.extend(extra);
        ports.extend(self.net.wireguard_port(&floor.interface));
        ports.sort_unstable();
        ports.dedup();
        self.net.replace(&policy::fallback(&floor.table, &floor.interface, &ports))?;
        self.save("floor.json", &Floor { ports, ..floor })
    }

    /// Restores the applied policy. Without one, a ufw Node loses Orbit's table (ufw is still its firewall), and an
    /// `nft` Node gets the fallback floor: removing the table there would leave it with no firewall.
    fn rollback(&self, pending: &Record, reason: &str) -> Result<(), Failure> {
        let applied: Option<Record> = self.load("applied.json");
        match &applied {
            Some(applied) => {
                let ports = self.ports_with_saved(&applied.policy);
                self.net.replace(&policy::render(&applied.policy, &ports))?;
            }
            None if self.backend_is_nft() => self.load_fallback(
                Floor {
                    table: pending.policy.table.clone(),
                    interface: pending.policy.wireguard_interface.clone(),
                    ports: pending.ports.clone(),
                },
                &[],
            )?,
            None => self.net.remove(&pending.policy.table)?,
        }
        self.save("rolled-back.json", &RolledBack {
            generation: pending.policy.generation,
            restored: applied.map_or(0, |a| a.policy.generation),
            reason: reason.to_owned(),
            at: self.clock.now(),
        })?;
        self.drop_file("pending.json")?;
        self.refresh_locked();
        Ok(())
    }

    /// Reads the kernel and writes `status.json`; a failed read is reported in the status, never as an error.
    pub fn refresh(&self) -> Status {
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.refresh_locked()
    }

    fn refresh_locked(&self) -> Status {
        let status = self.status(&self.live(Detail::Summary).unwrap_or_default());
        let _ = self.save("status.json", &status);
        status
    }

    fn status(&self, live: &Live) -> Status {
        let applied: Option<Record> = self.load("applied.json");
        let pending: Option<Record> = self.load("pending.json");
        let rolled_back: Option<RolledBack> = self.load("rolled-back.json");
        let current = pending.as_ref().or(applied.as_ref());
        let live_matches = current.is_some_and(|r| {
            live.identity.as_ref().is_some_and(|(g, _, h)| *g == r.policy.generation && *h == r.hash)
        });
        let fallback = live.identity.as_ref().is_some_and(|(g, _, h)| *g == 0 && h == "fallback");
        let rolled_last = rolled_back.as_ref().is_some_and(|r| applied.as_ref().map_or(true, |a| a.at <= r.at));
        let state = match (current, pending.is_some()) {
            _ if fallback => "fallback",
            (None, _) if rolled_last => "rolled_back",
            (None, _) if live.present => "drift",
            (None, _) => "absent",
            (Some(_), _) if !live_matches => "drift",
            (Some(_), true) => "pending",
            (Some(_), false) if rolled_last => "rolled_back",
            (Some(_), false) => "applied",
        };
        Status {
            backend: if self.backend_is_nft() { "nft" } else { "ufw" },
            state,
            generation: current.map_or(0, |r| r.policy.generation),
            mode: current.map(|r| r.policy.mode.as_str()),
            hash: current.map(|r| r.hash.clone()),
            live_matches,
            live_present: live.present,
            live_generation: live.identity.as_ref().map(|(g, _, _)| *g),
            would_drop_packets: live.would_drop_packets,
            ufw_loaded: live.ufw_loaded,
            rolled_back,
            at: self.clock.now(),
        }
    }

    /// `firewall.policy.read`: the status, the live rule comments by chain, and the would-drop flows.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    pub fn read(&self) -> Result<serde_json::Value, Failure> {
        let _guard = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.recover_rule_removal_locked()?;
        let live = self.live(Detail::Flows)?;
        let status = self.status(&live);
        let _ = self.save("status.json", &status);
        let chain = |name: &str| live.rules.iter().filter(|(c, _)| c == name).map(|(_, comment)| comment.clone()).collect::<Vec<_>>();
        Ok(serde_json::json!({
            "status": status,
            "live": {
                "mode": live.identity.as_ref().map(|(_, m, _)| m.clone()),
                "hash": live.identity.as_ref().map(|(_, _, h)| h.clone()),
                "rules": {"input": chain("input"), "forward": chain("forward")},
            },
            "would_drop": {
                "packets": live.would_drop_packets,
                "flow_count": live.flows.len(),
                "flows": live.flows.iter().take(MAX_FLOWS).collect::<Vec<_>>(),
            },
        }))
    }
}

/// Whether a backend flag file says `nft`.
#[must_use]
pub fn backend_is_nft(flag: &Path) -> bool {
    fs::read_to_string(flag).is_ok_and(|text| text.trim() == "nft")
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Writes `name` in `dir` through a synced temporary file and a rename, creating `dir` (mode 0700) when needed.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir)
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
