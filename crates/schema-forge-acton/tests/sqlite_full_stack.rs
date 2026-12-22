//! Full-stack SchemaForge capability verification directly on real WAL-file SQLite.
//!
//! Exercises the cross-layer HTTP/actor/storage subsystems that are not covered
//! by the narrower backend contract tests:
//! 1. Live HTTP schema lifecycle (`POST`/`PUT`/`DELETE /schemas`) + multi-step
//!    DSL evolution (`rename`, enum narrowing, required default backfill,
//!    relations, column drop) + `/meta` capability check + WAL reopen reload.
//! 2. Full REST CRUD, GET & POST filtering/sorting/pagination/sparse PATCH,
//!    `ForgeActor` aggregates, and every HTTP error code (`400`/`401`/`403`/
//!    `404`/`409` unique & FK with non-empty `constraint`/`422` validation &
//!    trigger rollback), including conditional FK conflict behavior.
//! 3. Cedar RBAC, anonymous public reads with relation scrubbing, cross-entity
//!    `related.<ref>.<col>` `@require`, tenant isolation, certified exact
//!    pagination, and inverse-relation read authorization.
//! 4. Sync CSV/NDJSON exports, async XLSX & ZIP-with-files exports via
//!    `ExportJobActor` + mock artifact store (parsed with `calamine` & `zip`),
//!    and file-attachment authorization + atomic clearing (`update_field_if_matches`).
//! 5. Full auth lifecycle: password login (`POST /auth/login`), real PASETO V4
//!    middleware + `SqliteTokenRevocation`, user CRUD & password change,
//!    RBAC enforcement, revocation cutoffs, and atomic account erasure.

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acton_service::auth::config::{PasetoGenerationConfig, TokenGenerationConfig};
use acton_service::auth::tokens::paseto_generator::PasetoGenerator;
use acton_service::config::{Config, PasetoConfig, TokenConfig};
use acton_service::middleware::{
    revocation::RevocationNamespace, Claims, PasetoAuth, TokenRevocation,
};
use acton_service::prelude::{ActorHandle, ActorHandleInterface};
use acton_service::service_builder::ServiceBuilder;
use acton_service::state::AppState;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::{Extension, Router};
use chrono::{Duration as ChronoDuration, Utc};
use http_body_util::BodyExt;
use schema_forge_acton::authz::{
    PolicyStore, PolicyStoreSnapshot, PrincipalClaimMappings, RoleRanks,
};
use schema_forge_acton::config::SchemaForgeConfig;
use schema_forge_acton::export_job::{
    ExportJobActor, ExportJobSpec, ExportJobStatus, GetExportJob, StartExportJob,
};
use schema_forge_acton::messages::{
    AggregateEntities, GetPolicyStore, GetRecordAccessPolicy, GetSchema, GetTenantConfig,
    InitForge, ReplyChannel,
};
use schema_forge_acton::middleware::tenant_scope::{
    middleware as tenant_scope_middleware, TenantScopeState,
};
use schema_forge_acton::revocation::SqliteTokenRevocation;
use schema_forge_acton::routes::{auth_routes, forge_routes, meta_routes, MetaInfo};
use schema_forge_acton::state::{DynAuthStore, DynForgeBackend};
use schema_forge_acton::storage::{
    ExportArtifactStore, StorageConfig, StorageError, StorageRegistry,
};
use schema_forge_acton::{ExportRateLimiter, ForgeActor, HookDispatchActor, SchemaForgeExtension};
use schema_forge_backend::entity::Entity;
use schema_forge_backend::oauth_identity::ProviderIdentity;
use schema_forge_backend::tenant::TenantConfig;
use schema_forge_backend::{AuthStore, EntityAuthStore, EntityStore, NewInvitation, SchemaBackend};
use schema_forge_core::migration::DiffEngine;
use schema_forge_core::query::{AggregateOp, AggregateQuery, FieldPath, Filter, Query};
use schema_forge_core::types::{
    Annotation, DynamicValue, EntityId, ExportFormat, FieldAnnotation, FieldDefinition,
    FieldModifier, FieldName, FieldType, FileAccess, FileConstraints, FileStatus, MimePattern,
    SchemaDefinition, SchemaId, SchemaName, TextConstraints,
};
use schema_forge_sqlite::SqliteBackend;
use serde_json::{json, Value};
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::oneshot;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Shared harness helpers
// ---------------------------------------------------------------------------

async fn open_wal_sqlite(name: &str) -> (TempDir, String, Arc<SqliteBackend>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!(
        "sqlite://{}",
        dir.path().join(format!("{name}.db")).display()
    );
    let backend = Arc::new(
        SqliteBackend::connect(&url)
            .await
            .expect("connect WAL SQLite"),
    );
    (dir, url, backend)
}

async fn assert_sqlite_integrity(backend: &SqliteBackend) {
    let mut rtx = backend.engine().begin_read().await.expect("begin_read");
    let integrity: String = schema_forge_sqlite::sqlx::query_scalar("PRAGMA integrity_check;")
        .fetch_one(&mut *rtx)
        .await
        .expect("integrity_check");
    assert_eq!(integrity, "ok", "SQLite integrity_check failed");
    let fk_rows = schema_forge_sqlite::sqlx::query("PRAGMA foreign_key_check;")
        .fetch_all(&mut *rtx)
        .await
        .expect("foreign_key_check");
    rtx.commit().await.expect("commit read");
    assert!(
        fk_rows.is_empty(),
        "PRAGMA foreign_key_check found {} violation(s)",
        fk_rows.len()
    );
}

fn make_claims(sub: &str, roles: &[&str], tenant_chain: Option<Value>) -> Claims {
    let mut custom = HashMap::new();
    if let Some(chain) = tenant_chain {
        custom.insert("tenant_chain".to_string(), chain);
    }
    Claims {
        sub: sub.to_string(),
        roles: roles.iter().map(|r| (*r).to_string()).collect(),
        perms: vec![],
        exp: 9_999_999_999,
        iat: None,
        jti: None,
        iss: None,
        aud: None,
        email: None,
        username: None,
        custom,
    }
}

async fn provision_schemas(backend: &SqliteBackend, schemas: &[SchemaDefinition]) {
    for schema in schemas {
        let plan = DiffEngine::create_new(schema);
        backend
            .apply_migration(&schema.name, &plan.steps)
            .await
            .unwrap_or_else(|e| panic!("apply_migration {}: {e}", schema.name));
        backend
            .store_schema_metadata(schema)
            .await
            .unwrap_or_else(|e| panic!("store_schema_metadata {}: {e}", schema.name));
    }
    backend
        .finalize_schema_migrations()
        .await
        .expect("finalize_schema_migrations");
}

async fn boot_state(
    backend: Arc<dyn DynForgeBackend>,
    schemas: Vec<SchemaDefinition>,
    tenant_config: Option<TenantConfig>,
    custom_policies_dir: Option<&Path>,
    custom_config: SchemaForgeConfig,
) -> AppState<SchemaForgeConfig> {
    let policy_store = Arc::new(PolicyStore::new(
        PolicyStoreSnapshot::from_schemas(
            &schemas,
            custom_policies_dir,
            RoleRanks::empty(),
            PrincipalClaimMappings::default(),
        )
        .expect("compile policy store"),
    ));
    let config = Config::<SchemaForgeConfig> {
        custom: custom_config,
        ..Default::default()
    };
    let service = ServiceBuilder::new()
        .with_config(config)
        .with_actor::<ForgeActor>()
        .with_actor::<HookDispatchActor>()
        .with_actor::<ExportJobActor>()
        .with_actor::<ExportRateLimiter>()
        .build();
    let forge = service.state().actor::<ForgeActor>().expect("ForgeActor");
    let (tx, rx) = oneshot::channel();
    forge
        .send(InitForge {
            registry: schemas
                .into_iter()
                .map(|s| (s.name.as_str().to_string(), s))
                .collect(),
            backend,
            tenant_config,
            record_access_policy: None,
            hook_dispatcher: None,
            storage_registry: StorageRegistry::default(),
            policy_store: Some(policy_store),
            custom_policies_dir: custom_policies_dir.map(Path::to_path_buf),
            reply: ReplyChannel::new(tx),
        })
        .await;
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("InitForge timeout")
        .expect("InitForge channel dropped");
    service.state().clone()
}

fn router_for(
    state: AppState<SchemaForgeConfig>,
    caller: Option<Claims>,
    tenant_scope: Option<TenantScopeState>,
) -> Router {
    let mut base = forge_routes().merge(meta_routes());
    if let Some(scope) = tenant_scope {
        base = base.layer(axum::middleware::from_fn_with_state(
            scope,
            tenant_scope_middleware,
        ));
    }
    base.layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| {
            let caller = caller.clone();
            async move {
                if let Some(claims) = caller {
                    req.extensions_mut().insert(claims);
                }
                next.run(req).await
            }
        },
    ))
    .layer(Extension(Arc::new(MetaInfo::new(
        "sqlite", "SQLite 3", 3600,
    ))))
    .with_state(state)
}

async fn send_raw(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let body = match body {
        Some(v) => Body::from(serde_json::to_vec(&v).unwrap()),
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let resp_headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, resp_headers, bytes.to_vec())
}

async fn send_json(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let (status, resp_headers, bytes) = send_raw(app, method, path, headers, body).await;
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, resp_headers, parsed)
}

// ---------------------------------------------------------------------------
// 1. Live HTTP schema lifecycle + multi-step schema evolution on WAL SQLite
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_live_http_schema_lifecycle_and_evolution() {
    let (_dir, url, backend) = open_wal_sqlite("schema_lifecycle").await;
    let state = boot_state(
        backend.clone(),
        vec![],
        None,
        None,
        SchemaForgeConfig::default(),
    )
    .await;
    let admin = router_for(
        state.clone(),
        Some(make_claims("user:admin", &["platform_admin"], None)),
        None,
    );
    let viewer = router_for(
        state.clone(),
        Some(make_claims("user:viewer", &["viewer"], None)),
        None,
    );
    let anon = router_for(state.clone(), None, None);

    // Public /meta advertises SQLite + conditional & create-intent capabilities.
    let (status, _, meta) = send_json(&anon, Method::GET, "/meta", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    assert_eq!(meta["backend"], "sqlite");
    assert_eq!(
        meta["capabilities"]["create_reconciliation"]["backend_supported"],
        true
    );
    assert_eq!(
        meta["capabilities"]["conditional_entity_mutations"]["backend_supported"],
        true
    );

    // Auth & validation gates on POST /schemas.
    let product_payload = json!({
        "name": "Product",
        "annotations": [
            {"annotation": "Access", "read": ["viewer", "editor"], "write": ["editor"], "delete": ["editor"], "cross_tenant_read": []}
        ],
        "fields": [
            {"name": "title", "field_type": "Text", "modifiers": ["required"]},
            {"name": "description", "field_type": "RichText"},
            {"name": "stock", "field_type": "Integer", "modifiers": ["required"]},
            {"name": "price", "field_type": "Float"},
            {"name": "available", "field_type": "Boolean", "modifiers": ["required"]},
            {"name": "released_at", "field_type": "DateTime"},
            {"name": "warranty", "field_type": "Duration"},
            {"name": "digest", "field_type": {"type": "Bytes", "data": {"max_size": 64}}},
            {"name": "metadata", "field_type": "Json"},
            {"name": "counters", "field_type": {"type": "Map", "data": {"value": "Integer"}}},
            {"name": "legacy_tag", "field_type": "Text"}
        ]
    });

    let (status, _, _) = send_json(
        &anon,
        Method::POST,
        "/schemas",
        &[],
        Some(product_payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = send_json(
        &viewer,
        Method::POST,
        "/schemas",
        &[],
        Some(product_payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = send_json(
        &admin,
        Method::POST,
        "/schemas",
        &[],
        Some(json!({"name": "bad_name", "fields": [{"name": "x", "field_type": "Text"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Create Product live via HTTP.
    let (status, _, created_schema) = send_json(
        &admin,
        Method::POST,
        "/schemas",
        &[],
        Some(product_payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_schema}");
    assert_eq!(created_schema["name"], "Product");
    assert_eq!(created_schema["fields"].as_array().unwrap().len(), 11);

    // Duplicate creation returns 409 Conflict.
    let (status, _, dup) = send_json(
        &admin,
        Method::POST,
        "/schemas",
        &[],
        Some(product_payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{dup}");

    // List & get schema reflect permissions (GET /schemas returns only readable schemas).
    let (status, _, listed) = send_json(&viewer, Method::GET, "/schemas", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["schemas"][0]["name"], "Product");
    assert_eq!(listed["schemas"][0]["permissions"]["create"], false);
    let (status, _, admin_listed) = send_json(&admin, Method::GET, "/schemas", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{admin_listed}");
    assert_eq!(admin_listed["schemas"][0]["permissions"]["create"], true);

    // Seed an entity exercising all 10 HTTP field types (including Unicode + map + bytes + duration).
    let (status, _, entity) = send_json(
        &admin,
        Method::POST,
        "/schemas/Product/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Widget — αβγ",
                "description": "# Rich markdown",
                "stock": 42,
                "price": 19.75,
                "available": true,
                "released_at": "2026-06-15T12:34:56.789000000Z",
                "warranty": "2h30m",
                "digest": "aGVsbG8=",
                "metadata": {"nested": [1, true, "ok"]},
                "counters": {"clicks": 7, "views": 100},
                "legacy_tag": "drop-me"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{entity}");
    let product_id = entity["id"].as_str().unwrap().to_string();

    // Round-trip GET verifies every field type persisted accurately in SQLite.
    let (status, _, fetched) = send_json(
        &viewer,
        Method::GET,
        &format!("/schemas/Product/entities/{product_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["fields"]["title"], "Widget — αβγ");
    assert_eq!(fetched["fields"]["stock"], 42);
    assert_eq!(fetched["fields"]["price"], 19.75);
    assert_eq!(fetched["fields"]["available"], true);
    assert_eq!(fetched["fields"]["warranty"], "9000s");
    assert_eq!(fetched["fields"]["digest"], "aGVsbG8=");
    assert_eq!(fetched["fields"]["metadata"]["nested"][2], "ok");
    assert_eq!(fetched["fields"]["counters"]["views"], 100);

    // Live HTTP PUT /schemas/Product: add field + index (non-destructive).
    let mut evolved_fields = product_payload["fields"].as_array().unwrap().clone();
    evolved_fields[0]["modifiers"] = json!(["required", "indexed"]);
    evolved_fields.push(json!({"name": "sku", "field_type": "Text"}));
    let (status, _, updated_schema) = send_json(
        &admin,
        Method::PUT,
        "/schemas/Product",
        &[],
        Some(json!({
            "name": "Product",
            "fields": evolved_fields,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated_schema}");
    assert_eq!(updated_schema["fields"].as_array().unwrap().len(), 12);

    // Existing row survives and accepts sparse PATCH to the newly added column.
    let (status, _, patched) = send_json(
        &admin,
        Method::PATCH,
        &format!("/schemas/Product/entities/{product_id}"),
        &[],
        Some(json!({"fields": {"sku": "SKU-001"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["fields"]["title"], "Widget — αβγ");
    assert_eq!(patched["fields"]["sku"], "SKU-001");

    // Destructive drop without allow_destructive_migrations is refused (422).
    let fields_without_legacy: Vec<Value> = evolved_fields
        .into_iter()
        .filter(|f| f["name"] != "legacy_tag")
        .collect();
    let (status, _, refused) = send_json(
        &admin,
        Method::PUT,
        "/schemas/Product",
        &[],
        Some(json!({
            "name": "Product",
            "fields": fields_without_legacy,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

    // With allow_destructive_migrations=true, drop succeeds and row data survives.
    let (status, _, dropped_schema) = send_json(
        &admin,
        Method::PUT,
        "/schemas/Product",
        &[],
        Some(json!({
            "name": "Product",
            "allow_destructive_migrations": true,
            "fields": fields_without_legacy,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dropped_schema}");
    let (status, _, after_drop) = send_json(
        &viewer,
        Method::GET,
        &format!("/schemas/Product/entities/{product_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_drop}");
    assert_eq!(after_drop["fields"]["sku"], "SKU-001");
    assert!(after_drop["fields"].get("legacy_tag").is_none());

    // Live HTTP DELETE /schemas/Product unregisters it from runtime.
    let (status, _, _) = send_json(&admin, Method::DELETE, "/schemas/Product", &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send_json(&viewer, Method::GET, "/schemas/Product", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Multi-step DSL evolution (rename, narrow enum, add required default, add relations, drop)
    // directly on the SAME WAL file, followed by fresh SchemaForgeExtension::build_init reload!
    let v1 = schema_forge_dsl::parse(
        r#"
        @display("name")
        @access(read: ["editor"], write: ["editor"], delete: ["editor"])
        schema Category {
            name: text required unique
        }
        @access(read: ["editor"], write: ["editor"], delete: ["editor"])
        schema CatalogItem {
            label: text required
            state: enum("draft", "active", "archived") required
            legacy_note: text
            category: -> Category
        }
    "#,
    )
    .unwrap();
    provision_schemas(&backend, &v1).await;

    let cat = Entity::new(
        SchemaName::new("Category").unwrap(),
        BTreeMap::from([("name".into(), DynamicValue::Text("Hardware".into()))]),
    );
    backend.create(&cat).await.unwrap();
    let item = Entity::new(
        SchemaName::new("CatalogItem").unwrap(),
        BTreeMap::from([
            ("label".into(), DynamicValue::Text("Router".into())),
            ("state".into(), DynamicValue::Enum("active".into())),
            ("legacy_note".into(), DynamicValue::Text("old".into())),
            ("category".into(), DynamicValue::Ref(cat.id.clone())),
        ]),
    );
    backend.create(&item).await.unwrap();

    // Evolve CatalogItem: rename label->title, narrow enum (remove draft), add required default
    // priority, add to-one secondary_category & to-many tags, drop legacy_note.
    let v2 = schema_forge_dsl::parse(
        r#"
        @access(read: ["editor"], write: ["editor"], delete: ["editor"])
        schema CatalogItem {
            title: text required @renamed_from("label")
            state: enum("active", "archived") required
            priority: integer required default(10)
            category: -> Category
            secondary_category: -> Category
            tags: -> Category[]
        }
    "#,
    )
    .unwrap()
    .remove(0);
    let mut v2 = v2;
    v2.id = v1[1].id.clone();
    let plan = DiffEngine::plan_update(&v1[1], &v2).expect("plan_update");
    backend
        .apply_migration(&v2.name, &plan.steps)
        .await
        .expect("apply evolution migration");
    backend.store_schema_metadata(&v2).await.unwrap();
    backend.finalize_schema_migrations().await.unwrap();

    // Reopen the WAL file from scratch and boot via SchemaForgeExtension::build_init.
    assert_sqlite_integrity(&backend).await;
    drop(backend);
    let reopened = Arc::new(SqliteBackend::connect(&url).await.expect("reopen WAL"));
    let init_data = SchemaForgeExtension::build_init(
        reopened.clone(),
        None,
        &StorageConfig::default(),
        RoleRanks::empty(),
        PrincipalClaimMappings::default(),
        None,
    )
    .await
    .expect("build_init on reopened WAL");
    let reloaded_schemas: Vec<SchemaDefinition> = init_data.registry.values().cloned().collect();
    let reloaded_state = boot_state(
        reopened.clone(),
        reloaded_schemas,
        init_data.tenant_config,
        None,
        SchemaForgeConfig::default(),
    )
    .await;
    let editor = router_for(
        reloaded_state,
        Some(make_claims("user:editor", &["editor"], None)),
        None,
    );

    // Evolved row survived rename, enum narrowing, default backfill, relation additions, and drop.
    let (status, _, reloaded_item) = send_json(
        &editor,
        Method::GET,
        &format!("/schemas/CatalogItem/entities/{}", item.id),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reloaded_item}");
    assert_eq!(reloaded_item["fields"]["title"], "Router");
    assert_eq!(reloaded_item["fields"]["state"], "active");
    assert_eq!(reloaded_item["fields"]["priority"], 10);
    assert_eq!(reloaded_item["fields"]["category"], cat.id.as_str());
    assert_eq!(reloaded_item["fields"]["category__display"], "Hardware");
    assert!(reloaded_item["fields"].get("label").is_none());
    assert!(reloaded_item["fields"].get("legacy_note").is_none());

    // Narrowed enum variant "draft" is now rejected with 422.
    let (status, _, bad_enum) = send_json(
        &editor,
        Method::POST,
        "/schemas/CatalogItem/entities",
        &[],
        Some(json!({"fields": {"title": "Bad", "state": "draft"}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad_enum}");

    assert_sqlite_integrity(&reopened).await;
}

// ---------------------------------------------------------------------------
// 2. REST CRUD + filtering + sorting + pagination + PATCH + aggregates + errors
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_rest_crud_queries_aggregates_and_all_error_codes() {
    let (_dir, _url, backend) = open_wal_sqlite("rest_crud").await;
    let schemas = schema_forge_dsl::parse(
        r#"
        @display("name")
        @access(read: ["viewer", "editor", "manager"], write: ["editor", "manager"], delete: ["editor", "manager"])
        schema Parent {
            name: text required unique
        }
        @access(read: ["viewer", "editor", "manager"], write: ["editor", "manager"], delete: ["editor", "manager"])
        schema Item {
            title: text required unique
            score: integer required @require("score >= 0", "score must be non-negative")
            rating: float
            status: enum("open", "closed") required
            tags: text[]
            parent: -> Parent
            secret: text @hidden @compute("'top-secret'")
            restricted: text @field_access(read: ["manager"], write: ["manager"])
        }
    "#,
    )
    .unwrap();
    let item_schema_id = schemas[1].id.clone();
    provision_schemas(&backend, &schemas).await;
    backend
        .prepare_record_revisions(&SchemaName::new("Parent").unwrap())
        .await
        .unwrap();

    let state = boot_state(
        backend.clone(),
        schemas,
        None,
        None,
        SchemaForgeConfig::default(),
    )
    .await;
    let editor = router_for(
        state.clone(),
        Some(make_claims("user:editor", &["editor"], None)),
        None,
    );
    let viewer = router_for(
        state.clone(),
        Some(make_claims("user:viewer", &["viewer"], None)),
        None,
    );
    let anon = router_for(state.clone(), None, None);

    // Seed parent.
    let (status, _, parent) = send_json(
        &editor,
        Method::POST,
        "/schemas/Parent/entities",
        &[],
        Some(json!({"fields": {"name": "Primary Group"}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{parent}");
    let parent_id = parent["id"].as_str().unwrap().to_string();

    // Attempting to write an @hidden field through HTTP is rejected with 422.
    let (status, _, hidden_err) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "HiddenAttempt",
                "score": 1,
                "status": "open",
                "secret": "forbidden-input"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{hidden_err}");

    // Seed 4 items (`secret` is computed & stored in SQLite, never returned; `restricted`
    // is stripped for editor on write and never returned on read).
    let mut item_ids = Vec::new();
    for (title, score, rating, st, tags) in [
        ("Alpha", 10, 4.5, "open", json!(["rust", "db"])),
        ("Beta", 20, 3.5, "open", json!(["sql"])),
        ("Gamma", 30, 5.0, "closed", json!(["rust"])),
        ("Delta", 40, 2.0, "closed", json!(["ops"])),
    ] {
        let (status, _, body) = send_json(
            &editor,
            Method::POST,
            "/schemas/Item/entities",
            &[],
            Some(json!({
                "fields": {
                    "title": title,
                    "score": score,
                    "rating": rating,
                    "status": st,
                    "tags": tags,
                    "parent": parent_id,
                    "restricted": "mgr-only"
                }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body["fields"].get("secret").is_none());
        assert!(body["fields"].get("restricted").is_none());
        item_ids.push(body["id"].as_str().unwrap().to_string());
    }

    // GET single with resolve=true vs resolve=false.
    let (status, _, resolved) = send_json(
        &editor,
        Method::GET,
        &format!("/schemas/Item/entities/{}?resolve=true", item_ids[0]),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["fields"]["parent__display"], "Primary Group");
    let (status, _, unresolved) = send_json(
        &editor,
        Method::GET,
        &format!("/schemas/Item/entities/{}?resolve=false", item_ids[0]),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{unresolved}");
    assert!(unresolved["fields"].get("parent__display").is_none());

    // Sparse PATCH preserves untouched fields; PUT replaces complete entity.
    let (status, _, patched) = send_json(
        &editor,
        Method::PATCH,
        &format!("/schemas/Item/entities/{}", item_ids[0]),
        &[],
        Some(json!({"fields": {"score": 15}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["fields"]["title"], "Alpha");
    assert_eq!(patched["fields"]["score"], 15);
    assert_eq!(patched["fields"]["status"], "open");

    let (status, _, put_res) = send_json(
        &editor,
        Method::PUT,
        &format!("/schemas/Item/entities/{}", item_ids[0]),
        &[],
        Some(json!({
            "fields": {
                "title": "Alpha",
                "score": 10,
                "rating": 4.5,
                "status": "open",
                "tags": ["rust", "db"],
                "parent": parent_id
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{put_res}");
    assert_eq!(put_res["fields"]["score"], 10);

    // GET query params: filter + sort DESC + limit + offset + projection.
    let (status, _, list) = send_json(
        &editor,
        Method::GET,
        "/schemas/Item/entities?score__gte=20&sort=-score&limit=2&offset=1&fields=title,score",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total_count"], 3, "{list}");
    assert_eq!(list["count"], 2, "{list}");
    assert_eq!(list["entities"][0]["fields"]["title"], "Gamma");
    assert_eq!(list["entities"][1]["fields"]["title"], "Beta");
    assert!(list["entities"][0]["fields"].get("status").is_none());

    // POST /schemas/Item/entities/query: nested and/or/not/contains/startswith/in + count=false.
    let (status, _, queried) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities/query",
        &[],
        Some(json!({
            "filter": {
                "op": "and",
                "filters": [
                    {
                        "op": "or",
                        "filters": [
                            {"op": "startswith", "field": "title", "value": "Al"},
                            {"op": "contains", "field": "title", "value": "amm"},
                            {"op": "in", "field": "score", "values": [40]}
                        ]
                    },
                    {
                        "op": "not",
                        "filter": {"op": "eq", "field": "title", "value": "Delta"}
                    }
                ]
            },
            "sort": [{"field": "score", "order": "asc"}],
            "count": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    assert_eq!(queried["count"], 2, "{queried}");
    assert!(queried.get("total_count").is_none() || queried["total_count"].is_null());
    assert_eq!(queried["entities"][0]["fields"]["title"], "Alpha");
    assert_eq!(queried["entities"][1]["fields"]["title"], "Gamma");

    // Aggregates via ForgeActor (`Count`, `Sum`, `Avg`) on real SQLite.
    let forge = state.actor::<ForgeActor>().expect("ForgeActor");
    let (tx, rx) = oneshot::channel();
    forge
        .send(AggregateEntities {
            query: AggregateQuery::new(item_schema_id.clone())
                .with_filter(Filter::gte(
                    FieldPath::single("score"),
                    DynamicValue::Integer(20),
                ))
                .with_op(AggregateOp::Count)
                .with_op(AggregateOp::Sum {
                    field: FieldPath::single("score"),
                })
                .with_op(AggregateOp::Avg {
                    field: FieldPath::single("rating"),
                }),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let agg = rx.await.unwrap().expect("aggregate succeeded");
    assert_eq!(agg.len(), 3);
    assert_eq!(agg[0].value, 3.0); // Beta(20), Gamma(30), Delta(40)
    assert_eq!(agg[1].value, 90.0);
    assert!((agg[2].value - 3.5).abs() < 1e-9, "avg={}", agg[2].value);

    // Every error status code:
    // 400 Bad Request: invalid schema name, invalid entity ID, unknown query field.
    let (status, _, _) = send_json(
        &editor,
        Method::GET,
        "/schemas/bad_name/entities",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send_json(
        &editor,
        Method::GET,
        "/schemas/Item/entities/not-a-typeid",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities/query",
        &[],
        Some(json!({"fields": ["nonexistent"]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 401 Unauthorized: anonymous caller on protected schema.
    let (status, _, _) = send_json(&anon, Method::GET, "/schemas/Item/entities", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 403 Forbidden: viewer write & editor querying restricted/hidden fields.
    let (status, _, _) = send_json(
        &viewer,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({"fields": {"title": "No", "score": 1, "status": "open"}})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = send_json(
        &editor,
        Method::GET,
        "/schemas/Item/entities?restricted=mgr-only",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 404 Not Found: unknown schema & unknown entity ID.
    let (status, _, _) =
        send_json(&editor, Method::GET, "/schemas/Missing/entities", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let bogus_id = EntityId::new("item");
    let (status, _, _) = send_json(
        &editor,
        Method::GET,
        &format!("/schemas/Item/entities/{bogus_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 409 Conflict (unique_violation).
    let (status, _, uniq_err) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({"fields": {"title": "Alpha", "score": 1, "status": "open"}})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{uniq_err}");
    assert_eq!(uniq_err["error"], "unique_violation");

    // 409 Conflict (foreign_key_violation with non-empty actionable `constraint`):
    // (a) dangling relation reference on create.
    let missing_parent = EntityId::new("parent");
    let (status, _, fk_create) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Orphan",
                "score": 1,
                "status": "open",
                "parent": missing_parent.as_str()
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{fk_create}");
    assert_eq!(fk_create["error"], "foreign_key_violation");
    assert_eq!(fk_create["constraint"], "fk_Item_parent");

    // (b) ON DELETE RESTRICT when deleting referenced Parent.
    let (status, _, fk_delete) = send_json(
        &editor,
        Method::DELETE,
        &format!("/schemas/Parent/entities/{parent_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{fk_delete}");
    assert_eq!(fk_delete["error"], "foreign_key_violation");
    assert_eq!(fk_delete["constraint"], "fk_Item_parent");

    // (c) Conditional DELETE (`If-Entity-Revision`) on referenced Parent must ALSO
    // surface 409 Conflict (not 502 BackendUnavailable)!
    let (status, parent_headers, _) = send_json(
        &editor,
        Method::GET,
        &format!("/schemas/Parent/entities/{parent_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parent_rev = parent_headers["entity-revision"]
        .to_str()
        .unwrap()
        .to_owned();
    let (status, _, cond_fk_delete) = send_json(
        &editor,
        Method::DELETE,
        &format!("/schemas/Parent/entities/{parent_id}"),
        &[("if-entity-revision", &parent_rev)],
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "conditional FK delete must return 409 Conflict, got: {cond_fk_delete}"
    );
    assert_eq!(cond_fk_delete["reason"], "foreign_key_violation");

    // (d) Reconciled create-intent commit with dangling FK must ALSO return 409 Conflict
    // (not 502 BackendUnavailable)!
    let bad_intent_fields = json!({
        "title": "IntentOrphan",
        "score": 1,
        "status": "open",
        "parent": missing_parent.as_str()
    });
    let (status, _, intent_receipt) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/create-intents",
        &[],
        Some(json!({"fields": bad_intent_fields})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{intent_receipt}");
    let intent_id = intent_receipt["id"].as_str().unwrap();
    let (status, _, intent_fk_err) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[("create-intent", intent_id)],
        Some(json!({"fields": bad_intent_fields})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "create-intent FK violation must return 409 Conflict, got: {intent_fk_err}"
    );
    assert_eq!(intent_fk_err["reason"], "foreign_key_violation");

    // 422 Unprocessable Entity: missing required field, @require rule, and SQLite CHECK/trigger.
    let (status, _, req_err) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({"fields": {"score": 1, "status": "open"}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{req_err}");

    let (status, _, rule_err) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({"fields": {"title": "Neg", "score": -5, "status": "open"}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rule_err}");
    assert!(
        rule_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("score must be non-negative"),
        "{rule_err}"
    );

    backend
        .engine()
        .execute_raw_write_sql(
            r#"CREATE TRIGGER block_banned_title BEFORE INSERT ON "Item"
               WHEN NEW."title" = 'Banned'
               BEGIN
                   SELECT RAISE(ABORT, 'Title is blocked by database policy.');
               END;"#,
        )
        .await
        .unwrap();
    let (status, _, trig_err) = send_json(
        &editor,
        Method::POST,
        "/schemas/Item/entities",
        &[],
        Some(json!({"fields": {"title": "Banned", "score": 5, "status": "open"}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{trig_err}");
    assert!(
        trig_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("Title is blocked by database policy."),
        "{trig_err}"
    );

    // Delete all child items, then Parent deletion succeeds with 204.
    for id in item_ids {
        let (status, _, _) = send_json(
            &editor,
            Method::DELETE,
            &format!("/schemas/Item/entities/{id}"),
            &[],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let (status, _, _) = send_json(
        &editor,
        Method::DELETE,
        &format!("/schemas/Parent/entities/{parent_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    assert_sqlite_integrity(&backend).await;
}

// ---------------------------------------------------------------------------
// 3. Cedar RBAC + Public Reads + Cross-Entity Relations + Tenant Isolation
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_cedar_rbac_public_reads_cross_entity_relations_and_tenant_isolation() {
    let (_dir, _url, backend) = open_wal_sqlite("rbac_tenancy").await;
    let mut schemas = schema_forge_dsl::parse(
        r#"
        @tenant(root)
        @access(read: ["member"], write: ["member"], delete: ["member"])
        schema Organization {
            name: text required
        }
        @tenant(parent: "Organization")
        @display("name")
        @access(read: ["member"], write: ["member"], delete: ["member"])
        schema Workspace {
            name: text required
            active: boolean required
            tasks: -> Task[]
        }
        @tenant(parent: "Organization")
        @access(read: ["member"], write: ["member"], delete: ["member"])
        schema Task {
            title: text required
            approved: boolean required
            workspace: -> Workspace @require("related.workspace.active == true", "workspace must be active")
            owner: text @owner
            secret: text @field_access(read: ["manager"], write: ["manager"])
        }
    "#,
    )
    .unwrap();
    schema_forge_core::inverse_relations::pair_inverse_relations(&mut schemas)
        .expect("pair inverse relations");
    assert_eq!(
        schemas[1]
            .field("tasks")
            .unwrap()
            .derived_from
            .as_ref()
            .map(FieldName::as_str),
        Some("workspace"),
        "Workspace.tasks must be derived from Task.workspace"
    );
    provision_schemas(&backend, &schemas).await;

    // Custom Cedar policy forbids non-admin reads on unapproved Tasks.
    let policy_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        policy_dir.path().join("task-visibility.cedar"),
        r#"
        forbid (principal is Forge::Principal, action == Action::"ReadTask", resource is Task)
        when {
            !context.resource_is_placeholder &&
            !(principal in Forge::Group::"platform_admin") &&
            resource has approved &&
            !resource.approved
        };
        "#,
    )
    .unwrap();

    let tenant_config = TenantConfig::from_schemas(&schemas).expect("tenant_config");
    let state = boot_state(
        backend.clone(),
        schemas.clone(),
        Some(tenant_config.clone()),
        Some(policy_dir.path()),
        SchemaForgeConfig::default(),
    )
    .await;
    let scope = TenantScopeState {
        entity_store: backend.clone(),
        tenant_config: Arc::new(Some(tenant_config)),
    };

    // Seed two tenant roots directly as platform_admin.
    let admin = router_for(
        state.clone(),
        Some(make_claims("user:admin", &["platform_admin"], None)),
        Some(scope.clone()),
    );
    let mut orgs = Vec::new();
    for name in ["AlphaCorp", "BetaCorp"] {
        let (status, _, org) = send_json(
            &admin,
            Method::POST,
            "/schemas/Organization/entities",
            &[],
            Some(json!({"fields": {"name": name}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{org}");
        orgs.push(org["id"].as_str().unwrap().to_string());
    }
    let (org_alpha, org_beta) = (&orgs[0], &orgs[1]);

    let alpha_member = router_for(
        state.clone(),
        Some(make_claims(
            "user:alice",
            &["member"],
            Some(json!([{"schema": "Organization", "entity_id": org_alpha}])),
        )),
        Some(scope.clone()),
    );
    let beta_member = router_for(
        state.clone(),
        Some(make_claims(
            "user:bob",
            &["member"],
            Some(json!([{"schema": "Organization", "entity_id": org_beta}])),
        )),
        Some(scope),
    );

    // Create active & inactive workspaces in Alpha, and active workspace in Beta.
    let (status, _, ws_alpha_active) = send_json(
        &alpha_member,
        Method::POST,
        "/schemas/Workspace/entities",
        &[],
        Some(json!({"fields": {"name": "Alpha Active", "active": true}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{ws_alpha_active}");
    let ws_alpha_active_id = ws_alpha_active["id"].as_str().unwrap().to_string();

    let (status, _, ws_alpha_inactive) = send_json(
        &alpha_member,
        Method::POST,
        "/schemas/Workspace/entities",
        &[],
        Some(json!({"fields": {"name": "Alpha Archived", "active": false}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{ws_alpha_inactive}");
    let ws_alpha_inactive_id = ws_alpha_inactive["id"].as_str().unwrap().to_string();

    let (status, _, ws_beta_active) = send_json(
        &beta_member,
        Method::POST,
        "/schemas/Workspace/entities",
        &[],
        Some(json!({"fields": {"name": "Beta Active", "active": true}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{ws_beta_active}");
    let ws_beta_active_id = ws_beta_active["id"].as_str().unwrap().to_string();

    // Cross-entity @require("related.workspace.active == true"):
    // (a) Active same-tenant workspace succeeds.
    let (status, _, approved_task) = send_json(
        &alpha_member,
        Method::POST,
        "/schemas/Task/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Visible task",
                "approved": true,
                "workspace": ws_alpha_active_id
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{approved_task}");
    let approved_task_id = approved_task["id"].as_str().unwrap().to_string();

    // Seed an unapproved task in the same workspace (admin creates it).
    let (status, _, unapproved_task) = send_json(
        &admin,
        Method::POST,
        "/schemas/Task/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Hidden draft",
                "approved": false,
                "workspace": ws_alpha_active_id,
                "_tenant": org_alpha
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{unapproved_task}");
    let unapproved_task_id = unapproved_task["id"].as_str().unwrap().to_string();

    // (b) Inactive same-tenant workspace rejected with 422.
    let (status, _, inactive_err) = send_json(
        &alpha_member,
        Method::POST,
        "/schemas/Task/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Rejected inactive",
                "approved": true,
                "workspace": ws_alpha_inactive_id
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{inactive_err}");
    assert!(
        inactive_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("workspace must be active"),
        "{inactive_err}"
    );

    // (c) Active workspace in ANOTHER tenant fails closed (must not leak/succeed).
    let (status, _, cross_err) = send_json(
        &alpha_member,
        Method::POST,
        "/schemas/Task/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Cross tenant attempt",
                "approved": true,
                "workspace": ws_beta_active_id
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{cross_err}");

    // Tenant isolation + inverse-relation read authorization:
    // Reading Alpha's Workspace resolves ONLY the approved Task in inverse `tasks`!
    let (status, _, ws_get) = send_json(
        &alpha_member,
        Method::GET,
        &format!("/schemas/Workspace/entities/{ws_alpha_active_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ws_get}");
    let inverse_tasks = ws_get["fields"]["tasks"].as_array().unwrap();
    assert_eq!(inverse_tasks, &[json!(approved_task_id)], "{ws_get}");
    assert!(!ws_get.to_string().contains(&unapproved_task_id));

    // Beta member sees only Beta's workspace (exact certified total_count == 1) and
    // is forbidden from reading/modifying Alpha's workspace.
    let (status, _, beta_list) = send_json(
        &beta_member,
        Method::GET,
        "/schemas/Workspace/entities?limit=10&offset=0",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{beta_list}");
    assert_eq!(beta_list["total_count"], 1, "{beta_list}");
    assert_eq!(beta_list["entities"][0]["fields"]["name"], "Beta Active");

    let (status, _, _) = send_json(
        &beta_member,
        Method::GET,
        &format!("/schemas/Workspace/entities/{ws_alpha_active_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = send_json(
        &beta_member,
        Method::PATCH,
        &format!("/schemas/Workspace/entities/{ws_alpha_active_id}"),
        &[],
        Some(json!({"fields": {"name": "Hijacked"}})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Public schema reads without authentication (non-tenanted public catalog pointing at
    // a private target schema): anonymous reads succeed, strip @hidden, and never disclose
    // private related display labels, while anonymous writes are rejected (401).
    let (_pub_dir, _pub_url, pub_backend) = open_wal_sqlite("public_reads").await;
    let pub_schemas = schema_forge_dsl::parse(
        r#"
        @display("name")
        @access(read: ["staff"], write: ["staff"], delete: ["staff"])
        schema PrivateDepartment {
            name: text required
        }
        @access(read: ["public"], write: ["platform_admin"], delete: ["platform_admin"])
        schema Announcement {
            title: text required
            internal_note: text @hidden @compute("'do-not-leak'")
            department: -> PrivateDepartment
        }
    "#,
    )
    .unwrap();
    provision_schemas(&pub_backend, &pub_schemas).await;
    let pub_state = boot_state(
        pub_backend.clone(),
        pub_schemas,
        None,
        None,
        SchemaForgeConfig::default(),
    )
    .await;
    let pub_admin = router_for(
        pub_state.clone(),
        Some(make_claims("user:admin", &["platform_admin"], None)),
        None,
    );
    let pub_anon = router_for(pub_state, None, None);

    let (status, _, dept) = send_json(
        &pub_admin,
        Method::POST,
        "/schemas/PrivateDepartment/entities",
        &[],
        Some(json!({"fields": {"name": "Secret Ops"}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dept}");
    let dept_id = dept["id"].as_str().unwrap().to_string();

    let (status, _, ann) = send_json(
        &pub_admin,
        Method::POST,
        "/schemas/Announcement/entities",
        &[],
        Some(json!({
            "fields": {
                "title": "Public Release Notes",
                "department": dept_id
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{ann}");
    let ann_id = ann["id"].as_str().unwrap().to_string();

    let (status, _, pub_list) = send_json(
        &pub_anon,
        Method::GET,
        "/schemas/Announcement/entities",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pub_list}");
    assert_eq!(pub_list["count"], 1, "{pub_list}");
    assert!(pub_list["total_count"].is_null(), "{pub_list}");
    assert_eq!(
        pub_list["entities"][0]["fields"]["title"],
        "Public Release Notes"
    );
    assert!(pub_list["entities"][0]["fields"]
        .get("internal_note")
        .is_none());
    // Private target display label must NOT be disclosed to anonymous callers.
    assert!(
        !pub_list.to_string().contains("Secret Ops"),
        "anonymous public read leaked private related display label: {pub_list}"
    );
    assert!(!pub_list.to_string().contains("do-not-leak"));

    let (status, _, pub_get) = send_json(
        &pub_anon,
        Method::GET,
        &format!("/schemas/Announcement/entities/{ann_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pub_get}");
    assert_eq!(pub_get["fields"]["title"], "Public Release Notes");

    // Anonymous writes to public-read schema are still rejected (401).
    let (status, _, _) = send_json(
        &pub_anon,
        Method::POST,
        "/schemas/Announcement/entities",
        &[],
        Some(json!({"fields": {"title": "Vandalism"}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    assert_sqlite_integrity(&pub_backend).await;
    assert_sqlite_integrity(&backend).await;
}

// ---------------------------------------------------------------------------
// 4. Exports (CSV, NDJSON, XLSX, ZIP+files) & File Attachments + Clearing
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct MockArtifactStore {
    objects: Mutex<HashMap<String, (Vec<u8>, String)>>,
}

#[async_trait]
impl ExportArtifactStore for MockArtifactStore {
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<(), StorageError> {
        self.objects
            .lock()
            .unwrap()
            .insert(key.to_string(), (bytes, content_type.to_string()));
        Ok(())
    }

    async fn presign_get(&self, key: &str, _ttl_secs: Option<u64>) -> Result<String, StorageError> {
        if self.objects.lock().unwrap().contains_key(key) {
            Ok(format!("https://mock-sqlite-exports.invalid/{key}?sig=ok"))
        } else {
            Err(StorageError::Request(format!("missing object '{key}'")))
        }
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .map(|(b, _)| b.clone())
            .ok_or_else(|| StorageError::Request(format!("missing object '{key}'")))
    }
}

async fn poll_export_job(
    job_actor: &ActorHandle,
    job_id: &str,
) -> schema_forge_acton::export_job::ExportJobRecord {
    for _ in 0..100 {
        let (tx, rx) = oneshot::channel();
        job_actor
            .send(GetExportJob {
                job_id: job_id.to_string(),
                reply: ReplyChannel::new(tx),
            })
            .await;
        if let Some(rec) = rx.await.unwrap() {
            if matches!(
                rec.status,
                ExportJobStatus::Complete | ExportJobStatus::Failed
            ) {
                return rec;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("export job '{job_id}' did not reach terminal state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_exports_csv_ndjson_xlsx_zip_and_file_attachment_clearing() {
    let (_dir, _url, backend) = open_wal_sqlite("exports_and_files").await;

    let report_schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Report").unwrap(),
        vec![
            FieldDefinition::with_annotations(
                FieldName::new("name").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Required],
                vec![FieldAnnotation::Exportable { flatten: None }],
            ),
            FieldDefinition::with_annotations(
                FieldName::new("amount").unwrap(),
                FieldType::Float(schema_forge_core::types::FloatConstraints::unconstrained()),
                vec![],
                vec![FieldAnnotation::Exportable { flatten: None }],
            ),
            FieldDefinition::with_annotations(
                FieldName::new("published").unwrap(),
                FieldType::Boolean,
                vec![],
                vec![FieldAnnotation::Exportable { flatten: None }],
            ),
            FieldDefinition::with_annotations(
                FieldName::new("attachment").unwrap(),
                FieldType::File(FileConstraints {
                    bucket: "documents".into(),
                    max_size_bytes: 1_000_000,
                    mime_allowlist: vec![MimePattern::Exact("text/plain".into())],
                    access: FileAccess::Presigned,
                }),
                vec![],
                vec![FieldAnnotation::Exportable { flatten: None }],
            ),
            FieldDefinition::new(
                FieldName::new("internal_ssn").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
        ],
        vec![
            Annotation::Access {
                read: vec!["analyst".into()],
                write: vec!["analyst".into()],
                delete: vec![],
                cross_tenant_read: vec![],
            },
            Annotation::Export {
                formats: vec![
                    ExportFormat::Csv,
                    ExportFormat::Ndjson,
                    ExportFormat::Xlsx,
                    ExportFormat::Zip,
                ],
                bundle_files: true,
                max_rows: 100,
            },
        ],
    )
    .unwrap();

    let document_schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Document").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("title").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("attachment").unwrap(),
                FieldType::File(FileConstraints {
                    bucket: "documents".into(),
                    max_size_bytes: 4096,
                    mime_allowlist: vec![MimePattern::Exact("text/plain".into())],
                    access: FileAccess::Presigned,
                }),
            ),
            FieldDefinition::with_modifiers(
                FieldName::new("contract").unwrap(),
                FieldType::File(FileConstraints {
                    bucket: "documents".into(),
                    max_size_bytes: 4096,
                    mime_allowlist: vec![MimePattern::Exact("application/pdf".into())],
                    access: FileAccess::Presigned,
                }),
                vec![FieldModifier::Required],
            ),
        ],
        vec![Annotation::Access {
            read: vec!["editor".into()],
            write: vec!["editor".into()],
            delete: vec![],
            cross_tenant_read: vec![],
        }],
    )
    .unwrap();

    let schemas = vec![report_schema.clone(), document_schema.clone()];
    provision_schemas(&backend, &schemas).await;

    // Seed Report rows directly into SQLite (including an Available file attachment).
    for (id_prefix, name, amount, published, ssn, key) in [
        (
            "r1",
            "Ada, Lovelace",
            123.5,
            true,
            "SSN-111",
            "blobs/ada.txt",
        ),
        (
            "r2",
            "Grace Hopper",
            456.0,
            false,
            "SSN-222",
            "blobs/grace.txt",
        ),
    ] {
        let entity = Entity::with_id(
            EntityId::new(id_prefix),
            report_schema.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text(name.into())),
                ("amount".into(), DynamicValue::Float(amount)),
                ("published".into(), DynamicValue::Boolean(published)),
                ("internal_ssn".into(), DynamicValue::Text(ssn.into())),
                (
                    "attachment".into(),
                    DynamicValue::Json(json!({
                        "key": key,
                        "size": 11,
                        "mime": "text/plain",
                        "status": FileStatus::Available.as_str(),
                        "created_at": "2026-01-01T00:00:00Z",
                        "uploaded_at": "2026-01-01T00:00:00Z",
                        "checksum": null
                    })),
                ),
            ]),
        );
        backend.create(&entity).await.unwrap();
    }

    // Seed Document row with both optional `attachment` and required `contract`.
    let doc_entity = Entity::with_id(
        EntityId::new("document"),
        document_schema.name.clone(),
        BTreeMap::from([
            (
                "title".into(),
                DynamicValue::Text("Quarterly Filing".into()),
            ),
            (
                "attachment".into(),
                DynamicValue::Json(json!({
                    "key": "docs/optional.txt",
                    "size": 12,
                    "mime": "text/plain",
                    "status": "available",
                    "created_at": "2026-01-01T00:00:00Z",
                    "uploaded_at": "2026-01-01T00:00:00Z",
                    "checksum": null
                })),
            ),
            (
                "contract".into(),
                DynamicValue::Json(json!({
                    "key": "docs/signed.pdf",
                    "size": 256,
                    "mime": "application/pdf",
                    "status": "available",
                    "created_at": "2026-01-01T00:00:00Z",
                    "uploaded_at": "2026-01-01T00:00:00Z",
                    "checksum": null
                })),
            ),
        ]),
    );
    backend.create(&doc_entity).await.unwrap();

    let state = boot_state(
        backend.clone(),
        schemas,
        None,
        None,
        SchemaForgeConfig::default(),
    )
    .await;
    let admin = router_for(
        state.clone(),
        Some(make_claims("user:admin", &["platform_admin"], None)),
        None,
    );
    let analyst = router_for(
        state.clone(),
        Some(make_claims("user:analyst", &["analyst"], None)),
        None,
    );
    let editor = router_for(
        state.clone(),
        Some(make_claims("user:editor", &["editor"], None)),
        None,
    );
    let anon = router_for(state.clone(), None, None);

    // Read-only analyst without export permission is refused (403).
    let (status, _, _) = send_raw(
        &analyst,
        Method::POST,
        "/schemas/Report/entities/export",
        &[],
        Some(json!({"format": "csv"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Sync CSV export from SQLite: proper quoting & zero secret leakage.
    let (status, headers, csv_bytes) = send_raw(
        &admin,
        Method::POST,
        "/schemas/Report/entities/export",
        &[],
        Some(json!({"format": "csv"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/csv"));
    let csv = String::from_utf8(csv_bytes).unwrap();
    assert_eq!(
        csv.lines().next().unwrap(),
        "name,amount,published,attachment"
    );
    assert!(csv.contains("\"Ada, Lovelace\""), "{csv}");
    assert!(csv.contains("Grace Hopper"), "{csv}");
    assert!(
        !csv.contains("SSN-111") && !csv.contains("SSN-222"),
        "{csv}"
    );

    // Sync NDJSON export from SQLite.
    let (status, headers, ndjson_bytes) = send_raw(
        &admin,
        Method::POST,
        "/schemas/Report/entities/export",
        &[],
        Some(json!({"format": "ndjson"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/x-ndjson");
    let ndjson = String::from_utf8(ndjson_bytes).unwrap();
    assert_eq!(ndjson.lines().count(), 2, "{ndjson}");
    for line in ndjson.lines() {
        let obj: Value = serde_json::from_str(line).unwrap();
        assert!(obj.get("internal_ssn").is_none());
    }

    // Async XLSX & ZIP-with-files export via ExportJobActor backed by SQLite + MockArtifactStore.
    let forge = state.actor::<ForgeActor>().unwrap().clone();
    let job_actor = state.actor::<ExportJobActor>().unwrap().clone();
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: "Report".into(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let live_report = rx.await.unwrap().unwrap();
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetPolicyStore {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let policy_store = rx.await.unwrap().unwrap();
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let tenant_config = rx.await.unwrap();
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_policy = rx.await.unwrap();

    let artifact_store = Arc::new(MockArtifactStore::default());
    artifact_store
        .put("blobs/ada.txt", b"ada-content".to_vec(), "text/plain")
        .await
        .unwrap();
    artifact_store
        .put("blobs/grace.txt", b"grace-bytes".to_vec(), "text/plain")
        .await
        .unwrap();

    // (a) XLSX job: verify valid workbook via calamine, native cell types, and HTTP status poll.
    let xlsx_job_id = schema_forge_acton::export_job::new_job_id();
    let xlsx_key = format!("exports/Report/{xlsx_job_id}.xlsx");
    job_actor
        .send(StartExportJob::new(ExportJobSpec {
            job_id: xlsx_job_id.clone(),
            schema_name: "Report".into(),
            schema_def: live_report.clone(),
            format: ExportFormat::Xlsx,
            filter: None,
            fields: None,
            max_rows: 100,
            bundle_files: false,
            claims: Some(make_claims("user:admin", &["platform_admin"], None)),
            tenant_config: tenant_config.clone(),
            policy_store: policy_store.clone(),
            record_access_policy: record_policy.clone(),
            forge: forge.clone(),
            store: artifact_store.clone(),
            object_key: xlsx_key.clone(),
            audit_logger: None,
            subject: Some("user:admin".into()),
        }))
        .await;
    let xlsx_rec = poll_export_job(&job_actor, &xlsx_job_id).await;
    assert_eq!(xlsx_rec.status, ExportJobStatus::Complete, "{xlsx_rec:?}");
    let xlsx_bytes = artifact_store.get(&xlsx_key).await.unwrap();
    assert_eq!(&xlsx_bytes[..2], b"PK");
    {
        use calamine::{Data, Reader, Xlsx};
        let mut wb: Xlsx<_> = calamine::open_workbook_from_rs(Cursor::new(xlsx_bytes)).unwrap();
        let range = wb.worksheet_range_at(0).unwrap().unwrap();
        assert_eq!(range.height(), 3, "header + 2 rows");
        assert_eq!(range.width(), 4, "only 4 @exportable columns");
        let mut saw_float = false;
        let mut saw_bool = false;
        for row in range.rows().skip(1) {
            if matches!(row[1], Data::Float(v) if (v - 123.5).abs() < 1e-6) {
                saw_float = true;
            }
            if matches!(row[2], Data::Bool(true)) {
                saw_bool = true;
            }
        }
        assert!(
            saw_float && saw_bool,
            "XLSX must preserve native float/bool types"
        );
    }

    // Owner polls status endpoint -> 200 with download_url; other subject -> 404.
    let (status, _, job_json) = send_json(
        &admin,
        Method::GET,
        &format!("/schemas/Report/exports/{xlsx_job_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{job_json}");
    assert_eq!(job_json["status"], "complete");
    assert!(job_json["download_url"]
        .as_str()
        .unwrap()
        .contains(&xlsx_key));

    let other_admin = router_for(
        state.clone(),
        Some(make_claims("user:other-admin", &["platform_admin"], None)),
        None,
    );
    let (status, _, _) = send_json(
        &other_admin,
        Method::GET,
        &format!("/schemas/Report/exports/{xlsx_job_id}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // (b) ZIP job with `bundle_files: true`: verify both data file and seeded blobs are bundled.
    let zip_job_id = schema_forge_acton::export_job::new_job_id();
    let zip_key = format!("exports/Report/{zip_job_id}.zip");
    job_actor
        .send(StartExportJob::new(ExportJobSpec {
            job_id: zip_job_id.clone(),
            schema_name: "Report".into(),
            schema_def: live_report,
            format: ExportFormat::Zip,
            filter: None,
            fields: None,
            max_rows: 100,
            bundle_files: true,
            claims: Some(make_claims("user:admin", &["platform_admin"], None)),
            tenant_config,
            policy_store,
            record_access_policy: record_policy,
            forge,
            store: artifact_store.clone(),
            object_key: zip_key.clone(),
            audit_logger: None,
            subject: Some("user:admin".into()),
        }))
        .await;
    let zip_rec = poll_export_job(&job_actor, &zip_job_id).await;
    assert_eq!(zip_rec.status, ExportJobStatus::Complete, "{zip_rec:?}");
    let zip_bytes = artifact_store.get(&zip_key).await.unwrap();
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let mut member_contents = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        member_contents.push((entry.name().to_string(), buf));
    }
    assert!(
        member_contents.iter().any(|(_, b)| b == b"ada-content"),
        "ZIP bundle missing ada blob: {:?}",
        member_contents.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    assert!(
        member_contents.iter().any(|(_, b)| b == b"grace-bytes"),
        "ZIP bundle missing grace blob"
    );

    // File attachment authorization & atomic clearing (`update_field_if_matches`) on SQLite.
    let opt_file_path = format!(
        "/schemas/Document/entities/{}/fields/attachment",
        doc_entity.id
    );
    let req_file_path = format!(
        "/schemas/Document/entities/{}/fields/contract",
        doc_entity.id
    );

    // Anonymous -> 401; analyst (no Document access) -> 403.
    let (status, _, _) = send_json(&anon, Method::DELETE, &opt_file_path, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send_json(&analyst, Method::DELETE, &opt_file_path, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Editor clears optional attachment -> 204; second clear is idempotent -> 204;
    // subsequent download -> 404; entity row keeps title + required contract intact.
    let (status, _, _) = send_json(&editor, Method::DELETE, &opt_file_path, &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send_json(&editor, Method::DELETE, &opt_file_path, &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send_json(&editor, Method::GET, &opt_file_path, &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, doc_after) = send_json(
        &editor,
        Method::GET,
        &format!("/schemas/Document/entities/{}", doc_entity.id),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc_after}");
    assert_eq!(doc_after["fields"]["title"], "Quarterly Filing");
    assert!(doc_after["fields"]["attachment"].is_null(), "{doc_after}");
    assert_eq!(doc_after["fields"]["contract"]["key"], "docs/signed.pdf");

    // Required file field cannot be cleared even by platform_admin (422).
    let (status, _, req_clear) = send_json(&admin, Method::DELETE, &req_file_path, &[], None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{req_clear}");

    assert_sqlite_integrity(&backend).await;
}

// ---------------------------------------------------------------------------
// 5. Full Auth Lifecycle: Login -> PASETO -> RBAC -> Revocation -> Erasure
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_full_auth_lifecycle_login_paseto_rbac_revocation_and_erasure() {
    let (_dir, _url, backend) = open_wal_sqlite("auth_lifecycle").await;

    // Seed system schemas (User, OAuthIdentity, TenantMembership, WebhookSubscription) + Memo.
    let mut registry = HashMap::new();
    schema_forge_acton::system::seed_system_schemas_into_map(&mut registry, backend.as_ref())
        .await
        .unwrap();
    let memo_schema = schema_forge_dsl::parse(
        r#"
        @access(read: ["editor"], write: ["editor"], delete: ["editor"])
        schema Memo {
            body: text required
        }
    "#,
    )
    .unwrap()
    .remove(0);
    provision_schemas(&backend, std::slice::from_ref(&memo_schema)).await;
    registry.insert("Memo".into(), memo_schema);

    let user_schema = registry["User"].clone();
    let identity_schema = registry["OAuthIdentity"].clone();
    let membership_schema = registry["TenantMembership"].clone();
    let auth_store_concrete = Arc::new(
        EntityAuthStore::new(backend.clone(), user_schema, Arc::new(|_| Some(10)))
            .with_oauth_identity_schema(identity_schema.clone())
            .with_tenant_membership_schema(membership_schema.clone()),
    );
    let auth_store: Arc<dyn DynAuthStore> = auth_store_concrete.clone();
    let invites =
        schema_forge_acton::system::provision_invite_store(backend.as_ref(), backend.clone())
            .await
            .unwrap();

    // Bootstrap initial platform_admin.
    schema_forge_acton::shared_auth::bootstrap_admin(auth_store.as_ref(), "admin", "admin-pass-1")
        .await
        .expect("bootstrap_admin");

    // Initialize real SQLite token revocation & PASETO V4 symmetric key.
    let revocation = Arc::new(SqliteTokenRevocation::new(
        backend.engine().clone(),
        RevocationNamespace::new("full_stack_auth").unwrap(),
    ));
    revocation.initialize().await.unwrap();

    let key_file = NamedTempFile::new().unwrap();
    std::fs::write(key_file.path(), [42u8; 32]).unwrap();
    let paseto_cfg = PasetoConfig {
        key_path: key_file.path().to_path_buf(),
        issuer: Some("schemaforge-sqlite-test".into()),
        ..PasetoConfig::default()
    };
    let generator = Arc::new(
        PasetoGenerator::new(
            &PasetoGenerationConfig {
                version: "v4".into(),
                purpose: "local".into(),
                key_path: key_file.path().to_path_buf(),
                issuer: Some("schemaforge-sqlite-test".into()),
                audience: None,
            },
            &TokenGenerationConfig {
                access_token_lifetime_secs: 3600,
                issuer: Some("schemaforge-sqlite-test".into()),
                audience: None,
                include_jti: true,
            },
        )
        .expect("PasetoGenerator"),
    );

    let schemas: Vec<SchemaDefinition> = registry.values().cloned().collect();
    let policy_store = Arc::new(PolicyStore::new(
        PolicyStoreSnapshot::from_schemas(
            &schemas,
            None,
            RoleRanks::empty(),
            PrincipalClaimMappings::default(),
        )
        .unwrap(),
    ));
    let service = ServiceBuilder::new()
        .with_config(Config::<SchemaForgeConfig> {
            token: Some(TokenConfig::Paseto(paseto_cfg.clone())),
            ..Default::default()
        })
        .with_token_revocation(revocation.clone())
        .with_actor::<ForgeActor>()
        .with_actor::<HookDispatchActor>()
        .build();
    let forge = service.state().actor::<ForgeActor>().unwrap();
    let (tx, rx) = oneshot::channel();
    forge
        .send(InitForge {
            registry,
            backend: backend.clone(),
            tenant_config: None,
            record_access_policy: None,
            hook_dispatcher: None,
            storage_registry: StorageRegistry::default(),
            policy_store: Some(policy_store),
            custom_policies_dir: None,
            reply: ReplyChannel::new(tx),
        })
        .await;
    rx.await.unwrap();

    let validator = PasetoAuth::new(&paseto_cfg)
        .expect("PasetoAuth")
        .with_shared_revocation(revocation.clone());
    let principal_claims = Arc::new(PrincipalClaimMappings::default());
    let no_tenant: Arc<Option<TenantConfig>> = Arc::new(None);

    let public_app = auth_routes()
        .layer(Extension(auth_store.clone()))
        .layer(Extension(generator))
        .layer(Extension(principal_claims))
        .layer(Extension(no_tenant))
        .with_state(service.state().clone());
    let protected_app = forge_routes()
        .layer(axum::middleware::from_fn_with_state(
            validator,
            PasetoAuth::middleware,
        ))
        .layer(Extension(auth_store.clone()))
        .with_state(service.state().clone());

    // 1. Login as admin -> mints real PASETO v4.local token.
    let (status, _, bad_login) = send_json(
        &public_app,
        Method::POST,
        "/auth/login",
        &[],
        Some(json!({"username": "admin", "password": "wrong"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{bad_login}");

    let (status, _, admin_login) = send_json(
        &public_app,
        Method::POST,
        "/auth/login",
        &[],
        Some(json!({"username": "admin", "password": "admin-pass-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{admin_login}");
    let admin_token = admin_login["token"].as_str().unwrap().to_string();
    assert!(admin_token.starts_with("v4.local."));
    let admin_auth = format!("Bearer {admin_token}");

    // 2. Admin creates user `alice` with role `editor` through HTTP.
    let (status, _, alice_created) = send_json(
        &protected_app,
        Method::POST,
        "/users",
        &[("authorization", &admin_auth)],
        Some(json!({
            "username": "alice",
            "password": "alice-pass-1",
            "roles": ["editor"],
            "display_name": "Alice Editor"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{alice_created}");

    // 3. Alice logs in via POST /auth/login and exercises real Bearer auth + RBAC.
    let (status, _, alice_login) = send_json(
        &public_app,
        Method::POST,
        "/auth/login",
        &[],
        Some(json!({"username": "alice", "password": "alice-pass-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{alice_login}");
    let alice_token = alice_login["token"].as_str().unwrap().to_string();
    let alice_auth = format!("Bearer {alice_token}");

    let (status, _, memo) = send_json(
        &protected_app,
        Method::POST,
        "/schemas/Memo/entities",
        &[("authorization", &alice_auth)],
        Some(json!({"fields": {"body": "Hello from PASETO on SQLite"}})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{memo}");

    // Editor cannot create users or revoke tokens (403 Forbidden).
    let (status, _, _) = send_json(
        &protected_app,
        Method::POST,
        "/users",
        &[("authorization", &alice_auth)],
        Some(json!({"username": "eve", "password": "p", "roles": ["editor"]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = send_json(
        &protected_app,
        Method::POST,
        "/auth/revocations",
        &[("authorization", &alice_auth)],
        Some(json!({"subject": "user:admin", "not_before": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 4. Admin revokes user:alice -> Alice's active token fails immediately with 401.
    let cutoff = Utc::now().timestamp();
    let (status, _, rev_res) = send_json(
        &protected_app,
        Method::POST,
        "/auth/revocations",
        &[("authorization", &admin_auth)],
        Some(json!({"subject": "user:alice", "not_before": cutoff})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rev_res}");
    assert_eq!(rev_res["not_before"], cutoff);

    let (status, _, _) = send_json(
        &protected_app,
        Method::GET,
        "/schemas/Memo/entities",
        &[("authorization", &alice_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 5. Admin rotates Alice's password; after 1s, new login succeeds while old password fails.
    let (status, _, _) = send_json(
        &protected_app,
        Method::POST,
        "/users/alice/password",
        &[("authorization", &admin_auth)],
        Some(json!({"password": "alice-pass-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = send_json(
        &public_app,
        Method::POST,
        "/auth/login",
        &[],
        Some(json!({"username": "alice", "password": "alice-pass-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    tokio::time::sleep(Duration::from_secs(1)).await;
    let (status, _, alice_relogin) = send_json(
        &public_app,
        Method::POST,
        "/auth/login",
        &[],
        Some(json!({"username": "alice", "password": "alice-pass-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{alice_relogin}");
    let alice_fresh_auth = format!("Bearer {}", alice_relogin["token"].as_str().unwrap());
    let (status, _, memos) = send_json(
        &protected_app,
        Method::GET,
        "/schemas/Memo/entities",
        &[("authorization", &alice_fresh_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{memos}");
    assert_eq!(memos["total_count"], 1);

    // 6. Populate dependants (OAuthIdentity, TenantMembership, ForgeInvitation) for Alice,
    //    then erase account via DELETE /users/alice and verify atomic cleanup in SQLite.
    let provider_id = ProviderIdentity::new("github", "alice-gh-42").unwrap();
    AuthStore::link_identity(
        auth_store_concrete.as_ref(),
        "alice",
        &provider_id,
        "alice@example.com",
    )
    .await
    .unwrap();
    AuthStore::add_tenant_membership(
        auth_store_concrete.as_ref(),
        "alice",
        "Organization",
        "org_1",
        Some("editor"),
    )
    .await
    .unwrap();
    invites
        .create(NewInvitation {
            email: "alice".into(),
            display_name: Some("Alice".into()),
            tenant_type: None,
            tenant_id: None,
            role: None,
            jti: "alice-invite-jti".into(),
            token: "SECRET-INVITE".into(),
            expires_at: Utc::now() + ChronoDuration::days(1),
            invited_by: Some("admin".into()),
        })
        .await
        .unwrap();
    let alice_user = AuthStore::get_user_entity(auth_store_concrete.as_ref(), "alice")
        .await
        .unwrap()
        .unwrap();

    let (status, _, erase_body) = send_json(
        &protected_app,
        Method::DELETE,
        "/users/alice",
        &[("authorization", &admin_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{erase_body}");

    // Verify User, OAuthIdentity, TenantMembership, and ForgeInvitation are all gone.
    assert!(auth_store.get_user("alice").await.unwrap().is_none());
    let (status, _, _) = send_json(
        &public_app,
        Method::POST,
        "/auth/login",
        &[],
        Some(json!({"username": "alice", "password": "alice-pass-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for dependant in [&identity_schema, &membership_schema] {
        let rows = backend
            .query(&Query::new(dependant.id.clone()).with_filter(Filter::eq(
                FieldPath::single("user"),
                DynamicValue::Ref(alice_user.id.clone()),
            )))
            .await
            .unwrap();
        assert!(rows.entities.is_empty(), "{}", dependant.name);
    }
    assert!(invites
        .find_by_jti("alice-invite-jti")
        .await
        .unwrap()
        .is_none());
    assert!(auth_store.get_user("admin").await.unwrap().is_some());

    assert_sqlite_integrity(&backend).await;
}
