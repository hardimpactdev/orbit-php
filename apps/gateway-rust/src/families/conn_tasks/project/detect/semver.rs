//! The parts of npm's node-semver 7.7.2 that dependency inspection uses: `valid`, `coerce`, `prerelease`, `validRange` and
//! `satisfies`, all without the loose and includePrerelease options.
//!
//! This is a port of node-semver's own code (`internal/re.js`, `classes/{semver,comparator,range}.js`), not of the semver
//! specification, so it keeps node-semver's quirks. The regular expressions are built from the same sources, made "safe" the same
//! way (`\s*` becomes at most one space), and run on PCRE2 with JavaScript's `\s`, `\d` and `$`. The differential corpus
//! (`detect/corpus/`) checks every function against node-semver itself.

use std::{cmp::Ordering, collections::HashMap, sync::LazyLock};

use pcre2::bytes::{Captures, Regex, RegexBuilder};

const MAX_LENGTH: usize = 256;
const MAX_SAFE_INTEGER: u128 = 9_007_199_254_740_991;
const MAX_SAFE_COMPONENT_LENGTH: usize = 16;
const MAX_SAFE_BUILD_LENGTH: usize = MAX_LENGTH - 6;

/// JavaScript's `\s` (WhiteSpace and LineTerminator), which `String.prototype.trim` also strips.
const JS_SPACE: &str = r"[\t\n\x{0B}\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

pub(crate) fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `text.split(/\s+/)`: empty pieces at the ends stay, as in JavaScript.
pub(crate) fn js_split_space(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if is_js_space(c) {
            pieces.push(&text[start..index]);
            let mut end = index + c.len_utf8();
            while let Some(&(next, c)) = chars.peek() {
                if !is_js_space(c) {
                    break;
                }
                end = next + c.len_utf8();
                chars.next();
            }
            start = end;
        }
    }
    pieces.push(&text[start..]);
    pieces
}

/// The regular expression sources of `internal/re.js`, as `safeRe`.
struct Sources(HashMap<&'static str, String>);

impl Sources {
    fn get(&self, name: &str) -> &str {
        &self.0[name]
    }

    fn build() -> Self {
        let ldn = "[a-zA-Z0-9-]";
        let numeric = r"0|[1-9]\d*".to_owned();
        let loose = r"\d+".to_owned();
        let nonnumeric = format!(r"\d*[a-zA-Z-]{ldn}*");
        let main = format!(r"({numeric})\.({numeric})\.({numeric})");
        let main_loose = format!(r"({loose})\.({loose})\.({loose})");
        let pid = format!("(?:{nonnumeric}|{numeric})");
        let pid_loose = format!("(?:{nonnumeric}|{loose})");
        let pre = format!(r"(?:-({pid}(?:\.{pid})*))");
        let pre_loose = format!(r"(?:-?({pid_loose}(?:\.{pid_loose})*))");
        let bid = format!("{ldn}+");
        let build = format!(r"(?:\+({bid}(?:\.{bid})*))");
        let full_plain = format!("v?{main}{pre}?{build}?");
        let loose_plain = format!(r"[v=\s]*{main_loose}{pre_loose}?{build}?");
        let gtlt = "((?:<|>)?=?)".to_owned();
        let xid = format!(r"{numeric}|x|X|\*");
        let xplain = format!(r"[v=\s]*({xid})(?:\.({xid})(?:\.({xid})(?:{pre})?{build}?)?)?");
        let c = MAX_SAFE_COMPONENT_LENGTH;
        let coerce_plain =
            format!(r"(^|[^\d])(\d{{1,{c}}})(?:\.(\d{{1,{c}}}))?(?:\.(\d{{1,{c}}}))?");
        let lone_tilde = "(?:~>?)";
        let lone_caret = r"(?:\^)";
        Self(HashMap::from([
            ("FULL", format!("^{full_plain}$")),
            ("XRANGE", format!(r"^{gtlt}\s*{xplain}$")),
            ("COERCE", format!(r"{coerce_plain}(?:$|[^\d])")),
            ("TILDETRIM", format!(r"(\s*){lone_tilde}\s+")),
            ("TILDE", format!("^{lone_tilde}{xplain}$")),
            ("CARETTRIM", format!(r"(\s*){lone_caret}\s+")),
            ("CARET", format!("^{lone_caret}{xplain}$")),
            ("COMPARATOR", format!(r"^{gtlt}\s*({full_plain})$|^$")),
            (
                "COMPARATORTRIM",
                format!(r"(\s*){gtlt}\s*({loose_plain}|{xplain})"),
            ),
            (
                "HYPHENRANGE",
                format!(r"^\s*({xplain})\s+-\s+({xplain})\s*$"),
            ),
            ("STAR", r"(<|>)?=?\s*\*".to_owned()),
            ("GTE0", r"^\s*>=\s*0\.0\.0\s*$".to_owned()),
        ]))
    }

    /// `makeSafeRegex`, then JavaScript's `\s`, `\d` and end anchor for PCRE2.
    fn compile(&self, name: &str) -> Regex {
        let mut value = self.get(name).to_owned();
        for (token, max) in [
            (r"\s", 1),
            (r"\d", MAX_LENGTH),
            ("[a-zA-Z0-9-]", MAX_SAFE_BUILD_LENGTH),
        ] {
            value = value
                .split(&format!("{token}*"))
                .collect::<Vec<_>>()
                .join(&format!("{token}{{0,{max}}}"));
            value = value
                .split(&format!("{token}+"))
                .collect::<Vec<_>>()
                .join(&format!("{token}{{1,{max}}}"));
        }
        let value = value
            .replace(r"[^\d]", "[^0-9]")
            .replace(r"[v=\s]", &format!("(?:[v=]|{JS_SPACE})"))
            .replace(r"\s", JS_SPACE)
            .replace(r"\d", "[0-9]")
            .replace('$', r"\z");
        RegexBuilder::new()
            .utf(true)
            .build(&value)
            .unwrap_or_else(|error| panic!("node-semver pattern {name}: {error}"))
    }
}

struct Patterns {
    full: Regex,
    xrange: Regex,
    coerce: Regex,
    tilde_trim: Regex,
    tilde: Regex,
    caret_trim: Regex,
    caret: Regex,
    comparator: Regex,
    comparator_trim: Regex,
    hyphen: Regex,
    star: Regex,
    gte0: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    let src = Sources::build();
    Patterns {
        full: src.compile("FULL"),
        xrange: src.compile("XRANGE"),
        coerce: src.compile("COERCE"),
        tilde_trim: src.compile("TILDETRIM"),
        tilde: src.compile("TILDE"),
        caret_trim: src.compile("CARETTRIM"),
        caret: src.compile("CARET"),
        comparator: src.compile("COMPARATOR"),
        comparator_trim: src.compile("COMPARATORTRIM"),
        hyphen: src.compile("HYPHENRANGE"),
        star: src.compile("STAR"),
        gte0: src.compile("GTE0"),
    }
});

/// A capture as JavaScript passes it to a replacer: absent and empty are both falsy.
fn group<'a>(captures: &Captures<'a>, index: usize) -> &'a str {
    captures
        .get(index)
        .map(|found| std::str::from_utf8(found.as_bytes()).unwrap_or_default())
        .unwrap_or_default()
}

/// `text.replace(regex, replacer)`; `global` replaces every match, as a `/g` regex does.
fn replace(
    regex: &Regex,
    text: &str,
    global: bool,
    replacer: impl Fn(&Captures<'_>) -> String,
) -> String {
    let mut output = String::with_capacity(text.len());
    let mut last = 0;
    for captures in regex.captures_iter(text.as_bytes()) {
        let Ok(captures) = captures else { break };
        let Some(whole) = captures.get(0) else { break };
        output.push_str(&text[last..whole.start()]);
        output.push_str(&replacer(&captures));
        last = whole.end();
        if !global {
            break;
        }
    }
    output.push_str(&text[last..]);
    output
}

fn captures<'s>(regex: &Regex, text: &'s str) -> Option<Captures<'s>> {
    regex.captures(text.as_bytes()).ok().flatten()
}

/// `+digits + 1`, written as JavaScript would print it while it stays a safe integer. Beyond that the result names an invalid
/// version, as node-semver's own result would.
fn plus_one(digits: &str) -> String {
    match digits.parse::<u128>() {
        Ok(value) if value < MAX_SAFE_INTEGER => (value + 1).to_string(),
        _ => "9007199254740993".into(),
    }
}

fn is_x(id: &str) -> bool {
    id.is_empty() || id.eq_ignore_ascii_case("x") || id == "*"
}

#[derive(Clone, Debug, PartialEq)]
enum Identifier {
    Number(u64),
    Text(String),
}

impl Identifier {
    fn text(&self) -> String {
        match self {
            Self::Number(number) => number.to_string(),
            Self::Text(text) => text.clone(),
        }
    }
}

/// `compareIdentifiers`: numeric identifiers compare as numbers and sort before text.
fn compare_identifiers(a: &str, b: &str) -> Ordering {
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    match (numeric(a), numeric(b)) {
        (true, true) => {
            let (x, y) = (
                a.parse::<f64>().unwrap_or(f64::INFINITY),
                b.parse::<f64>().unwrap_or(f64::INFINITY),
            );
            x.partial_cmp(&y).unwrap_or(Ordering::Equal)
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        // JavaScript compares strings by UTF-16 code units.
        (false, false) => a.encode_utf16().cmp(b.encode_utf16()),
    }
}

/// A parsed `SemVer` (strict).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Version {
    pub(crate) major: u64,
    pub(crate) minor: u64,
    pub(crate) patch: u64,
    prerelease: Vec<Identifier>,
}

impl Version {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw.encode_utf16().count() > MAX_LENGTH {
            return None;
        }
        let found = captures(&PATTERNS.full, js_trim(raw))?;
        let component = |index| {
            let value = group(&found, index).parse::<u128>().ok()?;
            (value <= MAX_SAFE_INTEGER).then_some(value as u64)
        };
        let (major, minor, patch) = (component(1)?, component(2)?, component(3)?);
        let prerelease = match group(&found, 4) {
            "" => Vec::new(),
            text => text
                .split('.')
                .map(|id| match id.parse::<u128>() {
                    Ok(number)
                        if id.bytes().all(|byte| byte.is_ascii_digit())
                            && number < MAX_SAFE_INTEGER =>
                    {
                        Identifier::Number(number as u64)
                    }
                    _ => Identifier::Text(id.to_owned()),
                })
                .collect(),
        };
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    /// `SemVer.version`: no build metadata.
    pub(crate) fn text(&self) -> String {
        let mut text = format!("{}.{}.{}", self.major, self.minor, self.patch);
        if !self.prerelease.is_empty() {
            text.push('-');
            text.push_str(
                &self
                    .prerelease
                    .iter()
                    .map(Identifier::text)
                    .collect::<Vec<_>>()
                    .join("."),
            );
        }
        text
    }

    pub(crate) fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }

    fn compare(&self, other: &Self) -> Ordering {
        if self.text() == other.text() {
            return Ordering::Equal;
        }
        let main = self
            .major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch));
        if main != Ordering::Equal {
            return main;
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            (true, true) => return Ordering::Equal,
            (false, false) => {}
        }
        for index in 0.. {
            match (self.prerelease.get(index), other.prerelease.get(index)) {
                (None, None) => return Ordering::Equal,
                (Some(_), None) => return Ordering::Greater,
                (None, Some(_)) => return Ordering::Less,
                (Some(a), Some(b)) if a == b => {}
                (Some(a), Some(b)) => return compare_identifiers(&a.text(), &b.text()),
            }
        }
        Ordering::Equal
    }
}

/// `semver.valid`.
pub(crate) fn valid(raw: &str) -> Option<String> {
    Version::parse(raw).map(|version| version.text())
}

/// `semver.coerce` without options: the first `M[.m[.p]]` in the text.
pub(crate) fn coerce(raw: &str) -> Option<Version> {
    let found = captures(&PATTERNS.coerce, raw)?;
    let or_zero = |text: &str| {
        if text.is_empty() {
            "0".to_owned()
        } else {
            text.to_owned()
        }
    };
    Version::parse(&format!(
        "{}.{}.{}",
        group(&found, 2),
        or_zero(group(&found, 3)),
        or_zero(group(&found, 4))
    ))
}

/// `semver.prerelease(version) !== null`.
pub(crate) fn has_prerelease(raw: &str) -> bool {
    Version::parse(raw).is_some_and(|version| version.is_prerelease())
}

#[derive(Clone, Debug)]
struct Comparator {
    operator: String,
    version: Option<Version>,
    value: String,
}

impl Comparator {
    fn parse(raw: &str) -> Option<Self> {
        let comp = js_split_space(js_trim(raw)).join(" ");
        let found = captures(&PATTERNS.comparator, &comp)?;
        let mut operator = group(&found, 1).to_owned();
        if operator == "=" {
            operator.clear();
        }
        let version = match group(&found, 2) {
            "" => None,
            text => Some(Version::parse(text)?),
        };
        let value = version.as_ref().map_or_else(String::new, |version| {
            format!("{operator}{}", version.text())
        });
        Some(Self {
            operator,
            version,
            value,
        })
    }

    fn test(&self, candidate: &Version) -> bool {
        let Some(version) = &self.version else {
            return true;
        };
        let order = candidate.compare(version);
        match self.operator.as_str() {
            "" => order == Ordering::Equal,
            ">" => order == Ordering::Greater,
            ">=" => order != Ordering::Less,
            "<" => order == Ordering::Less,
            "<=" => order != Ordering::Greater,
            _ => false,
        }
    }
}

/// A parsed node-semver `Range`.
#[derive(Clone, Debug)]
pub(crate) struct Range {
    set: Vec<Vec<Comparator>>,
}

impl Range {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let raw = js_split_space(js_trim(raw)).join(" ");
        let mut set = Vec::new();
        for part in raw.split("||") {
            let comparators = parse_range(js_trim(part))?;
            if !comparators.is_empty() {
                set.push(comparators);
            }
        }
        if set.is_empty() {
            return None;
        }
        if set.len() > 1 {
            let first = set[0].clone();
            set.retain(|comparators| comparators[0].value != "<0.0.0-0");
            if set.is_empty() {
                set = vec![first];
            } else if set.len() > 1
                && let Some(any) = set.iter().find(|c| c.len() == 1 && c[0].value.is_empty())
            {
                set = vec![any.clone()];
            }
        }
        Some(Self { set })
    }

    pub(crate) fn test(&self, raw: &str) -> bool {
        let Some(version) = Version::parse(raw) else {
            return false;
        };
        self.set
            .iter()
            .any(|comparators| test_set(comparators, &version))
    }
}

fn test_set(comparators: &[Comparator], version: &Version) -> bool {
    if !comparators
        .iter()
        .all(|comparator| comparator.test(version))
    {
        return false;
    }
    if version.is_prerelease() {
        return comparators.iter().any(|comparator| {
            comparator.version.as_ref().is_some_and(|allowed| {
                allowed.is_prerelease()
                    && (allowed.major, allowed.minor, allowed.patch)
                        == (version.major, version.minor, version.patch)
            })
        });
    }
    true
}

fn parse_range(range: &str) -> Option<Vec<Comparator>> {
    let p = &*PATTERNS;
    let range = replace(&p.hyphen, range, false, hyphen);
    let range = replace(&p.comparator_trim, &range, true, |c| {
        format!("{}{}{}", group(c, 1), group(c, 2), group(c, 3))
    });
    let range = replace(&p.tilde_trim, &range, true, |c| format!("{}~", group(c, 1)));
    let range = replace(&p.caret_trim, &range, true, |c| format!("{}^", group(c, 1)));
    let joined = range
        .split(' ')
        .map(parse_comparator)
        .collect::<Vec<_>>()
        .join(" ");
    let list = js_split_space(&joined)
        .into_iter()
        .map(|comp| replace(&p.gte0, js_trim(comp), false, |_| String::new()))
        .collect::<Vec<_>>();
    // node-semver builds every comparator before it looks for the null set, so a later invalid one still invalidates the range.
    let comparators = list
        .iter()
        .map(|raw| Comparator::parse(raw))
        .collect::<Option<Vec<_>>>()?;
    let mut values: Vec<Comparator> = Vec::new();
    for comparator in comparators {
        if comparator.value == "<0.0.0-0" {
            return Some(vec![comparator]);
        }
        match values
            .iter_mut()
            .find(|existing| existing.value == comparator.value)
        {
            Some(existing) => *existing = comparator,
            None => values.push(comparator),
        }
    }
    if values.len() > 1 {
        values.retain(|comparator| !comparator.value.is_empty());
    }
    Some(values)
}

fn parse_comparator(comp: &str) -> String {
    let p = &*PATTERNS;
    let comp = js_split_space(js_trim(comp))
        .into_iter()
        .map(|c| replace(&p.caret, c, false, caret))
        .collect::<Vec<_>>()
        .join(" ");
    let comp = js_split_space(js_trim(&comp))
        .into_iter()
        .map(|c| replace(&p.tilde, c, false, tilde))
        .collect::<Vec<_>>()
        .join(" ");
    let comp = js_split_space(&comp)
        .into_iter()
        .map(|c| replace(&p.xrange, js_trim(c), false, xrange))
        .collect::<Vec<_>>()
        .join(" ");
    replace(&p.star, js_trim(&comp), false, |_| String::new())
}

fn tilde(c: &Captures<'_>) -> String {
    let (major, minor, patch, pre) = (group(c, 1), group(c, 2), group(c, 3), group(c, 4));
    if is_x(major) {
        String::new()
    } else if is_x(minor) {
        format!(">={major}.0.0 <{}.0.0-0", plus_one(major))
    } else if is_x(patch) {
        format!(">={major}.{minor}.0 <{major}.{}.0-0", plus_one(minor))
    } else if !pre.is_empty() {
        format!(
            ">={major}.{minor}.{patch}-{pre} <{major}.{}.0-0",
            plus_one(minor)
        )
    } else {
        format!(">={major}.{minor}.{patch} <{major}.{}.0-0", plus_one(minor))
    }
}

fn caret(c: &Captures<'_>) -> String {
    let (major, minor, patch, pre) = (group(c, 1), group(c, 2), group(c, 3), group(c, 4));
    if is_x(major) {
        String::new()
    } else if is_x(minor) {
        format!(">={major}.0.0 <{}.0.0-0", plus_one(major))
    } else if is_x(patch) {
        if major == "0" {
            format!(">={major}.{minor}.0 <{major}.{}.0-0", plus_one(minor))
        } else {
            format!(">={major}.{minor}.0 <{}.0.0-0", plus_one(major))
        }
    } else if !pre.is_empty() {
        if major == "0" {
            if minor == "0" {
                format!(
                    ">={major}.{minor}.{patch}-{pre} <{major}.{minor}.{}-0",
                    plus_one(patch)
                )
            } else {
                format!(
                    ">={major}.{minor}.{patch}-{pre} <{major}.{}.0-0",
                    plus_one(minor)
                )
            }
        } else {
            format!(">={major}.{minor}.{patch}-{pre} <{}.0.0-0", plus_one(major))
        }
    } else if major == "0" {
        if minor == "0" {
            format!(
                ">={major}.{minor}.{patch} <{major}.{minor}.{}-0",
                plus_one(patch)
            )
        } else {
            format!(">={major}.{minor}.{patch} <{major}.{}.0-0", plus_one(minor))
        }
    } else {
        format!(">={major}.{minor}.{patch} <{}.0.0-0", plus_one(major))
    }
}

fn xrange(c: &Captures<'_>) -> String {
    let whole = group(c, 0).to_owned();
    let mut gtlt = group(c, 1).to_owned();
    let (major, minor, patch) = (group(c, 2), group(c, 3), group(c, 4));
    let xmajor = is_x(major);
    let xminor = xmajor || is_x(minor);
    let xpatch = xminor || is_x(patch);
    if gtlt == "=" && xpatch {
        gtlt.clear();
    }
    let mut pre = "";
    if xmajor {
        if gtlt == ">" || gtlt == "<" {
            "<0.0.0-0".into()
        } else {
            "*".into()
        }
    } else if !gtlt.is_empty() && xpatch {
        let (mut major, mut minor, mut patch) =
            (major.to_owned(), minor.to_owned(), "0".to_owned());
        if xminor {
            minor = "0".into();
        }
        if gtlt == ">" {
            gtlt = ">=".into();
            if xminor {
                major = plus_one(&major);
                minor = "0".into();
                patch = "0".into();
            } else {
                minor = plus_one(&minor);
                patch = "0".into();
            }
        } else if gtlt == "<=" {
            gtlt = "<".into();
            if xminor {
                major = plus_one(&major);
            } else {
                minor = plus_one(&minor);
            }
        }
        if gtlt == "<" {
            pre = "-0";
        }
        format!("{gtlt}{major}.{minor}.{patch}{pre}")
    } else if xminor {
        format!(">={major}.0.0 <{}.0.0-0", plus_one(major))
    } else if xpatch {
        format!(">={major}.{minor}.0 <{major}.{}.0-0", plus_one(minor))
    } else {
        whole
    }
}

fn hyphen(c: &Captures<'_>) -> String {
    let (from_all, fm_major, fm_minor, fm_patch) =
        (group(c, 1), group(c, 2), group(c, 3), group(c, 4));
    let (to_all, to_major, to_minor, to_patch, to_pre) = (
        group(c, 7),
        group(c, 8),
        group(c, 9),
        group(c, 10),
        group(c, 11),
    );
    let from = if is_x(fm_major) {
        String::new()
    } else if is_x(fm_minor) {
        format!(">={fm_major}.0.0")
    } else if is_x(fm_patch) {
        format!(">={fm_major}.{fm_minor}.0")
    } else {
        // With or without a prerelease: includePrerelease is off.
        format!(">={from_all}")
    };
    let to = if is_x(to_major) {
        String::new()
    } else if is_x(to_minor) {
        format!("<{}.0.0-0", plus_one(to_major))
    } else if is_x(to_patch) {
        format!("<{to_major}.{}.0-0", plus_one(to_minor))
    } else if !to_pre.is_empty() {
        format!("<={to_major}.{to_minor}.{to_patch}-{to_pre}")
    } else {
        format!("<={to_all}")
    };
    js_trim(&format!("{from} {to}")).to_owned()
}

/// `semver.validRange(range) !== null`.
pub(crate) fn valid_range(raw: &str) -> bool {
    Range::parse(raw).is_some()
}

/// `semver.satisfies(version, range)`.
pub(crate) fn satisfies(version: &str, range: &str) -> bool {
    Range::parse(range).is_some_and(|range| range.test(version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_node_semver_on_known_cases() {
        assert_eq!(valid("v1.2.3+build.5"), Some("1.2.3".into()));
        assert_eq!(valid(" =1.2.3"), None);
        assert_eq!(valid("1.2.3-beta.01"), None);
        assert_eq!(coerce("v2.4").map(|v| v.text()), Some("2.4.0".into()));
        assert_eq!(
            coerce("release-12.0.3.4").map(|v| v.text()),
            Some("12.0.3".into())
        );
        assert!(satisfies("1.4.0", "^1.2"));
        assert!(!satisfies("2.0.0", "^1.2"));
        assert!(satisfies("0.2.9", "~0.2.3"));
        assert!(!satisfies("1.3.0-beta.1", "^1.2.0"));
        assert!(satisfies("1.3.0-beta.2", ">=1.3.0-beta.1 <2"));
        assert!(satisfies("1.5.0", "1.2.3 - 1.6"));
        assert!(satisfies("3.0.0", ">=2.0.0 <2.1.0 || >=3.0.0"));
        assert!(satisfies("7.0.0", "*"));
        assert!(!valid_range("^1.2.3 foo"));
        assert!(valid_range(""));
        assert!(has_prerelease("1.0.0-rc.1"));
    }
}
