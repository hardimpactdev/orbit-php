//! The version helpers of the TypeScript inspection: `_lib/versions.ts` (`normaliseVersion`, `composerToNpmRange`, `toRange`,
//! `isMajorJump`) and `_lib/maintenance/batch.ts` (`compare`, `eligible`).

use std::{cmp::Ordering, sync::LazyLock};

use pcre2::bytes::{Regex, RegexBuilder};

use super::{
    js::date_parse,
    semver::{self, js_trim},
};

pub(crate) const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Ecosystem {
    Composer,
    Npm,
}

impl Ecosystem {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Composer => "composer",
            Self::Npm => "npm",
        }
    }
}

fn regex(pattern: &str, caseless: bool) -> Regex {
    // JavaScript's `\s`; patterns write JavaScript's `.` out as `{ANY}`, which stops at line terminators.
    let pattern = pattern
        .replace(r"\s", r"[\t\n\x{0B}\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]")
        .replace("{ANY}", r"[^\n\r\x{2028}\x{2029}]");
    RegexBuilder::new()
        .utf(true)
        .caseless(caseless)
        .build(&pattern.replace('$', r"\z"))
        .unwrap_or_else(|error| panic!("version pattern {pattern}: {error}"))
}

struct Patterns {
    four: Regex,
    alternatives: Regex,
    hyphen: Regex,
    terms: Regex,
    stability: Regex,
    term: Regex,
    plain: Regex,
    unsupported: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    four: regex(r"^(\d+)\.(\d+)\.(\d+)\.(\d+)({ANY}*)$", false),
    alternatives: regex(r"\s*\|\|?\s*", false),
    hyphen: regex(r"\s-\s", false),
    terms: regex(r"\s*,\s*|\s+", false),
    stability: regex(r"@(stable|RC|beta|alpha|dev)$", true),
    term: regex(r"^(\^|~|>=|<=|>|<|==|=|!=)?\s*v?([\d.x*]+{ANY}*)$", true),
    plain: regex(r"^\d+\.\d+\.\d+$", false),
    unsupported: regex(r"^(file|link|workspace|git|github|https?):", false),
});

fn text<'s>(captures: &pcre2::bytes::Captures<'s>, index: usize) -> &'s str {
    captures
        .get(index)
        .map(|m| std::str::from_utf8(m.as_bytes()).unwrap_or_default())
        .unwrap_or_default()
}

/// `text.split(regex)` for a regex without capture groups that never matches empty text.
fn split<'a>(regex: &Regex, text: &'a str) -> Vec<&'a str> {
    let mut pieces = Vec::new();
    let mut last = 0;
    for found in regex.find_iter(text.as_bytes()).flatten() {
        pieces.push(&text[last..found.start()]);
        last = found.end();
    }
    pieces.push(&text[last..]);
    pieces
}

/// `/^\d+\.\d+\.\d+$/.test(version)`.
pub(crate) fn plain(version: &str) -> bool {
    PATTERNS.plain.is_match(version.as_bytes()).unwrap_or(false)
}

/// `normaliseVersion`: a registry or lockfile version as strict SemVer, or None.
pub(crate) fn normalise_version(raw: &str) -> Option<String> {
    let trimmed = js_trim(raw);
    let v = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    if v.starts_with("dev-") || v.ends_with("-dev") {
        return None;
    }
    let candidate = match PATTERNS.four.captures(v.as_bytes()).ok().flatten() {
        Some(four) => format!(
            "{}.{}.{}{}",
            text(&four, 1),
            text(&four, 2),
            text(&four, 3),
            text(&four, 5)
        ),
        None => v.to_owned(),
    };
    semver::valid(&candidate).or_else(|| semver::coerce(&candidate).map(|version| version.text()))
}

/// The stable `M.m.p` form of a version, or None (`stable` in the TypeScript inspection).
pub(crate) fn stable(raw: &str) -> Option<String> {
    normalise_version(raw).filter(|version| plain(version))
}

/// `Number(text) + 1` printed as JavaScript prints it, for the digits, `x` and `*` a Composer tilde may hold.
fn js_number_plus_one(text: &str) -> String {
    if text.is_empty() {
        return "1".into();
    }
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return "NaN".into();
    }
    let value = text.parse::<f64>().unwrap_or(f64::INFINITY) + 1.0;
    if value < 1e21 {
        format!("{value:.0}")
    } else {
        "Infinity".into()
    }
}

fn composer_term(term: &str) -> Option<String> {
    let stripped = match PATTERNS.stability.find(term.as_bytes()).ok().flatten() {
        Some(found) => format!("{}{}", &term[..found.start()], &term[found.end()..]),
        None => term.to_owned(),
    };
    if stripped.is_empty() || stripped.starts_with("dev-") {
        return None;
    }
    let found = PATTERNS.term.captures(stripped.as_bytes()).ok().flatten()?;
    let (operator, version) = (text(&found, 1), text(&found, 2));
    if operator == "!=" {
        return None;
    }
    if operator == "~" {
        // Composer ~1.2 means >=1.2 <2.0; npm ~1.2 means <1.3. Three parts agree.
        let numbers: Vec<&str> = version.split('.').collect();
        if numbers.len() == 2 {
            return Some(format!(
                ">={}.{}.0 <{}.0.0",
                numbers[0],
                numbers[1],
                js_number_plus_one(numbers[0])
            ));
        }
    }
    Some(format!(
        "{}{version}",
        if operator == "==" { "=" } else { operator }
    ))
}

/// `composerToNpmRange`: one Composer constraint as a node-semver range, or None.
pub(crate) fn composer_to_npm_range(constraint: &str) -> Option<String> {
    let c = js_trim(constraint);
    if c.is_empty() || c.starts_with("dev-") {
        return None;
    }
    let mut alternatives = Vec::new();
    for alternative in split(&PATTERNS.alternatives, c) {
        if PATTERNS
            .hyphen
            .is_match(alternative.as_bytes())
            .unwrap_or(false)
        {
            alternatives.push(alternative.to_owned());
            continue;
        }
        let parts = split(&PATTERNS.terms, alternative)
            .into_iter()
            .filter(|part| !part.is_empty())
            .map(composer_term)
            .collect::<Option<Vec<_>>>()?;
        alternatives.push(parts.join(" "));
    }
    let range = alternatives.join(" || ");
    semver::valid_range(&range).then_some(range)
}

/// `toRange`: a declared constraint as a range satisfies() accepts, or None. An npm range is returned as written; validRange's
/// normalised text tests the same versions.
pub(crate) fn to_range(ecosystem: Ecosystem, constraint: &str) -> Option<String> {
    if ecosystem == Ecosystem::Composer {
        return composer_to_npm_range(constraint);
    }
    let c = js_trim(constraint);
    if c.starts_with("npm:") {
        let at = c.rfind('@')?;
        let tail = &c[at + 1..];
        return (c[..at].encode_utf16().count() > 4 && semver::valid_range(tail))
            .then(|| tail.to_owned());
    }
    if PATTERNS.unsupported.is_match(c.as_bytes()).unwrap_or(false) {
        return None;
    }
    semver::valid_range(c).then(|| c.to_owned())
}

pub(crate) fn satisfies(version: &str, range: &str) -> bool {
    semver::satisfies(version, range)
}

/// `isMajorJump`: the change leaves the caret range of the current version (0.x minors count).
pub(crate) fn is_major_jump(from: &str, to: &str) -> bool {
    !semver::satisfies(to, &format!("^{from}"))
}

/// `compare` of `batch.ts` for `M.m.p` versions.
pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    let parts = |v: &str| -> Vec<f64> {
        v.strip_prefix('v')
            .unwrap_or(v)
            .split('.')
            .map(|p| {
                if p.is_empty() {
                    0.0
                } else {
                    p.parse().unwrap_or(f64::NAN)
                }
            })
            .collect()
    };
    let (x, y) = (parts(a), parts(b));
    for index in 0..3 {
        let (p, q) = (
            x.get(index).copied().unwrap_or(f64::NAN),
            y.get(index).copied().unwrap_or(f64::NAN),
        );
        if p != q {
            return p.partial_cmp(&q).unwrap_or(Ordering::Equal);
        }
    }
    Ordering::Equal
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Release {
    pub(crate) version: String,
    pub(crate) published_at: String,
}

/// `eligible`: newer stable releases at least `days` old, newest first.
pub(crate) fn eligible<'r>(
    releases: &'r [Release],
    current: Option<&str>,
    days: i64,
    now: i64,
) -> Vec<&'r Release> {
    let mut found: Vec<&Release> = releases
        .iter()
        .filter(|release| {
            plain(&release.version)
                && date_parse(&release.published_at)
                    .is_some_and(|published| now - published >= days * DAY_MS)
                && current
                    .is_none_or(|current| compare(&release.version, current) == Ordering::Greater)
        })
        .collect();
    found.sort_by(|a, b| compare(&b.version, &a.version));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_composer_constraints() {
        assert_eq!(
            composer_to_npm_range("^8.2|^9.0"),
            Some("^8.2 || ^9.0".into())
        );
        assert_eq!(composer_to_npm_range("~1.2"), Some(">=1.2.0 <2.0.0".into()));
        assert_eq!(
            composer_to_npm_range(">=2.0,<2.5"),
            Some(">=2.0 <2.5".into())
        );
        assert_eq!(composer_to_npm_range("dev-main"), None);
        assert_eq!(composer_to_npm_range("!=1.0"), None);
        assert_eq!(normalise_version("v1.2.3.4"), Some("1.2.3".into()));
        assert_eq!(normalise_version("2.x-dev"), None);
        assert_eq!(stable("1.2.3-beta"), None);
        assert_eq!(
            to_range(Ecosystem::Npm, "npm:@scope/core@^1.1.0"),
            Some("^1.1.0".into())
        );
        assert_eq!(to_range(Ecosystem::Npm, "workspace:*"), None);
        assert!(is_major_jump("0.3.1", "0.4.0"));
        assert!(!is_major_jump("1.3.1", "1.9.0"));
    }
}
