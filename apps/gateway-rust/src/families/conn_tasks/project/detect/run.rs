//! One Project inspection (`project.detect`), before any write lock (design note F3): the GitHub App token, the commit and its
//! tree, the changed blobs, the lockfile inventory, registry facts and update targets. The result is a `Prepared` outcome that
//! settlement writes in one short transaction, or the error code the Operation fails with.

use std::collections::HashMap;

use futures_util::{StreamExt as _, stream};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{
    cache,
    inventory::{Files, inventory},
    js::{date_parse, iso_string},
    manifests::{TreeEntry, changed_sources, declared, manifests},
    policy::{DependencyProject, PolicyError, configured_project},
    registry::{self, Origins, RegistryFacts, fresh, registry_packages},
    updates::{Blocked, SourcePackages, UpdateTarget, updates},
    versions::{DAY_MS, Ecosystem},
};
use crate::activity_http::gateway_db;

/// The largest blob a scan reads, well above multi-MB lockfiles; the inventory itself reads at most 16 MiB per file.
const MAX_BLOB_BYTES: usize = 32 * 1024 * 1024;
/// Blob reads one scan runs at once.
const BLOB_CONCURRENCY: usize = 8;

pub(crate) const SCAN_FAILED: &str = "project.scan_failed";
pub(crate) const NOT_CONFIGURED: &str = "project.maintenance_not_configured";
pub(crate) const TOKEN_UNAVAILABLE: &str = "operation.github_token_unavailable";

/// The admitted Project, as the Operation input holds it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct Admitted {
    pub(crate) id: i64,
    pub(crate) repository: String,
    pub(crate) default_branch: String,
    pub(crate) check: String,
}

impl From<&super::super::Snapshot> for Admitted {
    fn from(project: &super::super::Snapshot) -> Self {
        Self {
            id: project.id,
            repository: project.repository.clone(),
            default_branch: project.default_branch.clone(),
            check: project.check.clone(),
        }
    }
}

/// What a finished scan writes: the parts of `project_inspections` it read, and the facts it fetched.
#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) revision: Option<i64>,
    pub(crate) commit: String,
    pub(crate) manifests: Map<String, Value>,
    pub(crate) changed: usize,
    /// Set when a source changed and its packages were listed again.
    pub(crate) sources: Option<Vec<SourcePackages>>,
    /// Set when the registries were checked (daily, or when packages changed).
    pub(crate) registries_checked_at: Option<String>,
    /// Set with the registries check.
    pub(crate) updates: Option<(Vec<UpdateTarget>, Vec<Blocked>)>,
    pub(crate) fetched: Vec<RegistryFacts>,
    /// With `open` and at least one target: the package group request settlement admits.
    pub(crate) request: Option<Value>,
    /// The Gateway's model of each role from its env file (`ORBIT_TASKS_COPY_<ROLE>_MODEL`), read before any lock.
    pub(crate) gateway_models: (Option<String>, Option<String>),
}

#[derive(Default)]
struct Previous {
    revision: Option<i64>,
    manifests: Map<String, Value>,
    sources: Vec<SourcePackages>,
    due: bool,
}

/// The last publication and the inventory the scan will use.
async fn previous(project: i64, now: i64) -> laravel::Result<Previous> {
    let row = gateway_db()?
        .query("select revision, manifests, sources, registry_checked_at from project_inspections where project_id = ?")
        .bind(project)
        .select_one_as::<(i64, Option<String>, Option<String>, Option<String>)>()
        .await?;
    let Some((revision, manifests, sources, checked)) = row else {
        return Ok(Previous {
            due: true,
            ..Previous::default()
        });
    };
    let sources: Option<Vec<SourcePackages>> = sources
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok());
    // Sources the Rust types cannot read count as never inspected: every source is read again.
    let manifests = match (
        &sources,
        manifests
            .as_deref()
            .and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok()),
    ) {
        (Some(_), Some(manifests)) => manifests,
        _ => Map::new(),
    };
    let due = checked
        .as_deref()
        .and_then(date_parse)
        .is_none_or(|checked| now >= checked + DAY_MS);
    Ok(Previous {
        revision: Some(revision),
        manifests,
        sources: sources.unwrap_or_default(),
        due,
    })
}

async fn get(
    client: &reqwest::Client,
    url: String,
    token: &str,
    accept: &str,
    limit: usize,
) -> Option<Vec<u8>> {
    let mut response = client
        .get(url)
        .bearer_auth(token)
        .header("Accept", accept)
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[derive(Deserialize)]
struct Tree {
    truncated: bool,
    tree: Vec<TreeItem>,
}

#[derive(Deserialize)]
struct TreeItem {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

/// Run one inspection of the admitted Project; `open` asks for the registry check at once.
pub(crate) async fn run(
    admitted: &Admitted,
    open: bool,
    now: i64,
) -> laravel::Result<Result<Prepared, &'static str>> {
    match Scan::start(admitted, false, now).await? {
        Ok(scan) => scan.inspect(admitted, open, now).await,
        Err(code) => Ok(Err(code)),
    }
}

/// One repository session. Its token never enters the prepared result or Operation state.
pub(in crate::families::conn_tasks::project) struct Scan {
    project: DependencyProject,
    forges: orbit_gateway::forge_urls::ForgeUrls,
    repository: String,
    previous: Previous,
    client: reqwest::Client,
    token: String,
}

impl Scan {
    pub(in crate::families::conn_tasks::project) async fn start(
        admitted: &Admitted,
        reads_pulls: bool,
        now: i64,
    ) -> laravel::Result<Result<Self, &'static str>> {
        let project = match configured_project(
            admitted.id,
            &admitted.repository,
            &admitted.default_branch,
            &admitted.check,
        ) {
            Ok(project) => project,
            Err(PolicyError::NotConfigured | PolicyError::SettingsMismatch) => {
                return Ok(Err(NOT_CONFIGURED));
            }
            Err(PolicyError::Invalid(_)) => return Ok(Err(SCAN_FAILED)),
        };
        let Ok(forges) = orbit_gateway::forge_urls::ForgeUrls::read() else {
            return Ok(Err(SCAN_FAILED));
        };
        let Some(repository) =
            crate::credential_admission::project_merge::repository(&admitted.repository)?
        else {
            return Ok(Err(NOT_CONFIGURED));
        };
        let previous = previous(admitted.id, now).await?;
        let Ok(client) = registry::client() else {
            return Ok(Err(SCAN_FAILED));
        };
        let Some(jwt) = crate::github_app::jwt_from_settings().await? else {
            return Ok(Err(TOKEN_UNAVAILABLE));
        };
        let permissions: &[&str] = if reads_pulls {
            &["contents", "pull_requests"]
        } else {
            &["contents"]
        };
        let Some(token) = crate::github_app::repository_token(
            &client,
            &forges.github_api,
            &jwt,
            &repository,
            permissions,
        )
        .await
        else {
            return Ok(Err(TOKEN_UNAVAILABLE));
        };
        Ok(Ok(Self {
            project,
            forges,
            repository,
            previous,
            client,
            token,
        }))
    }

    pub(in crate::families::conn_tasks::project) async fn pull(
        &self,
        number: i64,
    ) -> Option<Vec<u8>> {
        get(
            &self.client,
            format!(
                "{}/repos/{}/pulls/{number}",
                self.forges.github_api, self.repository
            ),
            &self.token,
            "application/vnd.github+json",
            1024 * 1024,
        )
        .await
    }

    pub(in crate::families::conn_tasks::project) async fn inspect(
        self,
        admitted: &Admitted,
        open: bool,
        now: i64,
    ) -> laravel::Result<Result<Prepared, &'static str>> {
        let Self {
            project,
            forges,
            repository,
            previous,
            client,
            token,
        } = self;
        let Ok(sources) = project.sources() else {
            return Ok(Err(SCAN_FAILED));
        };
        let Previous {
            revision,
            manifests: previous_manifests,
            sources: previous_sources,
            due,
        } = previous;
        let check_due = open || due;
        let base = format!("{}/repos/{repository}", forges.github_api);

        // The head commit, then the Git tree of exactly that commit.
        let commit = get(
            &client,
            format!("{base}/commits/{}", admitted.default_branch),
            &token,
            "application/vnd.github.sha",
            256,
        )
        .await
        .and_then(|body| String::from_utf8(body).ok())
        .map(|text| text.trim().to_owned())
        .filter(|sha| {
            sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        let Some(commit) = commit else {
            return Ok(Err(SCAN_FAILED));
        };
        let tree = get(
            &client,
            format!("{base}/git/trees/{commit}?recursive=1"),
            &token,
            "application/vnd.github+json",
            64 * 1024 * 1024,
        )
        .await
        .and_then(|body| serde_json::from_slice::<Tree>(&body).ok());
        // A tree too large to read in one request is a failed scan, as before.
        let Some(tree) = tree.filter(|tree| !tree.truncated) else {
            return Ok(Err(SCAN_FAILED));
        };
        let Ok(entries) = tree
            .tree
            .into_iter()
            .filter(|item| item.kind == "blob")
            .map(|item| TreeEntry::new(item.path, item.sha))
            .collect::<Result<Vec<_>, _>>()
        else {
            return Ok(Err(SCAN_FAILED));
        };
        let Ok(current) = manifests(&sources, &entries) else {
            return Ok(Err(SCAN_FAILED));
        };
        let changed = changed_sources(&current, &previous_manifests);

        // Only the files of changed sources, by blob SHA, so they match the tree just read.
        let wanted_blobs: Vec<(String, String)> = changed
            .iter()
            .filter_map(|key| current.get(key).and_then(Value::as_object))
            .flat_map(|files| {
                files
                    .iter()
                    .map(|(path, sha)| (path.clone(), sha.as_str().unwrap_or_default().to_owned()))
            })
            .collect();
        let blobs: Vec<Option<(String, Vec<u8>)>> = stream::iter(wanted_blobs)
            .map(|(path, sha)| {
                // Owned captures keep the stream's futures Send for the engine worker.
                let (client, token, url) = (
                    client.clone(),
                    token.clone(),
                    format!("{base}/git/blobs/{sha}"),
                );
                async move {
                    get(
                        &client,
                        url,
                        &token,
                        "application/vnd.github.raw+json",
                        MAX_BLOB_BYTES,
                    )
                    .await
                    .map(|body| (path, body))
                }
            })
            .buffer_unordered(BLOB_CONCURRENCY)
            .collect()
            .await;
        let Some(blobs) = blobs.into_iter().collect::<Option<Vec<_>>>() else {
            return Ok(Err(SCAN_FAILED));
        };
        let files: Files = blobs.into_iter().collect();

        // The lockfiles become the installed package list; unchanged sources keep their packages.
        let listed = if changed.is_empty() {
            None
        } else {
            let mut result = Vec::new();
            for source in &sources {
                let key = source.key();
                if let Some(kept) = previous_sources
                    .iter()
                    .find(|row| row.source.key() == key)
                    .filter(|_| !changed.contains(&key))
                {
                    result.push(kept.clone());
                    continue;
                }
                let manifest_path = format!(
                    "{}{}",
                    source.prefix(),
                    if source.ecosystem == Ecosystem::Composer {
                        "composer.json"
                    } else {
                        "package.json"
                    }
                );
                let manifest = files
                    .get(&manifest_path)
                    .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(bytes).ok());
                let (Some(manifest), Ok(packages)) = (manifest, inventory(&files, source)) else {
                    return Ok(Err(SCAN_FAILED));
                };
                let Ok(declared) = declared(source, &manifest) else {
                    return Ok(Err(SCAN_FAILED));
                };
                result.push(SourcePackages {
                    source: source.clone(),
                    packages,
                    declared,
                });
            }
            Some(result)
        };

        // Daily, or when the package list changed: facts are shared across Projects and reused for a day.
        let mut prepared = Prepared {
            revision,
            commit,
            manifests: current,
            changed: changed.len(),
            sources: listed,
            registries_checked_at: None,
            updates: None,
            fetched: Vec::new(),
            request: None,
            gateway_models: (
                orbit_gateway::forge_urls::setting("ORBIT_TASKS_COPY_IMPLEMENTER_MODEL"),
                orbit_gateway::forge_urls::setting("ORBIT_TASKS_COPY_REVIEWER_MODEL"),
            ),
        };
        if !check_due && changed.is_empty() {
            return Ok(Ok(prepared));
        }
        let checked_sources = prepared.sources.clone().unwrap_or(previous_sources);
        let pairs: Vec<_> = checked_sources
            .iter()
            .map(|row| (row.source.clone(), row.packages.clone()))
            .collect();
        let wanted = registry_packages(&pairs);
        let stored = cache::load(&wanted).await?;
        let stale: Vec<_> = wanted
            .into_iter()
            .filter(|package| {
                !fresh(
                    stored.get(&format!("{}:{}", package.ecosystem.name(), package.name)),
                    now,
                )
            })
            .collect();
        let origins = Origins {
            packagist: forges.packagist.clone(),
            npm_registry: forges.npm_registry.clone(),
        };
        let Ok(fetched) = registry::fetch_all(&origins, &stale, now).await else {
            return Ok(Err(SCAN_FAILED));
        };
        let mut facts: HashMap<String, RegistryFacts> = stored;
        for fact in &fetched {
            facts.insert(fact.key(), fact.clone());
        }
        let found = updates(&project, &checked_sources, &facts, now);
        if open {
            let Some(entry) = super::policy::policy_entry(admitted.id) else {
                return Ok(Err(NOT_CONFIGURED));
            };
            prepared.request =
                super::request::package_request(&project, &entry, &prepared.commit, &found.0);
        }
        prepared.updates = Some(found);
        prepared.registries_checked_at = Some(iso_string(now));
        prepared.fetched = fetched;
        Ok(Ok(prepared))
    }
}
