//! Registry and advisory facts per package (`composerFacts`, `npmFacts`, `fresh`, `registryPackages` of the TypeScript
//! inspection), cached across Projects for a day in `project_registry_facts`.
//!
//! The parsers take the registry's answers, so the differential corpus can feed them recorded bodies; `fetch_facts` reads the
//! answers from the configured origins (`ORBIT_PACKAGIST_URL`, `ORBIT_NPM_REGISTRY_URL`).

use std::{collections::HashMap, time::Duration};

use futures_util::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    inventory::Package,
    js::{date_parse, iso_string, locale_compare},
    policy::SourceIdentity,
    versions::{DAY_MS, Ecosystem, Release, stable, to_range},
};

/// Registry reads one inspection runs at once, as before.
pub(crate) const CONCURRENCY: usize = 8;

/// The largest registry answer read: npm's biggest package documents are tens of MB.
pub(crate) const MAX_ANSWER_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Advisory {
    pub(crate) id: String,
    pub(crate) url: Option<String>,
    pub(crate) affected: String,
}

/// `RegistryFactsSchema`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RegistryFacts {
    pub(crate) ecosystem: Ecosystem,
    pub(crate) name: String,
    pub(crate) fetched_at: String,
    pub(crate) releases: Vec<Release>,
    pub(crate) advisories: Vec<Advisory>,
}

impl RegistryFacts {
    /// The cache key, `${ecosystem}:${name}`.
    pub(crate) fn key(&self) -> String {
        format!("{}:{}", self.ecosystem.name(), self.name)
    }
}

/// Why facts could not be read; the Operation fails with `project.scan_failed`. The text names the step, as before
/// (`packagist_404`, `npm_invalid_json`, ...), never a response body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegistryError(pub(crate) String);

/// A registry answer: its HTTP status and body, or no answer.
pub(crate) type Answer = Result<(u16, Vec<u8>), RegistryError>;

/// `json(response, what)`: the decoded body of a 2xx answer.
fn decode(answer: Answer, what: &str) -> Result<Value, RegistryError> {
    let (status, body) = answer?;
    if !(200..300).contains(&status) {
        return Err(RegistryError(format!("{what}_{status}")));
    }
    serde_json::from_slice(&body).map_err(|_| RegistryError(format!("{what}_invalid_json")))
}

fn invalid(what: &str) -> RegistryError {
    RegistryError(format!("{what}_invalid_shape"))
}

/// `z.record(z.string(), z.array(z.record(z.string(), z.unknown())))`.
fn rows_by_name(value: Option<&Value>, what: &str) -> Result<Map<String, Value>, RegistryError> {
    let Some(Value::Object(map)) = value else {
        return Err(invalid(what));
    };
    let valid = map
        .values()
        .all(|rows| matches!(rows, Value::Array(items) if items.iter().all(Value::is_object)));
    if valid {
        Ok(map.clone())
    } else {
        Err(invalid(what))
    }
}

/// `fetchedAt` passes `z.iso.datetime()` only as a UTC `Z` time; `iso_string` always writes one.
fn facts(
    ecosystem: Ecosystem,
    name: &str,
    now: i64,
    releases: Vec<Release>,
    advisories: Vec<Advisory>,
) -> Result<RegistryFacts, RegistryError> {
    if name.is_empty()
        || advisories
            .iter()
            .any(|a| a.id.is_empty() || a.affected.is_empty())
    {
        return Err(invalid("facts"));
    }
    Ok(RegistryFacts {
        ecosystem,
        name: name.to_owned(),
        fetched_at: iso_string(now),
        releases,
        advisories,
    })
}

/// `composerFacts` from Packagist's minified p2 document and its security advisories.
pub(crate) fn composer_facts(
    name: &str,
    now: i64,
    package: Answer,
    advisories: Answer,
) -> Result<RegistryFacts, RegistryError> {
    let body = decode(package, "packagist")?;
    let packages = rows_by_name(body.get("packages"), "packagist")?;
    let Some(Value::Array(rows)) = packages.get(name) else {
        return Err(RegistryError("packagist_package_missing".into()));
    };
    // Each release repeats only the fields that changed.
    let mut inherited = Map::new();
    let mut releases = Vec::new();
    for row in rows {
        if let Value::Object(row) = row {
            for (key, value) in row {
                inherited.insert(key.clone(), value.clone());
            }
        }
        let version = inherited
            .get("version")
            .and_then(Value::as_str)
            .and_then(stable);
        if let (Some(version), Some(Value::String(time))) = (version, inherited.get("time")) {
            releases.push(Release {
                version,
                published_at: time.clone(),
            });
        }
    }
    let body = decode(advisories, "packagist_advisories")?;
    let rows = rows_by_name(body.get("advisories"), "packagist_advisories")?;
    let mut found = Vec::new();
    if let Some(Value::Array(items)) = rows.get(name) {
        for row in items {
            let range = row
                .get("affectedVersions")
                .and_then(Value::as_str)
                .and_then(|affected| to_range(Ecosystem::Composer, &affected.replace('|', "||")));
            if let (Some(Value::String(id)), Some(range)) = (row.get("advisoryId"), range) {
                found.push(Advisory {
                    id: id.clone(),
                    url: row.get("link").and_then(Value::as_str).map(str::to_owned),
                    affected: range,
                });
            }
        }
    }
    facts(Ecosystem::Composer, name, now, releases, found)
}

/// The parts of an npm package document `npmFacts` reads. Each version's manifest is skipped, not kept: a popular package's
/// document is tens of MB.
#[derive(Deserialize)]
struct NpmDocument {
    name: String,
    #[serde(default)]
    versions: Option<HashMap<String, serde::de::IgnoredAny>>,
    #[serde(default)]
    time: Option<Map<String, Value>>,
}

/// The versions npm's bulk advisory request names, from the package document (`npmFacts`' first half).
pub(crate) fn npm_releases(name: &str, package: Answer) -> Result<Vec<Release>, RegistryError> {
    let (status, body) = package?;
    if !(200..300).contains(&status) {
        return Err(RegistryError(format!("npm_{status}")));
    }
    let document: NpmDocument =
        serde_json::from_slice(&body).map_err(|error| match error.classify() {
            serde_json::error::Category::Data => invalid("npm"),
            _ => RegistryError("npm_invalid_json".into()),
        })?;
    let (versions, time) = (
        document.versions.unwrap_or_default(),
        document.time.unwrap_or_default(),
    );
    if !time.values().all(Value::is_string) {
        return Err(invalid("npm"));
    }
    if document.name != name {
        return Err(RegistryError("npm_foreign_package".into()));
    }
    // `time` also lists unpublished releases; only those still in `versions` can be installed.
    Ok(time
        .iter()
        .filter_map(|(raw, published)| {
            let version = stable(raw)?;
            (version == *raw && versions.contains_key(raw)).then(|| Release {
                version,
                published_at: published.as_str().unwrap_or_default().to_owned(),
            })
        })
        .collect())
}

/// `npmFacts`' second half: the advisories npm's bulk endpoint returned for those releases.
pub(crate) fn npm_facts(
    name: &str,
    now: i64,
    releases: Vec<Release>,
    advisories: Answer,
) -> Result<RegistryFacts, RegistryError> {
    let body = decode(advisories, "npm_advisories")?;
    let rows = rows_by_name(Some(&body), "npm_advisories")?;
    let mut found = Vec::new();
    if let Some(Value::Array(items)) = rows.get(name) {
        for row in items {
            let id = match row.get("id") {
                Some(Value::String(id)) => Some(id.clone()),
                Some(Value::Number(number)) => Some(js_number_text(number)),
                _ => None,
            };
            if let (Some(id), Some(Value::String(affected))) = (id, row.get("vulnerable_versions"))
            {
                found.push(Advisory {
                    id,
                    url: row.get("url").and_then(Value::as_str).map(str::to_owned),
                    affected: affected.clone(),
                });
            }
        }
    }
    facts(Ecosystem::Npm, name, now, releases, found)
}

fn js_number_text(number: &serde_json::Number) -> String {
    match number.as_f64() {
        Some(value) if value.fract() == 0.0 && value.abs() < 1e21 => format!("{value:.0}"),
        _ => number.to_string(),
    }
}

/// A fact is reused for a day: new releases and advisories appear without any repository change.
pub(crate) fn fresh(facts: Option<&RegistryFacts>, now: i64) -> bool {
    facts
        .and_then(|facts| date_parse(&facts.fetched_at))
        .is_some_and(|fetched| now - fetched < DAY_MS)
}

/// A package one inspection needs facts for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Wanted {
    pub(crate) ecosystem: Ecosystem,
    pub(crate) name: String,
}

/// `registryPackages`: each registry package of the sources once, sorted as `localeCompare` sorts `ecosystem:name`.
pub(crate) fn registry_packages(sources: &[(SourceIdentity, Vec<Package>)]) -> Vec<Wanted> {
    let mut seen: Vec<(String, Wanted)> = Vec::new();
    for (source, packages) in sources {
        for row in packages.iter().filter(|row| row.origin == "registry") {
            let key = format!("{}:{}", source.ecosystem.name(), row.name);
            if !seen.iter().any(|(existing, _)| *existing == key) {
                seen.push((
                    key,
                    Wanted {
                        ecosystem: source.ecosystem,
                        name: row.name.clone(),
                    },
                ));
            }
        }
    }
    seen.sort_by(|(a, _), (b, _)| locale_compare(a, b));
    seen.into_iter().map(|(_, wanted)| wanted).collect()
}

/// `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// The origins the registry reads go to (`ForgeUrls`).
#[derive(Clone, Debug)]
pub(crate) struct Origins {
    pub(crate) packagist: String,
    pub(crate) npm_registry: String,
}

async fn answer(request: reqwest::RequestBuilder, what: &str) -> Answer {
    let response = request
        .send()
        .await
        .map_err(|_| RegistryError(format!("{what}_unreachable")))?;
    let status = response.status().as_u16();
    // At most MAX_ANSWER_BYTES per answer: up to CONCURRENCY answers are read at once inside the Gateway.
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ANSWER_BYTES as u64)
    {
        return Err(RegistryError(format!("{what}_too_large")));
    }
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| RegistryError(format!("{what}_unreachable")))?
    {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err(RegistryError(format!("{what}_too_large")));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

/// Read one package's facts from its registry.
pub(crate) async fn fetch(
    client: &reqwest::Client,
    origins: &Origins,
    wanted: &Wanted,
    now: i64,
) -> Result<RegistryFacts, RegistryError> {
    let name = &wanted.name;
    match wanted.ecosystem {
        Ecosystem::Composer => {
            let package = answer(
                client.get(format!("{}/p2/{name}.json", origins.packagist)),
                "packagist",
            )
            .await;
            let advisories = answer(
                client.get(format!(
                    "{}/api/security-advisories/?packages[]={}",
                    origins.packagist,
                    encode_uri_component(name)
                )),
                "packagist_advisories",
            )
            .await;
            composer_facts(name, now, package, advisories)
        }
        Ecosystem::Npm => {
            let package = answer(
                client.get(format!(
                    "{}/{}",
                    origins.npm_registry,
                    name.replacen('/', "%2F", 1)
                )),
                "npm",
            )
            .await;
            let releases = npm_releases(name, package)?;
            let versions: Vec<&str> = releases
                .iter()
                .map(|release| release.version.as_str())
                .collect();
            let advisories = answer(
                client
                    .post(format!(
                        "{}/-/npm/v1/security/advisories/bulk",
                        origins.npm_registry
                    ))
                    .header("content-type", "application/json")
                    .body(json!({ name.as_str(): versions }).to_string()),
                "npm_advisories",
            )
            .await;
            npm_facts(name, now, releases, advisories)
        }
    }
}

/// The client registry reads use: no redirects, a per-request timeout, Orbit's user agent.
pub(crate) fn client() -> Result<reqwest::Client, RegistryError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("orbit-gateway")
        .build()
        .map_err(|_| RegistryError("registry_client_unavailable".into()))
}

/// Refresh every stale package, at most `CONCURRENCY` at once. The first failure fails the whole refresh, as before.
pub(crate) async fn fetch_all(
    origins: &Origins,
    stale: &[Wanted],
    now: i64,
) -> Result<Vec<RegistryFacts>, RegistryError> {
    let client = client()?;
    stream::iter(stale.to_vec())
        .map(|wanted| {
            // Owned captures keep the stream's futures Send for the engine worker.
            let (client, origins) = (client.clone(), origins.clone());
            async move { fetch(&client, &origins, &wanted, now).await }
        })
        .buffer_unordered(CONCURRENCY)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(body: Value) -> Answer {
        Ok((200, body.to_string().into_bytes()))
    }

    #[test]
    fn reads_minified_packagist_releases_and_advisories() {
        let facts = composer_facts(
            "acme/lib",
            0,
            ok(json!({"packages": {"acme/lib": [
                {"version": "v2.0.0", "time": "2024-02-01T00:00:00+00:00"},
                {"version": "1.9.0"},
                {"version": "2.1.0-beta1", "time": "2024-03-01T00:00:00+00:00"}
            ]}})),
            ok(json!({"advisories": {"acme/lib": [{"advisoryId": "PKSA-1", "link": "https://x.test/1", "affectedVersions": ">=1.0,<1.9.1|>=2.0,<2.0.1"}]}})),
        )
        .unwrap();
        assert_eq!(
            facts
                .releases
                .iter()
                .map(|r| (r.version.as_str(), r.published_at.as_str()))
                .collect::<Vec<_>>(),
            [
                ("2.0.0", "2024-02-01T00:00:00+00:00"),
                ("1.9.0", "2024-02-01T00:00:00+00:00"),
            ]
        );
        assert_eq!(facts.advisories[0].affected, ">=1.0 <1.9.1 || >=2.0 <2.0.1");
        assert_eq!(facts.fetched_at, "1970-01-01T00:00:00.000Z");
        assert_eq!(
            composer_facts("acme/lib", 0, Ok((404, vec![])), ok(json!({})))
                .unwrap_err()
                .0,
            "packagist_404"
        );
    }

    #[test]
    fn keeps_only_installable_npm_releases() {
        let releases = npm_releases(
            "@s/p",
            ok(json!({"name": "@s/p", "versions": {"1.0.0": {}, "2.0.0": {}}, "time": {"created": "x", "1.0.0": "2024-01-01T00:00:00.000Z", "1.5.0": "2024-01-02T00:00:00.000Z", "2.0.0": "2024-02-01T00:00:00.000Z"}})),
        )
        .unwrap();
        assert_eq!(
            releases
                .iter()
                .map(|r| r.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0", "2.0.0"]
        );
        let facts = npm_facts("@s/p", 0, releases, ok(json!({"@s/p": [{"id": 1096, "url": "https://g.test/a", "vulnerable_versions": "<2.0.0"}]}))).unwrap();
        assert_eq!(
            facts.advisories,
            [Advisory {
                id: "1096".into(),
                url: Some("https://g.test/a".into()),
                affected: "<2.0.0".into()
            }]
        );
        assert_eq!(
            npm_releases("a", ok(json!({"name": "b"}))).unwrap_err().0,
            "npm_foreign_package"
        );
        assert_eq!(encode_uri_component("vendor/pkg"), "vendor%2Fpkg");
    }
}
