//! Which files decide each source's packages (`manifests`), which sources changed since the last inspection (`changedSources`),
//! and the constraints a manifest declares (`declared`), as the TypeScript inspection computed them.

use serde_json::{Map, Value};

use super::{js::locale_compare, policy::SourceIdentity, versions::Ecosystem};

/// One blob of the Git tree at the inspected commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TreeEntry {
    pub(crate) path: String,
    pub(crate) sha: String,
}

/// Why a scan cannot go on; the Operation fails with `project.scan_failed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScanError {
    ManifestMissing(String),
    InvalidManifestSection(String),
    InvalidTreeEntry,
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManifestMissing(path) => write!(out, "manifest_missing: {path}"),
            Self::InvalidManifestSection(section) => {
                write!(out, "invalid_manifest_section: {section}")
            }
            Self::InvalidTreeEntry => out.write_str("invalid_tree_entry"),
        }
    }
}

fn blob_sha(sha: &str) -> bool {
    (40..=64).contains(&sha.len())
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl TreeEntry {
    /// `TreeEntrySchema`: a non-empty path and a lowercase hex blob SHA.
    pub(crate) fn new(path: String, sha: String) -> Result<Self, ScanError> {
        if path.is_empty() || !blob_sha(&sha) {
            return Err(ScanError::InvalidTreeEntry);
        }
        Ok(Self { path, sha })
    }
}

fn lock_name(manager: &str) -> &'static str {
    match manager {
        "bun" => "bun.lock",
        "pnpm" => "pnpm-lock.yaml",
        _ => "package-lock.json",
    }
}

/// `manifests`: source key -> repository path -> blob SHA, the files that decide one source's installed packages.
pub(crate) fn manifests(
    sources: &[SourceIdentity],
    tree: &[TreeEntry],
) -> Result<Map<String, Value>, ScanError> {
    let mut result = Map::new();
    for source in sources {
        let base = source.prefix();
        let wanted = match source.ecosystem {
            Ecosystem::Composer => [
                format!("{base}composer.json"),
                format!("{base}composer.lock"),
            ],
            Ecosystem::Npm => [
                format!("{base}package.json"),
                format!("{base}{}", lock_name(&source.package_manager)),
            ],
        };
        let mut files: Vec<(&str, &str)> = Vec::new();
        for entry in tree {
            let parts: Vec<&str> = entry.path.split('/').collect();
            let workspace_manifest = source.ecosystem == Ecosystem::Npm
                && entry.path.starts_with(&base)
                && entry.path.ends_with("/package.json")
                && !parts.contains(&"node_modules")
                && !parts.contains(&"vendor");
            if wanted.contains(&entry.path) || workspace_manifest {
                // A later tree entry of the same path replaces the earlier one, as an object key would.
                match files.iter_mut().find(|(path, _)| *path == entry.path) {
                    Some(existing) => existing.1 = &entry.sha,
                    None => files.push((&entry.path, &entry.sha)),
                }
            }
        }
        for required in &wanted {
            if !files.iter().any(|(path, _)| path == required) {
                return Err(ScanError::ManifestMissing(required.clone()));
            }
        }
        files.sort_by(|(a, _), (b, _)| locale_compare(a, b));
        let files: Map<String, Value> = files
            .into_iter()
            .map(|(path, sha)| (path.to_owned(), Value::from(sha)))
            .collect();
        result.insert(source.key(), Value::Object(files));
    }
    Ok(result)
}

/// `changedSources`: sources whose file set or any blob SHA differs from the last inspection, and sources the policy dropped;
/// sorted as JavaScript's default sort does (UTF-16 code units).
pub(crate) fn changed_sources(
    current: &Map<String, Value>,
    previous: &Map<String, Value>,
) -> Vec<String> {
    let mut keys: Vec<&String> = current.keys().collect();
    for key in previous.keys() {
        if !current.contains_key(key) {
            keys.push(key);
        }
    }
    let text = |map: &Map<String, Value>, key: &str| {
        serde_json::to_string(map.get(key).unwrap_or(&Value::Null)).unwrap_or_default()
    };
    let mut changed: Vec<String> = keys
        .into_iter()
        .filter(|key| text(current, key) != text(previous, key))
        .cloned()
        .collect();
    changed.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    changed
}

/// `declared`: the direct constraints a manifest names, so a major target is one its range does not allow yet.
pub(crate) fn declared(
    source: &SourceIdentity,
    manifest: &Map<String, Value>,
) -> Result<Map<String, Value>, ScanError> {
    let sections: &[&str] = match source.ecosystem {
        Ecosystem::Composer => &["require", "require-dev"],
        Ecosystem::Npm => &["dependencies", "devDependencies", "optionalDependencies"],
    };
    let mut result = Map::new();
    for section in sections {
        let Some(value) = manifest.get(*section) else {
            continue;
        };
        let Value::Object(entries) = value else {
            return Err(ScanError::InvalidManifestSection((*section).to_owned()));
        };
        for (name, constraint) in entries {
            if let Value::String(constraint) = constraint {
                // A later section's constraint replaces an earlier one at the same key position, as in JavaScript.
                result.insert(name.clone(), Value::from(constraint.as_str()));
            }
        }
    }
    Ok(result)
}
