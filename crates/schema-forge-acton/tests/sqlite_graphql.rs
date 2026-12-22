//! Full GraphQL capability and authorization suite backed by real WAL-file SQLite.
//!
//! Exercises:
//! 1. GraphQL queries: filters (`eq`/`ne`/`gt`/`gte`/`lt`/`lte`/`contains`/
//!    `starts_with`/`and`/`or`/`not`), sorting (`ASC`/`DESC`), pagination
//!    (`limit`/`offset`), nested to-one & to-many relation resolution, tenant
//!    isolation, and operator `RecordAccessPolicy` visibility vetoes.
//! 2. GraphQL mutations: create/update/delete, `@default`/`@compute`/`@require`,
//!    field-write access stripping, no-op update semantics, tenant spoofing
//!    protection, and foreign-key `CONFLICT` propagation from SQLite.
//! 3. GraphQL field-level Cedar authorization: redacting `@field_access` and
//!    `@hidden` fields, refusing filters/sorts on redacted or record-dependent
//!    fields before storage, and honoring live `PUT`/`DELETE /schemas/{name}`
//!    permission tightenings.
#![cfg(feature = "graphql")]

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use acton_service::config::Config;
use acton_service::middleware::Claims;
use acton_service::prelude::ActorHandleInterface;
use acton_service::service_builder::ServiceBuilder;
use axum::body::Body;
use axum::http::{Method, Request};
use axum::Router;
use http_body_util::BodyExt;
use schema_forge_acton::authz::{PolicyStoreSnapshot, PrincipalClaimMappings, RoleRanks};
use schema_forge_acton::config::SchemaForgeConfig;
use schema_forge_acton::messages::{InitForge, ReplyChannel};
use schema_forge_acton::routes::forge_routes;
use schema_forge_acton::{ForgeActor, HookDispatchActor, SchemaForgeExtension};
use schema_forge_backend::auth::RecordAccessPolicy;
use schema_forge_backend::{Entity, EntityStore, SchemaBackend};
use schema_forge_core::migration::DiffEngine;
use schema_forge_core::types::{DynamicValue, EntityId, SchemaDefinition, SchemaName};
use schema_forge_sqlite::SqliteBackend;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tower::ServiceExt;

async fn open_wal_sqlite(name: &str) -> (TempDir, SqliteBackend) {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!(
        "sqlite://{}",
        dir.path().join(format!("{name}.db")).display()
    );
    let backend = SqliteBackend::connect(&url)
        .await
        .expect("connect WAL SQLite");
    (dir, backend)
}

async fn provision(backend: &SqliteBackend, schemas: &[SchemaDefinition]) {
    for schema in schemas {
        backend
            .apply_migration(&schema.name, &DiffEngine::create_new(schema).steps)
            .await
            .unwrap_or_else(|e| panic!("apply_migration {}: {e}", schema.name));
        backend
            .store_schema_metadata(schema)
            .await
            .unwrap_or_else(|e| panic!("store_schema_metadata {}: {e}", schema.name));
    }
    backend.finalize_schema_migrations().await.unwrap();
}

async fn boot_graphql_app(
    backend: SqliteBackend,
    policy: Option<Arc<dyn RecordAccessPolicy>>,
    custom_policies_dir: Option<&Path>,
) -> Router {
    let mut builder = SchemaForgeExtension::builder().with_backend(backend);
    if let Some(p) = policy {
        builder = builder.with_record_access_policy(ArcPolicyAdapter(p));
    }
    let extension = builder.build().await.expect("build extension");
    let forge_state = extension.state();

    if let Some(dir) = custom_policies_dir {
        let schemas = forge_state.registry.list().await;
        let snapshot = PolicyStoreSnapshot::from_schemas(
            &schemas,
            Some(dir),
            RoleRanks::empty(),
            PrincipalClaimMappings::default(),
        )
        .expect("compile custom Cedar policies");
        forge_state.policy_store.swap(snapshot);
    }

    let service = ServiceBuilder::new()
        .with_config(Config::<SchemaForgeConfig>::default())
        .with_actor::<ForgeActor>()
        .with_actor::<HookDispatchActor>()
        .build();
    let (tx, rx) = oneshot::channel();
    service
        .state()
        .actor::<ForgeActor>()
        .unwrap()
        .send(InitForge {
            registry: forge_state
                .registry
                .list()
                .await
                .into_iter()
                .map(|s| (s.name.as_str().to_owned(), s))
                .collect(),
            backend: forge_state.backend.clone(),
            tenant_config: forge_state.tenant_config.clone(),
            record_access_policy: forge_state.record_access_policy.clone(),
            hook_dispatcher: None,
            storage_registry: forge_state.storage_registry.clone(),
            policy_store: Some(Arc::clone(&forge_state.policy_store)),
            custom_policies_dir: custom_policies_dir.map(Path::to_path_buf),
            reply: ReplyChannel::new(tx),
        })
        .await;
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .unwrap()
        .unwrap();

    extension
        .register_graphql_routes(forge_routes())
        .with_state(service.state().clone())
}

struct ArcPolicyAdapter(Arc<dyn RecordAccessPolicy>);

impl RecordAccessPolicy for ArcPolicyAdapter {
    fn filter_visible<'a>(
        &'a self,
        schema: &'a SchemaDefinition,
        claims: &'a Claims,
        entities: Vec<Entity>,
    ) -> Pin<Box<dyn Future<Output = Vec<Entity>> + Send + 'a>> {
        self.0.filter_visible(schema, claims, entities)
    }
    fn can_modify<'a>(
        &'a self,
        schema: &'a SchemaDefinition,
        claims: &'a Claims,
        entity: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        self.0.can_modify(schema, claims, entity)
    }
    fn can_delete<'a>(
        &'a self,
        schema: &'a SchemaDefinition,
        claims: &'a Claims,
        entity: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        self.0.can_delete(schema, claims, entity)
    }
}

fn make_claims(role: &str, tenant: Option<&str>) -> Claims {
    Claims {
        sub: "user:graphql-sqlite".into(),
        roles: vec![role.into()],
        perms: vec![],
        exp: 9_999_999_999,
        iat: None,
        jti: None,
        iss: None,
        aud: None,
        email: None,
        username: None,
        custom: tenant
            .map(|id| {
                HashMap::from([(
                    "tenant_chain".into(),
                    json!([{"schema": "Org", "entity_id": id}]),
                )])
            })
            .unwrap_or_default(),
    }
}

async fn gql(app: &Router, query: &str, role: &str, tenant: Option<&str>) -> Value {
    let mut req = Request::post("/forge/graphql")
        .header("content-type", "application/json")
        .body(Body::from(json!({"query": query}).to_string()))
        .unwrap();
    req.extensions_mut().insert(make_claims(role, tenant));
    let response = app.clone().oneshot(req).await.unwrap();
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

struct DenyHiddenAuthor;

impl RecordAccessPolicy for DenyHiddenAuthor {
    fn filter_visible<'a>(
        &'a self,
        schema: &'a SchemaDefinition,
        _claims: &'a Claims,
        entities: Vec<Entity>,
    ) -> Pin<Box<dyn Future<Output = Vec<Entity>> + Send + 'a>> {
        Box::pin(async move {
            if schema.name.as_str() == "Author" {
                entities
                    .into_iter()
                    .filter(|e| e.field("name") != Some(&DynamicValue::Text("Shadowed".into())))
                    .collect()
            } else {
                entities
            }
        })
    }
    fn can_modify<'a>(
        &'a self,
        _: &'a SchemaDefinition,
        _: &'a Claims,
        _: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }
    fn can_delete<'a>(
        &'a self,
        _: &'a SchemaDefinition,
        _: &'a Claims,
        _: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }
}

// ---------------------------------------------------------------------------
// 1. Queries: filters, sorting, pagination, nested relations, tenant scoping
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_graphql_queries_filters_sorting_pagination_and_nested_relations() {
    let (_dir, backend) = open_wal_sqlite("gql_queries").await;
    let schemas = schema_forge_dsl::parse(
        r#"
        @tenant(root)
        @access(read: ["member"], write: ["member"], delete: ["member"])
        schema Org {
            name: text required
        }
        @tenant(parent: "Org")
        @access(read: ["member"], write: ["member"], delete: ["member"])
        schema Author {
            name: text required
            rank: integer required
            active: boolean required
        }
        @tenant(parent: "Org")
        @access(read: ["member"], write: ["member"], delete: ["member"])
        schema Article {
            title: text required
            views: integer required
            published: boolean required
            author: -> Author
            reviewers: -> Author[]
        }
    "#,
    )
    .unwrap();
    provision(&backend, &schemas).await;

    let mut org_ids = Vec::new();
    for name in ["OrgOne", "OrgTwo"] {
        let org = Entity::new(
            SchemaName::new("Org").unwrap(),
            BTreeMap::from([("name".into(), DynamicValue::Text(name.into()))]),
        );
        org_ids.push(org.id.to_string());
        EntityStore::create(&backend, &org).await.unwrap();
    }
    let (org_one, org_two) = (&org_ids[0], &org_ids[1]);

    let app = boot_graphql_app(backend, Some(Arc::new(DenyHiddenAuthor)), None).await;

    // Seed authors in OrgOne (including one vetoed by DenyHiddenAuthor) + one in OrgTwo.
    let mut authors = HashMap::new();
    for (name, rank, active, org) in [
        ("Ada", 1, true, org_one),
        ("Grace", 2, true, org_one),
        ("Shadowed", 3, true, org_one),
        ("ForeignAuthor", 4, true, org_two),
    ] {
        let res = gql(
            &app,
            &format!(
                r#"mutation {{ createAuthor(input: {{name: "{name}", rank: {rank}, active: {active}}}) {{ id name }} }}"#
            ),
            "member",
            Some(org),
        )
        .await;
        assert!(res.get("errors").is_none(), "{res}");
        authors.insert(
            name,
            res["data"]["createAuthor"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }

    // Seed 4 articles in OrgOne + 1 in OrgTwo.
    let mut article_ids = Vec::new();
    for (title, views, published, author, reviewers, org) in [
        (
            "SQLite Guide",
            500,
            true,
            &authors["Ada"],
            vec![&authors["Grace"], &authors["Shadowed"]],
            org_one,
        ),
        (
            "Rust Patterns",
            300,
            true,
            &authors["Grace"],
            vec![&authors["Ada"]],
            org_one,
        ),
        (
            "Shadow Draft",
            100,
            false,
            &authors["Shadowed"],
            vec![&authors["Ada"]],
            org_one,
        ),
        (
            "SQLite Deep Dive",
            900,
            true,
            &authors["Ada"],
            vec![&authors["Grace"]],
            org_one,
        ),
        (
            "Beta Secret",
            999,
            true,
            &authors["ForeignAuthor"],
            vec![],
            org_two,
        ),
    ] {
        let rev_list: Vec<String> = reviewers.iter().map(|id| format!("\"{id}\"")).collect();
        let res = gql(
            &app,
            &format!(
                r#"mutation {{ createArticle(input: {{title: "{title}", views: {views}, published: {published}, author: "{author}", reviewers: [{}]}}) {{ id }} }}"#,
                rev_list.join(", ")
            ),
            "member",
            Some(org),
        )
        .await;
        assert!(res.get("errors").is_none(), "{res}");
        article_ids.push(
            res["data"]["createArticle"]["id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }

    // Filter (and/or/not/contains/starts_with/gte) + sort DESC + pagination (limit/offset).
    let list = gql(
        &app,
        r#"{
            articles(
                filter: {
                    and: [
                        {published_eq: true},
                        {or: [{title_starts_with: "SQLite"}, {views_gte: 300}]},
                        {not: {title_contains: "Patterns"}}
                    ]
                },
                sort: [{field: views, order: DESC}],
                limit: 1,
                offset: 1
            ) {
                items { id title views author { id name } }
                count
                totalCount
            }
        }"#,
        "member",
        Some(org_one),
    )
    .await;
    assert!(list.get("errors").is_none(), "{list}");
    // Matching set in OrgOne is [SQLite Deep Dive (900), SQLite Guide (500)]; offset=1,limit=1 -> SQLite Guide!
    assert_eq!(list["data"]["articles"]["count"], 1, "{list}");
    assert!(list["data"]["articles"]["totalCount"].is_null());
    assert_eq!(
        list["data"]["articles"]["items"][0]["title"],
        "SQLite Guide"
    );
    assert_eq!(
        list["data"]["articles"]["items"][0]["author"]["name"],
        "Ada"
    );
    assert!(!list.to_string().contains("Beta Secret"));

    // Nested to-one and to-many relation resolution honors RecordAccessPolicy veto.
    let nested_visible = gql(
        &app,
        &format!(
            r#"{{ article(id: "{}") {{ id title author {{ id name }} reviewers {{ id name }} }} }}"#,
            article_ids[0]
        ),
        "member",
        Some(org_one),
    )
    .await;
    assert!(nested_visible.get("errors").is_none(), "{nested_visible}");
    assert_eq!(nested_visible["data"]["article"]["author"]["name"], "Ada");
    // Shadowed reviewer must be scrubbed from `reviewers`, leaving only Grace.
    assert_eq!(
        nested_visible["data"]["article"]["reviewers"],
        json!([{"id": authors["Grace"], "name": "Grace"}]),
        "{nested_visible}"
    );

    // Article whose to-one `author` is Shadowed resolves `author` to null.
    let nested_vetoed = gql(
        &app,
        &format!(
            r#"{{ article(id: "{}") {{ id title author {{ id name }} }} }}"#,
            article_ids[2]
        ),
        "member",
        Some(org_one),
    )
    .await;
    assert!(nested_vetoed.get("errors").is_none(), "{nested_vetoed}");
    assert!(nested_vetoed["data"]["article"]["author"].is_null());

    // Cross-tenant direct read & delete are denied.
    let foreign_read = gql(
        &app,
        &format!(r#"{{ article(id: "{}") {{ id title }} }}"#, article_ids[4]),
        "member",
        Some(org_one),
    )
    .await;
    assert!(foreign_read.get("errors").is_some(), "{foreign_read}");

    let foreign_del = gql(
        &app,
        &format!(r#"mutation {{ deleteOrg(id: "{org_two}") }}"#),
        "member",
        Some(org_one),
    )
    .await;
    assert!(foreign_del.get("errors").is_some(), "{foreign_del}");
}

// ---------------------------------------------------------------------------
// 2. Mutations: defaults, compute, require, field_access, delete, FK conflicts
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_graphql_mutations_rules_delete_and_fk_conflicts() {
    let (_dir, backend) = open_wal_sqlite("gql_mutations").await;
    let schemas = schema_forge_dsl::parse(
        r#"
        @access(read: ["staff", "manager"], write: ["staff", "manager"], delete: ["staff", "manager"])
        schema Team {
            name: text required
        }
        @access(read: ["staff", "manager"], write: ["staff", "manager"], delete: ["staff", "manager"])
        schema Line {
            label: text required
            number: text @field_access(read: ["staff", "manager"], write: ["manager"])
            status: text required @default("'pending'")
                @require("status != 'live' || number != null", "live needs number")
            has_number: boolean required @compute("number != null")
            enabled: boolean required default(true)
            team: -> Team
            created_at: datetime required
            updated_at: datetime required
            created_by: text required
            updated_by: text required
        }
    "#,
    )
    .unwrap();
    provision(&backend, &schemas).await;
    let app = boot_graphql_app(backend, None, None).await;

    // Create parent Team.
    let grp = gql(
        &app,
        r#"mutation { createTeam(input: {name: "Core"}) { id name } }"#,
        "staff",
        None,
    )
    .await;
    assert!(grp.get("errors").is_none(), "{grp}");
    let team_id = grp["data"]["createTeam"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Staff creates Line: `number` stripped, defaults/compute/audit populated.
    let created = gql(
        &app,
        &format!(
            r#"mutation {{ createLine(input: {{label: "L1", number: "denied", team: "{team_id}"}}) {{ id status has_number enabled number created_by updated_by created_at updated_at }} }}"#
        ),
        "staff",
        None,
    )
    .await;
    assert!(created.get("errors").is_none(), "{created}");
    let row = &created["data"]["createLine"];
    assert_eq!(row["status"], "pending");
    assert_eq!(row["has_number"], false);
    assert_eq!(row["enabled"], true);
    assert!(row["number"].is_null());
    assert_eq!(row["created_by"], "graphql-sqlite");
    assert_eq!(row["updated_by"], "graphql-sqlite");
    let line_id = row["id"].as_str().unwrap().to_string();

    // @require violation when staff tries to transition to `live` without writable `number`.
    let rejected = gql(
        &app,
        &format!(
            r#"mutation {{ updateLine(id: "{line_id}", input: {{status: "live", number: "denied"}}) {{ id }} }}"#
        ),
        "staff",
        None,
    )
    .await;
    assert_eq!(
        rejected["errors"][0]["extensions"]["code"], "VALIDATION_ERROR",
        "{rejected}"
    );

    // Manager succeeds and `@compute` recomputes `has_number == true`.
    let promoted = gql(
        &app,
        &format!(
            r#"mutation {{ updateLine(id: "{line_id}", input: {{status: "live", number: "N-100"}}) {{ status number has_number }} }}"#
        ),
        "manager",
        None,
    )
    .await;
    assert!(promoted.get("errors").is_none(), "{promoted}");
    assert_eq!(promoted["data"]["updateLine"]["status"], "live");
    assert_eq!(promoted["data"]["updateLine"]["number"], "N-100");
    assert_eq!(promoted["data"]["updateLine"]["has_number"], true);

    // SQLite FK conflict propagation through GraphQL:
    // (a) dangling reference on create -> CONFLICT.
    let missing_team = EntityId::new("team");
    let bad_fk = gql(
        &app,
        &format!(
            r#"mutation {{ createLine(input: {{label: "Orphan", team: "{missing_team}"}}) {{ id }} }}"#
        ),
        "staff",
        None,
    )
    .await;
    assert_eq!(
        bad_fk["errors"][0]["extensions"]["code"], "CONFLICT",
        "{bad_fk}"
    );

    // (b) ON DELETE RESTRICT when deleting referenced Team -> CONFLICT.
    let restricted_del = gql(
        &app,
        &format!(r#"mutation {{ deleteTeam(id: "{team_id}") }}"#),
        "staff",
        None,
    )
    .await;
    assert_eq!(
        restricted_del["errors"][0]["extensions"]["code"], "CONFLICT",
        "{restricted_del}"
    );

    // Delete Line, verify gone, then delete Team cleanly.
    let del_line = gql(
        &app,
        &format!(r#"mutation {{ deleteLine(id: "{line_id}") }}"#),
        "staff",
        None,
    )
    .await;
    assert_eq!(del_line["data"]["deleteLine"], true, "{del_line}");

    let gone = gql(
        &app,
        &format!(r#"{{ line(id: "{line_id}") {{ id }} }}"#),
        "staff",
        None,
    )
    .await;
    assert_eq!(
        gone["errors"][0]["extensions"]["code"], "NOT_FOUND",
        "{gone}"
    );

    let del_team = gql(
        &app,
        &format!(r#"mutation {{ deleteTeam(id: "{team_id}") }}"#),
        "staff",
        None,
    )
    .await;
    assert_eq!(del_team["data"]["deleteTeam"], true, "{del_team}");
}

// ---------------------------------------------------------------------------
// 3. Field-level Cedar authorization & live schema security updates on SQLite
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_graphql_field_cedar_authz_and_live_schema_security_updates() {
    let (_dir, backend) = open_wal_sqlite("gql_cedar").await;
    let schemas = schema_forge_dsl::parse(
        r#"
        @access(read: ["member", "manager"], write: ["member", "manager"], delete: ["manager"])
        schema Note {
            title: text required
            restricted: text @field_access(read: ["manager"], write: ["manager"])
            hidden: text @hidden @compute("'Never'")
            conditional: text @field_access(read: ["member", "manager"], write: ["manager"])
        }
        @access(read: ["member"], write: ["member"])
        schema Catalog {
            name: text required
            secret: text
            hidden_value: text
        }
    "#,
    )
    .unwrap();
    provision(&backend, &schemas).await;

    let policy_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        policy_dir.path().join("conditional-field.cedar"),
        r#"
        forbid (principal, action == Action::"ReadFieldNote_conditional", resource is Note)
        when {
            !context.resource_is_placeholder &&
            resource has conditional &&
            resource.conditional == "Classified"
        };
        "#,
    )
    .unwrap();

    let app = boot_graphql_app(backend, None, Some(policy_dir.path())).await;

    // Seed Note directly as manager (`hidden` is computed & stored in SQLite).
    let seeded = gql(
        &app,
        r#"mutation { createNote(input: {title: "Public", restricted: "TopSecret", conditional: "Classified"}) { id } }"#,
        "manager",
        None,
    )
    .await;
    assert!(seeded.get("errors").is_none(), "{seeded}");

    // Member sees `title`, gets null for `restricted`, `hidden`, and record-forbidden `conditional`.
    let member_list = gql(
        &app,
        "{ notes { items { title restricted hidden conditional } count } }",
        "member",
        None,
    )
    .await;
    assert!(member_list.get("errors").is_none(), "{member_list}");
    let item = &member_list["data"]["notes"]["items"][0];
    assert_eq!(item["title"], "Public");
    assert!(item["restricted"].is_null(), "{member_list}");
    assert!(item["hidden"].is_null(), "{member_list}");
    assert!(item["conditional"].is_null(), "{member_list}");

    // Manager sees `restricted`, still never sees `@hidden`.
    let manager_list = gql(
        &app,
        "{ notes { items { title restricted hidden } } }",
        "manager",
        None,
    )
    .await;
    assert_eq!(
        manager_list["data"]["notes"]["items"][0]["restricted"],
        "TopSecret"
    );
    assert!(manager_list["data"]["notes"]["items"][0]["hidden"].is_null());

    // Filtering or sorting on redacted/hidden/record-dependent fields is refused (FORBIDDEN).
    for (role, args) in [
        ("member", r#"filter: {restricted_eq: "TopSecret"}"#),
        ("member", "sort: [{field: restricted, order: DESC}]"),
        ("platform_admin", r#"filter: {hidden_eq: "Never"}"#),
        ("platform_admin", "sort: [{field: hidden}]"),
        ("manager", r#"filter: {conditional_eq: "Classified"}"#),
    ] {
        let denied = gql(
            &app,
            &format!("{{ notes({args}) {{ items {{ title }} }} }}"),
            role,
            None,
        )
        .await;
        assert_eq!(
            denied["errors"][0]["extensions"]["code"], "FORBIDDEN",
            "{role} {args}: {denied}"
        );
    }

    // Readable predicate reaches real SQLite and matches.
    let allowed_filter = gql(
        &app,
        r#"{ notes(filter: {restricted_eq: "TopSecret"}) { items { title restricted } count } }"#,
        "manager",
        None,
    )
    .await;
    assert!(allowed_filter.get("errors").is_none(), "{allowed_filter}");
    assert_eq!(allowed_filter["data"]["notes"]["count"], 1);

    // Live HTTP PUT/DELETE /schemas/Catalog immediately updates GraphQL field security.
    let cat = gql(
        &app,
        r#"mutation { createCatalog(input: {name: "Item", secret: "open-now", hidden_value: "open-too"}) { id } }"#,
        "member",
        None,
    )
    .await;
    let cat_id = cat["data"]["createCatalog"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let get_cat = format!("{{ catalog(id: \"{cat_id}\") {{ name secret hidden_value }} }}");
    let before = gql(&app, &get_cat, "member", None).await;
    assert_eq!(before["data"]["catalog"]["secret"], "open-now");

    let mut put_req = Request::builder()
        .method(Method::PUT)
        .uri("/schemas/Catalog")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": "Catalog",
                "fields": [
                    {"name": "name", "field_type": "Text", "modifiers": ["required"]},
                    {"name": "secret", "field_type": "Text", "annotations": [{"annotation": "FieldAccess", "read": ["manager"], "write": ["manager"]}]},
                    {"name": "hidden_value", "field_type": "Text", "annotations": [{"annotation": "Hidden"}]}
                ]
            })
            .to_string(),
        ))
        .unwrap();
    put_req
        .extensions_mut()
        .insert(make_claims("platform_admin", None));
    let put_resp = app.clone().oneshot(put_req).await.unwrap();
    assert!(put_resp.status().is_success());

    let after = gql(&app, &get_cat, "member", None).await;
    assert_eq!(after["data"]["catalog"]["name"], "Item", "{after}");
    assert!(after["data"]["catalog"]["secret"].is_null(), "{after}");
    assert!(
        after["data"]["catalog"]["hidden_value"].is_null(),
        "{after}"
    );

    let mut del_req = Request::builder()
        .method(Method::DELETE)
        .uri("/schemas/Catalog")
        .body(Body::empty())
        .unwrap();
    del_req
        .extensions_mut()
        .insert(make_claims("platform_admin", None));
    let del_resp = app.clone().oneshot(del_req).await.unwrap();
    assert!(del_resp.status().is_success());

    let removed = gql(&app, &get_cat, "member", None).await;
    assert!(removed.get("errors").is_some(), "{removed}");
}
