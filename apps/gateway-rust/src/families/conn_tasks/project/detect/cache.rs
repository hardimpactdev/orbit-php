//! The `project_registry_facts` cache: one row per package, shared by every Project, reused for a day (`fresh`).
//! Reads happen before any write lock; writes happen in the settlement transaction.

use std::collections::HashMap;

use laravel::db::AnyTransaction;

use super::registry::{RegistryFacts, Wanted};
use crate::activity_http::gateway_db;

/// The stored facts of the wanted packages, by `ecosystem:name`. A row that no longer parses counts as missing, so it is fetched again.
pub(crate) async fn load(wanted: &[Wanted]) -> laravel::Result<HashMap<String, RegistryFacts>> {
    let keys: Vec<String> = wanted
        .iter()
        .map(|package| format!("{}:{}", package.ecosystem.name(), package.name))
        .collect();
    let rows = gateway_db()?
        .query(
            "select facts from project_registry_facts
            where ecosystem || ':' || name in (select value from json_each(?))",
        )
        .bind(serde_json::to_string(&keys)?)
        .select_as::<(String,)>()
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(facts,)| serde_json::from_str::<RegistryFacts>(&facts).ok())
        .map(|facts| (facts.key(), facts))
        .collect())
}

/// `2024-05-17T10:31:39.500Z` as the `Y-m-d H:i:s` text Laravel stores.
fn stored_time(iso: &str) -> String {
    iso.get(..19).unwrap_or(iso).replace('T', " ")
}

/// Write freshly fetched facts; a newer fetch replaces an older one.
pub(crate) async fn store(
    tx: &mut AnyTransaction<'_>,
    facts: &[RegistryFacts],
    now: &str,
) -> laravel::Result<()> {
    for fact in facts {
        tx.query(
            "insert into project_registry_facts (ecosystem, name, facts, fetched_at, created_at, updated_at)
             values (?, ?, ?, ?, ?, ?)
             on conflict(ecosystem, name) do update set
                facts = excluded.facts, fetched_at = excluded.fetched_at, updated_at = excluded.updated_at
             where excluded.fetched_at >= project_registry_facts.fetched_at",
        )
        .bind(fact.ecosystem.name())
        .bind(fact.name.clone())
        .bind(serde_json::to_string(fact)?)
        .bind(stored_time(&fact.fetched_at))
        .bind(now.to_owned())
        .bind(now.to_owned())
        .statement()
        .await?;
    }
    Ok(())
}
