pub(crate) mod analytics_disable;
pub(crate) mod analytics_http;
pub(crate) mod analytics_update;
pub(crate) mod metrics_credential_admission;
mod metrics_credentials_http;
mod metrics_credentials_reset;
mod metrics_credentials_worker;
mod metrics_disable;
mod metrics_enable;
pub(crate) mod metrics_exporter;
pub(crate) mod metrics_packages;
mod process_destroy;
mod process_lifecycle;
mod process_restart;
mod process_start;
mod process_stop;
mod process_update;
pub(crate) mod route_caddy;
pub(crate) mod route_target_set;
pub(crate) mod schedule_cron;
mod schedule_cron_calendar;
pub(crate) mod schedule_enable;
pub(crate) mod schedule_install;
pub(crate) mod schedule_run;
mod vault_catalog;
pub(crate) mod vault_public;
pub(crate) mod websocket_admission;

#[cfg(test)]
mod ai_router_result;
mod schedule_disable;
mod vault_result;
mod vault_session;
mod vault_worker;

use laravel::routing::Routing;

use crate::{firewall, firewall_deny, firewall_list, firewall_remove, route_create, route_ingress};

pub(crate) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/analytics/update", analytics_http::update);
        route.delete(
            "/v1/instances/{instance}/analytics",
            analytics_disable::disable,
        );
        route.post("/v1/nodes/{node}/firewall-rules/allow", firewall::allow);
        route.post("/v1/nodes/{node}/firewall-rules/deny", firewall_deny::deny);
        route.post(
            "/v1/nodes/{node}/firewall-rules/remove",
            firewall_remove::remove,
        );
        route.post(
            "/v1/nodes/{node}/firewall/migrate",
            crate::firewall_migrate::migrate,
        );
        route.get("/v1/firewall-rules", firewall_list::list);
        route.post(
            "/v1/metrics/credentials/reset",
            metrics_credentials_http::reset,
        );
        route.post("/v1/websocket-apps", websocket_admission::public_create);
        route.post(
            "/v1/websocket-apps/{app}/rotate",
            websocket_admission::public_rotate,
        );
        route.delete(
            "/v1/websocket-apps/{app}",
            websocket_admission::public_destroy,
        );
        route.post("/v1/websocket-sync", websocket_admission::public_sync);
    });
}

pub(crate) fn register_private_routes(routing: &mut Routing) {
    routing.routes(|route| {
        route.post("/internal/caddy-build", route_caddy::admit);
    });
    routing.api(|route| {
        route.post("/v1/routes", route_create::admit);
        route.delete("/v1/routes/{route}", route_ingress::destroy);
        route.patch("/v1/routes/{route}", route_ingress::update);
        route.put("/v1/routes/{route}/target", route_target_set::admit);
        route.post(
            "/v1/schedules/{schedule}/disable",
            schedule_disable::disable,
        );
    });
}

pub(crate) fn trace_websocket_queries() {
    if std::env::var_os("SPIKE_TRACE_WEBSOCKET_ATTACHMENTS").is_some() {
        websocket_admission::trace_attachment_queries();
    }
    if std::env::var_os("SPIKE_TRACE_WEBSOCKET_ROTATE_SQL").is_some() {
        websocket_admission::trace_rotate_queries();
    }
}

pub(crate) fn register_vault(routing: &mut Routing) {
    routing.api(|route| {
        route.put("/v1/vault", vault_public::dispatch);
        route.post("/v1/vault/sync", vault_public::dispatch);
        route.delete("/v1/vault", vault_public::dispatch);
    });
}

pub(crate) fn container_schedule_power_plan(
    kind: &str,
    input: &str,
    state: &serde_json::Value,
) -> bool {
    matches!(kind, "instance.sleep" | "instance.wake")
        && state["engine"]["receipt_plan"]["kind"] == kind
        && serde_json::from_str::<serde_json::Value>(input).is_ok_and(|input| {
            input["container_schedule_power"] == true && input["sleep_plan"].is_null()
        })
}

pub(crate) fn container_schedule_plan(kind: &str, input: &str, state: &serde_json::Value) -> bool {
    matches!(
        kind,
        "schedule.create"
            | "schedule.destroy"
            | "schedule.enable"
            | "schedule.disable"
            | "schedule.run"
    ) && state["engine"]["receipt_plan"]["kind"] == kind
        && serde_json::from_str::<serde_json::Value>(input)
            .is_ok_and(|input| input["container_schedule"] == true)
}

pub(crate) fn container_schedule_rearm_plan(kind: &str, state: &serde_json::Value) -> bool {
    matches!(kind, "instance.wake" | "instance.start" | "instance.deploy")
        && state["container_schedule_rearm"].is_object()
        && state["engine"]["receipt_plan"]["kind"] == kind
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[
    super::EngineHandler {
        supports: |kind| kind == analytics_enable::KIND,
        advance: |id, deadline| Box::pin(analytics_enable::advance(id, deadline)),
        on_receipt: |node, line| Box::pin(super::receipt_plan::on_receipt(node, line)),
    },
    process_lifecycle::HANDLER,
    schedule_install::ENGINE,
    schedule_run::ENGINE,
    super::EngineHandler {
        supports: |kind| kind == "schedule.container",
        advance: |id, deadline| Box::pin(super::receipt_plan::advance(id, deadline)),
        on_receipt: |node, line| Box::pin(super::receipt_plan::on_receipt(node, line)),
    },
    super::EngineHandler {
        supports: vault_worker::for_kind,
        advance: |id, deadline| Box::pin(vault_worker::advance(id, deadline)),
        on_receipt: |_, _| Box::pin(async { Ok(()) }),
    },
    super::EngineHandler {
        supports: |kind| kind == analytics_update::KIND,
        advance: |id, deadline| {
            Box::pin(super::receipt_plan::advance_plan(
                id,
                deadline,
                Some(analytics_update::next),
            ))
        },
        on_receipt: |node, line| {
            Box::pin(super::receipt_plan::on_receipt_plan(
                node,
                line,
                Some(analytics_update::next),
            ))
        },
    },
    super::EngineHandler {
        supports: |kind| matches!(kind, "ai_router.task_guard" | "ai_router.model_forwarder"),
        advance: |id, deadline| Box::pin(super::receipt_plan::advance(id, deadline)),
        on_receipt: |node, line| Box::pin(super::receipt_plan::on_receipt(node, line)),
    },
    super::EngineHandler {
        supports: metrics_credentials_worker::for_kind,
        advance: |id, deadline| Box::pin(metrics_credentials_worker::advance(id, deadline)),
        on_receipt: |node, line| Box::pin(metrics_credentials_worker::on_receipt(node, line)),
    },
    super::EngineHandler {
        supports: |kind| {
            matches!(
                kind,
                "firewall.allow" | "firewall.deny" | "firewall.remove" | "firewall.migrate"
            ) || crate::route_engine::route_kind(kind)
                || host_control(kind)
        },
        advance: |id, deadline| Box::pin(crate::engine::advance_core(id, deadline)),
        on_receipt: |node, line| Box::pin(crate::engine::on_receipt_core(node, line)),
    },
    metrics_disable::HANDLER,
    metrics_enable::HANDLER,
];

pub(crate) const PROCESS_LIFECYCLE_PLANS: &[&str] = process_lifecycle::PLANS;

pub(crate) fn host_control(kind: &str) -> bool {
    kind == schedule_enable::KIND
}

#[cfg(test)]
mod container_schedule_dispatch_tests {
    use serde_json::json;

    use super::{container_schedule_plan, container_schedule_rearm_plan};

    #[test]
    fn a_completed_native_boot_routes_only_its_bound_rearm_to_the_container_handler() {
        for kind in ["instance.wake", "instance.start", "instance.deploy"] {
            let mut state = json!({"engine": {"receipt_plan": {"kind": kind}}});
            assert!(!container_schedule_rearm_plan(kind, &state));
            state["container_schedule_rearm"] = json!({"power_state":"running"});
            assert!(container_schedule_rearm_plan(kind, &state));
            state["engine"]["receipt_plan"]["kind"] = json!("instance.sleep");
            assert!(!container_schedule_rearm_plan(kind, &state));
            assert!(!container_schedule_rearm_plan("instance.sleep", &state));
        }
    }

    #[test]
    fn only_a_bound_container_schedule_uses_the_container_handler() {
        for kind in [
            "schedule.create",
            "schedule.destroy",
            "schedule.enable",
            "schedule.disable",
            "schedule.run",
        ] {
            let state = json!({"engine": {"receipt_plan": {"kind": kind}}});
            assert!(container_schedule_plan(
                kind,
                r#"{"container_schedule":true}"#,
                &state
            ));
            assert!(!container_schedule_plan(kind, "{}", &state));
            assert!(!container_schedule_plan(
                kind,
                r#"{"container_schedule":true}"#,
                &json!({})
            ));
        }
        let state = json!({"engine": {"receipt_plan": {"kind": "process.start"}}});
        assert!(!container_schedule_plan(
            "process.start",
            r#"{"container_schedule":true}"#,
            &state
        ));
    }
}
pub(crate) mod analytics_enable;
