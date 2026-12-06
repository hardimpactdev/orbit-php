//! Settlement of a prepared inspection, inside the one short write transaction (design note F3). It keeps the parts of
//! `project_inspections` whose step did not run, as PHP `ProjectMaintenanceProjection::inspected()` did, and stores the
//! registry facts it fetched.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use super::{cache, run::Prepared};

/// `Y-m-d H:i:s` of an ISO time, as Laravel stores a date-time.
fn stored(iso: &str) -> String {
    iso.get(..19).unwrap_or(iso).replace('T', " ")
}

/// Write the inspection of `project` and return the Operation result (`requests` stays empty until slice B).
pub(crate) async fn write(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    prepared: &Prepared,
    now: &str,
) -> laravel::Result<Value> {
    let manifests = Value::Object(prepared.manifests.clone()).to_string();
    let sources = prepared
        .sources
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let (targets, blocked) = match &prepared.updates {
        Some((targets, blocked)) => (
            Some(serde_json::to_string(targets)?),
            Some(serde_json::to_string(blocked)?),
        ),
        None => (None, None),
    };
    let checked = prepared.registries_checked_at.as_deref().map(stored);
    tx.query(
        "insert into project_inspections
            (project_id, source_commit, manifests, sources, targets, blocked, inspected_at, registry_checked_at, created_at, updated_at, revision)
         values (?, ?, ?, coalesce(?, '[]'), coalesce(?, '[]'), coalesce(?, '[]'), ?, ?, ?, ?, 1)
         on conflict(project_id) do update set
            source_commit = excluded.source_commit, manifests = excluded.manifests,
            sources = coalesce(?, project_inspections.sources),
            targets = coalesce(?, project_inspections.targets),
            blocked = coalesce(?, project_inspections.blocked),
            inspected_at = excluded.inspected_at,
            registry_checked_at = coalesce(?, project_inspections.registry_checked_at),
            updated_at = excluded.updated_at,
            revision = project_inspections.revision + 1",
    )
    .bind(project)
    .bind(prepared.commit.clone())
    .bind(manifests)
    .bind(sources.clone())
    .bind(targets.clone())
    .bind(blocked.clone())
    .bind(now.to_owned())
    .bind(checked.clone())
    .bind(now.to_owned())
    .bind(now.to_owned())
    .bind(sources)
    .bind(targets)
    .bind(blocked)
    .bind(checked)
    .statement()
    .await?;
    cache::store(tx, &prepared.fetched, now).await?;
    let (targets, blocked) = tx
        .query("select json_array_length(targets), json_array_length(blocked) from project_inspections where project_id = ?")
        .bind(project)
        .select_one_as::<(i64, i64)>()
        .await?
        .unwrap_or_default();
    Ok(json!({
        "project_id": project, "source_commit": prepared.commit, "changed_sources": prepared.changed,
        "targets": targets, "blocked": blocked, "requests": []
    }))
}

/// Publish changed findings only while the scan's starting revision is current. The enclosing transaction already owns the writer.
pub(in crate::families::conn_tasks::project) async fn publish_observation(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    prepared: &Prepared,
    now: &str,
) -> laravel::Result<()> {
    let current = tx
        .query("select revision, source_commit, targets, blocked from project_inspections where project_id = ?")
        .bind(project)
        .select_one_as::<(i64, String, String, String)>()
        .await?;
    if current.as_ref().map(|row| row.0) != prepared.revision {
        return Ok(());
    }
    if let Some((_, commit, targets, blocked)) = current
        && commit == prepared.commit
        && prepared.changed == 0
    {
        let changed = match &prepared.updates {
            Some((next_targets, next_blocked)) => {
                serde_json::to_string(next_targets)? != targets
                    || serde_json::to_string(next_blocked)? != blocked
            }
            None => false,
        };
        if !changed {
            if let Some(checked) = prepared.registries_checked_at.as_deref().map(stored) {
                cache::store(tx, &prepared.fetched, now).await?;
                tx.query(
                    "update project_inspections set registry_checked_at = ? where project_id = ?
                    and (registry_checked_at is null or registry_checked_at < ?)",
                )
                .bind(&checked)
                .bind(project)
                .bind(&checked)
                .statement()
                .await?;
            }
            return Ok(());
        }
    }
    write(tx, project, prepared, now).await?;
    Ok(())
}
