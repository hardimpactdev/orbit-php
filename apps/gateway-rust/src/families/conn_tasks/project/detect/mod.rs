//! The Rust port of the TypeScript Project inspection (`project.detect`): policy and sources, manifest selection, lockfile
//! inventory, registry facts with their cache, and update targets. The detect plan (project.detect PR 3) wires it in; until then
//! the differential corpus (`corpus/`) checks it against the TypeScript.

mod cache;
pub(super) mod groups;
mod inventory;
mod js;
mod manifests;
mod policy;
mod registry;
pub(super) mod request;
pub(super) mod run;
mod semver;
mod updates;
mod versions;
pub(super) mod write;

#[cfg(test)]
mod corpus;
