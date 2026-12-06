use laravel::routing::Routing;

mod create;
pub(super) mod credentials;
mod destroy;
mod engine;
mod import;
mod notices;
pub(crate) mod public_create;
pub(crate) mod public_destroy;
pub(crate) mod public_server_create;
pub(crate) mod public_sql;
pub(crate) mod public_update;
mod read;
#[cfg(test)]
mod refusal_tests;
pub(crate) mod server_close;
mod server_close_public;
pub(crate) mod server_create;
pub(crate) mod server_destroy;
mod sql_validation;
mod update;
pub(crate) mod user_create;
mod user_public;
mod validation;
mod write;

pub(super) fn register(routing: &mut Routing) {
    create::register(routing);
    destroy::register(routing);
    public_sql::register(routing);
    server_close::register(routing);
    server_create::register(routing);
    server_destroy::register(routing);
    update::register(routing);
    user_create::register(routing);
}

// A definition becomes routable only alongside its guarded admission and host contract.
const ENGINE_DEFINITIONS: &[&engine::Definition] = &[
    &create::worker::ENGINE,
    &server_destroy::ENGINE,
    &server_close::ENGINE,
    &server_create::ENGINE,
    &destroy::worker::ENGINE,
    &import::ENGINE,
    &read::ENGINE,
    &write::ENGINE,
    &update::ENGINE,
    &user_create::ENGINE,
];

fn engine_definition(kind: &str) -> Option<&'static engine::Definition> {
    ENGINE_DEFINITIONS
        .iter()
        .copied()
        .find(|definition| definition.kind == kind)
}

pub(super) const ENGINE_HANDLERS: &[super::EngineHandler] = &[super::EngineHandler {
    supports: |kind| engine_definition(kind).is_some(),
    advance: |id, deadline| {
        Box::pin(async move {
            let definition = bound_definition(id).await?;
            if let Some(definition) = definition {
                engine::advance(definition, id, deadline).await?;
            }
            Ok(())
        })
    },
    on_receipt: |node, line| {
        Box::pin(async move {
            let Some((id, _)) = crate::engine::receipt_step(&line)? else {
                return Ok(());
            };
            let definition = bound_definition(id).await?;
            if let Some(definition) = definition {
                engine::on_receipt(definition, node, line).await?;
            }
            Ok(())
        })
    },
}];

async fn bound_definition(id: i64) -> laravel::Result<Option<&'static engine::Definition>> {
    let kind = crate::activity_http::gateway_db()?
        .query("select kind from operations where id=?")
        .bind(id)
        .scalar::<String>()
        .await?;
    kind.map(|kind| {
        engine_definition(&kind).ok_or_else(|| laravel::abort_with(503, "engine.kind_unregistered"))
    })
    .transpose()
}

pub(crate) use create::object;
pub(crate) use write::check_held as check_held_write;

#[cfg(test)]
mod tests {
    #[test]
    fn only_guarded_database_effects_have_a_worker() {
        let handler = &super::ENGINE_HANDLERS[0];
        assert!((handler.supports)("database_server.destroy"));
        assert!((handler.supports)("database_server.close"));
        assert!((handler.supports)("database_server.create"));
        for kind in [
            "database.read",
            "database.update",
            "database.write",
            "database.destroy",
            "database.import",
            "database_user.create",
        ] {
            assert!((handler.supports)(kind), "{kind}");
        }
        assert!((handler.supports)("database.create"));
    }

    #[test]
    fn all_database_routes_can_boot_together() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_routing(|routing, _| super::register(routing))
            .try_create();
        assert!(
            app.is_ok(),
            "database family route registration failed: {:?}",
            app.err()
        );
    }
}
