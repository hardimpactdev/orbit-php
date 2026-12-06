//! The firewall family of the executor (ADR 0271).
//!
//! **nftables (phase 1, `firewall.policy.*`).** The Gateway sends a Node's whole policy; the executor renders the one
//! `inet` table the policy names with a lockout floor ([`policy`]) and replaces it in one atomic netlink batch
//! ([`nft`], [`nl`], [`kernel`]). [`store`] keeps the generations, the pending/applied files, confirm and rollback, and
//! the boot restore. No `nft` or `ufw` program runs on this path.
//!
//! **ufw (until PR 3 removes it).** `ufw.ensure_rule`, a desired-state primitive on one ufw rule, and `ufw.rule.list`,
//! a read of ufw's rules under one comment prefix. The Gateway sends one typed rule. The primitive reads the Node's own
//! table, places the rule by Orbit's order ([`plan`]), applies each change as an argument list it builds itself, reads
//! the table again and checks it. A rule that names the tuple fields is addressed by its full tuple and owned by its
//! exact comment ([`owned`]). The executor refuses it on a Node whose backend flag says `nft`.

#[cfg(target_os = "linux")]
mod dnat;
#[cfg(target_os = "linux")]
pub mod kernel;
pub mod netread;
pub mod nft;
pub mod nl;
pub mod owned;
pub mod plan;
pub mod policy;
pub mod store;

#[cfg(test)]
mod owned_tests;
#[cfg(test)]
mod tests;

use std::process::Command;

use plan::{check, inventory, validated, Input, Refusal};

const UFW: &str = "/usr/sbin/ufw";
const TIMEOUT: &str = "/usr/bin/timeout";

/// A setting line of ufw's defaults, as `_get_defaults` matches it.
static DEFAULT: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r#"^\w+="?\w+"?"#).expect("the setting pattern is a valid regex"));

/// Why `ufw.ensure_rule` failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs, such as ufw's own error. Never sent to the Gateway.
    pub detail: String,
}

impl From<Refusal> for Failure {
    fn from(code: Refusal) -> Self {
        Self { code, detail: String::new() }
    }
}

/// How the primitive reaches ufw. The Node's ufw in production; a double in the tests.
pub trait Ufw {
    /// The output of `ufw status numbered`.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed` when ufw cannot be read.
    fn status(&self) -> Result<String, Failure>;

    /// ufw's own rule records of one family, `/etc/ufw/user.rules` or `/etc/ufw/user6.rules`, which ufw keeps whether or
    /// not the firewall is active.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed` when the file cannot be read.
    fn records(&self, family: IpFamily) -> Result<String, Failure>;

    /// Whether ufw uses IPv6, as its backend's `use_ipv6` decides: its `IPV6` setting is `yes`, read from `/etc/default/ufw`
    /// and `/etc/ufw/ufw.conf` as ufw reads it, and `/proc/sys/net/ipv6` exists.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed` when the file cannot be read.
    fn ipv6(&self) -> Result<bool, Failure>;

    /// Runs `ufw` with these arguments.
    ///
    /// # Errors
    ///
    /// `firewall.apply_failed` when ufw refuses the change.
    fn apply(&self, args: &[String]) -> Result<(), Failure>;
}

/// One of ufw's two address families, each with its own record file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IpFamily {
    /// IPv4: `/etc/ufw/user.rules`.
    Four,
    /// IPv6: `/etc/ufw/user6.rules`.
    Six,
}

/// The Node's own ufw, each call bounded by `timeout`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NodeUfw;

impl Ufw for NodeUfw {
    fn status(&self) -> Result<String, Failure> {
        match Command::new(TIMEOUT).args(["30", UFW, "status", "numbered"]).output() {
            Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
            Ok(output) => Err(Failure {
                code: "firewall.read_failed",
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            }),
            Err(error) => Err(Failure { code: "firewall.read_failed", detail: error.to_string() }),
        }
    }

    fn records(&self, family: IpFamily) -> Result<String, Failure> {
        file(match family {
            IpFamily::Four => "/etc/ufw/user.rules",
            IpFamily::Six => "/etc/ufw/user6.rules",
        })
    }

    fn ipv6(&self) -> Result<bool, Failure> {
        // As ufw's `_get_defaults` reads it: both files, the later line wins, keys and values lower-cased and unquoted.
        let mut ipv6 = None;
        for path in ["/etc/default/ufw", "/etc/ufw/ufw.conf"] {
            for line in file(path)?.lines() {
                if !DEFAULT.is_match(line) {
                    continue;
                }
                let mut parts = line.trim().split('=');
                if let (Some(key), Some(value)) = (parts.next(), parts.next()) {
                    if key.eq_ignore_ascii_case("ipv6") {
                        ipv6 = Some(value.to_lowercase().trim_matches(['"', '\'']).to_owned());
                    }
                }
            }
        }
        // ufw's `use_ipv6`: the setting, and the kernel's IPv6.
        Ok(ipv6.as_deref() == Some("yes") && std::path::Path::new("/proc/sys/net/ipv6").exists())
    }

    fn apply(&self, args: &[String]) -> Result<(), Failure> {
        match Command::new(TIMEOUT).arg("60").arg(UFW).args(args).output() {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(Failure {
                code: "firewall.apply_failed",
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            }),
            Err(error) => Err(Failure { code: "firewall.apply_failed", detail: error.to_string() }),
        }
    }
}

/// One of ufw's own files, at most 8 MiB.
fn file(path: &str) -> Result<String, Failure> {
    use std::io::Read;
    let failed = |detail: String| Failure { code: "firewall.read_failed", detail };
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(8 << 20).read_to_string(&mut text))
        .map_err(|error| failed(format!("{path}: {error}")))?;
    if text.len() >= 8 << 20 {
        return Err(failed(format!("{path}: over 8 MiB")));
    }
    Ok(text)
}

/// Converges one rule and returns how many ufw changes it made; 0 means the rule was already right.
///
/// A partial apply is not rolled back: a repeat of the same order reads the table again and repairs only the missing
/// lines.
///
/// # Errors
///
/// A [`Failure`] with `firewall.input_invalid`, `firewall.backend_inactive`, `firewall.read_failed`,
/// `firewall.apply_failed`, `firewall.verify_failed` or `firewall.remove_verify_failed`; with the tuple fields also
/// `firewall.rule_foreign` ([`owned::ensure`]).
pub fn ensure_rule(ufw: &impl Ufw, input: &serde_json::Value) -> Result<u32, Failure> {
    let input = serde_json::from_value::<Input>(input.clone()).map_err(|_| Failure::from("firewall.input_invalid"))?;
    if owned::addressed(&input) {
        return owned::ensure(ufw, input);
    }
    let rule = validated(input).map_err(Failure::from)?;
    let before = ufw.status()?;
    let commands = plan::plan(&rule, inventory(&before)?);
    for args in &commands {
        ufw.apply(args)?;
    }
    let after = if commands.is_empty() { before } else { ufw.status()? };
    check(&rule, &inventory(&after)?)?;
    Ok(u32::try_from(commands.len()).unwrap_or(u32::MAX))
}

/// `ufw.rule.list`: the rules whose comment starts with the input's `comment_prefix`, as typed tuples.
///
/// # Errors
///
/// See [`owned::list`].
pub fn rule_list(ufw: &impl Ufw, input: &serde_json::Value) -> Result<owned::Listed, Failure> {
    owned::list(ufw, input)
}

/// The optional inputs that this family's actions take, each with its block of the capability report and the wire name of the action that takes
/// it: the report (`features`) names those of the enabled actions, block by block, and the Gateway sends an input only to a
/// Node that names it.
#[must_use]
pub fn features() -> &'static [(u8, &'static str, &'static [&'static str])] {
    &[
        // `ufw.ensure_rule` takes a rule's tuple, owned by its exact comment, is receipt-fenced, and places a deny, a CIDR and a position.
        (4, "ufw.ensure_rule", &["ufw.ensure_rule_tuple", "ufw.ensure_rule_fenced", "ufw.ensure_rule_placed"]),
        (4, "ufw.ensure_rule", &["ufw.ensure_rule_untagged_input"]),
        (4, "ufw.ensure_rule", &["ufw.ensure_rule_interface_ipv4_any"]),
        (4, "ufw.rule.list", &["ufw.rule.list_untagged"]),
    ]
}
