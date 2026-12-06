//! The differential corpus: every answer the TypeScript inspection gave in `corpus/corpus.json` (written by `corpus/generate.ts`)
//! must come out of the Rust port unchanged. A mismatch names the case, the TypeScript answer and the Rust answer.

use std::{collections::HashMap, path::PathBuf};

use serde_json::{Map, Value, json};

use super::{
    inventory::{Files, inventory},
    js::{date_parse, locale_compare},
    manifests::{TreeEntry, changed_sources, declared, manifests},
    policy::{DependencyProject, SourceIdentity},
    registry::{Answer, RegistryFacts, composer_facts, npm_facts, npm_releases},
    semver,
    updates::{SourcePackages, updates},
    versions::{
        Ecosystem, Release, compare, composer_to_npm_range, eligible, is_major_jump,
        normalise_version, satisfies, to_range,
    },
};

fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/families/conn_tasks/project/detect/corpus")
}

fn corpus() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(folder().join("corpus.json")).expect("corpus.json"),
    )
    .expect("corpus JSON")
}

#[derive(Default)]
struct Mismatches(Vec<String>);

impl Mismatches {
    fn check(
        &mut self,
        case: impl std::fmt::Display,
        typescript: impl std::fmt::Debug + PartialEq,
        rust: impl std::fmt::Debug + PartialEq,
    ) {
        if format!("{typescript:?}") != format!("{rust:?}") {
            self.0.push(format!(
                "{case}\n    TypeScript: {typescript:?}\n    Rust:       {rust:?}"
            ));
        }
    }

    fn assert_none(self, what: &str) {
        assert!(
            self.0.is_empty(),
            "{what}: {} mismatches\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

#[test]
fn versions_ranges_dates_and_collation_match_the_typescript() {
    let c = corpus();
    let mut out = Mismatches::default();
    for row in c["versions"].as_array().unwrap() {
        let raw = row["raw"].as_str().unwrap();
        out.check(
            format!("valid({raw:?})"),
            text(&row["valid"]),
            semver::valid(raw),
        );
        out.check(
            format!("coerce({raw:?})"),
            text(&row["coerce"]),
            semver::coerce(raw).map(|v| v.text()),
        );
        out.check(
            format!("prerelease({raw:?})"),
            row["prerelease"].as_bool().unwrap(),
            semver::has_prerelease(raw),
        );
        out.check(
            format!("normaliseVersion({raw:?})"),
            text(&row["normalised"]),
            normalise_version(raw),
        );
    }
    let probes: Vec<&str> = c["probe_versions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for row in c["ranges"].as_array().unwrap() {
        let range = row["range"].as_str().unwrap();
        out.check(
            format!("validRange({range:?})"),
            row["valid"].as_bool().unwrap(),
            semver::valid_range(range),
        );
        let satisfied: Vec<&str> = probes
            .iter()
            .copied()
            .filter(|v| semver::satisfies(v, range))
            .collect();
        let expected: Vec<String> = row["satisfied"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(text)
            .collect();
        out.check(
            format!("satisfies(*, {range:?})"),
            expected,
            satisfied
                .iter()
                .map(|v| (*v).to_owned())
                .collect::<Vec<_>>(),
        );
    }
    for row in c["composer_ranges"].as_array().unwrap() {
        let constraint = row["constraint"].as_str().unwrap();
        out.check(
            format!("composerToNpmRange({constraint:?})"),
            text(&row["range"]),
            composer_to_npm_range(constraint),
        );
    }
    // toRange returns validRange's normalised text; Rust returns the range as written. Both must exist together and test alike.
    for row in c["npm_ranges"].as_array().unwrap() {
        let constraint = row["constraint"].as_str().unwrap();
        let (typescript, rust) = (text(&row["range"]), to_range(Ecosystem::Npm, constraint));
        out.check(
            format!("toRange(npm, {constraint:?}) exists"),
            typescript.is_some(),
            rust.is_some(),
        );
        if let (Some(typescript), Some(rust)) = (typescript, rust) {
            for probe in &probes {
                out.check(
                    format!("toRange(npm, {constraint:?}) on {probe}"),
                    satisfies(probe, &typescript),
                    satisfies(probe, &rust),
                );
            }
        }
    }
    for row in c["major_jumps"].as_array().unwrap() {
        let (from, to) = (row["from"].as_str().unwrap(), row["to"].as_str().unwrap());
        out.check(
            format!("isMajorJump({from}, {to})"),
            row["major"].as_bool().unwrap(),
            is_major_jump(from, to),
        );
    }
    for row in c["compares"].as_array().unwrap() {
        let (a, b) = (row["a"].as_str().unwrap(), row["b"].as_str().unwrap());
        out.check(
            format!("compare({a}, {b})"),
            row["sign"].as_i64().unwrap(),
            compare(a, b) as i64,
        );
    }
    let releases: Vec<Release> = serde_json::from_value(c["releases"].clone()).unwrap();
    let now = c["now"].as_i64().unwrap();
    for row in c["eligibles"].as_array().unwrap() {
        let current = row["current"].as_str();
        let days = row["days"].as_i64().unwrap();
        let found: Vec<String> = eligible(&releases, current, days, now)
            .iter()
            .map(|r| r.version.clone())
            .collect();
        let expected: Vec<String> = row["versions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(text)
            .collect();
        out.check(format!("eligible({current:?}, {days})"), expected, found);
    }
    let mut sorted: Vec<String> = c["collation"]["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(text)
        .collect();
    sorted.sort_by(|a, b| locale_compare(a, b));
    let expected: Vec<String> = c["collation"]["sorted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(text)
        .collect();
    out.check("localeCompare order", expected, sorted);
    for row in c["dates"].as_array().unwrap() {
        let raw = row["text"].as_str().unwrap();
        out.check(
            format!("Date.parse({raw:?})"),
            row["ms"].as_i64(),
            date_parse(raw),
        );
    }
    out.assert_none("versions, ranges, dates and collation");
}

/// The files of one fixture source, by path relative to it.
fn files(case: &str) -> Files {
    let root = folder().join("sources").join(case);
    let mut files = Files::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                files.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

fn policy(c: &Value) -> DependencyProject {
    serde_json::from_value::<DependencyProject>(c["policy"].clone())
        .expect("corpus policy")
        .validate()
        .expect("valid corpus policy")
}

#[test]
fn inventories_manifests_and_declared_ranges_match_the_typescript() {
    let c = corpus();
    let mut out = Mismatches::default();
    for case in c["inventories"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let source: SourceIdentity = serde_json::from_value(case["source"].clone()).unwrap();
        let fixture = files(name);
        let rust = inventory(&fixture, &source)
            .map(|packages| serde_json::to_value(packages).unwrap())
            .map_err(|error| error.0);
        let typescript = match (&case["packages"]["ok"], case["packages"]["error"].as_str()) {
            (Value::Array(_), _) => Ok(case["packages"]["ok"].clone()),
            (_, Some(error)) => Err(error.to_owned()),
            _ => panic!("{name}: malformed corpus row"),
        };
        out.check(format!("inventory({name})"), typescript, rust);
        let manifest_file = if source.ecosystem == Ecosystem::Composer {
            "composer.json"
        } else {
            "package.json"
        };
        let manifest: Map<String, Value> = serde_json::from_slice(&fixture[manifest_file]).unwrap();
        out.check(
            format!("declared({name})"),
            case["declared"]["ok"].clone(),
            declared(&source, &manifest)
                .map(Value::Object)
                .unwrap_or(Value::Null),
        );
    }
    let project = policy(&c);
    let sources = project.sources().unwrap();
    let tree: Vec<TreeEntry> = c["tree"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            TreeEntry::new(
                entry["path"].as_str().unwrap().into(),
                entry["sha"].as_str().unwrap().into(),
            )
            .unwrap()
        })
        .collect();
    let current = manifests(&sources, &tree).map_err(|error| error.to_string());
    out.check(
        "manifests(tree)",
        Ok::<_, String>(c["manifests"]["current"]["ok"].clone()),
        current.clone().map(Value::Object),
    );
    let previous = c["manifests"]["previous"].as_object().unwrap();
    if let Ok(current) = &current {
        let expected: Vec<String> = c["manifests"]["changed"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(text)
            .collect();
        out.check(
            "changedSources",
            expected,
            changed_sources(current, previous),
        );
    }
    let without: Vec<TreeEntry> = tree
        .iter()
        .filter(|entry| entry.path != "bun-desktop/bun.lock")
        .cloned()
        .collect();
    out.check(
        "manifests(tree without a lockfile)",
        c["manifests"]["missing"]["error"]
            .as_str()
            .map(str::to_owned),
        manifests(&sources, &without)
            .err()
            .map(|error| error.to_string()),
    );
    out.assert_none("inventories and manifests");
}

#[test]
fn recorded_registry_answers_become_the_same_facts() {
    let c = corpus();
    let now = c["now"].as_i64().unwrap();
    let recorded = c["recorded"].as_array().unwrap();
    let answer = |url_prefix: &str, body: Option<&str>| -> Answer {
        let row = recorded
            .iter()
            .find(|row| {
                row["url"].as_str().unwrap().starts_with(url_prefix)
                    && body.is_none_or(|body| row["body"].as_str() == Some(body))
            })
            .unwrap_or_else(|| panic!("no recorded answer for {url_prefix}"));
        Ok((
            row["status"].as_u64().unwrap() as u16,
            row["text"].as_str().unwrap().as_bytes().to_vec(),
        ))
    };
    let mut out = Mismatches::default();
    for name in ["psr/log", "symfony/polyfill-ctype"] {
        let facts = composer_facts(
            name,
            now,
            answer(&format!("https://repo.packagist.org/p2/{name}.json"), None),
            answer(
                &format!(
                    "https://packagist.org/api/security-advisories/?packages[]={}",
                    name.replace('/', "%2F")
                ),
                None,
            ),
        )
        .map(|facts| serde_json::to_value(facts).unwrap())
        .map_err(|error| error.0);
        out.check(
            format!("composerFacts({name})"),
            Ok::<_, String>(c["facts"][format!("composer:{name}")].clone()),
            facts,
        );
    }
    for name in ["ms", "is-number", "left-pad"] {
        let releases = npm_releases(
            name,
            answer(&format!("https://registry.npmjs.org/{name}"), None),
        )
        .unwrap();
        let versions: Vec<&str> = releases
            .iter()
            .map(|release| release.version.as_str())
            .collect();
        let request = json!({ name: versions }).to_string();
        let bulk = recorded
            .iter()
            .filter(|row| row["url"].as_str().unwrap().ends_with("/advisories/bulk"))
            .find(|row| {
                serde_json::from_str::<Value>(row["body"].as_str().unwrap())
                    .ok()
                    .is_some_and(|body| body.get(name).is_some())
            })
            .unwrap_or_else(|| panic!("no bulk request for {name}"));
        let sent: Value = serde_json::from_str(bulk["body"].as_str().unwrap()).unwrap();
        out.check(
            format!("npm bulk request({name})"),
            sent,
            serde_json::from_str::<Value>(&request).unwrap(),
        );
        let facts = npm_facts(
            name,
            now,
            releases,
            Ok((
                bulk["status"].as_u64().unwrap() as u16,
                bulk["text"].as_str().unwrap().as_bytes().to_vec(),
            )),
        )
        .map(|facts| serde_json::to_value(facts).unwrap())
        .map_err(|error| error.0);
        out.check(
            format!("npmFacts({name})"),
            Ok::<_, String>(c["facts"][format!("npm:{name}")].clone()),
            facts,
        );
    }
    // ORBIT_PACKAGIST_URL defaults to packagist.org, where the TypeScript read repo.packagist.org: the same answer, the same facts.
    let org = &c["packagist_org_p2"];
    out.check(
        "packagist.org/p2 answers",
        200,
        org["status"].as_u64().unwrap(),
    );
    let from_org = composer_facts(
        "psr/log",
        now,
        Ok((
            org["status"].as_u64().unwrap() as u16,
            org["text"].as_str().unwrap().as_bytes().to_vec(),
        )),
        answer(
            "https://packagist.org/api/security-advisories/?packages[]=psr%2Flog",
            None,
        ),
    )
    .map(|facts| serde_json::to_value(facts).unwrap())
    .map_err(|error| error.0);
    out.check(
        "composerFacts(psr/log) from packagist.org",
        Ok::<_, String>(c["facts"]["composer:psr/log"].clone()),
        from_org,
    );
    out.assert_none("registry facts");
}

#[test]
fn update_targets_match_the_typescript_on_real_and_crafted_facts() {
    let c = corpus();
    let now = c["now"].as_i64().unwrap();
    let project = policy(&c);
    let sources: Vec<SourcePackages> = c["inventories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["packages"]["ok"].is_array())
        .map(|case| {
            let mut source: SourceIdentity =
                serde_json::from_value(case["source"].clone()).unwrap();
            source.path = case["name"].as_str().unwrap().to_owned();
            SourcePackages {
                source,
                packages: serde_json::from_value(case["packages"]["ok"].clone()).unwrap(),
                declared: case["declared"]["ok"].as_object().unwrap().clone(),
            }
        })
        .collect();
    let facts: HashMap<String, RegistryFacts> = serde_json::from_value(c["facts"].clone()).unwrap();
    let mut crafted = facts.clone();
    for (key, advisories) in c["crafted_advisories"].as_object().unwrap() {
        crafted.get_mut(key).unwrap().advisories =
            serde_json::from_value(advisories.clone()).unwrap();
    }
    let mut out = Mismatches::default();
    for (label, facts) in [("real", &facts), ("crafted", &crafted)] {
        let (targets, blocked) = updates(&project, &sources, facts, now);
        out.check(
            format!("updates({label}).targets"),
            c["updates"][label]["targets"].clone(),
            serde_json::to_value(targets).unwrap(),
        );
        out.check(
            format!("updates({label}).blocked"),
            c["updates"][label]["blocked"].clone(),
            serde_json::to_value(blocked).unwrap(),
        );
    }
    out.assert_none("updates");
}

#[test]
fn package_group_requests_match_the_typescript_whole() {
    let text = std::fs::read_to_string(folder().join("requests.json")).unwrap();
    let corpus: Value = serde_json::from_str(&text).unwrap();
    let mut out = Mismatches::default();
    for case in corpus["cases"].as_array().unwrap() {
        let entry = &case["entry"];
        let project: DependencyProject = serde_json::from_value(entry.clone()).unwrap();
        let targets: Vec<super::updates::UpdateTarget> =
            serde_json::from_value(case["targets"].clone()).unwrap();
        let commit = case["commit"].as_str().unwrap();
        let built = super::request::package_request(&project, entry, commit, &targets);
        let label = format!(
            "request({}, {}, {commit})",
            entry["projectId"], case["name"]
        );
        out.check(
            label.clone(),
            case["request"].clone(),
            built.clone().unwrap_or(Value::Null),
        );
        // The stored form must be the same text, key order included: groups compare briefs as text.
        out.check(
            format!("{label} as text"),
            Value::String(case["request"].to_string()),
            Value::String(built.map(|request| request.to_string()).unwrap_or_default()),
        );
    }
    assert!(
        super::request::package_request(
            &serde_json::from_value(corpus["cases"][0]["entry"].clone()).unwrap(),
            &corpus["cases"][0]["entry"],
            "a",
            &[]
        )
        .is_none()
    );
    out.assert_none("package group requests");
}
