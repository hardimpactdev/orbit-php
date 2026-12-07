use std::future::Future;
use std::pin::Pin;

use laravel::routing::Routing;
use serde_json::Value;

mod cluster;
pub(crate) mod conn_tasks;
pub(crate) mod core_ops;
pub(crate) mod database;
pub(crate) mod fleet;
pub(crate) mod gateway;
pub(crate) mod instance;
pub(crate) mod instance_fleet;
pub(crate) mod node_tool;
mod receipt_plan;
mod tool;

pub(crate) fn register(routing: &mut Routing) {
    core_ops::register(routing);
    database::register(routing);
    conn_tasks::register(routing);
    instance_fleet::register(routing);
    instance::register(routing);
}

pub(crate) fn register_conn_provider(routing: &mut Routing) {
    conn_tasks::register_conn_provider(routing);
}

type Transition = Pin<Box<dyn Future<Output = laravel::Result<()>> + Send>>;

pub(super) struct EngineHandler {
    pub supports: fn(&str) -> bool,
    pub advance: fn(i64, bool) -> Transition,
    pub on_receipt: fn(i64, Value) -> Transition,
}

/// One engine handler, declared in its operation's own module with `engine_handler!`, so parallel operations never edit
/// one shared list. `module` is the declaring module's path; it gives the family and a stable order.
pub(crate) struct EngineEntry {
    pub module: &'static str,
    pub handler: EngineHandler,
}

inventory::collect!(EngineEntry);

/// One plan the engine worker runs locally (`/engine/local-plans`), declared in its operation's own module with `local_plan!`.
pub(crate) struct LocalPlan(pub &'static str);

inventory::collect!(LocalPlan);

/// Declare the engine handler of the operation in this module.
macro_rules! engine_handler {
    ($handler:expr) => {
        ::inventory::submit! {
            $crate::families::EngineEntry { module: module_path!(), handler: $handler }
        }
    };
}

/// Declare a plan of the operation in this module that the engine worker runs locally.
macro_rules! local_plan {
    ($plan:expr) => {
        ::inventory::submit! { $crate::families::LocalPlan($plan) }
    };
}

pub(crate) use {engine_handler, local_plan};

/// The families in lookup order. A family's fixed `ENGINE_HANDLERS` come first, then the handlers its modules declared, in
/// module order. The first handler that supports a kind runs it.
const FAMILY_ORDER: [&str; 10] = [
    "core_ops",
    "database",
    "fleet",
    "gateway",
    "node_tool",
    "conn_tasks",
    "instance_fleet",
    "instance",
    "tool",
    "cluster",
];

fn fixed_handlers(family: &str) -> &'static [EngineHandler] {
    match family {
        "core_ops" => core_ops::ENGINE_HANDLERS,
        "database" => database::ENGINE_HANDLERS,
        "fleet" => fleet::ENGINE_HANDLERS,
        "gateway" => gateway::ENGINE_HANDLERS,
        "tool" => tool::ENGINE_HANDLERS,
        "cluster" => cluster::ENGINE_HANDLERS,
        _ => &[],
    }
}

/// The family of a declaring module: the path segment after `families`.
fn family_of(module: &str) -> &str {
    module
        .split("::families::")
        .nth(1)
        .and_then(|rest| rest.split("::").next())
        .unwrap_or("")
}

fn registered_entries() -> Vec<&'static EngineEntry> {
    let mut entries: Vec<&'static EngineEntry> =
        inventory::iter::<EngineEntry>.into_iter().collect();
    entries.sort_by_key(|entry| entry.module);
    entries
}

static HANDLERS: std::sync::LazyLock<Vec<&'static EngineHandler>> =
    std::sync::LazyLock::new(|| {
        let registered = registered_entries();
        FAMILY_ORDER
            .iter()
            .flat_map(|family| {
                fixed_handlers(family).iter().chain(
                    registered
                        .iter()
                        .filter(move |entry| family_of(entry.module) == *family)
                        .map(|entry| &entry.handler),
                )
            })
            .collect()
    });

fn handler(kind: &str) -> laravel::Result<&'static EngineHandler> {
    HANDLERS
        .iter()
        .copied()
        .find(|handler| (handler.supports)(kind))
        .ok_or_else(|| laravel::abort_with(503, "engine.kind_unregistered"))
}

/// The local plans the operations declared, in name order.
pub(crate) fn registered_local_plans() -> Vec<&'static str> {
    let mut plans: Vec<&'static str> = inventory::iter::<LocalPlan>
        .into_iter()
        .map(|plan| plan.0)
        .collect();
    plans.sort_unstable();
    plans.dedup();
    plans
}

pub(crate) async fn advance(kind: &str, id: i64, deadline: bool) -> laravel::Result<()> {
    (handler(kind)?.advance)(id, deadline).await
}

pub(crate) async fn on_receipt(kind: &str, node: i64, line: Value) -> laravel::Result<()> {
    (handler(kind)?.on_receipt)(node, line).await
}

#[cfg(test)]
mod registry_tests {
    use super::{FAMILY_ORDER, family_of, registered_entries, registered_local_plans};

    #[test]
    fn retired_conn_launch_kinds_have_no_worker_or_child_plan() {
        let local = registered_local_plans();
        for kind in ["conn.launch", "conn.launch_dispatch", "conn.launch_inspect"] {
            assert!(super::handler(kind).is_err(), "{kind}");
            let prefix = format!("{kind}.");
            assert!(
                local.iter().all(|plan| !plan.starts_with(&prefix)),
                "{kind}"
            );
        }
        assert!(super::handler("instance.create").is_ok());
    }

    #[test]
    fn every_declared_handler_belongs_to_a_family_in_the_lookup_order() {
        let entries = registered_entries();
        assert!(!entries.is_empty());
        for entry in entries {
            assert!(
                FAMILY_ORDER.contains(&family_of(entry.module)),
                "{} declares an engine handler outside the families of FAMILY_ORDER",
                entry.module
            );
        }
    }

    #[test]
    fn each_module_declares_at_most_one_handler() {
        let modules: Vec<&str> = registered_entries()
            .iter()
            .map(|entry| entry.module)
            .collect();
        let mut unique = modules.clone();
        unique.dedup();
        assert_eq!(
            modules, unique,
            "one engine handler a module keeps the lookup order stable"
        );
    }

    #[test]
    fn the_family_is_the_segment_after_families() {
        assert_eq!(
            family_of("orbit_gateway_rust::families::instance::clone"),
            "instance"
        );
        assert_eq!(
            family_of("orbit_gateway_rust::families::node_tool::role_relocate::worker"),
            "node_tool"
        );
        assert_eq!(family_of("orbit_gateway_rust::engine_worker"), "");
    }

    /// The source files of the families that declare per module (`engine_handler!`, `local_plan!`).
    fn declaring_sources() -> Vec<(std::path::PathBuf, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(std::path::PathBuf, String)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    out.push((path, text));
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/families");
        let mut out = Vec::new();
        for family in ["instance", "instance_fleet", "node_tool", "conn_tasks"] {
            walk(&root.join(family), &mut out);
        }
        out
    }

    /// A dropped `local_plan!` or `engine_handler!` line fails here. Every crate-visible plan constant (`pub(crate)` or
    /// `pub(super)` `PLAN`, `*_PLAN`) of these families is declared in its own file, unless the line above it says
    /// `// not declared with local_plan!: <reason>`; the old shared `local_plans()` list could only name such constants. A
    /// private plan constant names a plan inside its module and is not served locally. Every handler constant (`HANDLER`,
    /// `ENGINE_HANDLER`) is declared with `engine_handler!`.
    #[test]
    fn every_plan_and_handler_constant_is_declared() {
        let mut missing = Vec::new();
        for (path, text) in declaring_sources() {
            let code = text.split("#[cfg(test)]").next().unwrap_or("");
            let lines: Vec<&str> = code.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                let visible = line
                    .strip_prefix("pub(crate) const ")
                    .or_else(|| line.strip_prefix("pub(super) const "));
                let Some(rest) = visible.or_else(|| line.strip_prefix("const ")) else {
                    continue;
                };
                let Some((name, kind)) = rest.split_once(": ") else {
                    continue;
                };
                let plan = visible.is_some()
                    && (name == "PLAN" || name.ends_with("_PLAN"))
                    && kind.starts_with("&str");
                let handler = (name == "HANDLER" || name == "ENGINE_HANDLER")
                    && kind.contains("EngineHandler");
                let excused = index > 0
                    && lines[index - 1]
                        .trim_start()
                        .starts_with("// not declared with local_plan!:");
                if plan && !excused && !text.contains(&format!("local_plan!({name})")) {
                    missing.push(format!("{}: local_plan!({name})", path.display()));
                }
                if handler && !text.contains(&format!("engine_handler!({name})")) {
                    missing.push(format!("{}: engine_handler!({name})", path.display()));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "declare these in their own file: {missing:#?}"
        );
    }

    #[test]
    fn declared_local_plans_are_sorted_and_unique() {
        let plans = registered_local_plans();
        assert!(plans.contains(&"instance.deploy.r1"));
        assert!(plans.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
