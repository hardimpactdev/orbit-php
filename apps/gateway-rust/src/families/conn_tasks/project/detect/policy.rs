//! The source-owned maintenance policy of a Project (`projects.json`, `DependencyProjectSchema`) and its dependency sources
//! (`sources`, `sourceKey`, `configuredProject` of the TypeScript inspection).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::super::repository_identity;
use super::versions::{DAY_MS, Ecosystem};

const POLICY: &str = include_str!(
    "../../../../../../../swamp/extensions/behaviors/operations/project-maintenance/projects.json"
);

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DependencyProject {
    #[serde(default)]
    pub(crate) exceptions: Exceptions,
    pub(crate) project_id: i64,
    pub(crate) repository: String,
    pub(crate) worker: Worker,
    pub(crate) check: String,
    pub(crate) default_branch: String,
    #[serde(default)]
    #[allow(
        dead_code,
        reason = "Part of the policy schema; the production smoke reads it, inspection does not"
    )]
    production_smoke: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(
        dead_code,
        reason = "Part of the policy schema; the merge step reads it, inspection does not"
    )]
    dependency_auto_merge: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Worker {
    pub(crate) composer_paths: Vec<String>,
    pub(crate) js_paths: Vec<String>,
    #[serde(default)]
    pub(crate) js_package_managers: BTreeMap<String, String>,
    pub(crate) policy: BTreeMap<String, PathPolicy>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PathPolicy {
    pub(crate) minimum_release_age_days: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Exceptions {
    #[allow(dead_code, reason = "Validated as 1 on read")]
    pub(crate) schema: u8,
    pub(crate) exceptions: Vec<Exception>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Exception {
    pub(crate) path: String,
    pub(crate) manager: String,
    pub(crate) package: String,
    pub(crate) recorded_on: String,
    pub(crate) days: i64,
}

impl Default for Exceptions {
    fn default() -> Self {
        Self {
            schema: 1,
            exceptions: Vec::new(),
        }
    }
}

/// One dependency source: a folder and the ecosystem and package manager that own its lockfile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceIdentity {
    pub(crate) path: String,
    pub(crate) ecosystem: Ecosystem,
    pub(crate) package_manager: String,
}

impl SourceIdentity {
    /// `sourceKey`: `JSON.stringify([path, ecosystem, package_manager])`.
    pub(crate) fn key(&self) -> String {
        serde_json::to_string(&[
            self.path.as_str(),
            self.ecosystem.name(),
            self.package_manager.as_str(),
        ])
        .unwrap_or_default()
    }

    /// `"" | "path/"`, the prefix of the source's files in the repository.
    pub(crate) fn prefix(&self) -> String {
        if self.path == "." {
            String::new()
        } else {
            format!("{}/", self.path)
        }
    }
}

/// Why a policy cannot be used; each is a `project.scan_failed` or a named refusal of the Operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PolicyError {
    /// No entry names this Project (`project.maintenance_not_configured`).
    NotConfigured,
    /// The entry names another repository, branch or check (`project_settings_mismatch`).
    SettingsMismatch,
    /// The checked-in policy breaks its schema.
    Invalid(&'static str),
}

/// `MaintenancePath`: `.` or a relative path without empty, `.` or `..` parts.
fn maintenance_path(path: &str) -> bool {
    path == "."
        || (!path.is_empty()
            && !path.starts_with('/')
            && !(path.len() >= 2
                && path.as_bytes()[0].is_ascii_alphabetic()
                && path.as_bytes()[1] == b':')
            && !path.contains('\\')
            && !path.split('/').any(|part| matches!(part, "" | "." | "..")))
}

impl DependencyProject {
    pub(super) fn validate(self) -> Result<Self, PolicyError> {
        let worker = &self.worker;
        let unique = |paths: &[String]| paths.iter().collect::<HashSet<_>>().len() == paths.len();
        let all: Vec<&String> = worker
            .composer_paths
            .iter()
            .chain(&worker.js_paths)
            .collect();
        if self.project_id <= 0
            || self.repository.is_empty()
            || self.check.is_empty()
            || self.default_branch.is_empty()
        {
            return Err(PolicyError::Invalid("project"));
        }
        if !all.iter().all(|path| maintenance_path(path))
            || !unique(&worker.composer_paths)
            || !unique(&worker.js_paths)
            || all.is_empty()
        {
            return Err(PolicyError::Invalid("paths"));
        }
        if !worker.js_package_managers.iter().all(|(path, manager)| {
            maintenance_path(path)
                && worker.js_paths.contains(path)
                && matches!(manager.as_str(), "npm" | "bun" | "pnpm")
        }) {
            return Err(PolicyError::Invalid("package managers"));
        }
        if !worker
            .policy
            .iter()
            .all(|(path, policy)| all.contains(&path) && policy.minimum_release_age_days >= 0)
        {
            return Err(PolicyError::Invalid("policy"));
        }
        let exceptions = &self.exceptions;
        if exceptions.schema != 1
            || !exceptions.exceptions.iter().all(|row| {
                matches!(row.manager.as_str(), "composer" | "js")
                    && row.days >= 0
                    && super::js::date_parse(&format!("{}T00:00:00Z", row.recorded_on)).is_some()
                    && row.recorded_on.len() == 10
            })
        {
            return Err(PolicyError::Invalid("exceptions"));
        }
        Ok(self)
    }

    /// `sources`: the composer paths, then the JavaScript paths with their package manager.
    pub(crate) fn sources(&self) -> Result<Vec<SourceIdentity>, PolicyError> {
        let mut sources: Vec<SourceIdentity> = self
            .worker
            .composer_paths
            .iter()
            .map(|path| SourceIdentity {
                path: path.clone(),
                ecosystem: Ecosystem::Composer,
                package_manager: "composer".into(),
            })
            .collect();
        for path in &self.worker.js_paths {
            let manager = self
                .worker
                .js_package_managers
                .get(path)
                .ok_or(PolicyError::Invalid("package manager"))?;
            sources.push(SourceIdentity {
                path: path.clone(),
                ecosystem: Ecosystem::Npm,
                package_manager: manager.clone(),
            });
        }
        if sources.len() > 64
            || sources
                .iter()
                .map(SourceIdentity::key)
                .collect::<HashSet<_>>()
                .len()
                != sources.len()
        {
            return Err(PolicyError::Invalid("source_configuration_limit"));
        }
        Ok(sources)
    }

    /// The minimum release age of a source path, in days.
    pub(crate) fn minimum_days(&self, path: &str) -> i64 {
        self.worker
            .policy
            .get(path)
            .map_or(0, |policy| policy.minimum_release_age_days)
    }

    /// An exception keeps a package out of maintenance until its recorded days have passed.
    pub(crate) fn excepted(&self, path: &str, manager: &str, package: &str, now: i64) -> bool {
        self.exceptions.exceptions.iter().any(|row| {
            row.path == path
                && row.manager == manager
                && row.package == package
                && super::js::date_parse(&format!("{}T00:00:00Z", row.recorded_on))
                    .is_some_and(|recorded| now < recorded + row.days * DAY_MS)
        })
    }
}

/// The checked-in policy entry of `project_id`, as written.
pub(crate) fn policy_entry(project_id: i64) -> Option<serde_json::Value> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(POLICY).ok()?;
    entries
        .into_iter()
        .find(|entry| entry["projectId"].as_i64() == Some(project_id))
}

/// `configuredProject`: the checked-in policy of the admitted Project, when its repository, branch and check still match.
pub(crate) fn configured_project(
    project_id: i64,
    repository: &str,
    default_branch: &str,
    check: &str,
) -> Result<DependencyProject, PolicyError> {
    configured_from(POLICY, project_id, repository, default_branch, check)
}

pub(crate) fn configured_from(
    policy: &str,
    project_id: i64,
    repository: &str,
    default_branch: &str,
    check: &str,
) -> Result<DependencyProject, PolicyError> {
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(policy).map_err(|_| PolicyError::Invalid("policy file"))?;
    let entry = entries
        .into_iter()
        .find(|entry| entry["projectId"].as_i64() == Some(project_id))
        .ok_or(PolicyError::NotConfigured)?;
    let project: DependencyProject =
        serde_json::from_value(entry).map_err(|_| PolicyError::Invalid("entry"))?;
    let project = project.validate()?;
    let same_repository = repository_identity(&project.repository)
        .zip(repository_identity(repository))
        .is_some_and(|(configured, admitted)| configured == admitted);
    if !same_repository || project.default_branch != default_branch || project.check != check {
        return Err(PolicyError::SettingsMismatch);
    }
    Ok(project)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_checked_in_entry_is_valid_and_yields_sources() {
        let entries: Vec<serde_json::Value> = serde_json::from_str(POLICY).unwrap();
        for entry in entries {
            let id = entry["projectId"].as_i64().unwrap();
            let project = configured_project(
                id,
                entry["repository"].as_str().unwrap(),
                entry["defaultBranch"].as_str().unwrap(),
                entry["check"].as_str().unwrap(),
            )
            .unwrap_or_else(|error| panic!("Project {id}: {error:?}"));
            assert!(!project.sources().unwrap().is_empty());
        }
        assert_eq!(
            configured_project(-1, "x", "main", "c").unwrap_err(),
            PolicyError::NotConfigured
        );
    }

    #[test]
    fn source_keys_match_json_stringify() {
        let source = SourceIdentity {
            path: "apps/web".into(),
            ecosystem: Ecosystem::Npm,
            package_manager: "bun".into(),
        };
        assert_eq!(source.key(), r#"["apps/web","npm","bun"]"#);
    }
}
