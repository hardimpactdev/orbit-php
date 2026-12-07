//! The executor's state: seen nonces, done records, per-target locks and crash recovery.
//!
//! Lock discipline: the nonce and done maps are held for one lookup or insert, with no I/O under them. A
//! target's own lock is held across its action on purpose, so that orders for one target run one at a time.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::action::{Action, Replay};
use crate::ids::{Nonce, OperationId, TargetId};
use crate::journal::{
    self, Compaction, DoneKey, Journal, JournalError, Live, Outcome, Record, DONE_RETENTION_MS,
};
use crate::order::VerifiedOrder;

/// Runs an allowlisted action. The binary implements it over the action family crates.
pub trait Run: Send + Sync {
    /// Whether an Instance action names a local target. No family accepts one by default.
    fn target_exists(&self, _action: Action, _target: &TargetId) -> bool {
        false
    }
    /// Runs the action of a verified order and reports how it ended. It must be safe to run again for the
    /// same Operation, action and target, because crash recovery repeats an action that has no result.
    fn run(&self, order: &VerifiedOrder) -> Outcome;
    /// Runs the action like [`Run::run`], with `note` to journal what the action found before it changes its resource. The
    /// note is written to the journal before `note` returns, and a repeat of the order reads it from
    /// [`VerifiedOrder::note`]. An action that keeps no note runs as [`Run::run`].
    fn run_noted(&self, order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
        let _ = note;
        self.run(order)
    }
}

/// The code of an order that expired while it waited for its target's lock. It never acted.
pub const ORDER_EXPIRED: &str = "executor.order_expired";
/// A Conn Server issue whose open record has no result: it may have made its item before the crash, so it never runs again.
pub const ISSUE_OUTCOME_UNKNOWN: &str = "conn.issue_outcome_unknown";

/// The code of an at-most-once order ([`Action::at_most_once`]) that start-up found open: it may have acted before the
/// executor stopped, so it never runs again. The Gateway reads the resource to learn what happened.
pub const RUN_INTERRUPTED: &str = "executor.run_interrupted";
/// A recovered MySQL write whose open order never recorded its pre-send session witness.
pub const DATABASE_WRITE_NOT_SENT: &str = "executor.database_write_not_sent";

/// The longest answer a journaled read keeps ([`Replay::First`]), as its encoded outcome: the read of a run is a few short
/// fields, so its `done` record stays small.
pub const MAX_FIRST_ANSWER_BYTES: usize = 4096;
/// The code a journaled read journals and answers instead of an answer longer than [`MAX_FIRST_ANSWER_BYTES`].
pub const ANSWER_TOO_LARGE: &str = "executor.answer_too_large";

/// The result line for one order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reply {
    /// The Operation.
    pub operation: OperationId,
    /// The action.
    pub action: Action,
    /// The target.
    pub target: TargetId,
    /// How the action ended.
    #[serde(flatten)]
    pub outcome: Outcome,
    /// Whether this is the stored result of an earlier order for the same key.
    pub repeat: bool,
}

/// Why a verified order is refused by the executor's state.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StateRefusal {
    /// The nonce was seen before, possibly before a restart. Carries the first result once it exists.
    #[error("replayed nonce")]
    ReplayedNonce {
        /// The first order's result, when it has one.
        first: Option<Box<Reply>>,
    },
    /// The open record could not be written, so the action did not run.
    #[error("journal write failed")]
    JournalWrite,
}

impl StateRefusal {
    /// The stable code the Gateway logs and alerts on.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ReplayedNonce { .. } => "replayed_nonce",
            Self::JournalWrite => "journal_write_failed",
        }
    }
}

#[derive(Debug, Clone)]
struct SeenNonce {
    expires_ms: u64,
    key: DoneKey,
    /// Whether the order is in the journal, so a replay of its nonce may carry the step's stored result. A read outside the
    /// journal has none, even when a journaled read of the same step stored one.
    journaled: bool,
}

#[derive(Debug, Clone)]
struct Finished {
    outcome: Outcome,
    at_ms: u64,
}

/// The long-running executor state, shared by every connection thread.
pub struct Executor<R> {
    journal: Journal,
    runner: R,
    nonces: Mutex<HashMap<Nonce, SeenNonce>>,
    done: Mutex<HashMap<DoneKey, Finished>>,
    /// The results of once-per-order actions whose `done` record failed: a resend gets one instead of acting again.
    unsettled: Mutex<HashMap<DoneKey, Outcome>>,
    targets: Mutex<HashMap<TargetId, Arc<Mutex<()>>>>,
    clock: fn() -> u64,
    /// Fails every `done` append, so a test can lose exactly the result record.
    #[cfg(test)]
    fail_done: std::sync::atomic::AtomicBool,
}

impl<R> std::fmt::Debug for Executor<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executor")
            .field("journal", &self.journal)
            .finish_non_exhaustive()
    }
}

/// The orders that were open in the journal without a result at start-up, for [`Executor::recover`].
#[derive(Debug)]
pub struct Pending(Vec<crate::journal::Unfinished>);

impl Pending {
    /// Whether no order waits for its repeat.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// An order that was open in the journal without a result, finished at start-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    /// The order's key.
    pub key: DoneKey,
    /// How the repeated action ended.
    pub outcome: Outcome,
}

impl<R: Run> Executor<R> {
    /// Reads the action family's target truth before accepting an order.
    pub fn target_exists(&self, action: Action, target: &TargetId) -> bool {
        self.runner.target_exists(action, target)
    }
    /// Loads the journal at `path`, keeps its [`Live`] records (nonces that have not expired, open orders and
    /// the done records of the last 24 hours), rewrites the journal with them, starts its writer, and
    /// finishes every open order that has no result.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] when the journal cannot be read, compacted or written.
    ///
    /// # Panics
    ///
    /// Panics when a lock of the new state is poisoned, which cannot happen before it is shared.
    pub fn start(
        path: &Path,
        runner: R,
        clock: fn() -> u64,
        log: fn(&str),
    ) -> Result<(Self, Vec<Recovered>), JournalError> {
        Self::start_with(path, runner, Compaction::default(), clock, log)
    }

    /// [`Executor::start`] with its own compaction schedule.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] when the journal cannot be read, compacted or written.
    ///
    /// # Panics
    ///
    /// Panics when a lock of the new state is poisoned, which cannot happen before it is shared.
    pub fn start_with(
        path: &Path,
        runner: R,
        compaction: Compaction,
        clock: fn() -> u64,
        log: fn(&str),
    ) -> Result<(Self, Vec<Recovered>), JournalError> {
        let (executor, pending) = Self::open_with(path, runner, compaction, clock, log)?;
        let recovered = executor.recover(pending, || {})?;
        Ok((executor, recovered))
    }

    /// [`Executor::start`] without running the open orders: the caller runs them with [`Executor::recover`], so it can
    /// accept new orders while they run.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] when the journal cannot be read, compacted or written.
    ///
    /// # Panics
    ///
    /// Panics when a lock of the new state is poisoned, which cannot happen before it is shared.
    pub fn open(path: &Path, runner: R, clock: fn() -> u64, log: fn(&str)) -> Result<(Self, Pending), JournalError> {
        Self::open_with(path, runner, Compaction::default(), clock, log)
    }

    fn open_with(
        path: &Path,
        runner: R,
        compaction: Compaction,
        clock: fn() -> u64,
        log: fn(&str),
    ) -> Result<(Self, Pending), JournalError> {
        let mut live = Live::from_records(journal::read(path)?);
        let now_ms = clock();
        let expired = Outcome::failed(ORDER_EXPIRED);
        for (nonce, key) in live.abandoned() {
            live.apply(&Record::Done {
                nonce,
                key,
                outcome: expired.clone(),
                at_ms: now_ms,
            });
        }
        live.prune(now_ms);
        let unfinished = live.unfinished();
        let nonces: HashMap<Nonce, SeenNonce> = live
            .nonces()
            .map(|(nonce, key, expires_ms)| {
                (
                    nonce,
                    SeenNonce {
                        expires_ms,
                        key: key.clone(),
                        journaled: true,
                    },
                )
            })
            .collect();
        let done: HashMap<DoneKey, Finished> = live
            .done()
            .map(|(key, _, outcome, at_ms)| {
                (
                    key.clone(),
                    Finished {
                        outcome: outcome.clone(),
                        at_ms,
                    },
                )
            })
            .collect();
        let journal = Journal::start(path, live, compaction, clock, log)?;
        // The Gateway reads this marker: this journal records an order when it is accepted, so no record past its expiry
        // proves that it never acted (ADR 0266, "Reconcile by the journal").
        journal::mark_accepts(path)?;
        let executor = Self {
            journal,
            runner,
            nonces: Mutex::new(nonces),
            done: Mutex::new(done),
            unsettled: Mutex::new(HashMap::new()),
            targets: Mutex::new(HashMap::new()),
            clock,
            #[cfg(test)]
            fail_done: std::sync::atomic::AtomicBool::new(false),
        };

        Ok((executor, Pending(unfinished)))
    }

    /// Finishes the open orders that start-up found, each under its target's lock. `held` runs once every such target's
    /// lock is held and before any order runs: from then on a new order is accepted at once, and one for a target that is
    /// being repeated waits for that repeat, as it would wait for any order of its target.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] when a done record cannot be written.
    ///
    /// # Panics
    ///
    /// Panics when a lock is poisoned: a thread panicked while it held the state, which is fatal.
    pub fn recover(&self, pending: Pending, held: impl FnOnce()) -> Result<Vec<Recovered>, JournalError> {
        let mut targets: Vec<TargetId> = pending.0.iter().map(|open| open.key.target.clone()).collect();
        targets.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        targets.dedup();
        let locks: Vec<(TargetId, Arc<Mutex<()>>)> = {
            let mut map = self.targets.lock().expect("target lock map poisoned");
            targets
                .into_iter()
                .map(|target| {
                    let lock = Arc::clone(map.entry(target.clone()).or_default());
                    (target, lock)
                })
                .collect()
        };
        let mut guards: HashMap<TargetId, std::sync::MutexGuard<'_, ()>> = locks
            .iter()
            .map(|(target, lock)| (target.clone(), lock.lock().expect("target lock poisoned")))
            .collect();
        held();
        let mut left: HashMap<TargetId, usize> = HashMap::new();
        for open in &pending.0 {
            *left.entry(open.key.target.clone()).or_default() += 1;
        }
        let mut recovered = Vec::new();
        for open in pending.0 {
            let key = open.key.clone();
            let replay = key.action.replay(&open.input);
            // An issue's open record is its intent: the item may exist without a receipt, so a second one is never made.
            let outcome = if key.action.issues_once() {
                Outcome::failed(ISSUE_OUTCOME_UNKNOWN)
            } else if replay == Replay::AtMostOnce {
                let code = if key.action == Action::DatabaseSqlWrite && open.input["driver"] == "mysql" && open.note.is_none() {
                    DATABASE_WRITE_NOT_SENT
                } else {
                    RUN_INTERRUPTED
                };
                Outcome::failed(code)
            } else {
                let order = VerifiedOrder::recovered(open.nonce, &open.key, open.power_check, open.input, open.note);
                kept(replay, self.runner.run_noted(&order, &|note| self.note(&order, note)))
            };
            self.finish(open.nonce, &key, replay, &outcome, (self.clock)())?;
            // The target's lock goes with its last repeat, so its new orders run without waiting for other targets.
            if left.get_mut(&key.target).is_some_and(|count| {
                *count -= 1;
                *count == 0
            }) {
                guards.remove(&key.target);
            }
            recovered.push(Recovered { key, outcome });
        }
        Ok(recovered)
    }

    /// Checks the nonce and the Operation of a verified order, records that it was accepted, then runs it once
    /// under its target's lock. An order that expired while it waited for the lock ends failed with
    /// `executor.order_expired` and does not act.
    ///
    /// # Errors
    ///
    /// Returns [`StateRefusal::ReplayedNonce`] for a nonce seen before, and [`StateRefusal::JournalWrite`]
    /// when the seen or open record cannot be written.
    ///
    /// # Panics
    ///
    /// Panics when a lock is poisoned: a thread panicked while it held the state, which is fatal.
    pub fn handle(&self, order: &VerifiedOrder, now_ms: u64) -> Result<Reply, StateRefusal> {
        let key = DoneKey {
            operation: order.operation().clone(),
            action: order.action(),
            target: order.target().clone(),
        };
        let replayed = {
            let mut nonces = self.nonces.lock().expect("nonce map lock poisoned");
            nonces.retain(|_, seen| seen.expires_ms > now_ms);
            if let Some(seen) = nonces.get(&order.nonce()) {
                Some((seen.key.clone(), seen.journaled))
            } else {
                nonces.insert(
                    order.nonce(),
                    SeenNonce {
                        expires_ms: order.expires_ms(),
                        key: key.clone(),
                        journaled: !key.action.outside_journal(order.input()),
                    },
                );
                None
            }
        };
        if let Some((first_key, journaled)) = replayed {
            let first = journaled
                .then(|| self.finished(&first_key))
                .flatten()
                .map(|finished| Box::new(reply(&first_key, finished.outcome, Source::Stored)));
            return Err(StateRefusal::ReplayedNonce { first });
        }
        // A read changes nothing: it writes no journal record, waits for no target lock and stores no result, so a repeat
        // (with a fresh nonce) is a fresh read. The nonce map still refuses the same order twice. A read with `replay: "first"`
        // takes the journal below instead, so every later delivery of its order answers its first answer.
        if key.action.outside_journal(order.input()) {
            let outcome = if (self.clock)().max(now_ms) >= order.expires_ms() {
                Outcome::failed(ORDER_EXPIRED)
            } else if key.action == Action::ExecutorJournalRead {
                self.read_journal(order.input())
            } else {
                self.runner.run(order)
            };
            return Ok(reply(&key, outcome, Source::Ran));
        }

        // The accept record is on file before the order waits for its target, so a reader of the journal sees
        // a pending order rather than no record.
        let seen = Record::Seen {
            nonce: order.nonce(),
            key: key.clone(),
            expires_ms: order.expires_ms(),
        };
        self.journal
            .append(&seen)
            .map_err(|_| StateRefusal::JournalWrite)?;

        let target_lock = {
            let mut targets = self.targets.lock().expect("target lock map poisoned");
            Arc::clone(targets.entry(order.target().clone()).or_default())
        };
        let _target = target_lock.lock().expect("target lock poisoned");

        if let Some(finished) = self.finished(&key) {
            return Ok(reply(&key, finished.outcome, Source::Stored));
        }
        let now_ms = (self.clock)().max(now_ms);
        let replay = key.action.replay(order.input());
        // A once-per-order action ran for this step, but its `done` record failed: settle that result, never run again.
        let unsettled = self.unsettled.lock().expect("unsettled map lock poisoned").get(&key).cloned();
        if let Some(outcome) = unsettled {
            self.finish(order.nonce(), &key, replay, &outcome, now_ms).map_err(|_| StateRefusal::JournalWrite)?;
            self.unsettled.lock().expect("unsettled map lock poisoned").remove(&key);
            return Ok(reply(&key, outcome, Source::Stored));
        }
        if now_ms >= order.expires_ms() {
            let outcome = Outcome::failed(ORDER_EXPIRED);
            let _ = self.finish(order.nonce(), &key, replay, &outcome, now_ms);
            return Ok(reply(&key, outcome, Source::Ran));
        }
        let mut input = order.input().clone();
        if matches!(key.action, Action::ConnAccessRevoke | Action::ConnGuestThreadRead | Action::ConnGuestThreadSend | Action::DatabaseSqlWrite | Action::GrafanaAdminPasswordRotate) {
            // None of these actions is replayed after its open record. Only the live verified order can open its envelope,
            // so the journal never holds a ciphertext beside the key that opens it.
            if let Some(input) = input.as_object_mut() {
                input.remove("sealed");
            }
        }
        let open = Record::Open {
            nonce: order.nonce(),
            key: key.clone(),
            expires_ms: order.expires_ms(),
            power_check: order.power_check(),
            input,
        };
        // An at-most-once action is spent once its open record is on disk, synced before it acts: recovery never runs it
        // again, even after a power loss. A once-per-order action's open record is synced too, so a recovery after a power
        // loss finds it and reads its note.
        let opened = if matches!(replay, Replay::Repeatable | Replay::First) {
            self.journal.append(&open)
        } else {
            self.journal.append_synced(&open)
        };
        opened.map_err(|_| StateRefusal::JournalWrite)?;
        let outcome = kept(replay, self.runner.run_noted(order, &|note| self.note(order, note)));
        // The action ran; a lost done record only means a repeat runs it again after a crash, which every
        // action allows, so the result still goes back.
        let written = self.finish(order.nonce(), &key, replay, &outcome, now_ms);
        if written.is_err() && replay == Replay::OncePerOrder {
            self.unsettled.lock().expect("unsettled map lock poisoned").insert(key.clone(), outcome.clone());
        }
        if answers_after_done(key.action, replay) {
            written.map_err(|_| StateRefusal::JournalWrite)?;
        }
        Ok(reply(&key, outcome, Source::Ran))
    }

    fn read_journal(&self, input: &serde_json::Value) -> Outcome {
        let Ok(query) = serde_json::from_value::<journal::Lookup>(input.clone()) else {
            return Outcome::failed("executor.journal_input_invalid");
        };
        if !query.valid() {
            return Outcome::failed("executor.journal_input_invalid");
        }
        let result = self.journal.lookup(query).unwrap_or_else(|_| serde_json::json!({"state": "unknown"}));
        Outcome::Output { stdout: result.to_string() }
    }

    /// Journals the note of an order that is running, synced to disk before it returns: the action acts only after it.
    fn note(&self, order: &VerifiedOrder, note: &serde_json::Value) -> Result<(), String> {
        let key = DoneKey { operation: order.operation().clone(), action: order.action(), target: order.target().clone() };
        self.journal
            .append_synced(&Record::Note { nonce: order.nonce(), key, note: note.clone() })
            .map_err(|error| error.to_string())
    }

    fn finished(&self, key: &DoneKey) -> Option<Finished> {
        self.done
            .lock()
            .expect("done map lock poisoned")
            .get(key)
            .cloned()
    }

    fn finish(
        &self,
        nonce: Nonce,
        key: &DoneKey,
        replay: Replay,
        outcome: &Outcome,
        now_ms: u64,
    ) -> Result<(), JournalError> {
        let record = Record::Done {
            nonce,
            key: key.clone(),
            outcome: outcome.clone(),
            at_ms: now_ms,
        };
        // A journaled read's answer is synced before it goes back, so a power loss never drops an answer that went out.
        let append = |record: &Record| if replay == Replay::First { self.journal.append_synced(record) } else { self.journal.append(record) };
        #[cfg(test)]
        let written = if self.fail_done.load(std::sync::atomic::Ordering::SeqCst) { Err(JournalError::WriterGone) } else { append(&record) };
        #[cfg(not(test))]
        let written = append(&record);
        // An at-most-once action keeps its result in memory even when the record is lost: it acted, so a resend answers the
        // result and never runs it again, and after a restart its synced open record ends it as interrupted.
        if !journal::ends_operation(outcome, key.action) || (answers_after_done(key.action, replay) && written.is_err() && replay != Replay::AtMostOnce) {
            return written;
        }
        let mut done = self.done.lock().expect("done map lock poisoned");
        done.retain(|_, finished| now_ms.saturating_sub(finished.at_ms) < DONE_RETENTION_MS);
        done.insert(
            key.clone(),
            Finished {
                outcome: outcome.clone(),
                at_ms: now_ms,
            },
        );
        written
    }
}

/// Whether a result goes back only once its `done` record is written: a fenced action's ([`Action::receipt_fenced`]), and a
/// journaled read's, whose every later delivery must answer the same.
fn answers_after_done(action: Action, replay: Replay) -> bool {
    action.receipt_fenced() || replay == Replay::First
}

/// The outcome the journal keeps: a journaled read's answer longer than [`MAX_FIRST_ANSWER_BYTES`] becomes
/// [`ANSWER_TOO_LARGE`], so its record stays bounded.
fn kept(replay: Replay, outcome: Outcome) -> Outcome {
    if replay == Replay::First && serde_json::to_vec(&outcome).map_or(true, |encoded| encoded.len() > MAX_FIRST_ANSWER_BYTES) {
        Outcome::failed(ANSWER_TOO_LARGE)
    } else {
        outcome
    }
}

/// Whether a result comes from this order's own run or from an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Ran,
    Stored,
}

fn reply(key: &DoneKey, outcome: Outcome, source: Source) -> Reply {
    let repeat = source == Source::Stored;
    Reply {
        operation: key.operation.clone(),
        action: key.action,
        target: key.target.clone(),
        outcome,
        repeat,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::action::Enabled;
    use crate::ids::NodeId;
    use crate::order::tests::{payload, pinned, sign, NOW};
    use crate::order::{check, Checks};

    #[derive(Debug, Default)]
    struct Counting(Arc<AtomicUsize>);

    impl Run for Counting {
        fn run(&self, _order: &VerifiedOrder) -> Outcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            Outcome::Done
        }
    }

    fn order(nonce: &str, operation: &str) -> VerifiedOrder {
        let mut p = payload();
        p["nonce"] = nonce.into();
        p["operation"] = operation.into();
        let keys = pinned(1);
        let enabled = Enabled::parse("proof").expect("valid");
        let node: NodeId = "7".parse().expect("id");
        check(
            &sign(1, &p),
            &Checks {
                keys: &keys,
                enabled: &enabled,
                node: &node,
            },
            NOW,
        )
        .expect("valid order")
    }

    const N1: &str = "00000000000000000000000000000001";
    const N2: &str = "00000000000000000000000000000002";
    const N3: &str = "00000000000000000000000000000003";

    fn fenced_discard(nonce: &str) -> VerifiedOrder {
        fenced_discard_at(nonce, NOW, NOW + 5000)
    }

    /// A removal's fenced `discard` on Instance 12, the fenced action that takes an Instance's target lock.
    fn fenced_discard_at(nonce: &str, now: u64, expiry: u64) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = "discard".into();
        fields["target"] = "12".into();
        fields["operation"] = "42:discard".into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = expiry.into();
        fields["input"] = serde_json::json!({"legacy": true});
        let keys = pinned(1);
        let enabled = Enabled::parse("power").expect("valid");
        let node = "7".parse().expect("id");
        crate::order::check_with_target(
            &sign(1, &fields),
            &Checks {
                keys: &keys,
                enabled: &enabled,
                node: &node,
            },
            now,
            |action, target| action == Action::Discard && target.as_str() == "12",
        )
        .expect("valid discard")
    }

    fn sync_order(action: &str, step: &str, nonce: &str, expiry: u64) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = action.into();
        fields["target"] = match action {
            "instance.fetch_branch" => "7:fetch-12",
            // A Route or DNS action targets its Node.
            "tls.ensure_csr" | "config.apply" | "file.ensure" | "conn.guest_session.issue" | "conn.session.issue"
            | "conn.pairing.issue" | "conn.guest_project.inspect" | "conn.guest_thread.send" | "conn.guest_thread.read" | "ufw.ensure_rule"
            | "database.sql.write" | "grafana.admin_password.rotate" => "7",
            _ => "12",
        }
        .into();
        fields["operation"] = format!("42:{step}").into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = expiry.into();
        fields["input"] = match action {
            "ufw.ensure_rule" => serde_json::json!({
                "action":"allow", "interface_in":"wg0", "source":"any", "destination":"192.0.2.1",
                "port":"any", "protocol":"any", "comment":"acme:members", "ensure":"absent"
            }),
            "conn.guest_thread.send" | "conn.guest_thread.read" => serde_json::json!({"sealed": "ciphertext-fixture", "incarnation": "witness.fixture"}),
            "database.sql.write" => serde_json::json!({"sealed": "ciphertext-fixture", "database": "witness.fixture"}),
            "grafana.admin_password.rotate" => serde_json::json!({"sealed": "ciphertext-fixture", "pending_sha256": "witness.fixture"}),
            _ => serde_json::json!({}),
        };
        let keys = pinned(1);
        let enabled = Enabled::parse("instance\nroute\ndns\nhost\nfirewall\n").expect("valid");
        let node = "7".parse().expect("id");
        crate::order::check_with_target(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW, |_, _| true)
            .expect("valid sync order")
    }

    #[test]
    fn a_copy_sync_step_that_expired_before_its_lock_runs_on_a_fresh_nonce_after_restart() {
        {
            let (action, step) = ("instance.fetch_branch", "fetch");
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            let expired = sync_order(action, step, N1, NOW + 5000);
            assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED));
            drop(executor);

            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            let fresh = executor.handle(&sync_order(action, step, N2, NOW + 5000), NOW).expect("fresh order acts");
            assert!(!fresh.repeat, "{action} {step}");
            let again = executor.handle(&sync_order(action, step, N3, NOW + 5000), NOW).expect("lost receipt");
            assert!(again.repeat, "{action} {step}: two sends, one execution");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action} {step}");
        }
    }

    #[test]
    fn a_withdrawal_step_that_expired_before_its_lock_runs_on_a_fresh_nonce_after_restart() {
        for (action, step) in [("config.apply", "dns-0"), ("config.apply", "withdraw-7")] {
            let order = |nonce: &str| {
                let mut fields = payload();
                fields["action"] = action.into();
                fields["target"] = "7".into();
                fields["operation"] = format!("42:{step}").into();
                fields["nonce"] = nonce.into();
                fields["expires_ms"] = (NOW + 5000).into();
                fields["input"] = serde_json::json!({});
                let keys = pinned(1);
                let enabled = Enabled::parse("host").expect("valid");
                let node = "7".parse().expect("id");
                crate::order::check(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW).expect("valid withdrawal order")
            };
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            let expired = order(N1);
            assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED));
            drop(executor);

            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            let fresh = executor.handle(&order(N2), NOW).expect("fresh order acts");
            assert!(!fresh.repeat, "{action}");
            let again = executor.handle(&order(N3), NOW).expect("lost receipt");
            assert!(again.repeat, "{action}: two sends, one execution");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
        }
    }


    /// Counts runs and answers one applied change, as an incus write does.
    struct Applying(Arc<AtomicUsize>);

    impl Run for Applying {
        fn run(&self, _order: &VerifiedOrder) -> Outcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            Outcome::Applied { changes: 1 }
        }
    }

    /// The incus writes a receipt-bound removal composes (ADR 0271 row 3, G1).
    const INCUS_WRITES: [&str; 3] = ["incus.acl.ensure", "incus.device.ensure", "incus.volume.ensure"];

    /// A signed incus order for the Node.
    fn incus_order(action: &str, nonce: &str) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = action.into();
        fields["target"] = "7".into();
        fields["operation"] = "42:remove".into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = (NOW + 5000).into();
        fields["input"] = serde_json::json!({});
        let keys = pinned(1);
        let enabled = Enabled::parse("incus").expect("valid");
        let node = "7".parse().expect("id");
        check(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW).expect("valid incus order")
    }

    #[test]
    fn an_incus_write_that_expired_before_its_lock_settles_nothing_and_a_resend_acts_live_and_after_restart() {
        for action in INCUS_WRITES {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Applying(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            let expired = incus_order(action, N1);
            assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED), "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 0, "{action}: the expired order never acted");
            // A resend under the same step with a fresh nonce acts: the expiry is not the step's result.
            let fresh = executor.handle(&incus_order(action, N2), NOW).expect("fresh order acts");
            assert!(!fresh.repeat && fresh.outcome == Outcome::Applied { changes: 1 }, "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
            drop(executor);

            // The same after a restart: the journaled expiry settles nothing.
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Applying(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED), "{action}");
            drop(executor);
            let (executor, _) = Executor::start(&path, Applying(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            assert!(!executor.handle(&incus_order(action, N2), NOW).expect("fresh order acts").repeat, "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
        }
    }

    #[test]
    fn an_incus_write_whose_receipt_was_dropped_replays_its_first_answer_live_and_after_restart() {
        for action in INCUS_WRITES {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Applying(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            assert!(!executor.handle(&incus_order(action, N1), NOW).expect("acts").repeat, "{action}");
            // The receipt is lost: the resend of the same step, a fresh nonce, gets the first answer and acts no more.
            let resend = executor.handle(&incus_order(action, N2), NOW).expect("resend");
            assert!(resend.repeat && resend.outcome == Outcome::Applied { changes: 1 }, "{action}");
            drop(executor);
            let (executor, _) = Executor::start(&path, Applying(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            let resend = executor.handle(&incus_order(action, N3), NOW).expect("resend after restart");
            assert!(resend.repeat && resend.outcome == Outcome::Applied { changes: 1 }, "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}: one execution");
        }
    }

    #[test]
    fn an_incus_write_answers_only_after_its_done_record_is_written() {
        for action in INCUS_WRITES {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Applying(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            // Only the done append fails: the action ran, and no answer goes back without its record.
            executor.fail_done.store(true, Ordering::SeqCst);
            assert_eq!(executor.handle(&incus_order(action, N1), NOW), Err(StateRefusal::JournalWrite), "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
            executor.fail_done.store(false, Ordering::SeqCst);
            // An answer that goes back has its done record on file already.
            let answered = executor.handle(&incus_order(action, N2), NOW).expect("answers");
            assert_eq!(answered.outcome, Outcome::Applied { changes: 1 }, "{action}");
            let operation: OperationId = "42:remove".parse().expect("id");
            let done = journal_records(&path).into_iter().any(|record| {
                matches!(record, Record::Done { nonce, key, outcome: Outcome::Applied { changes: 1 }, .. }
                    if nonce.to_string() == N2 && key.operation == operation && key.action.name() == action)
            });
            assert!(done, "{action}: the done record precedes the answer");
        }
    }

    /// A signed host action for the Node.
    fn unit_order(action: &str, nonce: &str, operation: &str) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = action.into();
        fields["target"] = "7".into();
        fields["operation"] = operation.into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = (NOW + 5000).into();
        fields["input"] = serde_json::json!({"unit": "web.service", "budget_ms": 1000});
        let keys = pinned(1);
        let enabled = Enabled::parse("host").expect("valid");
        let node = "7".parse().expect("id");
        check(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW).expect("valid host order")
    }

    #[test]
    fn at_most_once_host_actions_whose_done_record_is_lost_never_run_again() {
        for action in ["database.sql.write", "systemd.unit.restart", "systemd.unit.signal"] {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            // Only the done append fails: the open record is on file, the action ran, and its receipt cannot be recorded.
            executor.fail_done.store(true, Ordering::SeqCst);
            assert_eq!(executor.handle(&unit_order(action, N1, "42:restart"), NOW), Err(StateRefusal::JournalWrite), "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
            // A resend with a fresh nonce answers the result the action had and never runs it again.
            let resend = executor.handle(&unit_order(action, N2, "42:restart"), NOW).expect("resend");
            assert!(resend.repeat && resend.outcome == Outcome::Done, "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}: one execution");
            drop(executor);
            // After a restart the journal still holds no done record: the synced open record ends the order as interrupted.
            let (executor, recovered) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            assert_eq!(recovered.len(), 1, "{action}");
            assert_eq!(recovered[0].outcome, Outcome::failed(RUN_INTERRUPTED), "{action}");
            assert!(executor.handle(&unit_order(action, N3, "42:restart"), NOW).expect("resend").repeat, "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
        }
    }

    /// Counts runs, and checks that the order's open record is on file before the action acts.
    struct OpenFirst(Arc<AtomicUsize>, std::path::PathBuf);

    impl Run for OpenFirst {
        fn run(&self, order: &VerifiedOrder) -> Outcome {
            let opened = journal::read(&self.1).expect("journal").into_iter()
                .any(|record| matches!(record, Record::Open { nonce, .. } if nonce == order.nonce()));
            assert!(opened, "the open record is written before the action acts");
            self.0.fetch_add(1, Ordering::SeqCst);
            Outcome::Done
        }
    }

    #[test]
    fn a_unit_restart_or_signal_is_spent_on_disk_before_it_acts_and_a_seen_record_alone_never_runs_it() {
        for action in ["systemd.unit.restart", "systemd.unit.signal"] {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, OpenFirst(Arc::clone(&runs), path.clone()), || NOW, |_| {}).expect("start");
            assert!(!executor.handle(&unit_order(action, N1, "42:restart"), NOW).expect("acts").repeat);
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
            drop(executor);

            // A journal in which only the accept record survived: the order never reached its synced open record, so it never
            // acted, and recovery does not run it.
            let seen_only = directory.path().join("seen-only");
            let accepted = unit_order(action, N2, "43:restart");
            let key = DoneKey { operation: accepted.operation().clone(), action: accepted.action(), target: accepted.target().clone() };
            let record = Record::Seen { nonce: accepted.nonce(), key, expires_ms: accepted.expires_ms() };
            std::fs::write(&seen_only, format!("{}\n", serde_json::to_string(&record).expect("json"))).expect("journal");
            let ran = Arc::new(AtomicUsize::new(0));
            let (_, recovered) = Executor::start(&seen_only, Counting(Arc::clone(&ran)), || NOW, |_| {}).expect("recover");
            assert!(recovered.is_empty(), "{action}");
            assert_eq!(ran.load(Ordering::SeqCst), 0, "{action}: recovery never runs it");
        }
    }

    #[test]
    fn a_unit_restart_or_signal_acts_at_most_once_per_order_across_resends_and_a_restart() {
        for action in ["systemd.unit.restart", "systemd.unit.signal"] {
            let order = |nonce: &str, operation: &str| unit_order(action, nonce, operation);
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            assert!(!executor.handle(&order(N1, "42:restart"), NOW).expect("acts").repeat);
            let again = executor.handle(&order(N2, "42:restart"), NOW).expect("resend");
            assert!(again.repeat && again.outcome == Outcome::Done, "{action}: a resend answers the recorded result");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
            drop(executor);

            // The executor stopped after the open record of another order and before its done record: it may have acted.
            let open = order(N3, "43:restart");
            let key = DoneKey { operation: open.operation().clone(), action: open.action(), target: open.target().clone() };
            let record = Record::Open { nonce: open.nonce(), key: key.clone(), expires_ms: open.expires_ms(), power_check: crate::order::PowerCheck::Default, input: open.input().clone() };
            let mut journal = std::fs::read_to_string(&path).expect("journal");
            journal.push_str(&serde_json::to_string(&record).expect("json"));
            journal.push('\n');
            std::fs::write(&path, journal).expect("journal");
            let (executor, recovered) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("recover");
            assert_eq!(recovered, vec![Recovered { key, outcome: Outcome::failed(RUN_INTERRUPTED) }], "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}: recovery never acts again");
            let resend = executor.handle(&order("00000000000000000000000000000004", "43:restart"), NOW).expect("resend");
            assert!(resend.repeat && resend.outcome == Outcome::failed(RUN_INTERRUPTED), "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action}");
        }
    }

    #[test]
    fn a_route_step_that_expired_before_its_lock_runs_once_on_a_fresh_nonce_after_restart() {
        for (action, step) in [("tls.ensure_csr", "csr-0"), ("config.apply", "site-3-caddy"), ("file.ensure", "dnsunlink-0-records")] {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            let expired = sync_order(action, step, N1, NOW + 5000);
            assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED));
            drop(executor);

            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            let fresh = executor.handle(&sync_order(action, step, N2, NOW + 5000), NOW).expect("fresh order acts");
            assert!(!fresh.repeat, "{action} {step}");
            let again = executor.handle(&sync_order(action, step, N3, NOW + 5000), NOW).expect("lost receipt");
            assert!(again.repeat, "{action} {step}: two sends, one execution");
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{action} {step}");
        }
    }

    #[test]
    fn a_ufw_rule_step_is_fenced_an_early_expiry_settles_nothing_and_its_result_waits_for_its_done_record() {
        let directory = tempfile::tempdir().expect("scratch");
        let path = directory.path().join("journal");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
        let expired = sync_order("ufw.ensure_rule", "remove-rule-0", N1, NOW + 5000);
        assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        drop(executor);

        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
        // The done record fails: the result does not go back, so the Gateway's step stays fenced and resends.
        executor.fail_done.store(true, Ordering::SeqCst);
        let unsettled = executor.handle(&sync_order("ufw.ensure_rule", "remove-rule-0", N2, NOW + 5000), NOW);
        assert!(matches!(unsettled, Err(StateRefusal::JournalWrite)));
        executor.fail_done.store(false, Ordering::SeqCst);
        let resent = executor.handle(&sync_order("ufw.ensure_rule", "remove-rule-0", N3, NOW + 5000), NOW).expect("resend acts");
        assert!(!resent.repeat, "a rule converges again: a repeat changes nothing");
        let again = executor.handle(&sync_order("ufw.ensure_rule", "remove-rule-0", "00000000000000000000000000000004", NOW + 5000), NOW).expect("lost receipt");
        assert!(again.repeat, "a lost receipt gets the recorded result");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn only_fenced_actions_keep_an_expiry_out_of_the_journal() {
        // One line per action, sorted: the Route actions and the host primitives that change a resource are fenced, and the
        // read-only probe and reads are not.
        let fenced = |action: Action| action.receipt_fenced() && !action.read_only();
        let reads = |action: Action| action.read_only() && !action.receipt_fenced();
        assert!(fenced(Action::AccountEnsure), "AccountEnsure is fenced");
        assert!(fenced(Action::CaTrustEnsure), "CaTrustEnsure is fenced");
        assert!(fenced(Action::ConfigApply), "ConfigApply is fenced");
        assert!(fenced(Action::Discard), "Discard is fenced");
        assert!(fenced(Action::DockerContainerEnsure), "DockerContainerEnsure is fenced");
        assert!(fenced(Action::DockerContainerRestart), "DockerContainerRestart is fenced");
        assert!(fenced(Action::DotenvEnsure), "DotenvEnsure is fenced");
        assert!(fenced(Action::FileEnsure), "FileEnsure is fenced");
        assert!(fenced(Action::FileLineEnsure), "FileLineEnsure is fenced");
        assert!(fenced(Action::GitBundleEnsure), "GitBundleEnsure is fenced");
        assert!(fenced(Action::GitCheckout), "GitCheckout is fenced");
        assert!(fenced(Action::GitFetch), "GitFetch is fenced");
        assert!(fenced(Action::GitRefEnsure), "GitRefEnsure is fenced");
        assert!(fenced(Action::HostnameEnsure), "HostnameEnsure is fenced");
        assert!(fenced(Action::IncusAclEnsure), "IncusAclEnsure is fenced");
        assert!(fenced(Action::IncusConfigEnsure), "IncusConfigEnsure is fenced");
        assert!(fenced(Action::IncusDeviceEnsure), "IncusDeviceEnsure is fenced");
        assert!(fenced(Action::IncusInstanceEnsure), "IncusInstanceEnsure is fenced");
        assert!(fenced(Action::IncusNetworkEnsure), "IncusNetworkEnsure is fenced");
        assert!(fenced(Action::IncusProfileEnsure), "IncusProfileEnsure is fenced");
        assert!(fenced(Action::IncusProjectEnsure), "IncusProjectEnsure is fenced");
        assert!(fenced(Action::IncusSnapshotEnsure), "IncusSnapshotEnsure is fenced");
        assert!(fenced(Action::IncusSnapshotRename), "IncusSnapshotRename is fenced");
        assert!(fenced(Action::IncusVolumeEnsure), "IncusVolumeEnsure is fenced");
        assert!(fenced(Action::IncusVolumeSnapshotEnsure), "IncusVolumeSnapshotEnsure is fenced");
        assert!(fenced(Action::InstanceFetchBranch), "InstanceFetchBranch is fenced");
        assert!(fenced(Action::JsonEnsure), "JsonEnsure is fenced");
        assert!(fenced(Action::PosixAclEnsure), "PosixAclEnsure is fenced");
        assert!(fenced(Action::SystemdUnitEnsure), "SystemdUnitEnsure is fenced");
        assert!(fenced(Action::SystemdUnitRestart), "SystemdUnitRestart is fenced");
        assert!(fenced(Action::SystemdUnitSignal), "SystemdUnitSignal is fenced");
        assert!(fenced(Action::TlsEnsureCsr), "TlsEnsureCsr is fenced");
        assert!(fenced(Action::UfwEnsureRule), "UfwEnsureRule is fenced");
        assert!(!Action::Sleep.receipt_fenced() && !Action::InstanceCheckout.receipt_fenced());
        assert!(reads(Action::AccountRead), "AccountRead reads only");
        assert!(reads(Action::DockerContainerRead), "DockerContainerRead reads only");
        assert!(reads(Action::FileRead), "FileRead reads only");
        assert!(reads(Action::GitHistoryRead), "GitHistoryRead reads only");
        assert!(reads(Action::GitWorktreeRead), "GitWorktreeRead reads only");
        assert!(reads(Action::HttpProbe), "HttpProbe reads only");
        assert!(reads(Action::IncusAclRead), "IncusAclRead reads only");
        assert!(reads(Action::IncusInstanceRead), "IncusInstanceRead reads only");
        assert!(reads(Action::IncusProfileRead), "IncusProfileRead reads only");
        assert!(reads(Action::IncusProjectRead), "IncusProjectRead reads only");
        assert!(reads(Action::IncusVolumeList), "IncusVolumeList reads only");
        assert!(reads(Action::IncusPoolRead), "IncusPoolRead reads only");
        assert!(reads(Action::IncusVolumeRead), "IncusVolumeRead reads only");
        assert!(reads(Action::InstanceWorkRead), "InstanceWorkRead reads only");
        assert!(reads(Action::UfwRuleList), "UfwRuleList reads only");
    }

    /// A signed `discard` of Instance 12, as a receipt-bound removal sends it: with `legacy: true`.
    fn discard_order(nonce: &str, expiry: u64) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = "discard".into();
        fields["target"] = "12".into();
        fields["operation"] = "42:discard".into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = expiry.into();
        fields["input"] = serde_json::json!({"legacy": true});
        let keys = pinned(1);
        let enabled = Enabled::parse("power").expect("valid");
        let node = "7".parse().expect("id");
        crate::order::check_with_target(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW, |action, target| {
            action == Action::Discard && target.as_str() == "12"
        })
        .expect("valid discard")
    }

    #[test]
    fn a_discard_that_expired_before_its_lock_runs_on_a_fresh_nonce_after_restart_and_repeats_after_a_lost_receipt() {
        let directory = tempfile::tempdir().expect("scratch");
        let path = directory.path().join("journal");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
        let expired = discard_order(N1, NOW + 5000);
        assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED));
        assert_eq!(runs.load(Ordering::SeqCst), 0, "an expired discard never acts");
        // The expiry settles nothing: a fresh nonce of the same step acts, before and after a restart.
        drop(executor);
        let (executor, recovered) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
        assert_eq!(recovered, vec![]);
        let fresh = executor.handle(&discard_order(N2, NOW + 5000), NOW).expect("fresh order acts");
        assert!(!fresh.repeat && fresh.outcome == Outcome::Done);
        // A resend after a lost receipt answers the stored result and never discards again, also after a restart.
        let again = executor.handle(&discard_order(N3, NOW + 5000), NOW).expect("lost receipt");
        assert!(again.repeat && again.outcome == Outcome::Done, "two sends, one execution");
        drop(executor);
        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
        let stored = executor.handle(&discard_order("00000000000000000000000000000004", NOW + 5000), NOW).expect("stored result");
        assert!(stored.repeat && stored.outcome == Outcome::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_discard_answers_only_after_its_done_record_so_a_dropped_receipt_is_never_a_stored_result() {
        let directory = tempfile::tempdir().expect("scratch");
        let path = directory.path().join("journal");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
        // The done record cannot be written: no answer goes back, and nothing settles the step.
        executor.fail_done.store(true, Ordering::SeqCst);
        assert_eq!(executor.handle(&discard_order(N1, NOW + 5000), NOW), Err(StateRefusal::JournalWrite));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        executor.fail_done.store(false, Ordering::SeqCst);
        // A resend runs the discard again, which a discard allows, and its answer goes back after its done record.
        let resend = executor.handle(&discard_order(N2, NOW + 5000), NOW).expect("resend");
        assert!(!resend.repeat && resend.outcome == Outcome::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(records(&path).iter().any(|record| matches!(record, Record::Done { nonce, .. } if nonce.to_string() == N2)));
    }

    #[test]
    fn a_fenced_expired_order_does_not_settle_a_fresh_nonce_even_after_restart() {
        let directory = tempfile::tempdir().expect("scratch");
        let path = directory.path().join("journal");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
        let expired = fenced_discard(N1);
        let reply = executor.handle(&expired, expired.expires_ms()).expect("expires waiting for the lock");
        assert_eq!(reply.outcome, Outcome::failed(ORDER_EXPIRED));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        drop(executor);

        let (executor, recovered) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
        assert_eq!(recovered, vec![]);
        let reply = executor.handle(&fenced_discard(N2), NOW).expect("fresh order can act");
        assert_eq!(reply.outcome, Outcome::Done);
        assert!(!reply.repeat);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_fenced_repeat_after_a_lost_receipt_waits_for_its_target_recovery() {
        let directory = tempfile::tempdir().expect("scratch");
        let path = directory.path().join("journal");
        let first = fenced_discard(N1);
        let key = DoneKey { operation: first.operation().clone(), action: first.action(), target: first.target().clone() };
        let open = Record::Open { nonce: first.nonce(), key, expires_ms: first.expires_ms(), power_check: crate::order::PowerCheck::Default,
            input: first.input().clone() };
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&open).expect("record"))).expect("journal before crash");
        let runs = Arc::new(AtomicUsize::new(0));
        let (started, on_start) = std::sync::mpsc::channel();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let runner = Gated { runs: Arc::clone(&runs), started: Mutex::new(started), gate: Arc::clone(&gate) };
        let (executor, pending) = Executor::open(&path, runner, || NOW, |_| {}).expect("open");
        let fresh = fenced_discard(N2);
        std::thread::scope(|scope| {
            let recovery = scope.spawn(|| executor.recover(pending, || {}));
            on_start.recv().expect("recovery holds the Instance lock");
            let repeated = scope.spawn(|| executor.handle(&fresh, NOW));
            let accepted = (0..100).any(|_| {
                if records(&path).iter().any(|record| matches!(record, Record::Seen { nonce, .. } if nonce.to_string() == N2)) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            });
            let held_runs = runs.load(Ordering::SeqCst);
            let (open, opened) = &*gate;
            *open.lock().expect("gate") = true;
            opened.notify_all();
            assert!(accepted, "fresh nonce was recorded while recovery held the lock");
            assert_eq!(held_runs, 1, "the repeat did not enter the runner while recovery was active");
            assert_eq!(recovery.join().expect("thread").expect("recovers")[0].outcome, Outcome::Done);
            let reply = repeated.join().expect("thread").expect("repeat");
            assert!(reply.repeat);
            assert_eq!(reply.outcome, Outcome::Done);
        });
        drop(executor);
        let (executor, recovered) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart after stored result");
        assert_eq!(recovered, vec![]);
        let reply = executor.handle(&fenced_discard(N3), NOW).expect("replay stored receipt");
        assert!(reply.repeat);
        assert_eq!(reply.outcome, Outcome::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_fenced_step_repeats_a_journaled_terminal_refusal_with_its_detail_after_restart() {
        const REPLAY: u64 = NOW + DONE_RETENTION_MS - 1;
        struct DiscardFailed;
        impl Run for DiscardFailed {
            fn run(&self, _order: &VerifiedOrder) -> Outcome {
                Outcome::Failed {
                    code: "instance.power_discard_failed".to_owned(),
                    detail: Some("The legacy helper did not answer discarded.".to_owned()),
                    runtime_state: None,
                }
            }
        }

        let directory = tempfile::tempdir().expect("scratch");
        let path = directory.path().join("journal");
        let (executor, _) = Executor::start(&path, DiscardFailed, || NOW, |_| {}).expect("start");
        let first = executor
            .handle(&fenced_discard(N1), NOW)
            .expect("terminal refusal");
        drop(executor);

        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, recovered) =
            Executor::start(&path, Counting(Arc::clone(&runs)), || REPLAY, |_| {})
                .expect("restart");
        assert_eq!(recovered, vec![]);
        let repeat = executor
            .handle(&fenced_discard_at(N2, REPLAY, REPLAY + 1), REPLAY)
            .expect("repeat stored refusal");
        assert!(repeat.repeat);
        assert_eq!(repeat.outcome, first.outcome);
        assert_eq!(repeat.operation.as_str(), "42:discard");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    fn read_order(nonce: &str, expiry: u64) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = "instance.work_read".into();
        fields["target"] = "12".into();
        fields["operation"] = "read:12".into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = expiry.into();
        let keys = pinned(1);
        let enabled = Enabled::parse("instance").expect("valid");
        let node = "7".parse().expect("id");
        crate::order::check_with_target(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW, |_, target| {
            target.as_str() == "12"
        })
        .expect("valid read")
    }

    #[test]
    fn a_read_runs_every_time_outside_the_journal_and_the_target_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
        // A discard of the same target holds its lock; the read does not wait for it.
        let lock = {
            let mut targets = executor.targets.lock().expect("targets");
            Arc::clone(targets.entry("12".parse().expect("target")).or_default())
        };
        let held = lock.lock().expect("target lock");
        let first = executor.handle(&read_order(N1, NOW + 4000), NOW).expect("reads");
        let second = executor.handle(&read_order(N2, NOW + 4000), NOW).expect("reads again");
        drop(held);
        assert!(!first.repeat && !second.repeat, "a lost reply is read again, never repeated from a record");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(matches!(executor.handle(&read_order(N1, NOW + 4000), NOW), Err(StateRefusal::ReplayedNonce { first: None })));
        assert_eq!(executor.handle(&read_order(N3, NOW + 1), NOW + 1).expect("expired").outcome, Outcome::failed(ORDER_EXPIRED));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        drop(executor);
        assert!(records(&path).is_empty(), "a read writes no journal record");
    }

    #[test]
    fn an_order_runs_once_and_a_repeat_returns_the_first_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(
            &dir.path().join("j"),
            Counting(Arc::clone(&runs)),
            || NOW,
            |_| {},
        )
        .expect("start");
        let first = executor.handle(&order(N1, "op-1"), NOW).expect("runs");
        assert!(!first.repeat);
        let second = executor.handle(&order(N2, "op-1"), NOW).expect("repeat");
        assert!(second.repeat);
        assert_eq!(second.outcome, Outcome::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_replayed_nonce_refuses_with_the_first_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, _) = Executor::start(
            &dir.path().join("j"),
            Counting(Arc::clone(&runs)),
            || NOW,
            |_| {},
        )
        .expect("start");
        executor.handle(&order(N1, "op-1"), NOW).expect("runs");
        // A replay after the original completed carries the stored first result; the action does not run again.
        let Err(StateRefusal::ReplayedNonce { first: Some(first) }) =
            executor.handle(&order(N1, "op-1"), NOW)
        else {
            panic!("replay must refuse with the first result");
        };
        assert_eq!(first.operation.as_str(), "op-1");
        assert_eq!(first.outcome, Outcome::Done);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_interrupted_conn_issue_is_never_run_again_and_its_repeat_answers_the_refusal() {
        for action in [
            "conn.guest_session.issue", "conn.session.issue", "conn.pairing.issue", "conn.guest_project.inspect",
            "conn.guest_thread.send", "conn.guest_thread.read",
        ] {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let first = sync_order(action, "t3", N1, NOW + 5000);
            let key = DoneKey { operation: first.operation().clone(), action: first.action(), target: first.target().clone() };
            let seen = Record::Seen { nonce: first.nonce(), key: key.clone(), expires_ms: first.expires_ms() };
            let open = Record::Open { nonce: first.nonce(), key, expires_ms: first.expires_ms(), power_check: crate::order::PowerCheck::Default,
                input: first.input().clone() };
            let lines = [&seen, &open].map(|record| serde_json::to_string(record).expect("record")).join("\n");
            std::fs::write(&path, format!("{lines}\n")).expect("journal before crash");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, recovered) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("restart");
            assert_eq!(recovered.len(), 1, "{action}");
            assert_eq!(recovered[0].outcome, Outcome::failed(ISSUE_OUTCOME_UNKNOWN), "{action}");
            let reply = executor.handle(&sync_order(action, "t3", N2, NOW + 5000), NOW).expect("repeat");
            assert!(reply.repeat, "{action}");
            assert_eq!(reply.outcome, Outcome::failed(ISSUE_OUTCOME_UNKNOWN), "{action}");
            assert_eq!(runs.load(Ordering::SeqCst), 0, "{action}: nothing is issued again");
        }
    }

    #[test]
    fn journal_omits_the_sealed_envelope_and_keeps_the_first_result() {
        for action in ["conn.guest_thread.send", "conn.guest_thread.read", "database.sql.write", "grafana.admin_password.rotate"] {
            let directory = tempfile::tempdir().expect("scratch");
            let path = directory.path().join("journal");
            let runs = Arc::new(AtomicUsize::new(0));
            let (executor, _) = Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
            assert_eq!(executor.handle(&sync_order(action, "handoff", N1, NOW + 5000), NOW).expect("run").outcome, Outcome::Done);
            let replay = executor.handle(&sync_order(action, "handoff", N2, NOW + 5000), NOW).expect("stored answer");
            assert!(replay.repeat);
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            let journal = std::fs::read_to_string(&path).expect("journal");
            assert!(journal.contains("witness.fixture"));
            assert!(!journal.contains("ciphertext-fixture"));
        }
    }

    #[test]
    fn a_replayed_nonce_refuses_after_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        {
            let (executor, _) =
                Executor::start(&path, Counting::default(), || NOW, |_| {}).expect("start");
            executor.handle(&order(N1, "op-1"), NOW).expect("runs");
        }
        let (executor, recovered) =
            Executor::start(&path, Counting::default(), || NOW + 1, |_| {}).expect("restart");
        assert_eq!(recovered, vec![]);
        assert!(matches!(
            executor.handle(&order(N1, "op-1"), NOW + 1),
            Err(StateRefusal::ReplayedNonce { first: Some(_) })
        ));
        assert!(
            executor
                .handle(&order(N2, "op-1"), NOW + 1)
                .expect("repeat")
                .repeat
        );
    }

    #[test]
    fn start_up_finishes_an_open_order_and_a_repeat_returns_its_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let open = order(N1, "op-crash");
        let key = DoneKey {
            operation: open.operation().clone(),
            action: open.action(),
            target: open.target().clone(),
        };
        // A crash after the open record and before the done record leaves exactly this journal.
        let record = Record::Open {
            nonce: open.nonce(),
            key: key.clone(),
            expires_ms: open.expires_ms(),
            power_check: crate::order::PowerCheck::Default,
            input: serde_json::Value::Null,
        };
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&record).expect("json")),
        )
        .expect("journal");

        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, recovered) =
            Executor::start(&path, Counting(Arc::clone(&runs)), || NOW + 60_000, |_| {})
                .expect("recover");
        assert_eq!(
            recovered,
            vec![Recovered {
                key,
                outcome: Outcome::Done
            }]
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(matches!(
            executor.handle(&order(N1, "op-crash"), NOW),
            Err(StateRefusal::ReplayedNonce { first: Some(_) })
        ));
        assert!(
            executor
                .handle(&order(N2, "op-crash"), NOW)
                .expect("repeat")
                .repeat
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let (_, again) =
            Executor::start(&path, Counting(Arc::clone(&runs)), || NOW + 60_000, |_| {})
                .expect("second start");
        assert_eq!(
            again,
            vec![],
            "a finished order is not repeated at the next start"
        );
    }

    /// Records the input each run receives.
    #[derive(Debug, Default)]
    struct Inputs(Arc<std::sync::Mutex<Vec<serde_json::Value>>>);

    impl Run for Inputs {
        fn run(&self, order: &VerifiedOrder) -> Outcome {
            self.0.lock().expect("inputs lock").push(order.input().clone());
            Outcome::Done
        }
    }

    #[test]
    fn start_up_runs_an_open_order_with_its_recorded_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let open = order(N1, "op-input");
        let record = Record::Open {
            nonce: open.nonce(),
            key: DoneKey { operation: open.operation().clone(), action: open.action(), target: open.target().clone() },
            expires_ms: open.expires_ms(),
            power_check: crate::order::PowerCheck::Default,
            input: serde_json::json!({"path": "/etc/example", "mode": "0644"}),
        };
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&record).expect("json"))).expect("journal");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (_, recovered) = Executor::start(&path, Inputs(Arc::clone(&seen)), || NOW + 60_000, |_| {}).expect("recover");
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            *seen.lock().expect("inputs lock"),
            vec![serde_json::json!({"path": "/etc/example", "mode": "0644"})]
        );
    }

    /// The records of the journal file at `path`, parsed.
    fn journal_records(path: &Path) -> Vec<Record> {
        std::fs::read_to_string(path)
            .expect("journal")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("a record"))
            .collect()
    }

    /// The parsed JSON output of an outcome that carries one.
    fn output(outcome: &Outcome) -> serde_json::Value {
        match outcome {
            Outcome::Output { stdout } => serde_json::from_str(stdout).expect("JSON output"),
            other => panic!("no output: {other:?}"),
        }
    }

    /// One run's Operation and the note it found.
    type Noted = (String, Option<serde_json::Value>);

    /// Records each run's Operation and the note it found, and journals a note when it found none.
    #[derive(Debug, Default)]
    struct Noting(Arc<std::sync::Mutex<Vec<Noted>>>);

    impl Run for Noting {
        fn run(&self, _order: &VerifiedOrder) -> Outcome {
            Outcome::Done
        }
        fn run_noted(&self, order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
            let operation = order.operation().to_string();
            self.0.lock().expect("notes lock").push((operation.clone(), order.note().cloned()));
            if order.note().is_none() {
                note(&serde_json::json!({"operation": operation})).expect("the note is journaled");
            }
            Outcome::Done
        }
    }

    #[test]
    fn each_operation_reference_keeps_its_own_note_through_a_crash_and_a_compaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        // References that a mapping of `:` to `-` would have merged, and `_` and `.` that a file name could not hold.
        let operations = ["3730:rotate_worker.a", "3730:rotate:api", "3730:rotate-api"];
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let (executor, _) = Executor::start(&path, Noting(Arc::clone(&seen)), || NOW, |_| {}).expect("start");
            for (nonce, operation) in [N1, N2, N3].into_iter().zip(operations) {
                executor.handle(&order(nonce, operation), NOW).expect("runs");
            }
        }
        // A crash after each note and before each done record: the journal keeps the open records and their notes.
        let crashed: Vec<Record> = journal_records(&path).into_iter().filter(|record| !matches!(record, Record::Done { .. })).collect();
        assert_eq!(crashed.iter().filter(|record| matches!(record, Record::Note { .. })).count(), 3);
        // A compaction keeps every note with its open order.
        let compacted = Live::from_records(Live::from_records(crashed).records());
        let lines: Vec<String> = compacted.records().iter().map(|record| serde_json::to_string(record).expect("json")).collect();
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("journal");
        seen.lock().expect("notes lock").clear();
        let (_, recovered) = Executor::start(&path, Noting(Arc::clone(&seen)), || NOW + 1000, |_| {}).expect("recover");
        assert_eq!(recovered.len(), 3);
        let mut found = seen.lock().expect("notes lock").clone();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected: Vec<Noted> = operations
            .iter()
            .map(|operation| ((*operation).to_owned(), Some(serde_json::json!({"operation": operation}))))
            .collect();
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(found, expected, "each recovered order reads its own note, and no other");
    }

    /// A signed `systemd.unit.restart` order with `parity`, for the Node.
    fn parity_unit_order(nonce: &str, operation: &str) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = "systemd.unit.restart".into();
        fields["target"] = "7".into();
        fields["operation"] = operation.into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = (NOW + 5000).into();
        fields["input"] = serde_json::json!({"unit": "web.service", "budget_ms": 1000, "parity": true, "enabled": true, "expect_invocation": "", "call_ms": 1000, "polls": 1, "poll_ms": 1});
        let keys = pinned(1);
        let enabled = Enabled::parse("host").expect("valid");
        let node = "7".parse().expect("id");
        check(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW).expect("valid host order")
    }

    #[test]
    fn a_parity_unit_restart_is_once_per_order_and_its_recovery_reads_its_note() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let (executor, _) = Executor::start(&path, Noting(Arc::clone(&seen)), || NOW, |_| {}).expect("start");
            executor.handle(&parity_unit_order(N1, "42:restart"), NOW).expect("runs");
            executor.handle(&unit_order("systemd.unit.restart", N2, "43:restart"), NOW).expect("runs");
        }
        // A crash after each note and before each done record.
        let crashed: Vec<String> = journal_records(&path)
            .into_iter()
            .filter(|record| !matches!(record, Record::Done { .. }))
            .map(|record| serde_json::to_string(&record).expect("json"))
            .collect();
        std::fs::write(&path, format!("{}\n", crashed.join("\n"))).expect("journal");
        seen.lock().expect("notes lock").clear();
        let (_, mut recovered) = Executor::start(&path, Noting(Arc::clone(&seen)), || NOW + 1000, |_| {}).expect("recover");
        recovered.sort_by_key(|order| order.key.operation.to_string());
        // The parity order runs again with the note it journaled; the plain one stays at most once and never runs again.
        assert_eq!(recovered.iter().map(|order| order.outcome.clone()).collect::<Vec<_>>(), vec![Outcome::Done, Outcome::failed(RUN_INTERRUPTED)]);
        assert_eq!(*seen.lock().expect("notes lock"), vec![("42:restart".to_owned(), Some(serde_json::json!({"operation": "42:restart"})))]);
    }

    fn restart_order(nonce: &str, operation: &str) -> VerifiedOrder {
        let mut p = payload();
        p["action"] = "docker.container.restart".into();
        p["target"] = "7".into();
        p["nonce"] = nonce.into();
        p["operation"] = operation.into();
        p["input"] = serde_json::json!({"name": "web-1", "timeout_seconds": 5});
        let keys = pinned(1);
        let enabled = Enabled::parse("docker").expect("valid");
        let node: NodeId = "7".parse().expect("id");
        check(&sign(1, &p), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW).expect("valid order")
    }

    /// One restart run: whether it was recovered, the note it found, and whether its own note was on disk.
    type RestartRun = (bool, Option<serde_json::Value>, bool);

    /// A restart: what each run found, and whether its note was in the journal file once `note` returned.
    #[derive(Debug, Default)]
    struct Restarting {
        path: std::path::PathBuf,
        runs: Arc<std::sync::Mutex<Vec<RestartRun>>>,
    }

    impl Run for Restarting {
        fn run(&self, _order: &VerifiedOrder) -> Outcome {
            Outcome::failed("no journal")
        }
        fn run_noted(&self, order: &VerifiedOrder, note: &dyn Fn(&serde_json::Value) -> Result<(), String>) -> Outcome {
            let mut on_disk = false;
            if order.note().is_none() && !order.is_recovered() {
                note(&serde_json::json!({"id": "abc", "started_at": "2026-11-28T10:00:00Z"})).expect("synced");
                on_disk = journal_records(&self.path).iter().any(|record| matches!(record, Record::Note { .. }));
            }
            self.runs.lock().expect("runs").push((order.is_recovered(), order.note().cloned(), on_disk));
            Outcome::Output { stdout: r#"{"restarted":"now"}"#.to_owned() }
        }
    }

    #[test]
    fn a_restart_note_is_on_disk_before_it_acts_and_a_recovery_without_one_is_marked_recovered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let runs = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let (executor, _) = Executor::start(&path, Restarting { path: path.clone(), runs: Arc::clone(&runs) }, || NOW, |_| {}).expect("start");
            executor.handle(&restart_order(N1, "3746:restart"), NOW).expect("runs");
        }
        assert_eq!(runs.lock().expect("runs").as_slice(), [(false, None, true)]);
        // An open record whose note never reached the journal: the recovery is marked, so the primitive never restarts.
        let open = restart_order(N2, "3746:other");
        let record = Record::Open {
            nonce: open.nonce(),
            key: DoneKey { operation: open.operation().clone(), action: open.action(), target: open.target().clone() },
            expires_ms: open.expires_ms(),
            power_check: crate::order::PowerCheck::Default,
            input: open.input().clone(),
        };
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&record).expect("json"))).expect("journal");
        runs.lock().expect("runs").clear();
        let (_, recovered) = Executor::start(&path, Restarting { path: path.clone(), runs: Arc::clone(&runs) }, || NOW + 1000, |_| {}).expect("recover");
        assert_eq!(recovered.len(), 1);
        assert_eq!(runs.lock().expect("runs").as_slice(), [(true, None, false)]);
    }

    #[test]
    fn a_failed_done_record_keeps_the_restart_result_so_a_resend_never_runs_it_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let runs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (executor, _) = Executor::start(&path, Restarting { path: path.clone(), runs: Arc::clone(&runs) }, || NOW, |_| {}).expect("start");
        // Only the done append fails: the open record and the note are written.
        executor.fail_done.store(true, Ordering::SeqCst);
        assert!(matches!(executor.handle(&restart_order(N1, "3746:restart"), NOW), Err(StateRefusal::JournalWrite)));
        executor.fail_done.store(false, Ordering::SeqCst);
        // The same step with a fresh nonce gets the kept result, and the done record is written now.
        let resent = executor.handle(&restart_order(N2, "3746:restart"), NOW).expect("a resend");
        assert!(resent.repeat);
        assert_eq!(output(&resent.outcome), serde_json::json!({"restarted": "now"}));
        let again = executor.handle(&restart_order(N3, "3746:restart"), NOW).expect("again");
        assert_eq!(output(&again.outcome), serde_json::json!({"restarted": "now"}));
        assert_eq!(runs.lock().expect("runs").len(), 1, "the restart ran once");
        let operation: OperationId = "3746:restart".parse().expect("id");
        assert!(journal_records(&path).iter().any(|record| matches!(record, Record::Done { key, .. } if key.operation == operation)));
    }

    #[test]
    fn done_records_older_than_a_day_are_dropped_at_start_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        {
            let (executor, _) =
                Executor::start(&path, Counting::default(), || NOW, |_| {}).expect("start");
            executor.handle(&order(N1, "op-1"), NOW).expect("runs");
        }
        let runs = Arc::new(AtomicUsize::new(0));
        let later = NOW + DONE_RETENTION_MS;
        let (executor, _) = Executor::start(
            &path,
            Counting(Arc::clone(&runs)),
            || NOW + DONE_RETENTION_MS,
            |_| {},
        )
        .expect("restart");
        let mut fresh = payload();
        fresh["nonce"] = N2.into();
        fresh["expires_ms"] = (later + 5_000).into();
        let keys = pinned(1);
        let enabled = Enabled::parse("proof").expect("valid");
        let node: NodeId = "7".parse().expect("id");
        let late = check(
            &sign(1, &fresh),
            &Checks {
                keys: &keys,
                enabled: &enabled,
                node: &node,
            },
            later,
        )
        .expect("valid");
        assert!(!executor.handle(&late, later).expect("runs").repeat);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    static GATED_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(NOW);

    /// Holds its first order's action until the test opens the gate.
    struct Gated {
        runs: Arc<AtomicUsize>,
        started: Mutex<std::sync::mpsc::Sender<()>>,
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl Run for Gated {
        fn run(&self, _order: &VerifiedOrder) -> Outcome {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let _ = self.started.lock().expect("sender").send(());
            let (open, opened) = &*self.gate;
            let mut open = open.lock().expect("gate");
            while !*open {
                open = opened.wait(open).expect("gate");
            }
            Outcome::Done
        }
    }

    fn records(path: &Path) -> Vec<Record> {
        journal::read(path).expect("journal")
    }

    #[test]
    fn an_order_is_recorded_when_accepted_and_never_acts_once_it_expired_waiting_for_its_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let runs = Arc::new(AtomicUsize::new(0));
        let (started, on_start) = std::sync::mpsc::channel();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let runner = Gated {
            runs: Arc::clone(&runs),
            started: Mutex::new(started),
            gate: Arc::clone(&gate),
        };
        let (executor, _) =
            Executor::start(&path, runner, || GATED_CLOCK.load(Ordering::SeqCst), |_| {})
                .expect("start");
        assert!(journal::accept_marker(&path).exists());
        std::thread::scope(|scope| {
            let first = scope.spawn(|| executor.handle(&order(N1, "op-1"), NOW));
            on_start.recv().expect("first order runs");
            let waiting = scope.spawn(|| executor.handle(&order(N2, "op-2"), NOW));
            let accepted = |records: &[Record]| {
                records.iter().any(|record| {
                    matches!(record, Record::Seen { key, .. } if key.operation.as_str() == "op-2")
                })
            };
            let mut tries = 0;
            while !accepted(&records(&path)) {
                tries += 1;
                assert!(tries < 500, "the waiting order has no accept record");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            GATED_CLOCK.store(NOW + 10_000, Ordering::SeqCst);
            let (open, opened) = &*gate;
            *open.lock().expect("gate") = true;
            opened.notify_all();
            assert_eq!(
                first.join().expect("first").expect("runs").outcome,
                Outcome::Done
            );
            let late = waiting.join().expect("second").expect("answers");
            assert!(!late.repeat);
            assert_eq!(late.outcome, Outcome::failed(ORDER_EXPIRED));
        });
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(records(&path).iter().any(|record| matches!(record,
            Record::Done { key, outcome: Outcome::Failed { code, .. }, .. }
                if key.operation.as_str() == "op-2" && code == ORDER_EXPIRED)));
    }

    #[test]
    fn a_new_order_is_accepted_while_start_up_repeats_an_open_order_and_waits_for_that_repeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let open = order(N1, "op-open");
        let record = Record::Open {
            nonce: open.nonce(),
            key: DoneKey { operation: open.operation().clone(), action: open.action(), target: open.target().clone() },
            expires_ms: open.expires_ms(),
            power_check: crate::order::PowerCheck::Default,
            input: serde_json::Value::Null,
        };
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&record).expect("json"))).expect("journal");
        let runs = Arc::new(AtomicUsize::new(0));
        let (started, on_start) = std::sync::mpsc::channel();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let runner = Gated { runs: Arc::clone(&runs), started: Mutex::new(started), gate: Arc::clone(&gate) };
        let (executor, pending) = Executor::open(&path, runner, || NOW, |_| {}).expect("open");
        assert!(!pending.is_empty());
        let (held, locked) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let repeat = scope.spawn(|| executor.recover(pending, move || held.send(()).expect("held")));
            locked.recv().expect("the repeat holds its target");
            on_start.recv().expect("the open order repeats");
            // The executor serves now: a new order for the same target is accepted at once and waits for the repeat.
            let second = scope.spawn(|| executor.handle(&order(N2, "op-2"), NOW));
            let accepted = |records: &[Record]| {
                records.iter().any(|record| matches!(record, Record::Seen { key, .. } if key.operation.as_str() == "op-2"))
            };
            let mut tries = 0;
            while !accepted(&records(&path)) {
                tries += 1;
                assert!(tries < 500, "the new order has no accept record while the repeat runs");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(runs.load(Ordering::SeqCst), 1, "the new order waits for its target's repeat");
            let (open, opened) = &*gate;
            *open.lock().expect("gate") = true;
            opened.notify_all();
            let recovered = repeat.join().expect("repeat").expect("recovers");
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].outcome, Outcome::Done);
            let reply = second.join().expect("second").expect("runs");
            assert!(!reply.repeat);
            assert_eq!(reply.outcome, Outcome::Done);
        });
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn start_up_ends_an_order_accepted_without_an_open_record_as_expired() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("j");
        let accepted = order(N1, "op-wait");
        let key = DoneKey {
            operation: accepted.operation().clone(),
            action: accepted.action(),
            target: accepted.target().clone(),
        };
        // A crash while the order waited for its target's lock leaves exactly this journal.
        let record = Record::Seen {
            nonce: accepted.nonce(),
            key,
            expires_ms: accepted.expires_ms(),
        };
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&record).expect("json")),
        )
        .expect("journal");
        let runs = Arc::new(AtomicUsize::new(0));
        let (executor, recovered) =
            Executor::start(&path, Counting(Arc::clone(&runs)), || NOW, |_| {}).expect("start");
        assert_eq!(recovered, vec![]);
        let repeat = executor.handle(&order(N2, "op-wait"), NOW).expect("repeat");
        assert!(repeat.repeat);
        assert_eq!(repeat.outcome, Outcome::failed(ORDER_EXPIRED));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// A read of a run: it answers whatever the resource holds when it runs, a run or a failure.
    #[derive(Debug, Clone)]
    struct Reading(Arc<std::sync::Mutex<Outcome>>);

    impl Run for Reading {
        fn run(&self, _order: &VerifiedOrder) -> Outcome {
            self.0.lock().expect("run lock").clone()
        }
    }

    fn run_answer(run: &str) -> Outcome {
        Outcome::Output { stdout: format!(r#"{{"load_state":"loaded","active_state":"active","unit_file_state":"enabled","invocation_id":"{run}"}}"#) }
    }

    /// One order of `action`, a read of a restart, for operation `42:read` on Node 7, with its `replay` if any.
    fn restart_read_order(action: &str, nonce: &str, replay: Option<&str>) -> VerifiedOrder {
        let mut fields = payload();
        fields["action"] = action.into();
        fields["target"] = "7".into();
        fields["operation"] = "42:read".into();
        fields["nonce"] = nonce.into();
        fields["expires_ms"] = (NOW + 5000).into();
        fields["input"] = if action == "docker.container.read" {
            serde_json::json!({"name": "web-1", "timeout_seconds": 5})
        } else {
            serde_json::json!({"unit": "web.service", "budget_ms": 1000})
        };
        if let Some(replay) = replay {
            fields["input"]["replay"] = replay.into();
        }
        let keys = pinned(1);
        let enabled = Enabled::parse("host\ndocker").expect("valid");
        let node = "7".parse().expect("id");
        check(&sign(1, &fields), &Checks { keys: &keys, enabled: &enabled, node: &node }, NOW).expect("valid read order")
    }

    const READS: [&str; 2] = ["systemd.unit.read", "docker.container.read"];
    const FIRST: Option<&str> = Some("first");

    /// The first answer of a `replay: "first"` read when its receipt is lost, the journal reopens and the resource changes.
    fn resent_after_a_restart(action: &str, replay: Option<&str>, before: Outcome, after: Outcome) -> (Reply, Result<Reply, StateRefusal>, Vec<Record>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal");
        let run = Arc::new(std::sync::Mutex::new(before));
        let answered = {
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            executor.handle(&restart_read_order(action, N1, replay), NOW).expect("reads")
        };
        // The receipt is lost and the executor restarts on the same journal; then the run is replaced.
        *run.lock().expect("run lock") = after;
        let (executor, recovered) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW + 1000, |_| {}).expect("restart");
        assert_eq!(recovered, vec![], "{action}: the read finished before the restart");
        let resent = executor.handle(&restart_read_order(action, N1, replay), NOW + 1000);
        (answered, resent, journal_records(&path))
    }

    fn first_of(resent: Result<Reply, StateRefusal>) -> Option<Reply> {
        match resent {
            Err(StateRefusal::ReplayedNonce { first }) => first.map(|reply| *reply),
            other => panic!("a resend of the same order is a replayed nonce: {other:?}"),
        }
    }

    #[test]
    fn a_replay_first_read_answers_its_first_run_to_a_resend_after_a_restart() {
        for action in READS {
            let (answered, resent, records) = resent_after_a_restart(action, FIRST, run_answer("A"), run_answer("B"));
            assert_eq!((answered.outcome.clone(), answered.repeat), (run_answer("A"), false), "{action}");
            let first = first_of(resent).expect("the first answer");
            assert_eq!((first.outcome, first.repeat), (run_answer("A"), true), "{action}: the resend answers run A, not run B");
            // The answer is the journal's own `done` record on disk, one small line.
            let done: Vec<&Record> = records.iter().filter(|record| matches!(record, Record::Done { .. })).collect();
            assert!(matches!(done.as_slice(), [Record::Done { outcome, .. }] if *outcome == run_answer("A")), "{action}: {records:?}");
            assert!(serde_json::to_vec(done[0]).expect("json").len() < MAX_FIRST_ANSWER_BYTES + 512, "{action}");
        }
    }

    #[test]
    fn a_replay_first_read_answers_its_first_run_to_a_fresh_nonce_of_the_same_step_too() {
        for action in READS {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("journal");
            let run = Arc::new(std::sync::Mutex::new(run_answer("A")));
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            executor.handle(&restart_read_order(action, N1, FIRST), NOW).expect("reads");
            *run.lock().expect("run lock") = run_answer("B");
            let again = executor.handle(&restart_read_order(action, N2, FIRST), NOW).expect("stored");
            assert_eq!((again.outcome, again.repeat), (run_answer("A"), true), "{action}");
        }
    }

    #[test]
    fn a_failed_first_read_replays_as_the_same_failure_after_a_restart() {
        for action in READS {
            let failed = Outcome::failed("unit.missing");
            let (answered, resent, _) = resent_after_a_restart(action, FIRST, failed.clone(), run_answer("B"));
            assert_eq!(answered.outcome, failed, "{action}");
            let first = first_of(resent).expect("the first answer");
            assert_eq!((first.outcome, first.repeat), (failed, true), "{action}: a failure never replays as a success");
        }
    }

    #[test]
    fn a_read_without_replay_reads_again_on_a_resend_and_writes_no_journal_record() {
        for action in READS {
            let (answered, resent, records) = resent_after_a_restart(action, None, run_answer("A"), run_answer("B"));
            assert_eq!(answered.outcome, run_answer("A"), "{action}");
            let resent = resent.expect("a fresh read");
            assert_eq!((resent.outcome, resent.repeat), (run_answer("B"), false), "{action}: the resend reads run B");
            assert_eq!(records, vec![], "{action}: a plain read stays outside the journal");
        }
    }

    #[test]
    fn a_replay_first_answer_over_the_bound_is_journaled_as_too_large() {
        let long = Outcome::Output { stdout: "x".repeat(MAX_FIRST_ANSWER_BYTES) };
        let (answered, resent, _) = resent_after_a_restart("systemd.unit.read", FIRST, long, run_answer("B"));
        assert_eq!(answered.outcome, Outcome::failed(ANSWER_TOO_LARGE));
        assert_eq!(first_of(resent).map(|first| first.outcome), Some(Outcome::failed(ANSWER_TOO_LARGE)));
    }

    #[test]
    fn a_replay_first_read_whose_done_record_fails_answers_nothing_and_its_recovery_reads_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal");
        let run = Arc::new(std::sync::Mutex::new(run_answer("A")));
        {
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            executor.fail_done.store(true, Ordering::SeqCst);
            assert_eq!(executor.handle(&restart_read_order("docker.container.read", N1, FIRST), NOW), Err(StateRefusal::JournalWrite));
            // No answer went back, so none is kept: the resend has no first answer yet.
            assert_eq!(first_of(executor.handle(&restart_read_order("docker.container.read", N1, FIRST), NOW)), None);
        }
        // The restart finds the open read and reads once; that answer is the order's first, for every later delivery.
        *run.lock().expect("run lock") = run_answer("B");
        let (executor, recovered) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW + 1000, |_| {}).expect("restart");
        assert_eq!(recovered.iter().map(|order| order.outcome.clone()).collect::<Vec<_>>(), vec![run_answer("B")]);
        *run.lock().expect("run lock") = run_answer("C");
        assert_eq!(first_of(executor.handle(&restart_read_order("docker.container.read", N1, FIRST), NOW + 1000)).map(|first| first.outcome), Some(run_answer("B")));
    }

    /// A power loss: the journal keeps only what was synced. The syncer's periodic sync may not have run yet.
    fn lose_unsynced<R>(executor: Executor<R>, path: &Path) {
        let synced = executor.journal.synced_len();
        drop(executor);
        std::fs::OpenOptions::new().write(true).open(path).expect("journal").set_len(synced).expect("truncate");
    }

    #[test]
    fn a_replay_first_answer_is_synced_before_it_goes_back_so_a_power_loss_keeps_it() {
        for action in READS {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("journal");
            let run = Arc::new(std::sync::Mutex::new(run_answer("A")));
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            assert_eq!(executor.handle(&restart_read_order(action, N1, FIRST), NOW).expect("reads").outcome, run_answer("A"));
            lose_unsynced(executor, &path);
            *run.lock().expect("run lock") = run_answer("B");
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW + 1000, |_| {}).expect("restart");
            let first = first_of(executor.handle(&restart_read_order(action, N1, FIRST), NOW + 1000)).expect("the first answer");
            assert_eq!(first.outcome, run_answer("A"), "{action}: the answer that went out survives the power loss");
            let again = executor.handle(&restart_read_order(action, N2, FIRST), NOW + 1000).expect("stored");
            assert_eq!((again.outcome, again.repeat), (run_answer("A"), true), "{action}");
        }
    }

    #[test]
    fn a_replay_first_read_that_expired_waiting_for_its_lock_leaves_the_step_to_a_fresh_nonce() {
        for action in READS {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("journal");
            let run = Arc::new(std::sync::Mutex::new(run_answer("A")));
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            let expired = restart_read_order(action, N1, FIRST);
            assert_eq!(executor.handle(&expired, expired.expires_ms()).expect("expires").outcome, Outcome::failed(ORDER_EXPIRED));
            let fresh = executor.handle(&restart_read_order(action, N2, FIRST), NOW).expect("reads");
            assert_eq!((fresh.outcome, fresh.repeat), (run_answer("A"), false), "{action}: the expiry is no first answer");
            drop(executor);
            // Nor after a restart: the expiry's done record settles nothing, and the read that ran is the first answer.
            *run.lock().expect("run lock") = run_answer("B");
            let (executor, _) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW + 1000, |_| {}).expect("restart");
            let again = executor.handle(&restart_read_order(action, N3, FIRST), NOW + 1000).expect("stored");
            assert_eq!((again.outcome, again.repeat), (run_answer("A"), true), "{action}");
        }
    }

    #[test]
    fn a_replay_first_read_that_a_crash_left_only_accepted_leaves_the_step_to_a_fresh_nonce() {
        for action in READS {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("journal");
            let accepted = restart_read_order(action, N1, FIRST);
            let seen = Record::Seen {
                nonce: accepted.nonce(),
                key: DoneKey { operation: accepted.operation().clone(), action: accepted.action(), target: accepted.target().clone() },
                expires_ms: accepted.expires_ms(),
            };
            std::fs::write(&path, format!("{}\n", serde_json::to_string(&seen).expect("json"))).expect("journal");
            let run = Arc::new(std::sync::Mutex::new(run_answer("B")));
            let (executor, recovered) = Executor::start(&path, Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            assert_eq!(recovered, vec![], "{action}");
            assert_eq!(first_of(executor.handle(&accepted, NOW)), None, "{action}: the accepted order never answered");
            let fresh = executor.handle(&restart_read_order(action, N2, FIRST), NOW).expect("reads");
            assert_eq!((fresh.outcome, fresh.repeat), (run_answer("B"), false), "{action}: start-up's expiry is no first answer");
        }
    }

    #[test]
    fn a_plain_read_replayed_on_its_own_nonce_never_carries_a_journaled_read_of_the_same_step() {
        for action in READS {
            // A journaled read first, then a plain read of the same step.
            let run = Arc::new(std::sync::Mutex::new(run_answer("A")));
            let dir = tempfile::tempdir().expect("tempdir");
            let (executor, _) = Executor::start(&dir.path().join("journal"), Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            executor.handle(&restart_read_order(action, N1, FIRST), NOW).expect("journaled read");
            *run.lock().expect("run lock") = run_answer("B");
            let plain = executor.handle(&restart_read_order(action, N2, None), NOW).expect("plain read");
            assert_eq!((plain.outcome, plain.repeat), (run_answer("B"), false), "{action}");
            assert_eq!(first_of(executor.handle(&restart_read_order(action, N2, None), NOW)), None, "{action}: as on main");
            assert_eq!(first_of(executor.handle(&restart_read_order(action, N1, FIRST), NOW)).map(|first| first.outcome), Some(run_answer("A")));

            // A plain read first, then a journaled read of the same step.
            let run = Arc::new(std::sync::Mutex::new(run_answer("A")));
            let dir = tempfile::tempdir().expect("tempdir");
            let (executor, _) = Executor::start(&dir.path().join("journal"), Reading(Arc::clone(&run)), || NOW, |_| {}).expect("start");
            executor.handle(&restart_read_order(action, N1, None), NOW).expect("plain read");
            assert_eq!(first_of(executor.handle(&restart_read_order(action, N1, None), NOW)), None, "{action}");
            *run.lock().expect("run lock") = run_answer("B");
            let journaled = executor.handle(&restart_read_order(action, N2, FIRST), NOW).expect("journaled read");
            assert_eq!((journaled.outcome, journaled.repeat), (run_answer("B"), false), "{action}");
            assert_eq!(first_of(executor.handle(&restart_read_order(action, N1, None), NOW)), None, "{action}: as on main");
            assert_eq!(first_of(executor.handle(&restart_read_order(action, N2, FIRST), NOW)).map(|first| first.outcome), Some(run_answer("B")));
        }
    }
}
