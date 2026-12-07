//! The docker family of the executor (ADR 0271 N3; docs/reference/executor.md#primitives): primitives on one Docker
//! container, one image or one Docker volume, through the Docker Engine API over its unix socket. No primitive here runs
//! the `docker` command.
//!
//! - [`container_ensure`] (`docker.container.ensure`): one container, running, stopped or absent. With `create` it can
//!   create a missing container from a pinned image.
//! - [`container_restart`] (`docker.container.restart`): one restart of one container, at most once per order.
//! - [`container_read`] (`docker.container.read`): one container's run, status and image. With `labels`, also the named
//!   labels and the networks it is attached to, when that answer fits one reply. It changes nothing.
//! - [`image_ensure`] (`docker.image.ensure`): one image at a named digest, present or absent.
//! - [`image_pull`] (`docker.image.pull`): one image pulled by tag or digest, answered as its pinned repository digest.
//! - [`promtool_validate`] (`docker.promtool.validate`): one configuration checked with a pinned local image.
//! - [`volume_ensure`] (`docker.volume.ensure`): one named volume, present or absent. The order decides retention and names its labels.
//! - [`volume_read`] (`docker.volume.read`): one named volume and the ownership labels ordered by the Gateway.
//! - [`container_process_create`], [`container_oneshot`], [`container_rename`], [`container_sweep`] and [`container_owned_read`]:
//!   the primitives of a Process container's replacement (`analytics.update`); see the `process` module.
//!
//! The Gateway sends every container name, image name and volume name. The socket is the Docker default unless the input
//! names another one. A restart's record lives in the executor's journal, which hands it to the primitive, so this crate
//! holds no other path.

mod api;
mod configured;
mod container;
mod create;
mod image;
mod process;
mod promtool;
mod pull;
mod volume;

#[cfg(test)]
mod tests;

pub use api::NodeSystem;
pub use configured::{container_configured_create, container_configured_health, database_acl_restart, database_acl_volume};
pub use container::{
    container_ensure, container_read, container_read_owned, container_read_presence, container_restart, container_signal, Attempt,
    Container, Restart,
};
pub use image::image_ensure;
pub use process::{
    container_oneshot, container_owned_read, container_process_create, container_process_remove, container_process_replace,
    container_rename, container_sweep,
};
pub use promtool::promtool_validate;
pub use pull::image_pull;
pub use volume::{volume_dedicated, volume_ensure, volume_read, DedicatedVolume};

/// Why a primitive failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs, such as Docker's own message. Never sent to the Gateway.
    pub detail: String,
    /// The public state of the container after a readback, when available.
    pub runtime_state: Option<String>,
}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            runtime_state: None,
        }
    }

    pub(crate) fn with_runtime_state(mut self, state: String) -> Self {
        self.runtime_state = Some(state);
        self
    }
}

/// The optional inputs that this family's actions take, each with its block of the capability report and the wire name of the action that takes
/// it: the report (`features`) names those of the enabled actions, block by block, and the Gateway sends an input only to a
/// Node that names it.
#[must_use]
pub fn features() -> &'static [(u8, &'static str, &'static [&'static str])] {
    &[
        (7, "docker.container.configured.create", &["docker.container.configured_database"]),
        (7, "docker.promtool.validate", &["docker.promtool.validate_rules"]),
        // `docker.container.ensure` takes `parity` and its `image`: the container branch of `process.ensure_state`.
        (
            7,
            "docker.container.ensure",
            &["docker.container.parity", "docker.container.parity_expected_id"],
        ),
        // `docker.container.restart` takes `parity` and its `image`, `expect` and `restart_seconds`: the container branch of
        // `process.restart`.
        (
            7,
            "docker.container.restart",
            &["docker.container.restart_parity", "docker.container.restart_by_id"],
        ),
        // `docker.container.read` takes `replay: "first"`, as `systemd.unit.read` does.
        (7, "docker.container.read", &["docker.container.read_replay"]),
        // `docker.container.ensure` takes `create`, and with it a pinned image reference, mounts and an env file.
        (7, "docker.container.ensure", &["docker.container.create"]),
        // `docker.container.ensure` takes a full expected ID or an explicit absence assertion.
        (
            7,
            "docker.container.ensure",
            &["docker.container.expected_id"],
        ),
        // `docker.container.ensure` `stopped` takes a full expected ID and stops only that run.
        (
            7,
            "docker.container.ensure",
            &["docker.container.stop_expected"],
        ),
        (
            7,
            "docker.container.read",
            &["docker.container.read_presence", "docker.container.read_owner_labels"],
        ),
        // `docker.container.read` takes `labels`: the named labels, and the networks the container is attached to.
        (
            7,
            "docker.container.read",
            &["docker.container.read_membership"],
        ),
        // `docker.volume.ensure` with `absent` takes `unlabelled`: an older Orbit volume of the exact name without labels.
        (
            7,
            "docker.volume.ensure",
            &["docker.volume.ensure_unlabelled"],
        ),
        // `docker.container.read` with `presence` takes `runtime`: whether the run runs, its main process ID and its restart
        // count, from the same inspect.
        (
            7,
            "docker.container.read",
            &["docker.container.read_runtime"],
        ),
    ]
}
