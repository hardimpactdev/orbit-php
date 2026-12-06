//! Rules owned by their exact comment (ADR 0271): `ufw.ensure_rule` with the tuple fields, and `ufw.rule.list`. The comment
//! and the list's prefix come wholly from the order, checked by charset and length only.
//!
//! The primitive writes and deletes one shape: an `allow` (plain or `route`) or a `deny` that is not a `route` rule, with
//! exact interfaces, one address, one canonical CIDR or `any` on each side, `tcp` or `udp`, one destination port and the
//! exact comment. A named inbound interface and IPv4 destination also admit any port and protocol. A `position` places
//! that one rule at ufw's logical number. The `ufw insert` argument is the stored
//! position `set_rule` walks, and only a number `get_rules_count` admits before that walk.
//! It reads ufw's own records, the `### tuple ###` lines of
//! `/etc/ufw/user.rules` and `/etc/ufw/user6.rules`, which exist whether or not the
//! firewall is active and keep each family and each comment (hex-encoded, so read whole) apart. A record belongs to the rule
//! only when its traffic, action, log and comment all match. ufw keeps one rule per traffic tuple and family, replaces it on
//! an add that differs in action, log or comment, and deletes by specification whatever comment it has, so any other
//! record with the rule's traffic refuses before any change. A rule from and to anywhere has one record per family, and the
//! primitive adds and deletes each family's record on its own, through ufw's explicit `0.0.0.0/0` and `::/0`.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use super::plan::{Input, Refusal};
use super::{Failure, IpFamily, Ufw};

/// The most rules `ufw.rule.list` answers; more refuse `firewall.output_too_large`.
pub const MAX_RULES: usize = 256;

const BAD: Refusal = "firewall.input_invalid";

/// One rule in the form `ufw.ensure_rule` takes it, without `ensure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tuple {
    /// A `ufw route` rule.
    pub route: bool,
    /// `allow`, or `deny` on a rule that is not `route`.
    pub action: String,
    /// `in on <interface>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_in: Option<String>,
    /// `out on <interface>`, on a route rule with `interface_in`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface_out: Option<String>,
    /// `any`, one address, or one canonical CIDR.
    pub source: String,
    /// `any`, one address, or one canonical CIDR.
    pub destination: String,
    /// One destination port, or `any` on an interface-scoped IPv4 rule.
    pub port: String,
    /// `tcp` or `udp`, or `any` with port `any`.
    pub protocol: String,
    /// The exact comment, from the order.
    pub comment: String,
    /// The 1-based place in ufw's numbered rules. An application profile that expands to several tuples is one place.
    /// The list omits it: a listed rule is deleted by its specification.
    #[serde(skip)]
    pub position: Option<u32>,
}

/// One rule `ufw.rule.list` answers: a tuple, or a rule under the prefix in another shape, which this primitive never
/// deletes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Entry {
    /// A rule `ufw.ensure_rule` addresses.
    Rule(Tuple),
    /// A rule in a shape Orbit never writes, or with a comment that is not exact.
    Unaddressable {
        /// Always `true`.
        unaddressable: bool,
        /// Its comment, whole.
        comment: String,
    },
}

/// `ufw.rule.list`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The rules whose comment starts with the prefix, in ufw's order, one entry for both families of a rule.
    pub rules: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    comment_prefix: String,
}

/// The traffic, action and log of one `### tuple ###` record, as ufw keeps them, and its comment decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    family: IpFamily,
    route: bool,
    action: String,
    log: String,
    protocol: String,
    port: String,
    destination: String,
    source_port: String,
    source: String,
    apps: String,
    interfaces: String,
    comment: String,
}

/// The longest comment or prefix: ufw sets no limit of its own, so the limit of iptables' comment match.
pub const MAX_COMMENT_BYTES: usize = 255;

/// Every word ufw 0.36.2 reads as syntax in a command line, compared case-insensitively. From `ufw/frontend.py`'s
/// `parse_command`: the basic, app, logging, default, status, show and rule commands it registers; and from `ufw/parser.py`'s
/// `UFWCommandRule.parse` and `UFWCommandRouteRule.parse`: the rule keys, `route`, `rule`, `log`, `log-all` and `any`.
pub const UFW_WORDS: &[&str] = &[
    "added", "after-rules", "allow", "any", "app", "basic", "before-rules", "builtins", "comment", "default", "delete",
    "deny", "disable", "enable", "from", "full", "help", "high", "in", "info", "insert", "limit", "list", "listening", "log",
    "log-all", "logging", "logging-rules", "low", "medium", "numbered", "off", "on", "out", "port", "prepend", "proto", "raw",
    "reject", "reload", "reset", "route", "rule", "show", "status", "to", "update", "user-rules", "verbose", "version",
];

/// Whether `text` is a comment or a comment prefix this primitive takes, so that ufw reads it as plain data: 1 to
/// [`MAX_COMMENT_BYTES`] bytes of letters, digits, `.`, `_`, `:`, `/` and `-`, one token with no leading `-` (no flag, such
/// as `--rootdir=`), and none of [`UFW_WORDS`]. A newline is never in it, so a comment ufw keeps over two lines never
/// matches one.
pub fn exact_comment(text: &str) -> bool {
    (1..=MAX_COMMENT_BYTES).contains(&text.len())
        && !text.starts_with('-')
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        && !UFW_WORDS.iter().any(|word| word.eq_ignore_ascii_case(text))
}

/// Whether the input takes the comment-owned form: it names any tuple field, `route`, `interface_in`, `interface_out` or
/// `destination`. Each tuple `ufw.rule.list` answers names `route` and `destination`.
pub fn addressed(input: &Input) -> bool {
    input.route.is_some()
        || input.interface_in.is_some()
        || input.interface_out.is_some()
        || input.destination.is_some()
        || input.position.is_some()
}

fn interface_shape(text: &str) -> bool {
    (1..=15).contains(&text.len())
        && text.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn port_shape(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 5
        && text.bytes().all(|b| b.is_ascii_digit())
        && !text.starts_with('0')
        && text.parse::<u32>().is_ok_and(|port| port <= 65_535)
}

/// One side of a rule: anywhere, one address, or one network of one family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Any,
    Address(IpFamily),
    Network(IpFamily),
}

/// `any`, one address as ufw writes it back, or one canonical CIDR (the network address and its prefix). A prefix of `0`
/// is `any`. A prefix of the full width is the address without a slash. Host bits and a non-canonical spelling refuse.
fn address(text: &str) -> Option<Side> {
    if text == "any" {
        return Some(Side::Any);
    }
    if text.contains('/') {
        return network(text);
    }
    let parsed = text.parse::<IpAddr>().ok().filter(|parsed| parsed.to_string() == text)?;
    Some(Side::Address(if parsed.is_ipv6() { IpFamily::Six } else { IpFamily::Four }))
}

/// A canonical CIDR, or `None` when the text is not the network ufw keeps.
fn network(text: &str) -> Option<Side> {
    let (address, prefix) = text.split_once('/')?;
    if prefix.is_empty() || prefix.starts_with('0') || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let bits: u32 = prefix.parse().ok()?;
    let ip: IpAddr = address.parse().ok()?;
    let (family, width, value) = match ip {
        IpAddr::V4(four) => (IpFamily::Four, 32_u32, u128::from(u32::from(four))),
        IpAddr::V6(six) => (IpFamily::Six, 128, u128::from(six)),
    };
    if bits == 0 || bits >= width {
        return None;
    }
    let host = width - bits;
    let mask = (1_u128 << host) - 1;
    (value & mask == 0 && format!("{ip}/{prefix}") == text).then_some(Side::Network(family))
}

/// Both families, which a rule from and to anywhere has where ufw keeps IPv6.
const BOTH: &[IpFamily] = &[IpFamily::Four, IpFamily::Six];

/// The family of a side that names an address or a network.
fn side_family(side: Side) -> Option<IpFamily> {
    match side {
        Side::Any => None,
        Side::Address(family) | Side::Network(family) => Some(family),
    }
}

/// The families the rule has records in: an address or network's family, or for a rule from and to anywhere the families
/// ufw keeps (`anywhere`). `None` when the two sides disagree or one is not an address or a network.
fn families(tuple: &Tuple, anywhere: &[IpFamily]) -> Option<Vec<IpFamily>> {
    match (address(&tuple.source)?, address(&tuple.destination)?) {
        (Side::Any, Side::Any) => Some(anywhere.to_vec()),
        (left, right) => match (side_family(left), side_family(right)) {
            (Some(a), Some(b)) if a == b => Some(vec![a]),
            (Some(family), None) | (None, Some(family)) => Some(vec![family]),
            _ => None,
        },
    }
}

/// A position places one input rule of one family. `0`, a `route` rule, and a rule from and to anywhere have none.
fn position_ok(tuple: &Tuple) -> bool {
    match tuple.position {
        None => true,
        Some(0) => false,
        Some(_) => !(tuple.route || tuple.source == "any" && tuple.destination == "any"),
    }
}

/// Whether the tuple is in the one shape this primitive writes. `deny` is an input rule, not a `route` rule.
fn valid(tuple: &Tuple) -> bool {
    matches!(tuple.action.as_str(), "allow" | "deny")
        && (tuple.action == "allow" || !tuple.route)
        && position_ok(tuple)
        && tuple.interface_in.as_deref().map_or(true, interface_shape)
        && tuple.interface_out.as_deref().map_or(true, |out| tuple.route && tuple.interface_in.is_some() && interface_shape(out))
        && (port_shape(&tuple.port) && matches!(tuple.protocol.as_str(), "tcp" | "udp")
            || interface_ipv4_any(tuple))
        && (exact_comment(&tuple.comment) || untagged_input(tuple))
        && families(tuple, BOTH).is_some()
}

/// All ports and protocols on a named inbound interface and a specific IPv4 destination.
fn interface_ipv4_any(tuple: &Tuple) -> bool {
    !tuple.route
        && tuple.interface_in.is_some()
        && tuple.port == "any"
        && tuple.protocol == "any"
        && matches!(address(&tuple.destination), Some(Side::Address(IpFamily::Four)))
        && matches!(address(&tuple.source), Some(Side::Any | Side::Address(IpFamily::Four) | Side::Network(IpFamily::Four)))
}

/// An exact legacy inbound allow that has no comment, interface, or destination narrowing.
fn untagged_input(tuple: &Tuple) -> bool {
    tuple.comment.is_empty()
        && tuple.action == "allow"
        && !tuple.route
        && tuple.interface_in.is_none()
        && tuple.interface_out.is_none()
        && tuple.destination == "any"
        && tuple.position.is_none()
        && tuple.protocol == "tcp"
        && matches!(address(&tuple.source), Some(Side::Address(IpFamily::Four)))
}

/// The words after `ufw` that add or delete the rule's record of one family, without the comment. A side that is `any` of a
/// rule from and to anywhere is written `0.0.0.0/0` or `::/0`, which ufw keeps for that family alone.
fn spec(tuple: &Tuple, family: IpFamily) -> Vec<String> {
    let anywhere = tuple.source == "any" && tuple.destination == "any";
    let side = |location: &str| match (anywhere, family) {
        (true, IpFamily::Six) => "::/0".to_owned(),
        (true, _) => "0.0.0.0/0".to_owned(),
        (false, _) => location.to_owned(),
    };
    let mut words: Vec<String> = Vec::new();
    if tuple.route {
        words.push("route".to_owned());
    }
    words.push(tuple.action.clone());
    if let Some(interface) = &tuple.interface_in {
        words.extend(["in".to_owned(), "on".to_owned(), interface.clone()]);
    }
    if let Some(interface) = &tuple.interface_out {
        words.extend(["out".to_owned(), "on".to_owned(), interface.clone()]);
    }
    words.extend(["from".to_owned(), side(&tuple.source), "to".to_owned(), side(&tuple.destination)]);
    if tuple.port != "any" {
        words.extend(["port".to_owned(), tuple.port.clone(), "proto".to_owned(), tuple.protocol.clone()]);
    }
    words
}

/// The record ufw keeps for the tuple in one family, without its comment.
fn wanted(tuple: &Tuple, family: IpFamily) -> Record {
    let anywhere = |location: &str| match (location, family) {
        ("any", IpFamily::Six) => "::/0".to_owned(),
        ("any", _) => "0.0.0.0/0".to_owned(),
        (other, _) => other.to_owned(),
    };
    let interfaces = match (&tuple.interface_in, &tuple.interface_out) {
        (Some(inbound), Some(outbound)) => format!("in_{inbound}!out_{outbound}"),
        (Some(inbound), None) => format!("in_{inbound}"),
        _ => "in".to_owned(),
    };
    Record {
        family,
        route: tuple.route,
        action: tuple.action.clone(),
        log: String::new(),
        protocol: tuple.protocol.clone(),
        port: tuple.port.clone(),
        destination: anywhere(&tuple.destination),
        source_port: "any".to_owned(),
        source: anywhere(&tuple.source),
        apps: String::new(),
        interfaces,
        comment: tuple.comment.clone(),
    }
}

/// Whether two records have the same traffic, as ufw's `UFWRule.match` compares them: all but the action, the log and the
/// comment.
fn same_traffic(a: &Record, b: &Record) -> bool {
    (&a.family, a.route, &a.protocol, &a.port, &a.destination, &a.source_port, &a.source, &a.apps, &a.interfaces)
        == (&b.family, b.route, &b.protocol, &b.port, &b.destination, &b.source_port, &b.source, &b.apps, &b.interfaces)
}

fn hex(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let decoded: Option<Vec<u8>> =
        bytes.chunks(2).map(|pair| std::str::from_utf8(pair).ok().and_then(|pair| u8::from_str_radix(pair, 16).ok())).collect();
    String::from_utf8(decoded?).ok()
}

/// An address as Rust writes the parsed value, so a record and an input compare as addresses: ufw keeps `::c000:201` as
/// `::192.0.2.1`. Anything else (`0.0.0.0/0`, a network) stays as ufw wrote it.
fn canonical(text: &str) -> String {
    text.parse::<IpAddr>().map_or_else(|_| text.to_owned(), |address| address.to_string())
}

/// One `### tuple ###` line as ufw writes it (`_write_rules`); `None` for a record outside that form.
fn record(line: &str, family: IpFamily) -> Option<Record> {
    let body = line.strip_prefix("### tuple ### ")?;
    let (body, comment) = match body.split_once(" comment=") {
        Some((body, encoded)) => (body, hex(encoded.trim())?),
        None => (body, String::new()),
    };
    let fields: Vec<&str> = body.split(' ').collect();
    let (core, apps, interfaces) = match fields.as_slice() {
        [core @ .., interfaces] if core.len() == 6 => (core, String::new(), *interfaces),
        [core @ .., dapp, sapp, interfaces] if core.len() == 6 => (core, format!("{dapp} {sapp}"), *interfaces),
        _ => return None,
    };
    let [action, protocol, port, destination, source_port, source] = core else { return None };
    let (route, action) = action.strip_prefix("route:").map_or((false, *action), |action| (true, action));
    let (action, log) = action.split_once('_').unwrap_or((action, ""));
    Some(Record {
        family,
        route,
        action: action.to_owned(),
        log: log.to_owned(),
        protocol: (*protocol).to_owned(),
        port: (*port).to_owned(),
        destination: canonical(destination),
        source_port: (*source_port).to_owned(),
        source: canonical(source),
        apps,
        interfaces: interfaces.to_owned(),
        comment,
    })
}

/// The record's rule as a tuple, when it is in the one shape this primitive writes and ufw keeps it as this primitive would.
fn tuple(record: &Record) -> Option<Tuple> {
    let anywhere = |location: &str| if matches!(location, "0.0.0.0/0" | "::/0") { "any".to_owned() } else { location.to_owned() };
    let (interface_in, interface_out) = match record.interfaces.split_once('!') {
        Some((inbound, outbound)) => (Some(inbound.strip_prefix("in_")?.to_owned()), Some(outbound.strip_prefix("out_")?.to_owned())),
        None if record.interfaces == "in" => (None, None),
        None => (Some(record.interfaces.strip_prefix("in_")?.to_owned()), None),
    };
    let tuple = Tuple {
        route: record.route,
        action: record.action.clone(),
        interface_in,
        interface_out,
        source: anywhere(&record.source),
        destination: anywhere(&record.destination),
        port: record.port.clone(),
        protocol: record.protocol.clone(),
        comment: record.comment.clone(),
        position: None,
    };
    (valid(&tuple) && families(&tuple, BOTH)?.contains(&record.family) && wanted(&tuple, record.family) == *record).then_some(tuple)
}

/// The families ufw manages: IPv6 too only when ufw can use it ([`Ufw::ipv6`]), as its backend decides.
fn usable(ufw: &impl Ufw) -> Result<&'static [IpFamily], Failure> {
    Ok(if ufw.ipv6()? { BOTH } else { &[IpFamily::Four] })
}

/// Every record of the families ufw manages, in ufw's order: like ufw, it reads `user6.rules` only when it uses IPv6. A line
/// that only looks like a record refuses.
fn records(ufw: &impl Ufw, families: &[IpFamily]) -> Result<Vec<Record>, Failure> {
    let mut all = Vec::new();
    for family in families.iter().copied() {
        for line in ufw.records(family)?.lines().filter(|line| line.starts_with("### tuple ###")) {
            all.push(record(line, family).ok_or(Failure { code: "firewall.read_failed", detail: format!("unread record: {line}") })?);
        }
    }
    Ok(all)
}

/// Checks an input with an exact comment and returns its tuple and whether it is absent.
fn owned(input: Input) -> Result<(Tuple, bool), Refusal> {
    if input.retain || !matches!(input.ensure.as_str(), "present" | "absent") {
        return Err(BAD);
    }
    let tuple = Tuple {
        route: input.route.unwrap_or(false),
        action: input.action,
        interface_in: input.interface_in,
        interface_out: input.interface_out,
        source: input.source,
        destination: input.destination.unwrap_or_else(|| "any".to_owned()),
        port: input.port,
        protocol: input.protocol,
        comment: input.comment,
        position: input.position,
    };
    if !valid(&tuple) {
        return Err(BAD);
    }
    Ok((tuple, input.ensure == "absent"))
}

/// The words that delete the rule's record of one family. The stored tuple establishes ownership before deletion.
fn delete_args(tuple: &Tuple, family: IpFamily) -> Vec<String> {
    let mut words = spec(tuple, family);
    if tuple.port != "any" && !tuple.comment.is_empty() {
        words.extend(["comment".to_owned(), tuple.comment.clone()]);
    }
    let (scope, rule) = words
        .split_first()
        .filter(|(first, _)| *first == "route")
        .map_or((None, words.as_slice()), |(first, rule)| (Some(first.as_str()), rule));
    [vec!["--force".to_owned()], scope.map(str::to_owned).into_iter().collect(), vec!["delete".to_owned()], rule.to_vec()].concat()
}

/// The words that add the rule's record of one family. `insert` is the user-facing numbered position; `None` appends.
fn add_args(tuple: &Tuple, family: IpFamily, insert: Option<u32>) -> Vec<String> {
    let mut words = Vec::new();
    if let Some(position) = insert {
        words.extend(["insert".to_owned(), position.to_string()]);
    }
    words.extend(spec(tuple, family));
    if !tuple.comment.is_empty() {
        words.extend(["comment".to_owned(), tuple.comment.clone()]);
    }
    words
}

/// An application name from a tuple field, or `None` for ufw's empty `-`.
fn app_label(raw: &str) -> Option<String> {
    (raw != "-").then(|| raw.replace("%20", " "))
}

/// The identity ufw's `UFWRule.get_app_tuple` shares across every stored tuple of one application rule, or `None` when
/// the record is not an application profile. The interface suffix is the stored field with `!` written as a space, which
/// is the suffix `get_app_tuple` builds from the interface names.
fn app_tuple(record: &Record) -> Option<String> {
    let apps = record.apps.split_once(' ')?;
    let body = match (app_label(apps.0), app_label(apps.1)) {
        (None, None) => return None,
        (None, Some(sapp)) => format!("{} {} {sapp} {}", record.port, record.destination, record.source),
        (Some(dapp), None) => format!("{dapp} {} {} {}", record.destination, record.source_port, record.source),
        (Some(destination_app), Some(source_app)) => {
            format!("{destination_app} {} {source_app} {}", record.destination, record.source)
        }
    };
    Some(format!("{body} {}", record.interfaces.replace('!', " ")))
}

/// Whether `record` takes the next number. ufw's `get_rules_count` and `get_rule_by_number` skip a later tuple whose
/// `get_app_tuple` was already seen, so an expanded application profile is one rule.
fn claims_number(record: &Record, seen: &mut Vec<String>) -> bool {
    let Some(key) = app_tuple(record) else {
        return true;
    };
    if seen.contains(&key) {
        return false;
    }
    seen.push(key);
    true
}

/// How many logical rules `family` has, as `get_rules_count` counts that family's stored tuples.
fn family_count(records: &[Record], family: IpFamily) -> usize {
    let mut seen = Vec::new();
    let mut count = 0;
    for record in records.iter().filter(|record| record.family == family) {
        if claims_number(record, &mut seen) {
            count += 1;
        }
    }
    count
}

/// The 1-based place of `wanted` in `ufw status numbered`, as `get_rule_by_number` walks IPv4 then IPv6.
fn numbered_at(records: &[Record], wanted: &Record) -> Option<u32> {
    let mut seen = Vec::new();
    let mut count = 0u32;
    for record in records {
        if !claims_number(record, &mut seen) {
            continue;
        }
        count = count.checked_add(1)?;
        if record == wanted {
            return Some(count);
        }
    }
    None
}

/// The `(destination, source, dapp, sapp)` key `set_rule` compares while it walks one family's stored tuples.
#[derive(Clone, PartialEq, Eq)]
struct InsertKey {
    destination: String,
    source: String,
    dapp: String,
    sapp: String,
}

fn insert_key(record: &Record) -> InsertKey {
    let (dapp, sapp) = record.apps.split_once(' ').unwrap_or(("", ""));
    InsertKey {
        destination: record.destination.clone(),
        source: record.source.clone(),
        dapp: app_label(dapp).unwrap_or_default(),
        sapp: app_label(sapp).unwrap_or_default(),
    }
}

/// The index where ufw 0.36.2's `set_rule` inserts at `position`. `None` when `position` is outside the stored tuples.
/// A later tuple that repeats the previous application key steps the counter on, which is the `position += 1` branch in
/// `backend_iptables.py`.
fn landing(rules: &[Record], position: u32) -> Option<usize> {
    let len = u32::try_from(rules.len()).ok()?;
    if position == 0 || position > len {
        return None;
    }
    let mut pos = position;
    let mut last = InsertKey { destination: String::new(), source: String::new(), dapp: String::new(), sapp: String::new() };
    for (count, (index, rule)) in (1u32..).zip(rules.iter().enumerate()) {
        let current = insert_key(rule);
        let reached = count == pos;
        let place_here = (last.dapp.is_empty() && last.sapp.is_empty() && count > 1)
            || (current.dapp.is_empty() && current.sapp.is_empty())
            || last != current;
        if reached && place_here {
            return Some(index);
        }
        if reached {
            pos += 1;
        }
        last = current;
    }
    Some(rules.len())
}

/// Whether inserting at stored `position` puts a plain rule at within-family logical place `within`.
fn lands(stored: &[Record], position: u32, within: usize) -> bool {
    let Some(index) = landing(stored, position) else {
        return false;
    };
    let marker = Record {
        family: IpFamily::Four,
        route: false,
        action: "allow".to_owned(),
        log: String::new(),
        protocol: "tcp".to_owned(),
        port: "1".to_owned(),
        destination: "marker".to_owned(),
        source_port: "any".to_owned(),
        source: "marker".to_owned(),
        apps: String::new(),
        interfaces: "in".to_owned(),
        comment: "marker".to_owned(),
    };
    let mut placed = Vec::with_capacity(stored.len() + 1);
    for (at, rule) in stored.iter().enumerate() {
        if at == index {
            placed.push(marker.clone());
        }
        placed.push(rule.clone());
    }
    if index == stored.len() {
        placed.push(marker.clone());
    }
    numbered_at(&placed, &marker) == u32::try_from(within).ok()
}

/// The number `ufw insert` shows for a within-family stored `position`. IPv6 numbers follow the logical IPv4 count.
fn shown_insert(family: IpFamily, position: u32, v4: usize) -> Option<u32> {
    match family {
        IpFamily::Four => Some(position),
        IpFamily::Six => u32::try_from(v4).ok()?.checked_add(position),
    }
}

/// Whether ufw 0.36.2's frontend admits `shown` before it calls `set_rule`. `get_rules_count` is the logical count.
/// A position past the IPv4 count plus the IPv6 count is refused. An IPv4 position past the IPv4 count is refused too:
/// with IPv6 off that count is zero, and with IPv6 on the frontend checks the IPv4 count on its own.
fn frontend_admits(family: IpFamily, shown: u32, rest: &[Record]) -> bool {
    let Ok(v4) = u32::try_from(family_count(rest, IpFamily::Four)) else {
        return false;
    };
    let Ok(v6) = u32::try_from(family_count(rest, IpFamily::Six)) else {
        return false;
    };
    let Some(total) = v4.checked_add(v6) else {
        return false;
    };
    if shown == 0 || shown > total {
        return false;
    }
    match family {
        IpFamily::Four => shown <= v4,
        IpFamily::Six => shown > v4,
    }
}

/// Where a new record of `family` goes among `rest`, which does not yet hold it. `None` appends. `Some` is the stored
/// position `ufw insert` passes to ufw 0.36.2's `set_rule`, when the frontend's `get_rules_count` admits that number.
/// An expanded profile's extra tuples move the stored position past the logical number. A position outside that
/// family's span, a place that walk cannot reach, or a stored position the frontend refuses, refuses.
///
/// `ufw status numbered` lists every IPv4 rule, then every IPv6 rule, and an expanded application profile is one number.
/// The next place after a family's own rules is an append, which lands at the end of that family.
fn insertion(family: IpFamily, position: u32, rest: &[Record]) -> Result<Option<u32>, Failure> {
    let v4 = family_count(rest, IpFamily::Four);
    let v6 = family_count(rest, IpFamily::Six);
    let target = usize::try_from(position).map_err(|_| Failure::from(BAD))?;
    let (start, end) = match family {
        IpFamily::Four => (1, v4 + 1),
        IpFamily::Six => (v4 + 1, v4 + v6 + 1),
    };
    if target < start || target > end {
        return Err(Failure::from(BAD));
    }
    if target == end {
        return Ok(None);
    }
    let stored: Vec<Record> = rest.iter().filter(|record| record.family == family).cloned().collect();
    let within = match family {
        IpFamily::Four => target,
        IpFamily::Six => target - v4,
    };
    let limit = u32::try_from(stored.len()).map_err(|_| Failure::from(BAD))?;
    (1..=limit)
        .filter(|pos| lands(&stored, *pos, within))
        .find_map(|pos| shown_insert(family, pos, v4).filter(|shown| frontend_admits(family, *shown, rest)))
        .ok_or(Failure::from(BAD))
        .map(Some)
}

/// Places one present rule at the position the order names. A rule already at that logical number is left alone. A rule
/// elsewhere is deleted by its specification and inserted at the admitted stored position. The delete runs only when
/// the previous place is also a position the frontend would admit on the list without the rule. If the insert fails
/// after the delete, that place is written back and the records are read again. A restored order that differs is
/// `firewall.verify_failed`.
fn place(ufw: &impl Ufw, tuple: &Tuple, managed: &[IpFamily], before: &[Record]) -> Result<u32, Failure> {
    let position = tuple.position.ok_or(Failure::from(BAD))?;
    let family = match families(tuple, managed).as_deref() {
        Some([family]) => *family,
        _ => return Err(Failure::from(BAD)),
    };
    let wanted = wanted(tuple, family);
    if numbered_at(before, &wanted) == Some(position) {
        return Ok(0);
    }
    let mut rest = before.to_vec();
    let owned = rest.iter().position(|record| record == &wanted);
    if let Some(found) = owned {
        rest.remove(found);
    }
    let insert = insertion(family, position, &rest)?;
    // Both places are checked against the list the commands will see, before the delete.
    let restore = match owned {
        Some(_) => Some(insertion(family, numbered_at(before, &wanted).ok_or(Failure::from(BAD))?, &rest)?),
        None => None,
    };
    let mut made = 0;
    if let Some(restore) = restore {
        ufw.apply(&delete_args(tuple, family))?;
        made += 1;
        if let Err(failure) = ufw.apply(&add_args(tuple, family, insert)) {
            ufw.apply(&add_args(tuple, family, restore))?;
            if records(ufw, managed)? != before {
                return Err(Failure::from("firewall.verify_failed"));
            }
            return Err(failure);
        }
    } else {
        ufw.apply(&add_args(tuple, family, insert))?;
    }
    made += 1;
    let after = records(ufw, managed)?;
    if numbered_at(&after, &wanted) != Some(position) {
        return Err(Failure::from("firewall.verify_failed"));
    }
    Ok(made)
}

/// Converges a rule owned by its exact comment and returns how many ufw changes it made: one per family, or the delete
/// and the insert when a positioned rule moves.
///
/// # Errors
///
/// `firewall.input_invalid`, `firewall.backend_inactive` (present only), `firewall.read_failed`, `firewall.rule_foreign`
/// when another record has the rule's traffic, `firewall.apply_failed`, `firewall.verify_failed` or
/// `firewall.remove_verify_failed`.
pub fn ensure(ufw: &impl Ufw, input: Input) -> Result<u32, Failure> {
    let (tuple, absent) = owned(input)?;
    if !absent {
        super::plan::inventory(&ufw.status()?)?;
    }
    let managed = usable(ufw)?;
    let before = records(ufw, managed)?;
    let mine: Vec<Record> = [IpFamily::Four, IpFamily::Six].into_iter().map(|family| wanted(&tuple, family)).collect();
    if before.iter().any(|record| mine.iter().any(|own| same_traffic(record, own) && record != own)) {
        return Err(Failure::from("firewall.rule_foreign"));
    }
    // A position places this one rule. Absent still deletes by specification, wherever the rule sits.
    if tuple.position.is_some() && !absent {
        return place(ufw, &tuple, managed, &before);
    }
    let held = |all: &[Record], family: IpFamily| all.contains(&wanted(&tuple, family));
    // Absent deletes each record left in a family ufw manages, as `ufw delete` does. Present adds each needed record that is
    // missing; ufw refuses an IPv6 address it cannot use, so that add fails instead of passing unwritten.
    let changes: Vec<IpFamily> = families(&tuple, managed)
        .ok_or(Failure::from(BAD))?
        .into_iter()
        .filter(|family| if absent { managed.contains(family) && held(&before, *family) } else { !held(&before, *family) })
        .collect();
    for family in &changes {
        let args = if absent { delete_args(&tuple, *family) } else { add_args(&tuple, *family, None) };
        ufw.apply(&args)?;
    }
    if changes.is_empty() {
        return Ok(0);
    }
    let after = records(ufw, managed)?;
    if changes.iter().any(|family| held(&after, *family) == absent) {
        return Err(Failure::from(if absent { "firewall.remove_verify_failed" } else { "firewall.verify_failed" }));
    }
    Ok(u32::try_from(changes.len()).unwrap_or(u32::MAX))
}

/// `ufw.rule.list`: the rules whose comment starts with `comment_prefix`, each a tuple or unaddressable, one entry for both
/// families of a rule. It changes nothing, and it reads an inactive firewall too.
///
/// # Errors
///
/// An empty prefix selects only untagged records. A nonempty prefix must have a comment's shape ([`exact_comment`]).
/// `firewall.input_invalid` for invalid input; `firewall.read_failed`;
/// `firewall.output_too_large` past [`MAX_RULES`].
pub fn list(ufw: &impl Ufw, input: &serde_json::Value) -> Result<Listed, Failure> {
    let prefix = serde_json::from_value::<ListInput>(input.clone())
        .ok()
        .filter(|input| input.comment_prefix.is_empty() || exact_comment(&input.comment_prefix))
        .ok_or(Failure::from(BAD))?
        .comment_prefix;
    let mut rules: Vec<Entry> = Vec::new();
    for record in records(ufw, usable(ufw)?)?.iter().filter(|record| {
        if prefix.is_empty() { record.comment.is_empty() } else { record.comment.starts_with(&prefix) }
    }) {
        let entry = tuple(record)
            .map_or_else(|| Entry::Unaddressable { unaddressable: true, comment: record.comment.clone() }, Entry::Rule);
        if !rules.contains(&entry) {
            rules.push(entry);
        }
        if rules.len() > MAX_RULES {
            return Err(Failure::from("firewall.output_too_large"));
        }
    }
    Ok(Listed { rules })
}
