//! Lockfile inventory without a clone or an install (`_lib/dependency_inventory.ts`): the installed packages of one source,
//! read from the blobs fetched for it. It keeps the TypeScript's results exactly, quirks included; the differential corpus
//! checks it against the TypeScript on real lockfiles.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::LazyLock,
};

use pcre2::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{js::locale_compare, policy::SourceIdentity, versions::Ecosystem};

/// Each source file and lockfile may hold at most 16 MiB, as before.
pub(crate) const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// One installed package (`PackageSchema`), in the field order the TypeScript stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Package {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) direct: bool,
    pub(crate) scopes: Vec<String>,
    pub(crate) origin: String,
}

/// Why an inventory failed; the Operation fails with `project.scan_failed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InventoryError(pub(crate) String);

impl std::fmt::Display for InventoryError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

fn fail<T>(reason: &str) -> Result<T, InventoryError> {
    Err(InventoryError(reason.to_owned()))
}

/// The fetched blobs of one source, by repository path.
pub(crate) type Files = HashMap<String, Vec<u8>>;

struct Node {
    name: String,
    version: String,
    origin: &'static str,
    dependencies: Map<String, Value>,
    scopes: BTreeSet<&'static str>,
    direct: bool,
}

/// Insertion-ordered nodes, as a JavaScript `Map`.
#[derive(Default)]
struct Nodes {
    order: Vec<String>,
    by_key: HashMap<String, Node>,
}

impl Nodes {
    fn has(&self, key: &str) -> bool {
        self.by_key.contains_key(key)
    }

    fn set(&mut self, key: String, node: Node) {
        if !self.by_key.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.by_key.insert(key, node);
    }
}

fn regex(pattern: &str) -> Regex {
    RegexBuilder::new()
        .utf(true)
        .build(pattern)
        .unwrap_or_else(|error| panic!("inventory pattern {pattern}: {error}"))
}

struct Patterns {
    unsafe_version: Regex,
    remote: Regex,
    commit: Regex,
    path_origin: Regex,
    git_origin: Regex,
    yaml_alias: Regex,
    text_path: Regex,
    name: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    Patterns {
    unsafe_version: regex(r"^(?:/|[A-Za-z]:[\\/]|file://)"),
    remote: regex(r"^(?:https?:|git[+:@]|ssh:|github:)"),
    commit: regex(r"#([a-f0-9]{40}|[a-f0-9]{64})\z"),
    path_origin: regex(r"^(?:file:|link:|workspace:|\.\.?/|/)"),
    git_origin: regex(r"^(?:git(?:\+|:)|ssh:|github:|git@)"),
    // The TypeScript's multiline `^` and `\s`.
    yaml_alias: RegexBuilder::new()
        .utf(true)
        .multi_line(true)
        .build(r"(?:^|[\t\n\x{0B}\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}:\[,{])(?:&|\*)[^\t\n\x{0B}\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF},\[\]{}]+")
        .unwrap_or_else(|error| panic!("yaml alias pattern: {error}")),
    // `text()` in dependency_results_schema.ts: no absolute local paths.
    text_path: RegexBuilder::new()
        .utf(true)
        .caseless(true)
        .build(r"(?:\bfile://|(?<![\p{L}\p{N}_./@-])/(?:home|fast|etc|tmp|root|var|Users|srv|opt|private|mnt|media|usr|run|dev|proc|sys|Volumes|workspace|workspaces)/|(?<![\p{L}\p{N}_])[a-z]:[\\/]|\\\\)")
        .unwrap_or_else(|error| panic!("text pattern: {error}")),
    name: regex(r"^(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9_][A-Za-z0-9_.-]*(?:/[A-Za-z0-9_.-]+)?\z"),
}
});

fn matches(regex: &Regex, text: &str) -> bool {
    regex.is_match(text.as_bytes()).unwrap_or(false)
}

/// `record`: an object, or `{}` for anything else.
fn record(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

fn object<'a>(
    value: Option<&'a Value>,
    label: &str,
) -> Result<&'a Map<String, Value>, InventoryError> {
    match value {
        Some(Value::Object(map)) => Ok(map),
        _ => fail(&format!("Cannot read {label}")),
    }
}

/// JavaScript truthiness of a JSON value (`undefined` is None).
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// `Number(value)` for a lockfile version field.
fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => {
            let text = super::semver::js_trim(text);
            if text.is_empty() {
                0.0
            } else {
                text.parse().unwrap_or(f64::NAN)
            }
        }
        Some(_) => f64::NAN,
    }
}

/// `String(value)`.
fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(n) if n.fract() == 0.0 && n.abs() < 1e21 => format!("{n:.0}"),
            _ => number.to_string(),
        },
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `{...a, ...b, ...c}` of three records.
fn spread(parts: [Map<String, Value>; 3]) -> Map<String, Value> {
    let mut result = Map::new();
    for part in parts {
        for (key, value) in part {
            result.insert(key, value);
        }
    }
    result
}

fn origin(raw: Option<&Value>, local: bool) -> &'static str {
    let text = raw.and_then(Value::as_str);
    if local || text.is_some_and(|text| matches(&PATTERNS.path_origin, text)) {
        "path"
    } else if text.is_some_and(|text| matches(&PATTERNS.git_origin, text)) {
        "git"
    } else {
        "registry"
    }
}

/// `safeVersion`: no local paths, and a remote resolution only when pinned to a commit.
fn safe_version(raw: Option<&Value>) -> Result<String, InventoryError> {
    let Some(text) = raw.and_then(Value::as_str).filter(|text| !text.is_empty()) else {
        return fail("unsafe_locked_version");
    };
    if matches(&PATTERNS.unsafe_version, text) {
        return fail("unsafe_locked_version");
    }
    if matches(&PATTERNS.remote, text) {
        let commit = PATTERNS
            .commit
            .captures(text.as_bytes())
            .ok()
            .flatten()
            .and_then(|c| c.get(1).map(|m| m.as_bytes().to_vec()));
        let Some(commit) = commit else {
            return fail("unverified_git_resolution");
        };
        return Ok(format!("git:{}", String::from_utf8_lossy(&commit)));
    }
    Ok(text.to_owned())
}

/// `descriptor`: `name@version`, scoped names included.
pub(crate) fn descriptor(raw: &str) -> Result<(String, String), InventoryError> {
    let raw = raw.strip_prefix("npm:").unwrap_or(raw);
    let from = if raw.starts_with('@') {
        raw.find('/').map_or(0, |slash| slash + 1)
    } else {
        0
    };
    let at = raw[from..].find('@').map(|index| index + from);
    match at {
        Some(at) if at > 0 && at != raw.len() - 1 => {
            Ok((raw[..at].to_owned(), raw[at + 1..].to_owned()))
        }
        _ => fail("Invalid package descriptor"),
    }
}

/// `text(max)` of `PackageSchema`.
fn text_ok(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.chars().count() <= max
        && !text.chars().any(char::is_control)
        && !matches(&PATTERNS.text_path, text)
}

fn read<'f>(files: &'f Files, path: &str) -> Result<&'f [u8], InventoryError> {
    let Some(bytes) = files.get(path) else {
        return fail(&format!("Cannot read {path}"));
    };
    if bytes.len() > MAX_FILE_BYTES {
        return fail("source_file_too_large");
    }
    Ok(bytes)
}

fn read_json(files: &Files, path: &str) -> Result<Map<String, Value>, InventoryError> {
    let text = String::from_utf8_lossy(read(files, path)?);
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => fail(&format!("Cannot read {path}")),
    }
}

/// `rows`: packages sorted by key as `localeCompare` sorts.
fn rows(nodes: Nodes) -> Result<Vec<Package>, InventoryError> {
    let mut keys = nodes.order.clone();
    keys.sort_by(|a, b| locale_compare(a, b));
    let mut packages = Vec::with_capacity(keys.len());
    for key in keys {
        let node = &nodes.by_key[&key];
        if node.scopes.is_empty() {
            return fail("unclassified_resolution");
        }
        let identity =
            serde_json::to_string(&[key.as_str(), node.name.as_str(), node.version.as_str()])
                .unwrap_or_default();
        let id = hex::encode(Sha256::digest(identity.as_bytes()));
        let version = safe_version(Some(&Value::from(node.version.as_str())))?;
        if !text_ok(&node.name, 512)
            || !matches(&PATTERNS.name, &node.name)
            || !text_ok(&version, 256)
        {
            return fail("invalid_package");
        }
        packages.push(Package {
            id,
            name: node.name.clone(),
            version,
            direct: node.direct,
            scopes: node
                .scopes
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            origin: node.origin.to_owned(),
        });
    }
    Ok(packages)
}

fn composer(files: &Files, prefix: &str) -> Result<Vec<Package>, InventoryError> {
    let manifest = read_json(files, &format!("{prefix}composer.json"))?;
    let lock = read_json(files, &format!("{prefix}composer.lock"))?;
    let mut nodes = Nodes::default();
    let require = record(manifest.get("require"));
    let require_dev = record(manifest.get("require-dev"));
    for (section, scope) in [("packages", "regular"), ("packages-dev", "development")] {
        let Some(Value::Array(rows)) = lock.get(section) else {
            return fail("invalid_composer_lock");
        };
        for raw in rows {
            let package = object(Some(raw), "Composer resolution")?;
            let (Some(Value::String(name)), Some(Value::String(version))) =
                (package.get("name"), package.get("version"))
            else {
                return fail("invalid_composer_resolution");
            };
            let key = format!("{name}@{version}");
            let dist = record(package.get("dist"));
            let source = record(package.get("source"));
            let direct = require.contains_key(name) || require_dev.contains_key(name);
            let mut scopes = nodes
                .by_key
                .get(&key)
                .map(|old| old.scopes.clone())
                .unwrap_or_default();
            scopes.insert(scope);
            if require.contains_key(name) {
                scopes.insert("regular");
            }
            if require_dev.contains_key(name) {
                scopes.insert("development");
            }
            let origin = if dist.get("type").and_then(Value::as_str) == Some("path") {
                "path"
            } else if truthy(dist.get("type")) {
                "registry"
            } else if source.get("type").and_then(Value::as_str) == Some("git") {
                "git"
            } else {
                "registry"
            };
            nodes.set(
                key,
                Node {
                    name: name.clone(),
                    version: version.clone(),
                    direct,
                    scopes,
                    origin,
                    dependencies: record(package.get("require")),
                },
            );
        }
    }
    // A shared transitive resolution can be required by both dependency graphs.
    let by_name: HashMap<String, String> = nodes
        .order
        .iter()
        .map(|key| (nodes.by_key[key].name.clone(), key.clone()))
        .collect();
    let mut queue: VecDeque<String> = nodes.order.iter().cloned().collect();
    while let Some(key) = queue.pop_front() {
        let (scopes, dependencies) = {
            let node = &nodes.by_key[&key];
            (
                node.scopes.clone(),
                node.dependencies.keys().cloned().collect::<Vec<_>>(),
            )
        };
        for name in dependencies {
            let Some(child_key) = by_name.get(&name) else {
                continue;
            };
            let Some(child) = nodes.by_key.get_mut(child_key) else {
                continue;
            };
            let before = child.scopes.len();
            child.scopes.extend(scopes.iter().copied());
            if before != child.scopes.len() {
                queue.push_back(child_key.clone());
            }
        }
    }
    rows(nodes)
}

fn parse_lock(text: &str, manager: &str) -> Result<Map<String, Value>, InventoryError> {
    let decoded = match manager {
        "pnpm" => {
            if matches(&PATTERNS.yaml_alias, text) {
                return fail("yaml_aliases_unsupported");
            }
            serde_yaml::from_str::<Value>(text)
                .map_err(|_| InventoryError("Cannot read pnpm lock".into()))?
        }
        "bun" => {
            // Bun's lockfile is JSON with trailing commas: drop a comma outside a string before `}` or `]`.
            let chars: Vec<char> = text.chars().collect();
            let mut output = String::with_capacity(text.len());
            let (mut quoted, mut escaped) = (false, false);
            for (index, &c) in chars.iter().enumerate() {
                if !quoted && c == ',' {
                    let rest = chars[index + 1..]
                        .iter()
                        .find(|c| !super::semver::is_js_space(**c));
                    if matches!(rest, Some('}' | ']')) {
                        continue;
                    }
                }
                output.push(c);
                if quoted && escaped {
                    escaped = false;
                } else if quoted && c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    quoted = !quoted;
                }
            }
            serde_json::from_str::<Value>(&output)
                .map_err(|_| InventoryError("Cannot read bun.lock".into()))?
        }
        _ => serde_json::from_str::<Value>(text)
            .map_err(|_| InventoryError("Cannot read package-lock.json".into()))?,
    };
    match decoded {
        Value::Object(map) => Ok(map),
        _ => fail(&format!("Cannot read {manager} lock")),
    }
}

/// `inventory`: the installed packages of one source, from its fetched manifests and lockfile only.
pub(crate) fn inventory(
    files: &Files,
    source: &SourceIdentity,
) -> Result<Vec<Package>, InventoryError> {
    let prefix = source.prefix();
    if source.ecosystem == Ecosystem::Composer {
        return composer(files, &prefix);
    }
    let manifest = read_json(files, &format!("{prefix}package.json"))?;
    let manager = source.package_manager.as_str();
    let file = match manager {
        "bun" => "bun.lock",
        "pnpm" => "pnpm-lock.yaml",
        _ => "package-lock.json",
    };
    let Some(raw) = files.get(&format!("{prefix}{file}")) else {
        return fail("lockfile_unavailable");
    };
    if raw.len() > MAX_FILE_BYTES {
        return fail("lockfile_unavailable");
    }
    let lock = parse_lock(&String::from_utf8_lossy(raw), manager)?;
    let packages = object(lock.get("packages"), "locked packages")?.clone();
    let mut nodes = Nodes::default();
    let mut roots: Vec<(String, Map<String, Value>)> = vec![(String::new(), manifest)];
    match manager {
        "npm" => {
            let version = js_number(lock.get("lockfileVersion"));
            if version != 2.0 && version != 3.0 {
                return fail("unsupported_npm_lock_version");
            }
            for (key, raw) in &packages {
                if key.is_empty() {
                    continue;
                }
                let package = object(Some(raw), "npm resolution")?;
                if package.get("link") == Some(&Value::Bool(true)) {
                    continue; // Its workspace row is inventoried once.
                }
                let local = !key.contains("node_modules/");
                let name = match package.get("name") {
                    Some(Value::String(name)) => name.clone(),
                    _ if !local => key
                        .rsplit("node_modules/")
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    _ => {
                        match read_json(files, &format!("{prefix}{key}/package.json"))?.get("name")
                        {
                            Some(Value::String(name)) => name.clone(),
                            _ => return fail("invalid_npm_resolution"),
                        }
                    }
                };
                let version = if local && !package.contains_key("version") {
                    "workspace".to_owned()
                } else {
                    safe_version(package.get("version"))?
                };
                let scopes: BTreeSet<&'static str> = if truthy(package.get("devOptional")) {
                    ["regular", "development"].into()
                } else if truthy(package.get("dev")) {
                    ["development"].into()
                } else {
                    ["regular"].into()
                };
                nodes.set(
                    key.clone(),
                    Node {
                        name,
                        version,
                        origin: origin(package.get("resolved"), local),
                        dependencies: spread([
                            record(package.get("dependencies")),
                            record(package.get("optionalDependencies")),
                            record(package.get("peerDependencies")),
                        ]),
                        direct: false,
                        scopes,
                    },
                );
                if local {
                    roots.push((
                        key.clone(),
                        read_json(files, &format!("{prefix}{key}/package.json"))?,
                    ));
                }
            }
        }
        "bun" => {
            for (key, raw) in &packages {
                let Value::Array(entry) = raw else {
                    return fail("invalid_bun_resolution");
                };
                let Some(Value::String(descriptor_text)) = entry.first() else {
                    return fail("invalid_bun_resolution");
                };
                let (name, version) = descriptor(descriptor_text)?;
                let meta = record(entry.get(2));
                let version_value = Value::from(version.as_str());
                nodes.set(
                    key.clone(),
                    Node {
                        name,
                        version: safe_version(Some(&version_value))?,
                        origin: origin(Some(&version_value), false),
                        dependencies: spread([
                            record(meta.get("dependencies")),
                            record(meta.get("optionalDependencies")),
                            record(meta.get("peerDependencies")),
                        ]),
                        scopes: BTreeSet::new(),
                        direct: false,
                    },
                );
            }
            for (path, raw) in record(lock.get("workspaces")) {
                if !path.is_empty() {
                    roots.push((path, record(Some(&raw))));
                }
            }
        }
        _ => {
            if js_number(lock.get("lockfileVersion")) != 9.0 {
                return fail("unsupported_pnpm_lock_version");
            }
            let snapshots = object(lock.get("snapshots"), "pnpm snapshots")?;
            for (key, raw) in snapshots {
                let base = key.split('(').next().unwrap_or_default();
                let package = object(packages.get(base), "pnpm package")?;
                let plain = base.strip_prefix('/').unwrap_or(base);
                let (name, version) = descriptor(plain)?;
                let snapshot = record(Some(raw));
                let resolution = record(package.get("resolution"));
                let source = if resolution.get("type").and_then(Value::as_str) == Some("directory")
                {
                    Some(Value::from("file:relative"))
                } else {
                    resolution.get("tarball").cloned()
                };
                nodes.set(
                    key.clone(),
                    Node {
                        name,
                        version: safe_version(Some(&Value::from(version.as_str())))?,
                        origin: origin(source.as_ref(), false),
                        dependencies: spread([
                            record(snapshot.get("dependencies")),
                            record(snapshot.get("optionalDependencies")),
                            Map::new(),
                        ]),
                        scopes: BTreeSet::new(),
                        direct: false,
                    },
                );
            }
            roots = record(lock.get("importers"))
                .into_iter()
                .map(|(key, value)| {
                    (
                        if key == "." { String::new() } else { key },
                        record(Some(&value)),
                    )
                })
                .collect();
        }
    }
    let resolve = |nodes: &Nodes, parent: &str, name: &str, selected: &Value| -> Option<String> {
        match manager {
            "npm" => {
                let mut prefix = parent.to_owned();
                loop {
                    let key = format!(
                        "{}node_modules/{name}",
                        if prefix.is_empty() {
                            String::new()
                        } else {
                            format!("{prefix}/")
                        }
                    );
                    let link = record(packages.get(&key));
                    if link.get("link") == Some(&Value::Bool(true))
                        && let Some(Value::String(resolved)) = link.get("resolved")
                        && nodes.has(resolved)
                    {
                        return Some(resolved.clone());
                    }
                    if nodes.has(&key) {
                        return Some(key);
                    }
                    if prefix.is_empty() {
                        return None;
                    }
                    prefix = match prefix.rfind("/node_modules/") {
                        Some(index) => prefix[..index].to_owned(),
                        None => String::new(),
                    };
                }
            }
            "bun" => [format!("{parent}/{name}"), name.to_owned()]
                .into_iter()
                .find(|key| nodes.has(key)),
            _ => {
                let version = match selected {
                    Value::String(text) => js_string(Some(&Value::from(text.as_str()))),
                    other => js_string(record(Some(other)).get("version")),
                };
                let version_value = match selected {
                    Value::String(_) => Some(selected.clone()),
                    other => record(Some(other)).get("version").cloned(),
                };
                let plain = js_string(version_value.as_ref());
                let plain = plain.strip_prefix("npm:").unwrap_or(&plain).to_owned();
                [
                    format!("{name}@{version}"),
                    format!("/{name}@{version}"),
                    plain,
                ]
                .into_iter()
                .find(|key| nodes.has(key))
            }
        }
    };
    let mut queue: VecDeque<(String, &'static str)> = VecDeque::new();
    for (path, root) in &roots {
        for section in ["dependencies", "optionalDependencies", "devDependencies"] {
            for (name, version) in record(root.get(section)) {
                let Some(key) = resolve(&nodes, path, &name, &version) else {
                    if section != "optionalDependencies" {
                        return fail("unresolved_direct_dependency");
                    }
                    continue;
                };
                if let Some(node) = nodes.by_key.get_mut(&key) {
                    node.direct = true;
                }
                queue.push_back((
                    key,
                    if section == "devDependencies" {
                        "development"
                    } else {
                        "regular"
                    },
                ));
            }
        }
    }
    let mut visited = std::collections::HashSet::new();
    while let Some((key, scope)) = queue.pop_front() {
        if !visited.insert(format!("{key}:{scope}")) {
            continue;
        }
        let dependencies = match nodes.by_key.get_mut(&key) {
            Some(node) => {
                node.scopes.insert(scope);
                node.dependencies.clone()
            }
            None => continue,
        };
        for (name, version) in dependencies {
            if let Some(child) = resolve(&nodes, &key, &name, &version) {
                queue.push_back((child, scope));
            }
        }
    }
    rows(nodes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(entries: &[(&str, &str)]) -> Files {
        entries
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn reads_an_npm_lock_with_scopes_and_direct_flags() {
        let source = SourceIdentity {
            path: ".".into(),
            ecosystem: Ecosystem::Npm,
            package_manager: "npm".into(),
        };
        let packages = inventory(
            &files(&[
                ("package.json", r#"{"dependencies":{"a":"^1.0.0"},"devDependencies":{"b":"^2.0.0"}}"#),
                (
                    "package-lock.json",
                    r#"{"lockfileVersion":3,"packages":{"":{},"node_modules/a":{"version":"1.2.0","dependencies":{"c":"*"}},
                    "node_modules/b":{"version":"2.0.1","dev":true},"node_modules/c":{"version":"0.1.0"}}}"#,
                ),
            ]),
            &source,
        )
        .unwrap();
        let summary: Vec<_> = packages
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.version.as_str(),
                    p.direct,
                    p.scopes.join(","),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("a", "1.2.0", true, "regular".into()),
                ("b", "2.0.1", true, "development".into()),
                ("c", "0.1.0", false, "regular".into())
            ]
        );
    }

    #[test]
    fn refuses_yaml_aliases_and_unpinned_git() {
        let pnpm = SourceIdentity {
            path: ".".into(),
            ecosystem: Ecosystem::Npm,
            package_manager: "pnpm".into(),
        };
        let error = inventory(
            &files(&[
                ("package.json", "{}"),
                ("pnpm-lock.yaml", "lockfileVersion: '9.0'\nx: &a 1\n"),
            ]),
            &pnpm,
        );
        assert_eq!(error.unwrap_err().0, "yaml_aliases_unsupported");
        assert_eq!(
            safe_version(Some(&Value::from("git+https://x/y.git")))
                .unwrap_err()
                .0,
            "unverified_git_resolution"
        );
        assert_eq!(
            descriptor("@scope/pkg@1.0.0").unwrap(),
            ("@scope/pkg".into(), "1.0.0".into())
        );
    }
}
