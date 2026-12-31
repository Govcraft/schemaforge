pub mod audit;
pub mod auth;
pub mod create_intents;
mod creator_membership;
pub mod entities;
#[cfg(feature = "sse")]
pub mod events;
pub mod export;
pub mod files;
pub mod health;
pub mod invites;
pub mod meta;
#[cfg(feature = "oauth")]
pub mod oauth;
pub mod permissions;
pub mod query_params;
pub mod revocations;
pub mod schemas;
pub mod users;

pub use auth::auth_routes;
pub use health::{
    schema_forge_health_middleware, HealthResponse, SCHEMA_FORGE_ACTON_VERSION,
    SCHEMA_FORGE_SERVICE_NAME,
};
pub use meta::{meta_routes, MetaAuth, MetaBuild, MetaInfo};

use axum::routing::{delete, get, post};
use axum::Router;

use acton_service::state::AppState;

use crate::config::SchemaForgeConfig;

/// Build the SchemaForge router with all schema and entity CRUD routes.
///
/// The router is generic over `AppState<SchemaForgeConfig>`. Handler state
/// comes from the actor extension (`state.actor::<ForgeActor>()`) and from
/// a `ForgeState` extension layer set by the caller.
///
/// Auth middleware is applied externally when the state is available
/// (see [`SchemaForgeExtension::register_routes`]).
pub fn forge_routes() -> Router<AppState<SchemaForgeConfig>> {
    let router = Router::new()
        .route("/auth/revocations", post(revocations::revoke_subject))
        // Deployment-wide audit access uses its own platform-admin gate.
        .route("/audit/status", get(audit::status))
        .route("/audit/events", get(audit::events))
        .route("/audit/verify", post(audit::verify))
        // Schema management
        .route(
            "/schemas",
            post(schemas::create_schema).get(schemas::list_schemas),
        )
        .route(
            "/schemas/{name}",
            get(schemas::get_schema)
                .put(schemas::update_schema)
                .delete(schemas::delete_schema),
        )
        .route(
            "/schemas/{schema}/create-intents",
            post(create_intents::reserve),
        )
        .route(
            "/schemas/{schema}/create-intents/{id}",
            get(create_intents::read),
        )
        // Entity CRUD (nested under schema)
        .route(
            "/schemas/{schema}/entities",
            post(entities::create_entity).get(entities::list_entities),
        )
        .route(
            "/schemas/{schema}/entities/query",
            post(entities::query_entities),
        )
        // Bulk export (sync streamable CSV/NDJSON; async-job for the rest)
        .route(
            "/schemas/{schema}/entities/export",
            post(export::export_entities),
        )
        // Async export-job status + presigned download URL
        .route(
            "/schemas/{schema}/exports/{job_id}",
            get(export::get_export_job),
        )
        .route(
            "/schemas/{schema}/entities/{id}",
            get(entities::get_entity)
                .put(entities::update_entity)
                .patch(entities::patch_entity)
                .delete(entities::delete_entity),
        )
        // File fields (presigned upload, confirm, and download)
        .route(
            "/schemas/{schema}/entities/{id}/fields/{field}/upload-url",
            post(files::mint_upload_url),
        )
        .route(
            "/schemas/{schema}/entities/{id}/fields/{field}/confirm-upload",
            post(files::confirm_upload),
        )
        .route(
            "/schemas/{schema}/entities/{id}/fields/{field}",
            get(files::download_file).delete(files::clear_file),
        )
        .route(
            "/schemas/{schema}/entities/{id}/fields/{field}/scan-complete",
            post(files::scan_complete),
        )
        // Admin-shell permission summary (drives sidebar gating)
        .route("/permissions", get(permissions::get_permissions))
        // User management
        .route("/users", post(users::create_user).get(users::list_users))
        .route("/users/roles", get(users::list_roles))
        .route(
            "/users/{username}",
            delete(users::delete_user).put(users::update_user),
        )
        .route("/users/{username}/password", post(users::change_password));
    #[cfg(feature = "sse")]
    let router = router
        // Schema names start with a capital, so this path cannot hide one.
        .route("/schemas/events", get(events::subscribe_schemas))
        .route("/schemas/{schema}/events", get(events::subscribe));
    router
}

#[cfg(all(test, not(feature = "sse")))]
mod disabled_events_tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn events_route_is_absent_without_compiled_feature() {
        let app = forge_routes().with_state(AppState::<SchemaForgeConfig>::default());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/schemas/Note/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
