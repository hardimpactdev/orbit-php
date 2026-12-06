//! `config.apply`: one set of configuration files that share a lock (docs/reference/executor.md#primitives-that-span-more-than-one-file-or-call).
//!
//! Lifted from `route.withdraw_site` (its guard, restore and rollback) and `dns.publish_records` (its lock and restore). The
//! Gateway renders every whole file and names, for each, the digest of the live file it rendered from; the lock path, the
//! validators and the units come from the input too. Under the lock each live file must hold that digest or already the
//! desired bytes; anything else refuses before any write. Any `sudoers` validator stages the order's files under the
//! recovery folder and checks them with `visudo` before any live file changes. The changed files are written, every remaining validator runs, and every
//! unit reloads or restarts on every run, so a repeat after a crash still loads the files. A failed validation or load
//! puts every file back to its exact prior bytes, owner and mode, or removes it when it did not exist, and a failed load
//! loads the old files again. The prior state is recorded in the executor's recovery folder before the first write, so a run
//! that stopped is undone by the next run under the same lock.

use std::ffi::CString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use serde::{Deserialize, Serialize};

use crate::fs::{self, Previous};
use crate::{absolute, invalid, lock, parse, sha256, strings, BlobRef, Failure, Ids, Owner, System, DIGEST, NAME};

static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]\.[0-9]{1,2}$").expect("a valid pattern"));
static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\.[A-Za-z0-9_-]{1,32}$").expect("a valid pattern"));
pub(crate) static UNIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9@_.:-]{1,200}\.service$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    /// The lock file every writer of these files takes.
    lock: String,
    /// The folder the executor keeps this lock's recovery record in, outside every managed path.
    recovery_dir: String,
    files: Vec<File>,
    #[serde(default)]
    guarded_link: Option<GuardedLink>,
    #[serde(default)]
    validators: Vec<Validator>,
    #[serde(default)]
    units: Vec<Unit>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: String,
    content: BlobRef,
    /// The digest of the live file the Gateway rendered from; absent when it rendered a new file.
    from_sha256: Option<String>,
    owner: Owner,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuardedLink {
    path: String,
    target: String,
    from_link_sha256: String,
    uid: u32,
    gid: u32,
}

impl GuardedLink {
    fn prior(&self, system: &impl System) -> Result<LinkPrior, Failure> {
        let target = crate::conditional::guarded_link_target(system, &self.path, self.uid, self.gid)?;
        if target != self.target && sha256(target.as_bytes()) != self.from_link_sha256 {
            return Err(Failure::new("owned_revision_conflict", "the guarded link target changed"));
        }
        Ok(LinkPrior {
            path: self.path.clone(), before: target, after: self.target.clone(),
            uid: self.uid, gid: self.gid,
        })
    }
}

/// One owned link in the configuration set, journalled beside the prior file bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkPrior {
    path: String,
    before: String,
    after: String,
    uid: u32,
    gid: u32,
}

impl LinkPrior {
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "The flags represent independent properties of the request"
    )]
    fn replace(&self, system: &impl System, reverse: bool) -> Result<u32, Failure> {
        let (before, after) = if reverse { (&self.after, &self.before) } else { (&self.before, &self.after) };
        crate::conditional::replace_link_locked(system, &self.path, after, self.uid, self.gid, &sha256(before.as_bytes()))
    }
}

/// A validator from the fixed list. Its command is built here; no part of it is a free string from the order.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Validator {
    /// `caddy validate` of one Caddyfile, as its service user.
    Caddy { config: String, user: String },
    /// `php-fpm<version> -t`, with an optional main configuration and ini scan folders.
    PhpFpm {
        version: String,
        #[serde(default)]
        fpm_config: Option<String>,
        #[serde(default)]
        ini_scan_dir: Vec<String>,
    },
    /// `dnsmasq --test` of the configuration the service loads: its main file and its configuration folder, with the
    /// suffixes the service skips there.
    Dnsmasq {
        conf_file: String,
        conf_dir: String,
        #[serde(default)]
        skip_suffixes: Vec<String>,
    },
    /// `visudo -c -f` of one file in the staged candidate set, before any live write. The order names the file. It names no command.
    Sudoers { file: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Unit {
    pub(crate) unit: String,
    pub(crate) load: Load,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Load {
    Reload,
    Restart,
}

impl Validator {
    fn valid(&self) -> bool {
        match self {
            Self::Caddy { config, user } => absolute(config) && NAME.is_match(user),
            Self::PhpFpm { version, fpm_config, ini_scan_dir } => {
                VERSION.is_match(version) && fpm_config.as_deref().is_none_or(absolute) && ini_scan_dir.iter().all(|dir| absolute(dir) && !dir.contains(':'))
            }
            Self::Dnsmasq { conf_file, conf_dir, skip_suffixes } => {
                absolute(conf_file) && absolute(conf_dir) && !conf_dir.contains(',') && !conf_file.contains(',') && skip_suffixes.iter().all(|suffix| SUFFIX.is_match(suffix))
            }
            Self::Sudoers { file } => absolute(file),
        }
    }

    pub(crate) fn argv(&self) -> Option<Vec<String>> {
        match self {
            Self::Caddy { config, user } => {
                let mut argv = strings(&["/usr/sbin/runuser", "-u", user, "--", "/usr/bin/caddy", "validate", "--config", config]);
                argv.extend(strings(&["--adapter", "caddyfile"]));
                Some(argv)
            }
            Self::PhpFpm { version, fpm_config, ini_scan_dir } => {
                let mut argv = Vec::new();
                if !ini_scan_dir.is_empty() {
                    argv.push("/usr/bin/env".to_owned());
                    argv.push(format!("PHP_INI_SCAN_DIR={}", ini_scan_dir.join(":")));
                }
                argv.push(format!("/usr/sbin/php-fpm{version}"));
                argv.push("-t".to_owned());
                if let Some(config) = fpm_config {
                    argv.extend(strings(&["--fpm-config", config]));
                }
                Some(argv)
            }
            Self::Dnsmasq { conf_file, conf_dir, skip_suffixes } => {
                let folder = std::iter::once(conf_dir.as_str()).chain(skip_suffixes.iter().map(String::as_str)).collect::<Vec<_>>().join(",");
                Some(vec!["/usr/sbin/dnsmasq".to_owned(), "--test".to_owned(), format!("--conf-file={conf_file}"), format!("--conf-dir={folder}")])
            }
            // `sudoers` checks a staged copy before any live write.
            Self::Sudoers { .. } => None,
        }
    }
}

/// The most a sudoers check may leave in the log. A longer message keeps this many bytes, on a character boundary, and says it was cut.
const VALIDATION_DETAIL: usize = 512;

fn bound_detail(detail: &str) -> String {
    if detail.len() <= VALIDATION_DETAIL {
        return detail.to_owned();
    }
    let mut end = VALIDATION_DETAIL;
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = detail[..end].to_owned();
    bounded.push_str(" [truncated]");
    bounded
}

/// Applies a configuration set and counts changed files. With `caddy_publication`, validates the
/// staged Caddyfile, counts promotions and keeps the validated file installed if reload fails.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, including a validator outside the fixed list;
/// `host.content_missing` for a blob the executor did not read; `host.lock_busy`, `host.lock_invalid` or
/// `host.lock_failed` for the lock; `owned_revision_conflict` when a live file holds neither its rendered-from digest nor
/// the desired bytes; `config.write_failed`, `config.validate_failed` or `config.load_failed`.
/// The configuration-set form restores the prior state on failure. Staged Caddy publication can
/// also return `config.verify_failed` if the promoted revision changes across reload.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn config_apply(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if let Some(publication) = input.get("caddy_publication") {
        if input.as_object().is_none_or(|fields| fields.len() != 1) {
            return Err(invalid("caddy_publication must be the only input"));
        }
        return crate::caddy_publish::apply(system, publication);
    }
    // The order's identity: the same input is the same order, so a retry of a step finds its own record.
    let order = sha256(&serde_json::to_vec(input).map_err(|error| invalid(&error.to_string()))?);
    let input: Input = parse(input)?;
    validate(&input)?;
    let mut desired = Vec::new();
    for file in &input.files {
        let resolve = |error| Failure::new("config.write_failed", error);
        let ids = Ids {
            uid: system.config_user(&file.owner.user).map_err(resolve)?,
            gid: system.config_group(&file.owner.group).map_err(resolve)?,
            mode: crate::mode(&file.owner.mode).ok_or_else(|| invalid("config owner mode"))?,
        };
        desired.push((file, file.content.bytes(system)?, ids));
    }
    // The same check through links: a folder reached by two names holds the same files.
    let mut places: Vec<PathBuf> = input.files.iter().map(|file| system.path(&file.path))
        .chain(input.guarded_link.iter().map(|link| system.path(&link.path))).chain([system.path(&input.lock)]).map(|path| resolved(&path)).collect();
    let named = places.len();
    places.sort_unstable();
    places.dedup();
    if places.len() != named {
        return Err(invalid("two names of one file, or of the lock"));
    }
    let _lock = if input.guarded_link.is_some() {
        lock::checked(system, &input.lock)?
    } else {
        lock::exclusive(system, &input.lock, lock::WAIT)?
    };

    // A run under this lock that stopped before its end left its record. A replay of that same order restores the prior
    // state and loads it again in the units the record reached; any other order refuses and touches nothing.
    let record = Record { folder: system.path(&input.recovery_dir).join(sha256(input.lock.as_bytes())), order };
    if let Some(pending) = record.pending()? {
        if pending.order != record.order {
            return Err(Failure::new("config.recovery_pending", format!("{} holds the record of another order", input.lock)));
        }
        record.recover(system, &pending, &input.units)?;
    }

    // Every guard holds before the first write. Each file's restore point is what it held before this run: absent, or its
    // bytes with owner and mode. Only a live file that holds neither digest refuses.
    let mut replaced: Vec<(PathBuf, Previous)> = Vec::new();
    let mut changes = 0;
    for (file, content, _) in &desired {
        let dest = system.path(&file.path);
        let live = fs::read(&dest).map_err(|error| Failure::new("config.write_failed", format!("{}: {error}", file.path)))?;
        let current = live.as_ref().map(|(bytes, _)| bytes.as_slice());
        let guarded = match (&file.from_sha256, current) {
            (None, None) => true,
            (_, Some(bytes)) if bytes == content.as_slice() => true,
            (Some(from), Some(bytes)) => sha256(bytes) == *from,
            (Some(_) | None, _) => false,
        };
        if !guarded {
            return Err(Failure::new("owned_revision_conflict", format!("{} changed outside this render", file.path)));
        }
        replaced.push((dest, Previous { content: live }));
    }
    let link = input.guarded_link.as_ref().map(|link| link.prior(system)).transpose()?;
    let restore = |replaced: &[(PathBuf, Previous)]| -> Result<(), String> {
        fs::restore(replaced)?;
        if let Some(link) = &link {
            link.replace(system, true).map_err(|failure| failure.detail)?;
        }
        Ok(())
    };
    // Validate staged sudoers copies before touching any live path or writing a recovery record.
    validate_sudoers(system, &record, &desired, &input.validators)?;
    // The prior state is on record before the first write, so a replay after a stop restores it, absence and metadata too.
    let paths: Vec<&str> = input.files.iter().map(|file| file.path.as_str()).collect();
    record.write(&paths, &replaced, link.as_ref()).map_err(|error| Failure::new("config.write_failed", format!("recovery record: {error}")))?;
    let undo = |code: &'static str, detail: String, replaced: &[(PathBuf, Previous)]| match restore(replaced) {
        Ok(()) => {
            record.drop();
            Failure::new(code, detail)
        }
        // The record stays, so the next run under this lock restores again.
        Err(restore) => Failure::new("config.restore_failed", format!("{detail}; restore: {restore}")),
    };
    for ((dest, _), (file, content, ids)) in replaced.iter().zip(&desired) {
        match fs::ensure(dest, content, *ids) {
            Ok(written) => changes += u32::from(written),
            Err(error) => return Err(undo("config.write_failed", format!("{}: {error}", file.path), &replaced)),
        }
    }
    // The installed set is read back before anything validates or loads it.
    for ((dest, _), (file, content, ids)) in replaced.iter().zip(&desired) {
        if !fs::read(dest).is_ok_and(|live| live.is_some_and(|(bytes, held)| bytes == *content && held == *ids)) {
            return Err(undo("config.write_failed", format!("{} read-back", file.path), &replaced));
        }
    }
    for validator in &input.validators {
        if let Some(argv) = validator.argv() {
            if let Err(detail) = system.run_config_validation(&argv) {
                return Err(undo("config.validate_failed", detail, &replaced));
            }
        }
    }
    if let Some(link) = &link {
        match link.replace(system, false) {
            Ok(written) => changes += written,
            Err(error) => return Err(undo(error.code, error.detail, &replaced)),
        }
    }
    // After a unit has loaded the candidate, a failure restores the old files and loads them again in every unit reached.
    // The record goes only once both hold, so a replay finishes a recovery that failed, and no other order is admitted
    // while a reached unit may still serve the candidate.
    let recover_reached = |code: &'static str, detail: String, reached: &[Unit]| {
        let mut failure = match restore(&replaced) {
            Ok(()) => Failure::new(code, detail),
            Err(restore) => return Failure::new("config.restore_failed", format!("{detail}; restore: {restore}")),
        };
        for unit in reached {
            if let Err(again) = load(system, unit) {
                failure = Failure::new("config.restore_failed", format!("{}; reload {}: {again}", failure.detail, unit.unit));
            }
        }
        if failure.code == code {
            record.drop();
        }
        failure
    };
    for (index, unit) in input.units.iter().enumerate() {
        // The record names a unit as reached before it loads; when that write fails, the unit is not loaded.
        if let Err(error) = record.reach(index + 1) {
            return Err(recover_reached("config.write_failed", format!("recovery record: {error}"), &input.units[..index]));
        }
        if let Err(detail) = load(system, unit) {
            return Err(recover_reached("config.load_failed", detail, &input.units[..=index]));
        }
    }
    // The set is live: its prior state is no longer the one to restore.
    record.drop();
    Ok(changes)
}

/// The prior state of one run's files under one lock, kept in the order's recovery folder with the order's identity and the
/// units it reached. Every file in it was written by this executor; nothing beside a managed file is.
struct Record {
    folder: PathBuf,
    order: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    order: String,
    priors: Vec<Prior>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guarded_link: Option<LinkPrior>,
    /// How many of the order's units, in order, a load was started in.
    reached: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prior {
    path: String,
    /// `None` when the file did not exist; else its bytes are in the record folder under `index`.
    held: Option<(u32, u32, u32)>,
    index: usize,
}

impl Record {
    /// The record a stopped run left, if any.
    fn pending(&self) -> Result<Option<Listing>, Failure> {
        let failed = |detail: String| Failure::new("config.restore_failed", detail);
        match std::fs::read(self.folder.join("record.json")) {
            Ok(listing) => serde_json::from_slice(&listing).map(Some).map_err(|error| failed(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.drop();
                Ok(None)
            }
            Err(error) => Err(failed(error.to_string())),
        }
    }

    /// Restores every file of this order's record to its prior state, loads it again in the units the record reached, then
    /// drops the record. A failure keeps the record, so the next replay tries again.
    fn recover(&self, system: &impl System, listing: &Listing, units: &[Unit]) -> Result<(), Failure> {
        let failed = |detail: String| Failure::new("config.restore_failed", detail);
        let mut replaced = Vec::new();
        for prior in &listing.priors {
            let content = match prior.held {
                Some((uid, gid, mode)) => Some((std::fs::read(self.folder.join(prior.index.to_string())).map_err(|error| failed(error.to_string()))?, Ids { uid, gid, mode })),
                None => None,
            };
            replaced.push((system.path(&prior.path), Previous { content }));
        }
        fs::restore(&replaced).map_err(failed)?;
        if let Some(link) = &listing.guarded_link {
            link.replace(system, true).map_err(|error| failed(error.detail))?;
        }
        for unit in units.iter().take(listing.reached) {
            load(system, unit).map_err(|detail| failed(format!("reload {}: {detail}", unit.unit)))?;
        }
        self.drop();
        Ok(())
    }

    /// Creates the order's private folder under `recovery_dir`, removing any stale files left by a stopped run.
    fn prepare(&self) -> std::io::Result<()> {
        self.drop();
        std::fs::create_dir_all(&self.folder)?;
        std::fs::set_permissions(&self.folder, std::fs::Permissions::from_mode(0o700))
    }

    /// Writes the prior state: each file's bytes first, then the listing that makes the record count.
    fn write(&self, paths: &[&str], replaced: &[(PathBuf, Previous)], guarded_link: Option<&LinkPrior>) -> std::io::Result<()> {
        self.prepare()?;
        let mut priors = Vec::new();
        for (index, (path, (_, previous))) in paths.iter().zip(replaced).enumerate() {
            let held = match &previous.content {
                Some((bytes, ids)) => {
                    fs::write_new(&self.folder.join(index.to_string()), bytes, OWN)?;
                    Some((ids.uid, ids.gid, ids.mode))
                }
                None => None,
            };
            priors.push(Prior { path: (*path).to_owned(), held, index });
        }
        self.list(&Listing { order: self.order.clone(), priors, guarded_link: guarded_link.cloned(), reached: 0 })
    }

    /// Records that a load starts in the first `reached` units.
    fn reach(&self, reached: usize) -> std::io::Result<()> {
        let listing: Listing = serde_json::from_slice(&std::fs::read(self.folder.join("record.json"))?).map_err(std::io::Error::other)?;
        self.list(&Listing { reached, ..listing })
    }

    fn list(&self, listing: &Listing) -> std::io::Result<()> {
        fs::write_new(&self.folder.join("record.json"), &serde_json::to_vec(listing).map_err(std::io::Error::other)?, OWN)
    }

    fn drop(&self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// Checks every `sudoers` validator against the candidate set staged under the order's recovery folder, before any live
/// file changes. `visudo` can echo a file, so a failed check keeps a bounded prefix in the log.
fn validate_sudoers(system: &impl System, record: &Record, desired: &[(&File, Vec<u8>, Ids)], validators: &[Validator]) -> Result<(), Failure> {
    let checked: Vec<&str> = validators.iter().filter_map(|validator| match validator { Validator::Sudoers { file } => Some(file.as_str()), _ => None }).collect();
    if checked.is_empty() {
        return Ok(());
    }
    let staging = |error: std::io::Error| Failure::new("config.write_failed", format!("sudoers staging: {error}"));
    record.prepare().map_err(staging)?;
    let layout = record.folder.join("sudoers");
    let staged = |path: &str| layout.join(path.trim_start_matches('/'));
    for (file, content, _) in desired {
        if let Err(error) = stage_file(&staged(&file.path), content) {
            record.drop();
            return Err(staging(error));
        }
    }
    let mut files = std::collections::BTreeMap::new();
    for (file, content, _) in desired {
        files.insert(file.path.as_str(), content.as_slice());
    }
    let host = match system.hostname() {
        Ok(name) => HostName::Named(short_host(&name)),
        Err(_) => HostName::Unknown,
    };
    for file in &checked {
        if let Err(fault) = includes_stay(&files, system, file, &host) {
            record.drop();
            return Err(Failure::new("config.validate_failed", bound_detail(&fault)));
        }
    }
    let lives: Vec<PathBuf> = desired.iter().map(|(file, _, _)| system.path(&file.path)).collect();
    let overlays = match sudoers_overlays(system.root(), &layout, &lives) {
        Ok(overlays) => overlays,
        Err(detail) => {
            record.drop();
            return Err(Failure::new("config.write_failed", format!("sudoers staging: {detail}")));
        }
    };
    for file in &checked {
        if let Err(detail) = system.run_visudo(60, &staged(file), &overlays) {
            record.drop();
            return Err(Failure::new("config.validate_failed", bound_detail(&detail)));
        }
    }
    record.drop();
    Ok(())
}

/// The command `run_visudo` runs. `file` is the staged copy, under the recovery folder, in the candidate layout.
pub(crate) fn visudo_command(file: &Path) -> Vec<String> {
    strings(&["/usr/sbin/visudo", "-c", "-f", &file.to_string_lossy()])
}

/// One private overlay `visudo` applies in its own mount namespace. `target` shows the staged directory over the host's
/// own directory for that process only.
#[derive(Debug)]
pub struct SudoersOverlay {
    target: CString,
    data: CString,
}

/// Writes `content` to a new file at `path`, creating its parents. The file is mode `0600` and is not a link.
fn stage_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut stream = std::fs::File::options().write(true).create_new(true).custom_flags(fs::NOFOLLOW).mode(0o600).open(path)?;
    stream.write_all(content)?;
    stream.sync_all()
}

/// Overlays that make each managed `live` path show the staged bytes of the same name under `layout`.
pub(crate) fn sudoers_overlays(root: &Path, layout: &Path, lives: &[PathBuf]) -> Result<Vec<SudoersOverlay>, String> {
    let mut anchors = Vec::new();
    for live in lives {
        let anchor = deepest_directory(live)?;
        if !anchors.contains(&anchor) {
            anchors.push(anchor);
        }
    }
    anchors.sort_by_key(|path| path.as_os_str().len());
    let mut kept = Vec::new();
    for anchor in anchors {
        let nested = kept.iter().any(|earlier: &PathBuf| anchor.starts_with(earlier));
        if !nested {
            kept.push(anchor);
        }
    }
    let mut overlays = Vec::new();
    for (index, target) in kept.into_iter().enumerate() {
        let relative = target.strip_prefix(root).map_err(|_| format!("{} is outside the host root", target.display()))?;
        let upper = layout.join(relative);
        // Beside the layout: a work directory inside the upper directory is not a valid overlay.
        let work = layout.with_file_name(format!("sudoers-work-{index}"));
        std::fs::create_dir_all(&upper).map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&work).map_err(|error| error.to_string())?;
        let data = overlay_data(&target, &upper, &work)?;
        let target = cstring(&target)?;
        overlays.push(SudoersOverlay { target, data });
    }
    Ok(overlays)
}

/// The deepest real directory that is an ancestor of `live`. A link on that walk is refused: a mount must not follow it.
fn deepest_directory(live: &Path) -> Result<PathBuf, String> {
    let mut current = live.parent().ok_or_else(|| format!("{} has no parent", live.display()))?.to_path_buf();
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(format!("{} is a link", current.display())),
            Ok(meta) if meta.is_dir() => return Ok(current),
            Ok(_) => return Err(format!("{} is not a directory", current.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                current = current.parent().ok_or_else(|| format!("{} has no directory", live.display()))?.to_path_buf();
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn overlay_data(target: &Path, upper: &Path, work: &Path) -> Result<CString, String> {
    for path in [target, upper, work] {
        let text = path.to_str().ok_or_else(|| format!("{} is not utf-8", path.display()))?;
        if text.contains([',', '\\']) {
            return Err(format!("{} cannot be an overlay path", path.display()));
        }
    }
    CString::new(format!("lowerdir={},upperdir={},workdir={}", target.display(), upper.display(), work.display())).map_err(|error| error.to_string())
}

fn cstring(path: &Path) -> Result<CString, String> {
    CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())
}

/// How the `visudo` process enters a private mount namespace.
enum MountUser {
    /// The caller is root and can make a mount namespace of its own.
    AlreadyRoot,
    /// The caller is not root: a new user namespace, then a mount namespace. The pipes carry the child pid and the
    /// parent's go-ahead once the id maps are written.
    Map { ready: std::os::fd::RawFd, go: std::os::fd::RawFd },
}

/// Runs `visudo -c -f file` in a private mount namespace when `overlays` is not empty. The namespace ends with the
/// process, so a failed check leaves no mount behind. An empty `overlays` runs `visudo` in the caller's namespace.
pub(crate) fn run_visudo_mounted(seconds: u32, file: &Path, overlays: &[SudoersOverlay]) -> Result<String, String> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::Command;

    let argv = visudo_command(file);
    if overlays.is_empty() {
        let output = Command::new("/usr/bin/timeout").arg(seconds.to_string()).args(&argv).output().map_err(|error| error.to_string())?;
        return finish_output(&output);
    }
    let mounts: Vec<(CString, CString)> = overlays.iter().map(|overlay| (overlay.target.clone(), overlay.data.clone())).collect();
    // These ends stay open until the child exits, so the raw descriptors in `user` are still live at `fork`.
    let mut ready_write = None;
    let mut go_read = None;
    let (user, helper) = if rustix::process::geteuid().is_root() {
        (MountUser::AlreadyRoot, None)
    } else {
        let (ready_read, ready_owned) = std::io::pipe().map_err(|error| error.to_string())?;
        let (go_owned, go_write) = std::io::pipe().map_err(|error| error.to_string())?;
        let user = MountUser::Map { ready: ready_owned.as_raw_fd(), go: go_owned.as_raw_fd() };
        ready_write = Some(ready_owned);
        go_read = Some(go_owned);
        (user, Some(std::thread::spawn(move || map_mount_user(ready_read, go_write))))
    };
    let mut command = Command::new("/usr/bin/timeout");
    command.arg(seconds.to_string()).args(&argv);
    // SAFETY: `pre_exec` runs in the forked child before `exec`. It only unshares, mounts, and reads or writes the
    // pipes the parent holds open until this wait returns. Those calls do not run on the parent's locks.
    unsafe {
        command.pre_exec(move || mount_candidate(&user, &mounts));
    }
    let ran = command.output().map_err(|error| error.to_string());
    drop(ready_write);
    drop(go_read);
    if let Some(helper) = helper {
        let _ = helper.join();
    }
    finish_output(&ran?)
}

fn finish_output(output: &std::process::Output) -> Result<String, String> {
    if output.status.success() { Ok(String::from_utf8_lossy(&output.stdout).into_owned()) } else { Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()) }
}

/// Writes this process's ids as root in `pid`'s new user namespace, then lets that process mount.
fn map_mount_user(mut ready: std::io::PipeReader, mut go: std::io::PipeWriter) {
    use std::io::{Read as _, Write as _};
    let mut bytes = [0u8; 4];
    if ready.read_exact(&mut bytes).is_err() {
        return;
    }
    let pid = i32::from_ne_bytes(bytes);
    if pid <= 0 || write_id_maps(pid).is_err() {
        return;
    }
    let _ = go.write_all(&[1]);
}

fn write_id_maps(pid: i32) -> std::io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    std::fs::write(format!("/proc/{pid}/setgroups"), "deny\n")?;
    std::fs::write(format!("/proc/{pid}/uid_map"), format!("0 {uid} 1\n"))?;
    std::fs::write(format!("/proc/{pid}/gid_map"), format!("0 {gid} 1\n"))
}

fn mount_candidate(user: &MountUser, mounts: &[(CString, CString)]) -> std::io::Result<()> {
    use std::os::fd::BorrowedFd;
    if let MountUser::Map { ready, go } = *user {
        // SAFETY: `unshare` of a new user namespace is a syscall. The child has one thread here, the one `fork` kept.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let pid = rustix::process::getpid().as_raw_nonzero().get().to_ne_bytes();
        // SAFETY: the parent holds these pipes until the child exits, and this child inherited them at fork.
        let ready_fd = unsafe { BorrowedFd::borrow_raw(ready) };
        write_all(ready_fd, &pid)?;
        // SAFETY: the parent holds this pipe until the child exits, and this child inherited it at fork.
        let go_fd = unsafe { BorrowedFd::borrow_raw(go) };
        let mut byte = [0u8; 1];
        read_exact(go_fd, &mut byte)?;
        // SAFETY: this is the child's copy of the ready pipe, and nothing in this child uses it again.
        unsafe { libc::close(ready) };
        // SAFETY: this is the child's copy of the go pipe, and nothing in this child uses it again.
        unsafe { libc::close(go) };
    }
    // SAFETY: a new mount namespace is private to this child. `fork` left it one thread, so the namespace change cannot
    // surprise another thread of this process.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: make the copied mounts private so the overlays below stay in this namespace.
    if unsafe { libc::mount(c"".as_ptr(), c"/".as_ptr(), c"".as_ptr(), libc::MS_REC | libc::MS_PRIVATE, std::ptr::null()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for (target, data) in mounts {
        // SAFETY: `target` and `data` outlive this call. The overlay is in the private namespace only.
        if unsafe { libc::mount(c"overlay".as_ptr(), target.as_ptr(), c"overlay".as_ptr(), 0, data.as_ptr().cast()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn write_all(fd: std::os::fd::BorrowedFd<'_>, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(fd, bytes) {
            Ok(0) => return Err(std::io::Error::other("sudoers mount")),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn read_exact(fd: std::os::fd::BorrowedFd<'_>, bytes: &mut [u8]) -> std::io::Result<()> {
    let mut got = 0;
    while got < bytes.len() {
        match rustix::io::read(fd, &mut bytes[got..]) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "sudoers mount")),
            Ok(count) => got += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

enum HostName {
    Named(String),
    Unknown,
}

/// Refuses an include `visudo` would open that is not one of `files`. The path rules are `visudo`'s: a path that does
/// not start with `/` is beside the file that names it, `%h` is the short host name, and `@include`, `#include`,
/// `@includedir` and `#includedir` are the only directives. A directive this cannot resolve is refused too.
fn includes_stay(files: &std::collections::BTreeMap<&str, &[u8]>, system: &impl System, file: &str, host: &HostName) -> Result<(), String> {
    let mut stack = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    walk_includes(files, system, file, host, &mut stack, &mut seen)
}

fn walk_includes(files: &std::collections::BTreeMap<&str, &[u8]>, system: &impl System, file: &str, host: &HostName, stack: &mut Vec<String>, seen: &mut std::collections::BTreeSet<String>) -> Result<(), String> {
    if seen.contains(file) || stack.iter().any(|open| open == file) {
        return Ok(());
    }
    let Some(content) = files.get(file).copied() else {
        return Err(format!("sudoers include outside the candidate set: {file}"));
    };
    stack.push(file.to_owned());
    for directive in include_directives(content)? {
        match directive.kind {
            IncludeKind::File => {
                let path = resolve_include(&directive.path, file, host)?;
                walk_includes(files, system, &path, host, stack, seen)?;
            }
            IncludeKind::Directory => {
                let dir = resolve_include(&directive.path, file, host)?;
                for path in includedir_files(system, &dir, files)? {
                    walk_includes(files, system, &path, host, stack, seen)?;
                }
            }
        }
    }
    stack.pop();
    seen.insert(file.to_owned());
    Ok(())
}

#[derive(Clone, Copy)]
enum IncludeKind {
    File,
    Directory,
}

struct IncludeDirective {
    kind: IncludeKind,
    path: String,
}

fn include_directives(content: &[u8]) -> Result<Vec<IncludeDirective>, String> {
    let mut directives = Vec::new();
    for line in logical_lines(content) {
        if let Some(directive) = directive_of(&line)? {
            directives.push(directive);
        }
    }
    Ok(directives)
}

fn logical_lines(content: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut current = Vec::new();
    for physical in content.split(|byte| *byte == b'\n') {
        let physical = physical.strip_suffix(b"\r").unwrap_or(physical);
        if let Some(stem) = continuation_stem(physical) {
            current.extend_from_slice(stem);
        } else {
            current.extend_from_slice(physical);
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// The line without a trailing `\` and the blanks after it, when the line is continued.
fn continuation_stem(line: &[u8]) -> Option<&[u8]> {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    line[..end].strip_suffix(b"\\")
}

fn directive_of(line: &[u8]) -> Result<Option<IncludeDirective>, String> {
    let hash_at_start = line.first() == Some(&b'#');
    let trimmed = trim_start_blanks(line);
    if trimmed.is_empty() {
        return Ok(None);
    }
    if hash_at_start {
        if let Some(rest) = directive_rest(line, b"#includedir") {
            return include_path(IncludeKind::Directory, rest).map(Some);
        }
        if let Some(rest) = directive_rest(line, b"#include") {
            return include_path(IncludeKind::File, rest).map(Some);
        }
        return Ok(None);
    }
    if let Some(rest) = directive_rest(trimmed, b"@includedir") {
        return include_path(IncludeKind::Directory, rest).map(Some);
    }
    if let Some(rest) = directive_rest(trimmed, b"@include") {
        return include_path(IncludeKind::File, rest).map(Some);
    }
    Ok(None)
}

fn directive_rest<'a>(line: &'a [u8], keyword: &[u8]) -> Option<&'a [u8]> {
    let rest = line.strip_prefix(keyword)?;
    matches!(rest.first(), Some(&b' ' | &b'\t')).then_some(rest)
}

fn include_path(kind: IncludeKind, rest: &[u8]) -> Result<IncludeDirective, String> {
    let rest = trim_start_blanks(rest);
    let (token, after) = path_token(rest)?;
    let after = trim_start_blanks(after);
    if !after.is_empty() && after[0] != b'#' {
        return Err("sudoers include cannot be resolved".to_owned());
    }
    if !token.is_ascii() || token.contains('\\') {
        return Err("sudoers include cannot be resolved".to_owned());
    }
    Ok(IncludeDirective { kind, path: token })
}

fn path_token(rest: &[u8]) -> Result<(String, &[u8]), String> {
    if rest.is_empty() {
        return Err("sudoers include cannot be resolved".to_owned());
    }
    if rest[0] == b'"' {
        let Some(end) = rest[1..].iter().position(|byte| *byte == b'"') else {
            return Err("sudoers include cannot be resolved".to_owned());
        };
        let token = String::from_utf8(rest[..=end + 1].to_vec()).map_err(|_| "sudoers include cannot be resolved".to_owned())?;
        return Ok((token, &rest[end + 2..]));
    }
    let end = rest.iter().position(|byte| matches!(byte, b' ' | b'\t')).unwrap_or(rest.len());
    let token = String::from_utf8(rest[..end].to_vec()).map_err(|_| "sudoers include cannot be resolved".to_owned())?;
    if token.is_empty() {
        return Err("sudoers include cannot be resolved".to_owned());
    }
    Ok((token, &rest[end..]))
}

fn trim_start_blanks(line: &[u8]) -> &[u8] {
    let start = line.iter().position(|byte| !matches!(byte, b' ' | b'\t')).unwrap_or(line.len());
    &line[start..]
}

fn resolve_include(token: &str, current: &str, host: &HostName) -> Result<String, String> {
    let bare = token.strip_prefix('"').and_then(|inner| inner.strip_suffix('"')).unwrap_or(token);
    if bare.is_empty() {
        return Err("sudoers include cannot be resolved".to_owned());
    }
    let expanded = expand_host(bare, host)?;
    let absolute = if let Some(path) = expanded.strip_prefix('/') { format!("/{path}") } else {
        let directory = current.rsplit_once('/').map_or("", |(directory, _)| directory);
        format!("{directory}/{expanded}")
    };
    lexical_path(&absolute).ok_or_else(|| "sudoers include cannot be resolved".to_owned())
}

fn expand_host(token: &str, host: &HostName) -> Result<String, String> {
    let mut expanded = String::new();
    let bytes = token.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && bytes.get(index + 1) == Some(&b'h') {
            let HostName::Named(name) = host else {
                return Err("sudoers include cannot be resolved".to_owned());
            };
            expanded.push_str(name);
            index += 2;
        } else {
            expanded.push(char::from(bytes[index]));
            index += 1;
        }
    }
    Ok(expanded)
}

fn short_host(name: &str) -> String {
    name.split('.').next().unwrap_or(name).replace('/', "_")
}

fn lexical_path(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop()?;
            continue;
        }
        if part.contains('\0') {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() { None } else { Some(format!("/{}", parts.join("/"))) }
}

fn includedir_files(system: &impl System, dir: &str, files: &std::collections::BTreeMap<&str, &[u8]>) -> Result<Vec<String>, String> {
    let mut found = std::collections::BTreeSet::new();
    match std::fs::read_dir(system.path(dir)) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|_| "sudoers include cannot be resolved".to_owned())?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    return Err("sudoers include cannot be resolved".to_owned());
                };
                if !includedir_name(name) {
                    continue;
                }
                let path = lexical_path(&format!("{dir}/{name}")).ok_or_else(|| "sudoers include cannot be resolved".to_owned())?;
                let live = system.path(&path);
                if std::fs::metadata(&live).is_ok_and(|meta| meta.is_file()) {
                    found.insert(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("sudoers include cannot be resolved".to_owned()),
    }
    for managed in files.keys() {
        let managed = *managed;
        let Some((parent, name)) = managed.rsplit_once('/') else { continue };
        if parent == dir && includedir_name(name) {
            found.insert(managed.to_owned());
        }
    }
    for path in &found {
        if !files.contains_key(path.as_str()) {
            return Err(format!("sudoers include outside the candidate set: {path}"));
        }
    }
    Ok(found.into_iter().collect())
}

fn includedir_name(name: &str) -> bool {
    !name.is_empty() && !name.ends_with('~') && !name.contains('.')
}

/// The mode of the executor's own record files.
const OWN: Ids = Ids { uid: 0, gid: 0, mode: 0o600 };

/// A path with its folder's links resolved, where the folder exists.
fn resolved(path: &std::path::Path) -> PathBuf {
    match (path.parent().and_then(|parent| std::fs::canonicalize(parent).ok()), path.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

pub(crate) fn load(system: &impl System, unit: &Unit) -> Result<String, String> {
    let verb = match unit.load {
        Load::Reload => "reload",
        Load::Restart => "restart",
    };
    // The reload or restart waits for its job, as `systemctl` does, through systemd's D-Bus API.
    crate::systemd_bus::text(system, &strings(&["/usr/bin/systemctl", verb, &unit.unit]), std::time::Duration::from_secs(60))
}

fn validate(input: &Input) -> Result<(), Failure> {
    if !absolute(&input.lock) {
        return Err(invalid("lock"));
    }
    // The record folder is the executor's: no managed file or lock lies in it.
    let inside = |path: &str| path == input.recovery_dir || path.starts_with(&format!("{}/", input.recovery_dir));
    if !absolute(&input.recovery_dir) || inside(&input.lock) || input.files.iter().any(|file| inside(&file.path)) {
        return Err(invalid("recovery_dir"));
    }
    if input.files.is_empty()
        || !input.files.iter().all(|file| {
            absolute(&file.path) && file.path != input.lock && file.owner.valid() && file.from_sha256.as_ref().is_none_or(|from| DIGEST.is_match(from))
        })
    {
        return Err(invalid("files"));
    }
    if input.guarded_link.as_ref().is_some_and(|link| {
        !absolute(&link.path) || link.path.len() > 4096 || inside(&link.path)
            || link.target.is_empty() || link.target.len() > 4096 || link.target.chars().any(char::is_control)
            || !DIGEST.is_match(&link.from_link_sha256) || link.uid == u32::MAX || link.gid == u32::MAX
    }) {
        return Err(invalid("guarded_link"));
    }
    let mut paths: Vec<&str> = input.files.iter().map(|file| file.path.as_str())
        .chain(input.guarded_link.iter().map(|link| link.path.as_str())).chain([input.lock.as_str()]).collect();
    let named = paths.len();
    paths.sort_unstable();
    paths.dedup();
    if paths.len() != named {
        return Err(invalid("a file named twice, or as the lock"));
    }
    if !input.validators.iter().all(Validator::valid)
        || input.validators.iter().any(|validator| matches!(validator, Validator::Sudoers { file } if !input.files.iter().any(|managed| managed.path == *file)))
    {
        return Err(invalid("validators"));
    }
    if !input.units.iter().all(|unit| UNIT.is_match(&unit.unit)) {
        return Err(invalid("units"));
    }
    Ok(())
}

pub(crate) fn run_validator(arguments: &[String]) -> Result<String, String> {
    let words: Vec<_> = arguments.iter().map(String::as_str).collect();
    let mut command = match words.as_slice() {
        ["/usr/sbin/runuser", "-u", name, "--", "/usr/bin/caddy", flags @ ..] => {
            let account = crate::account::native_passwd(name).map_err(|error| error.to_string())?
                .ok_or_else(|| "Caddy validator account is missing".to_owned())?;
            let mut command = tokio::process::Command::new("/usr/bin/caddy");
            command.args(flags).uid(account.uid).gid(account.gid).env("HOME", account.home);
            command
        }
        [program, flags @ ..] => {
            let mut command = tokio::process::Command::new(program);
            command.args(flags);
            command
        }
        [] => return Err("missing configuration validator".into()),
    };
    command.kill_on_drop(true);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let output = tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
            .await.map_err(|_| "the configuration validator outlasted its limit".to_owned())?
            .map_err(|error| error.to_string())?;
        finish_output(&output)
    })
}
