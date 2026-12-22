//! Backend-neutral fixtures for conditional HTTP mutation and projection contracts.
use acton_service::{
    config::Config, middleware::Claims, prelude::ActorHandleInterface,
    service_builder::ServiceBuilder,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use schema_forge_acton::{
    config::SchemaForgeConfig,
    messages::{InitForge, ReplyChannel},
    routes::forge_routes,
    state::{DynEntityStore, DynForgeBackend},
    storage::StorageRegistry,
    ForgeActor,
};
use schema_forge_backend::entity::Entity;
use schema_forge_core::types::{
    Annotation, DynamicValue, EntityId, FieldAnnotation, FieldDefinition, FieldModifier, FieldName,
    FieldType, SchemaDefinition, SchemaId, SchemaName, TextConstraints,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::oneshot;
use tower::ServiceExt;

pub async fn fixture_with_backend(
    backend: Arc<dyn DynForgeBackend>,
    owner: &str,
    roles: &[&str],
    prepare_revisions: bool,
) -> (Router, String) {
    let schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Note").unwrap(),
        vec![
            FieldDefinition::with_modifiers(
                FieldName::new("title").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Required, FieldModifier::Unique],
            ),
            FieldDefinition::with_annotations(
                FieldName::new("owner").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![],
                vec![FieldAnnotation::Owner],
            ),
            FieldDefinition::with_annotations(
                FieldName::new("name_key").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![],
                vec![
                    FieldAnnotation::Hidden,
                    FieldAnnotation::Compute {
                        expr: "string(size(owner)) + ':' + owner + title".into(),
                    },
                ],
            ),
            FieldDefinition::with_annotations(
                FieldName::new("restricted").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![],
                vec![FieldAnnotation::FieldAccess {
                    read: vec!["editor".into()],
                    write: vec!["manager".into()],
                }],
            ),
        ],
        vec![Annotation::Access {
            read: vec!["editor".into()],
            write: vec!["editor".into()],
            delete: vec!["editor".into()],
            cross_tenant_read: vec![],
        }],
    )
    .unwrap();
    let plan = schema_forge_core::migration::DiffEngine::create_new(&schema);
    backend
        .apply_migration(&schema.name, &plan.steps)
        .await
        .unwrap();
    backend.store_schema_metadata(&schema).await.unwrap();
    if prepare_revisions {
        backend
            .prepare_record_revisions(&schema.name)
            .await
            .unwrap();
    }
    let entity = Entity::with_id(
        EntityId::new("note"),
        schema.name.clone(),
        BTreeMap::from([
            ("title".into(), DynamicValue::Text("Original".into())),
            ("owner".into(), DynamicValue::Text(owner.into())),
            ("restricted".into(), DynamicValue::Text("Restricted".into())),
        ]),
    );
    DynEntityStore::create(backend.as_ref(), &entity)
        .await
        .unwrap();
    let app = app_with_backend(backend, schema, roles).await;
    (app, format!("/schemas/Note/entities/{}", entity.id))
}

pub async fn app_with_backend(
    backend: Arc<dyn DynForgeBackend>,
    schema: SchemaDefinition,
    roles: &[&str],
) -> Router {
    app_with_policies(backend, schema, roles, None).await
}

pub async fn app_with_policies(
    backend: Arc<dyn DynForgeBackend>,
    schema: SchemaDefinition,
    roles: &[&str],
    custom_policies_dir: Option<std::path::PathBuf>,
) -> Router {
    let policy_store = custom_policies_dir.as_ref().map(|directory| {
        use schema_forge_acton::authz::{
            PolicyStore, PolicyStoreSnapshot, PrincipalClaimMappings, RoleRanks,
        };
        Arc::new(PolicyStore::new(
            PolicyStoreSnapshot::from_schemas(
                std::slice::from_ref(&schema),
                Some(directory),
                RoleRanks::empty(),
                PrincipalClaimMappings::default(),
            )
            .unwrap(),
        ))
    });
    let service = ServiceBuilder::new()
        .with_config(Config::<SchemaForgeConfig>::default())
        .with_actor::<ForgeActor>()
        .build();
    let (tx, rx) = oneshot::channel();
    service
        .state()
        .actor::<ForgeActor>()
        .unwrap()
        .send(InitForge {
            registry: HashMap::from([(schema.name.to_string(), schema)]),
            backend,
            tenant_config: None,
            record_access_policy: None,
            hook_dispatcher: None,
            storage_registry: StorageRegistry::default(),
            policy_store,
            custom_policies_dir,
            reply: ReplyChannel::new(tx),
        })
        .await;
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    let caller = Claims {
        sub: "user:editor".into(),
        roles: roles.iter().map(|role| (*role).into()).collect(),
        perms: vec![],
        exp: 9_999_999_999,
        iat: None,
        jti: None,
        iss: None,
        aud: None,
        email: None,
        username: None,
        custom: HashMap::new(),
    };
    forge_routes()
        .layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| {
                let caller = caller.clone();
                async move {
                    req.extensions_mut().insert(caller);
                    next.run(req).await
                }
            },
        ))
        .with_state(service.state().clone())
}

pub async fn request(
    app: &Router,
    path: &str,
    method: &str,
    condition: Option<&str>,
    fields: serde_json::Value,
) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    request_in_tenant(app, path, method, condition, fields, None).await
}

pub async fn request_in_tenant(
    app: &Router,
    path: &str,
    method: &str,
    condition: Option<&str>,
    fields: serde_json::Value,
    tenant: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(condition) = condition {
        request = request.header("if-entity-revision", condition);
    }
    if let Some(tenant) = tenant {
        request = request.header("x-active-tenant", tenant);
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(Body::from(
                    serde_json::json!({"fields": fields}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

pub async fn deployment_settings_patch_contract(
    backend: Arc<dyn DynForgeBackend>,
    conditional: bool,
) {
    let schema = schema_forge_dsl::parse(r#"
        @version(1)
        @display("key")
        @access(read: ["public"], write: ["platform_admin"], delete: ["platform_admin"])
        schema CharterDeploymentSettings {
            key: enum("deployment") required unique
            published_profile: json required
            draft_profile: json @field_access(read: ["platform_admin"], write: ["platform_admin"])
            previous_profile: json @field_access(read: ["platform_admin"], write: ["platform_admin"])
        }
    "#).unwrap().remove(0);
    let plan = schema_forge_core::migration::DiffEngine::create_new(&schema);
    backend
        .apply_migration(&schema.name, &plan.steps)
        .await
        .unwrap();
    backend.store_schema_metadata(&schema).await.unwrap();
    if conditional {
        backend
            .prepare_record_revisions(&schema.name)
            .await
            .unwrap();
    }
    let app = app_with_backend(backend, schema, &["platform_admin"]).await;
    let collection = "/schemas/CharterDeploymentSettings/entities";
    let (status, _, body) = request(
        &app,
        collection,
        "POST",
        None,
        serde_json::json!({"key": "deployment", "published_profile": {"version": 1},
            "draft_profile": {"version": 1}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let path = format!("{collection}/{}", body["id"].as_str().unwrap());
    for version in [2, 3] {
        let (status, headers, body) =
            request(&app, &path, "GET", None, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let revision = conditional.then(|| headers["entity-revision"].to_str().unwrap().to_owned());
        let mut fields = serde_json::json!({"draft_profile": {"version": version}});
        if version == 3 {
            fields["key"] = serde_json::json!("deployment");
        }
        let (status, _, body) =
            request(&app, &path, "PATCH", revision.as_deref(), fields.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["fields"]["draft_profile"], fields["draft_profile"]);
        let (status, headers, body) =
            request(&app, &path, "GET", None, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["fields"]["draft_profile"], fields["draft_profile"]);
        assert_eq!(
            body["fields"]["published_profile"],
            serde_json::json!({"version": 1})
        );
        assert_eq!(body["fields"]["key"], "deployment");
        if let Some(revision) = revision {
            assert_ne!(headers["entity-revision"].to_str().unwrap(), revision);
            let (status, _, body) = request(
                &app,
                &path,
                "PATCH",
                Some(&revision),
                serde_json::json!({"draft_profile": {"version": 999}}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["reason"], "revision_conflict");
            let (_, _, body) = request(&app, &path, "GET", None, serde_json::json!({})).await;
            assert_eq!(body["fields"]["draft_profile"], fields["draft_profile"]);
        }
    }
}

#[allow(dead_code)]
pub fn response_revision(
    headers: &axum::http::HeaderMap,
) -> schema_forge_backend::conditional::EntityRevision {
    assert!(!headers.contains_key("etag"));
    assert_eq!(headers["access-control-expose-headers"], "Entity-Revision");
    headers["entity-revision"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[allow(dead_code)]
pub fn assert_revision_conflict(result: &(StatusCode, axum::http::HeaderMap, serde_json::Value)) {
    assert_eq!(result.0, StatusCode::CONFLICT, "{}", result.2);
    assert!(!result.1.contains_key("entity-revision"));
    let serialized = result.2.to_string();
    assert_eq!(result.2["reason"], "revision_conflict");
    assert_eq!(result.2.as_object().unwrap().len(), 3);
    assert!(result.2.get("revision").is_none());
    assert!(!serialized.contains("fields"));
    assert!(!serialized.contains("restricted"));
}

/// Shared conditional-mutation, revision, authorization, concurrency, and
/// admin `PUT` contract executed after a backend's transactional trigger check.
#[allow(dead_code)]
pub async fn exercise_http_revisions_after_trigger_check(
    backend: Arc<dyn DynForgeBackend>,
    app: &Router,
    path: &str,
    initial: &schema_forge_backend::conditional::EntityRevision,
) {
    use schema_forge_acton::state::DynSchemaBackend;

    // A conditional write must preserve ordinary uniqueness semantics, and a
    // rejected write must roll back both fields and the revision marker.
    let occupied = Entity::with_id(
        EntityId::new("note"),
        SchemaName::new("Note").unwrap(),
        BTreeMap::from([
            ("title".into(), DynamicValue::Text("Taken".into())),
            ("owner".into(), DynamicValue::Text("editor".into())),
        ]),
    );
    DynEntityStore::create(backend.as_ref(), &occupied)
        .await
        .unwrap();
    for method in ["PATCH", "PUT"] {
        let (status, headers, body) = request(
            app,
            path,
            method,
            Some(initial.as_str()),
            serde_json::json!({"title": "Taken"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reason"], "unique_violation");
        assert!(body.get("field").is_none());
        assert!(body.get("schema").is_none());
        assert!(!headers.contains_key("entity-revision"));
        let (status, headers, body) = request(app, path, "GET", None, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["fields"]["title"], "Original");
        assert_eq!(&response_revision(&headers), initial);
    }

    let (status, headers, body) = request(
        app,
        path,
        "PATCH",
        Some(initial.as_str()),
        serde_json::json!({"title":"First edit"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"]["title"], "First edit");
    assert_eq!(body["fields"]["restricted"], "Restricted");
    let patched = response_revision(&headers);
    assert_ne!(initial, &patched);
    assert_revision_conflict(
        &request(
            app,
            path,
            "PATCH",
            Some(initial.as_str()),
            serde_json::json!({"title":"Stale edit"}),
        )
        .await,
    );

    let (status, headers, body) = request(
        app,
        path,
        "PATCH",
        Some(patched.as_str()),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let no_op = response_revision(&headers);
    assert_ne!(
        patched, no_op,
        "an accepted conditional no-op advances the revision"
    );
    let (status, headers, body) = request(
        app,
        path,
        "PUT",
        Some(no_op.as_str()),
        serde_json::json!({"title":"Put edit"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"]["title"], "Put edit");
    let put = response_revision(&headers);
    assert_ne!(no_op, put);

    let (left, right) = tokio::join!(
        request(
            app,
            path,
            "PATCH",
            Some(put.as_str()),
            serde_json::json!({"title":"Left winner"})
        ),
        request(
            app,
            path,
            "PATCH",
            Some(put.as_str()),
            serde_json::json!({"title":"Right winner"})
        ),
    );
    let (winner, loser) = if left.0 == StatusCode::OK {
        (&left, &right)
    } else {
        (&right, &left)
    };
    assert_eq!(winner.0, StatusCode::OK, "{}", winner.2);
    assert_revision_conflict(loser);
    let won = response_revision(&winner.1);
    let (status, headers, body) = request(app, path, "GET", None, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["fields"]["title"], winner.2["fields"]["title"]);
    assert_eq!(response_revision(&headers), won);
    // A stale empty patch must not escape through the no-op early return.
    assert_revision_conflict(
        &request(
            app,
            path,
            "PATCH",
            Some(put.as_str()),
            serde_json::json!({}),
        )
        .await,
    );

    // Ordinary clients still write successfully, invalidating earlier revisions.
    let (status, _, body) = request(
        app,
        path,
        "PATCH",
        None,
        serde_json::json!({"title":"Ordinary write"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_revision_conflict(
        &request(
            app,
            path,
            "PUT",
            Some(won.as_str()),
            serde_json::json!({"title":"Lost update"}),
        )
        .await,
    );

    // Even supported storage must authorize before disclosing token freshness.
    let other = Entity::with_id(
        EntityId::new("note"),
        SchemaName::new("Note").unwrap(),
        BTreeMap::from([
            (
                "title".into(),
                DynamicValue::Text("Other owner record".into()),
            ),
            ("owner".into(), DynamicValue::Text("other".into())),
            (
                "restricted".into(),
                DynamicValue::Text("Private field".into()),
            ),
        ]),
    );
    DynEntityStore::create(backend.as_ref(), &other)
        .await
        .unwrap();
    let other_path = format!("/schemas/Note/entities/{}", other.id);
    // `@owner` governs the mutations, not the read. Every attempt to change a record the caller
    // does not own is refused before the conditional header is honored, and the refusal leaks
    // neither a revision nor the record it was denied.
    for method in ["PUT", "PATCH", "DELETE"] {
        let (status, headers, body) = request(
            app,
            &other_path,
            method,
            Some(initial.as_str()),
            serde_json::json!({"title":"Denied"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method}: {body}");
        assert!(!headers.contains_key("entity-revision"));
        assert!(!body.to_string().contains("revision_conflict"));
        assert!(!body.to_string().contains("Other owner record"));
    }
    // The read the schema grants to `editor` still succeeds, and says plainly that this caller
    // may not change what it is reading.
    let (status, _, body) = request(app, &other_path, "GET", None, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"]["title"], "Other owner record");
    assert_eq!(body["permissions"]["update"], false, "{body}");
    assert_eq!(body["permissions"]["delete"], false, "{body}");
    let (status, headers, body) = request(
        app,
        path,
        "PATCH",
        Some(initial.as_str()),
        serde_json::json!({"restricted":"Denied"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!headers.contains_key("entity-revision"));
    assert!(!body.to_string().contains("revision_conflict"));

    assert_revision_conflict(
        &request(
            app,
            path,
            "DELETE",
            Some(initial.as_str()),
            serde_json::json!({}),
        )
        .await,
    );
    let (status, headers, body) = request(app, path, "GET", None, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"]["title"], "Ordinary write");
    let current = response_revision(&headers);
    let (status, headers, body) = request(
        app,
        path,
        "DELETE",
        Some(current.as_str()),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!headers.contains_key("entity-revision"));
    let (status, headers, _) = request(app, path, "GET", None, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!headers.contains_key("entity-revision"));

    // Different records with independent valid revisions still compete for
    // one unique value. The loser is a business conflict, not an outage.
    let mut contenders = Vec::new();
    for title in ["Left original", "Right original"] {
        let entity = Entity::with_id(
            EntityId::new("note"),
            SchemaName::new("Note").unwrap(),
            BTreeMap::from([
                ("title".into(), DynamicValue::Text(title.into())),
                ("owner".into(), DynamicValue::Text("editor".into())),
            ]),
        );
        DynEntityStore::create(backend.as_ref(), &entity)
            .await
            .unwrap();
        let contender_path = format!("/schemas/Note/entities/{}", entity.id);
        let (status, headers, _) =
            request(app, &contender_path, "GET", None, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        contenders.push((contender_path, response_revision(&headers), title));
    }
    let (left, right) = tokio::join!(
        request(
            app,
            &contenders[0].0,
            "PATCH",
            Some(contenders[0].1.as_str()),
            serde_json::json!({"title":"Shared name"})
        ),
        request(
            app,
            &contenders[1].0,
            "PATCH",
            Some(contenders[1].1.as_str()),
            serde_json::json!({"title":"Shared name"})
        ),
    );
    assert_eq!(
        [left.0, right.0]
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    for (result, (contender_path, baseline, original)) in [left, right].iter().zip(&contenders) {
        let (status, headers, body) =
            request(app, contender_path, "GET", None, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK);
        if result.0 == StatusCode::OK {
            assert_eq!(body["fields"]["title"], "Shared name");
            assert_ne!(&response_revision(&headers), baseline);
        } else {
            assert_eq!(result.0, StatusCode::CONFLICT, "{}", result.2);
            assert_eq!(result.2["reason"], "unique_violation");
            assert!(!result.1.contains_key("entity-revision"));
            assert_eq!(body["fields"]["title"], *original);
            assert_eq!(&response_revision(&headers), baseline);
        }
    }

    let schema = DynSchemaBackend::load_schema_metadata(backend.as_ref(), &other.schema)
        .await
        .unwrap()
        .unwrap();
    let admin_app = app_with_backend(backend.clone(), schema, &["platform_admin"]).await;
    for (index, conditional) in [false, true].into_iter().enumerate() {
        for supplied_owner in [None, Some("attempted-transfer")] {
            let (_, headers, _) =
                request(&admin_app, &other_path, "GET", None, serde_json::json!({})).await;
            let baseline = response_revision(&headers);
            let title = format!("Admin {index} {}", supplied_owner.unwrap_or("omitted"));
            let mut body = serde_json::json!({"title": title});
            if let Some(owner) = supplied_owner {
                body["owner"] = serde_json::json!(owner);
            }
            let (status, headers, response) = request(
                &admin_app,
                &other_path,
                "PUT",
                conditional.then_some(baseline.as_str()),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(response["fields"]["owner"], "other");
            assert!(response["fields"].get("name_key").is_none());
            if conditional {
                assert_ne!(response_revision(&headers), baseline);
            }
            let stored = DynEntityStore::get(backend.as_ref(), &other.schema, &other.id)
                .await
                .unwrap();
            assert_eq!(stored.fields["owner"], DynamicValue::Text("other".into()));
            assert_eq!(
                stored.fields["name_key"],
                DynamicValue::Text(format!("5:other{title}"))
            );
        }
    }
}

/// Shared exact-count, field-projection, and malformed-row Cedar-fallback contract.
#[allow(dead_code)]
pub async fn exercise_exact_counts_and_malformed_row_fallback(backend: Arc<dyn DynForgeBackend>) {
    let mut schema = schema_forge_dsl::parse(
        r#"
        @access(read: ["editor"], write: ["editor"], delete: ["editor"])
        schema CountNotice {
            title: text
            secret: text @field_access(read: ["manager"], write: ["manager"])
        }
    "#,
    )
    .unwrap()
    .remove(0);
    backend
        .apply_migration(
            &schema.name,
            &schema_forge_core::migration::DiffEngine::create_new(&schema).steps,
        )
        .await
        .unwrap();
    // Deliberately retain a nullable physical column, as can occur after drift.
    schema.fields[0].modifiers.push(FieldModifier::Required);
    backend.store_schema_metadata(&schema).await.unwrap();
    for title in ["Alpha", "Beta", "Gamma"] {
        DynEntityStore::create(
            backend.as_ref(),
            &Entity::new(
                schema.name.clone(),
                BTreeMap::from([
                    ("title".into(), DynamicValue::Text(title.into())),
                    ("secret".into(), DynamicValue::Text("restricted".into())),
                ]),
            ),
        )
        .await
        .unwrap();
    }
    let app = app_with_backend(backend.clone(), schema.clone(), &["editor"]).await;
    let path = "/schemas/CountNotice/entities?limit=1&offset=1&sort=title&fields=title,secret";
    for malformed in [false, true] {
        if malformed {
            DynEntityStore::create(
                backend.as_ref(),
                &Entity::new(schema.name.clone(), BTreeMap::new()),
            )
            .await
            .unwrap();
        }
        let (status, _, body) = request(&app, path, "GET", None, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total_count"], 3, "{body}");
        assert_eq!(body["count"], 1, "{body}");
        assert_eq!(body["entities"][0]["fields"]["title"], "Beta", "{body}");
        assert!(
            body["entities"][0]["fields"].get("secret").is_none(),
            "{body}"
        );
    }
}

/// Shared atomic account-erasure HTTP contract verifying deletion of `User`,
/// `OAuthIdentity`, `TenantMembership`, and `ForgeInvitation` dependants.
#[allow(dead_code)]
pub async fn erase_populated_account_through_http<B>(backend: Arc<B>)
where
    B: schema_forge_backend::SchemaBackend + schema_forge_backend::EntityStore + 'static,
{
    use axum::Extension;
    use chrono::{Duration as ChronoDuration, Utc};
    use schema_forge_backend::{AuthStore, EntityAuthStore, NewInvitation};
    use schema_forge_core::query::{FieldPath, Filter, Query};

    let mut registry = HashMap::new();
    schema_forge_acton::system::seed_system_schemas_into_map(&mut registry, backend.as_ref())
        .await
        .unwrap();
    let user_schema = registry["User"].clone();
    let identity_schema = registry["OAuthIdentity"].clone();
    let membership_schema = registry["TenantMembership"].clone();
    let store = Arc::new(
        EntityAuthStore::new(backend.clone(), user_schema.clone(), Arc::new(|_| Some(10)))
            .with_oauth_identity_schema(identity_schema.clone())
            .with_tenant_membership_schema(membership_schema.clone()),
    );
    store
        .add_tenant_membership(
            "alice@example.com",
            "Organization",
            "tenant",
            Some("member"),
        )
        .await
        .unwrap();
    let user = store
        .get_user_entity("alice@example.com")
        .await
        .unwrap()
        .unwrap();
    let invites =
        schema_forge_acton::system::provision_invite_store(backend.as_ref(), backend.clone())
            .await
            .unwrap();
    let invitation = invites
        .create(NewInvitation {
            email: "alice@example.com".into(),
            display_name: None,
            tenant_type: None,
            tenant_id: None,
            role: None,
            jti: "account-erasure".into(),
            token: "PRIVATE".into(),
            expires_at: Utc::now() + ChronoDuration::days(1),
            invited_by: Some("operator".into()),
        })
        .await
        .unwrap();
    invites
        .mark_consumed(&invitation.id, Utc::now())
        .await
        .unwrap();
    let entities = |schema: &SchemaDefinition| {
        Query::new(schema.id.clone()).with_filter(Filter::eq(
            FieldPath::single("user"),
            DynamicValue::Ref(user.id.clone()),
        ))
    };
    assert_eq!(
        backend
            .query(&entities(&identity_schema))
            .await
            .unwrap()
            .entities
            .len(),
        1
    );
    assert_eq!(
        backend
            .query(&entities(&membership_schema))
            .await
            .unwrap()
            .entities
            .len(),
        1
    );
    let dynamic: Arc<dyn DynForgeBackend> = backend.clone();
    let auth: Arc<dyn schema_forge_acton::state::DynAuthStore> = store.clone();
    let app = app_with_backend(dynamic, user_schema, &["platform_admin"])
        .await
        .layer(Extension(auth));
    let (status, _, body) = request(
        &app,
        "/users/alice@example.com",
        "DELETE",
        None,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(backend
        .get(&SchemaName::new("User").unwrap(), &user.id)
        .await
        .is_err());
    assert!(backend
        .query(&entities(&identity_schema))
        .await
        .unwrap()
        .entities
        .is_empty());
    assert!(backend
        .query(&entities(&membership_schema))
        .await
        .unwrap()
        .entities
        .is_empty());
    assert!(invites
        .find_by_jti("account-erasure")
        .await
        .unwrap()
        .is_none());
    assert!(store.get_user("bob@example.com").await.unwrap().is_some());
}
