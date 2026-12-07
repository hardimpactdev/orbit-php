//! Update targets under the Project policy (`updates` of `_lib/maintenance/inspect.ts`): majors for direct dependencies whose
//! declared range does not allow the newest eligible release yet, and the lowest eligible fix for any installed package an
//! advisory affects.

use std::{cmp::Ordering, collections::HashMap, sync::LazyLock};

use pcre2::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    inventory::Package,
    js::locale_compare,
    policy::{DependencyProject, SourceIdentity},
    registry::RegistryFacts,
    versions::{Ecosystem, compare, eligible, is_major_jump, satisfies, stable, to_range},
};

/// The packages of one source and the constraints its manifest declares (`SourcePackagesSchema`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourcePackages {
    pub(crate) source: SourceIdentity,
    pub(crate) packages: Vec<Package>,
    pub(crate) declared: Map<String, Value>,
}

/// `UpdateTargetSchema`, in the field order the TypeScript stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UpdateTarget {
    pub(crate) path: String,
    pub(crate) manager: String,
    pub(crate) package: String,
    pub(crate) version: String,
    pub(crate) purpose: String,
    pub(crate) advisories: Vec<String>,
    pub(crate) advisory_urls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Blocked {
    pub(crate) path: String,
    pub(crate) manager: String,
    pub(crate) package: String,
    pub(crate) reason: String,
}

const PACKAGE_PATTERN: &str =
    r"/^(?:@[a-z0-9][a-z0-9_.-]*\/)?[a-z0-9][a-z0-9_.-]*(?:\/[a-z0-9][a-z0-9_.-]*)?$/i";
const VERSION_PATTERN: &str = r"/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/";

struct Patterns {
    package: Regex,
    version: Regex,
    composer: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    let build = |pattern: &str, caseless: bool| {
        RegexBuilder::new()
            .utf(true)
            .caseless(caseless)
            .build(pattern)
            .unwrap_or_else(|error| panic!("target pattern: {error}"))
    };
    Patterns {
        package: build(
            r"^(?:@[a-z0-9][a-z0-9_.-]*/)?[a-z0-9][a-z0-9_.-]*(?:/[a-z0-9][a-z0-9_.-]*)?\z",
            true,
        ),
        version: build(
            r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\z",
            false,
        ),
        composer: build(r"^[a-z0-9][a-z0-9_.-]*/[a-z0-9][a-z0-9_.-]*\z", false),
    }
});

fn matches(regex: &Regex, text: &str) -> bool {
    regex.is_match(text.as_bytes()).unwrap_or(false)
}

/// `z.string().url().startsWith("https://")` for an advisory link.
fn https_url(url: &str) -> bool {
    url.starts_with("https://")
        && reqwest::Url::parse(url)
            .is_ok_and(|parsed| parsed.host_str().is_some_and(|host| !host.is_empty()))
}

/// `UpdateTargetSchema.safeParse`: the target, or zod's issue messages joined by "; ".
fn validate(target: UpdateTarget) -> Result<UpdateTarget, String> {
    let mut issues = Vec::new();
    if !matches(&PATTERNS.package, &target.package) {
        issues.push(format!(
            "Invalid string: must match pattern {PACKAGE_PATTERN}"
        ));
    }
    if !matches(&PATTERNS.version, &target.version) {
        issues.push(format!(
            "Invalid string: must match pattern {VERSION_PATTERN}"
        ));
    }
    if target.advisories.iter().any(String::is_empty) {
        issues.push("Too small: expected string to have >=1 characters".into());
    }
    if target.advisory_urls.iter().any(|url| !https_url(url)) {
        issues.push("Invalid string: must start with \"https://\"".into());
    }
    if (target.purpose == "security") != !target.advisories.is_empty()
        || target.advisories.len() != target.advisory_urls.len()
    {
        issues.push("security needs current advisory IDs and source URLs".into());
    }
    if target.manager == "composer" && !matches(&PATTERNS.composer, &target.package) {
        issues.push("invalid Composer package".into());
    }
    if target.manager == "js" && target.package.contains('/') && !target.package.starts_with('@') {
        issues.push("invalid JS package".into());
    }
    if issues.is_empty() {
        Ok(target)
    } else {
        Err(issues.join("; "))
    }
}

/// `key` of `batch.ts`.
pub(crate) fn key(manager: &str, path: &str, package: &str) -> String {
    format!("{manager}:{path}:{package}")
}

/// The union of two security targets' advisories, ids sorted as JavaScript's default sort does.
fn merged(prior: Option<&UpdateTarget>, next: &UpdateTarget) -> Option<(Vec<String>, Vec<String>)> {
    let prior = prior.filter(|prior| prior.purpose == "security")?;
    let mut rows: Vec<(String, String)> = Vec::new();
    for target in [prior, next] {
        for (id, url) in target.advisories.iter().zip(&target.advisory_urls) {
            match rows.iter_mut().find(|(existing, _)| existing == id) {
                Some(row) => row.1 = url.clone(),
                None => rows.push((id.clone(), url.clone())),
            }
        }
    }
    rows.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    Some(rows.into_iter().unzip())
}

/// `updates`: the targets (sorted by key as `localeCompare` sorts) and the packages that could not get one.
pub(crate) fn updates(
    project: &DependencyProject,
    sources: &[SourcePackages],
    facts: &HashMap<String, RegistryFacts>,
    now: i64,
) -> (Vec<UpdateTarget>, Vec<Blocked>) {
    let mut targets: Vec<(String, UpdateTarget)> = Vec::new();
    let mut blocked = Vec::new();
    let set = |targets: &mut Vec<(String, UpdateTarget)>, key: String, target: UpdateTarget| {
        match targets.iter_mut().find(|(k, _)| *k == key) {
            Some(existing) => existing.1 = target,
            None => targets.push((key, target)),
        }
    };
    for SourcePackages {
        source,
        packages,
        declared,
    } in sources
    {
        let manager = if source.ecosystem == Ecosystem::Composer {
            "composer"
        } else {
            "js"
        };
        let days = project.minimum_days(&source.path);
        for row in packages {
            let fact = facts.get(&format!("{}:{}", source.ecosystem.name(), row.name));
            let current = stable(&row.version);
            let (Some(fact), Some(current)) = (fact, current) else {
                continue;
            };
            if row.origin != "registry" || project.excepted(&source.path, manager, &row.name, now) {
                continue;
            }
            let identity = |version: String,
                            purpose: &str,
                            advisories: Vec<String>,
                            advisory_urls: Vec<String>| UpdateTarget {
                path: source.path.clone(),
                manager: manager.into(),
                package: row.name.clone(),
                version,
                purpose: purpose.into(),
                advisories,
                advisory_urls,
            };
            let target_key = key(manager, &source.path, &row.name);
            let affecting: Vec<_> = fact
                .advisories
                .iter()
                .filter(|advisory| satisfies(&current, &advisory.affected))
                .collect();
            if !affecting.is_empty() {
                let releases = eligible(&fact.releases, Some(&current), days, now);
                let fix = releases.iter().rev().find(|release| {
                    !fact
                        .advisories
                        .iter()
                        .any(|advisory| satisfies(&release.version, &advisory.affected))
                });
                let verified = affecting.iter().all(|advisory| {
                    advisory
                        .url
                        .as_deref()
                        .is_some_and(|url| url.starts_with("https://"))
                });
                let parsed = fix.filter(|_| verified).map(|fix| {
                    validate(identity(
                        fix.version.clone(),
                        "security",
                        affecting
                            .iter()
                            .map(|advisory| advisory.id.clone())
                            .collect(),
                        affecting
                            .iter()
                            .map(|advisory| advisory.url.clone().unwrap_or_default())
                            .collect(),
                    ))
                });
                match parsed {
                    Some(Ok(next)) => {
                        // Several locked copies of one package share a target: keep the highest fix and every advisory.
                        let prior = targets
                            .iter()
                            .find(|(k, _)| *k == target_key)
                            .map(|(_, target)| target.clone());
                        let union = merged(prior.as_ref(), &next);
                        let mut chosen = match &prior {
                            Some(prior)
                                if prior.purpose == "security"
                                    && compare(&next.version, &prior.version)
                                        != Ordering::Greater =>
                            {
                                prior.clone()
                            }
                            _ => next,
                        };
                        if let Some((advisories, advisory_urls)) = union {
                            chosen.advisories = advisories;
                            chosen.advisory_urls = advisory_urls;
                        }
                        set(&mut targets, target_key, chosen);
                    }
                    _ => blocked.push(Blocked {
                        path: source.path.clone(),
                        manager: manager.into(),
                        package: row.name.clone(),
                        reason: if fix.is_some() {
                            "Advisory has no verified source URL"
                        } else {
                            "No eligible release fixes the advisory"
                        }
                        .into(),
                    }),
                }
                continue;
            }
            let constraint = declared
                .get(&row.name)
                .and_then(Value::as_str)
                .and_then(|range| to_range(source.ecosystem, range));
            let Some(constraint) = constraint.filter(|_| row.direct) else {
                continue;
            };
            let releases = eligible(&fact.releases, Some(&current), days, now);
            let Some(newest) = releases.first() else {
                continue;
            };
            if satisfies(&newest.version, &constraint) || !is_major_jump(&current, &newest.version)
            {
                continue;
            }
            match validate(identity(
                newest.version.clone(),
                "major",
                Vec::new(),
                Vec::new(),
            )) {
                Ok(target) => set(&mut targets, target_key, target),
                Err(reason) => blocked.push(Blocked {
                    path: source.path.clone(),
                    manager: manager.into(),
                    package: row.name.clone(),
                    reason,
                }),
            }
        }
    }
    targets.sort_by(|(a, _), (b, _)| locale_compare(a, b));
    (
        targets.into_iter().map(|(_, target)| target).collect(),
        blocked,
    )
}
