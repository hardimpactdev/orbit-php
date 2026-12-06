use laravel::routing::Routing;
pub(crate) mod access_revoke;
pub(crate) mod conn;
#[allow(
    unused_imports,
    reason = "The dependent Instance sleep worker calls this interface"
)]
pub(crate) use conn::thread_refresh::before_sleep as refresh_conn_threads_before_sleep;
mod conn_launch_receipts;
mod environment_renew;
pub(crate) mod executor;
pub(crate) mod project;
mod task_copy_completion;
pub(crate) mod tasks_check;
pub(crate) mod tasks_copy_turn;
mod tasks_maintenance_finish;
pub(crate) mod tasks_publish;
pub(crate) mod tasks_pull_request;
mod tasks_sync;
mod tasks_sync_plan;

pub(super) fn register(routing: &mut Routing) {
    project::register(routing);
    conn::public::register(routing);
}

pub(super) fn register_conn_provider(routing: &mut Routing) {
    conn::register(routing);
}

pub(crate) fn register_conn_worker(routing: &mut Routing) {
    conn::register_worker(routing);
}
