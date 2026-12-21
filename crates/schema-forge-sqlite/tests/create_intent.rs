//! Live SQLite durable create-intent (`create-intent-v1`) and atomic creator
//! membership integration tests.
//!
//! Runs un-ignored against both `:memory:` and WAL file databases.

mod support;

use std::{collections::BTreeMap, sync::Arc};

use chrono::{TimeDelta, Utc};
use schema_forge_backend::{
    create_intent::{
        CreateFingerprint, CreateIntentError, CreateIntentId, CreateIntentRequest,
        CreateIntentScope,
    },
    Entity, EntityStore, SchemaBackend,
};
use schema_forge_core::types::{
    DynamicValue, FieldDefinition, FieldModifier, FieldName, FieldType, SchemaDefinition, SchemaId,
    SchemaName, TextConstraints,
};
use schema_forge_sqlite::{value::format_datetime, SqliteBackend};
use support::{exec_bind, install_schema, scalar_i64, wal_backend};
use tokio::sync::Barrier;

#[path = "../../schema-forge-backend/tests/support/creator_membership.rs"]
mod creator_membership;

fn definition() -> SchemaDefinition {
    SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Note").unwrap(),
        ["name", "detail"]
            .map(|name| {
                FieldDefinition::new(
                    FieldName::new(name).unwrap(),
                    FieldType::Text(TextConstraints::unconstrained()),
                )
            })
            .to_vec(),
        vec![],
    )
    .unwrap()
}

fn patch(entity: &Entity, name: &str) -> Entity {
    Entity::with_id(
        entity.id.clone(),
        entity.schema.clone(),
        BTreeMap::from([("name".into(), DynamicValue::Text(name.into()))]),
    )
}

#[tokio::test]
async fn atomic_create_receipts_memory() {
    let backend = Arc::new(SqliteBackend::connect_in_memory().await.unwrap());
    exercise(backend.clone()).await;
    backend.close().await;
}

#[tokio::test]
async fn atomic_create_receipts_wal_file() {
    let (_dir, backend) = wal_backend("create_intent.db").await;
    let backend = Arc::new(backend);
    exercise(backend.clone()).await;
    backend.close().await;
}

#[tokio::test]
async fn cross_connection_create_intent_visibility_wal_file() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}",
        dir.path().join("create_intent_cross.db").display()
    );
    let writer_a = SqliteBackend::connect(&url).await.unwrap();
    let writer_b = SqliteBackend::connect(&url).await.unwrap();

    let schema = definition();
    install_schema(&writer_a, &schema).await;
    writer_a
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();

    let scope = CreateIntentScope {
        principal: "alice".into(),
        tenant: "Organization:one".into(),
        schema: schema.clone(),
    };
    let fingerprint = CreateFingerprint::parse("d".repeat(64)).unwrap();

    let reserved = writer_a
        .create_intent(&CreateIntentRequest::Reserve {
            scope: scope.clone(),
            fingerprint: fingerprint.clone(),
        })
        .await
        .unwrap();
    assert!(writer_b
        .create_intent(&CreateIntentRequest::Read {
            scope: scope.clone(),
            id: reserved.id.clone(),
        })
        .await
        .unwrap()
        .entity_id
        .is_none());

    let entity = Entity::new(
        schema.name.clone(),
        BTreeMap::from([
            ("name".into(), DynamicValue::Text("cross-conn".into())),
            ("detail".into(), DynamicValue::Text("ok".into())),
        ]),
    );
    let committed = writer_b
        .create_intent(&CreateIntentRequest::Commit {
            scope: scope.clone(),
            id: reserved.id.clone(),
            fingerprint: fingerprint.clone(),
            entity: entity.clone(),
        })
        .await
        .unwrap();
    assert!(committed.created);
    assert_eq!(committed.entity_id, Some(entity.id.clone()));

    let replayed = writer_a
        .create_intent(&CreateIntentRequest::Commit {
            scope,
            id: reserved.id,
            fingerprint,
            entity: Entity::new(schema.name.clone(), entity.fields.clone()),
        })
        .await
        .unwrap();
    assert!(!replayed.created);
    assert_eq!(replayed.entity_id, Some(entity.id));

    writer_b.close().await;
    writer_a.close().await;
}

async fn exercise(backend: Arc<SqliteBackend>) {
    creator_membership::exercise(backend.as_ref()).await;
    atomic_creator_intents(backend.as_ref()).await;

    let mut schema = definition();
    schema.fields[0].modifiers.push(FieldModifier::Unique);
    install_schema(&backend, &schema).await;
    backend
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();

    let scope = CreateIntentScope {
        principal: "alice".into(),
        tenant: "Organization:one".into(),
        schema: schema.clone(),
    };
    let fingerprint = CreateFingerprint::parse("a".repeat(64)).unwrap();
    let reserve = CreateIntentRequest::Reserve {
        scope: scope.clone(),
        fingerprint: fingerprint.clone(),
    };
    let receipt = backend.create_intent(&reserve).await.unwrap();
    let entity = Entity::new(
        schema.name.clone(),
        BTreeMap::from([
            ("name".into(), DynamicValue::Text("original".into())),
            ("detail".into(), DynamicValue::Text("value".into())),
        ]),
    );
    let commit = CreateIntentRequest::Commit {
        scope: scope.clone(),
        id: receipt.id.clone(),
        fingerprint: fingerprint.clone(),
        entity: entity.clone(),
    };
    let read = CreateIntentRequest::Read {
        scope: scope.clone(),
        id: receipt.id.clone(),
    };
    assert!(backend
        .create_intent(&read)
        .await
        .unwrap()
        .entity_id
        .is_none());

    for changed_scope in [
        CreateIntentScope {
            principal: "bob".into(),
            ..scope.clone()
        },
        CreateIntentScope {
            tenant: "Organization:two".into(),
            ..scope.clone()
        },
    ] {
        assert!(matches!(
            backend
                .create_intent(&CreateIntentRequest::Read {
                    scope: changed_scope.clone(),
                    id: receipt.id.clone(),
                })
                .await,
            Err(CreateIntentError::Unavailable)
        ));
        assert!(matches!(
            backend
                .create_intent(&CreateIntentRequest::Commit {
                    scope: changed_scope,
                    id: receipt.id.clone(),
                    fingerprint: fingerprint.clone(),
                    entity: entity.clone(),
                })
                .await,
            Err(CreateIntentError::Unavailable)
        ));
    }

    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = vec![];
    for _ in 0..2 {
        let backend = backend.clone();
        let barrier = barrier.clone();
        let commit = commit.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            backend.create_intent(&commit).await.unwrap()
        }));
    }
    let a = tasks.remove(0).await.unwrap();
    let b = tasks.remove(0).await.unwrap();
    assert_eq!(usize::from(a.created) + usize::from(b.created), 1);
    assert_eq!(a.entity_id, b.entity_id);

    let baseline = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    assert!(!backend.create_intent(&commit).await.unwrap().created);
    assert_eq!(
        backend
            .get_versioned(&schema.name, &entity.id)
            .await
            .unwrap()
            .revision,
        baseline.revision
    );
    assert!(matches!(
        backend
            .create_intent(&CreateIntentRequest::Commit {
                scope: scope.clone(),
                id: receipt.id.clone(),
                fingerprint: CreateFingerprint::parse("b".repeat(64)).unwrap(),
                entity: entity.clone(),
            })
            .await,
        Err(CreateIntentError::ContentConflict)
    ));

    backend.update(&patch(&entity, "renamed")).await.unwrap();
    assert_eq!(
        backend.create_intent(&read).await.unwrap().entity_id,
        Some(entity.id.clone())
    );
    backend.delete(&schema.name, &entity.id).await.unwrap();
    assert_eq!(
        backend.create_intent(&commit).await.unwrap().entity_id,
        Some(entity.id.clone())
    );
    assert!(backend.get(&schema.name, &entity.id).await.is_err());

    // Failed insertion rolls back receipt commitment and its revision together.
    backend.create(&entity).await.unwrap();
    let existing = Entity::new(entity.schema.clone(), entity.fields.clone());
    let pending = backend.create_intent(&reserve).await.unwrap();
    assert!(matches!(
        backend
            .create_intent(&CreateIntentRequest::Commit {
                scope: scope.clone(),
                id: pending.id.clone(),
                fingerprint: fingerprint.clone(),
                entity: existing,
            })
            .await,
        Err(CreateIntentError::Backend(
            schema_forge_backend::BackendError::UniqueViolation { .. }
        ))
    ));
    assert!(backend
        .create_intent(&CreateIntentRequest::Read {
            scope: scope.clone(),
            id: pending.id.clone(),
        })
        .await
        .unwrap()
        .entity_id
        .is_none());

    let past = format_datetime(&(Utc::now() - TimeDelta::seconds(5)));
    exec_bind(
        &backend,
        "UPDATE \"_schema_create_intents\" SET \"expires_at\" = ?1 WHERE \"id\" = ?2",
        &[Some(&past), Some(pending.id.as_str())],
    )
    .await;
    for id in [pending.id, CreateIntentId::fresh()] {
        assert!(matches!(
            backend
                .create_intent(&CreateIntentRequest::Commit {
                    scope: scope.clone(),
                    id,
                    fingerprint: fingerprint.clone(),
                    entity: entity.clone(),
                })
                .await,
            Err(CreateIntentError::Unavailable)
        ));
    }

    exec_bind(
        &backend,
        "UPDATE \"_schema_create_intents\" SET \"recover_until\" = ?1 WHERE \"id\" = ?2",
        &[Some(&past), Some(receipt.id.as_str())],
    )
    .await;
    assert!(matches!(
        backend.create_intent(&commit).await,
        Err(CreateIntentError::Unavailable)
    ));
    backend.create_intent(&reserve).await.unwrap(); // Prunes the expired receipt.
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM \"_schema_create_intents\" WHERE \"id\" = ?1",
            &[receipt.id.as_str()],
        )
        .await,
        0,
        "expired receipt should be pruned on next Reserve"
    );
    assert!(matches!(
        backend.create_intent(&commit).await,
        Err(CreateIntentError::Unavailable)
    ));

    let pending = backend.create_intent(&reserve).await.unwrap();
    let mut changed = scope.clone();
    changed
        .schema
        .annotations
        .push(schema_forge_core::types::Annotation::Version {
            version: schema_forge_core::types::SchemaVersion::new(2).unwrap(),
        });
    backend
        .store_schema_metadata(&changed.schema)
        .await
        .unwrap();
    assert!(matches!(
        backend
            .create_intent(&CreateIntentRequest::Commit {
                scope: changed,
                id: pending.id,
                fingerprint,
                entity,
            })
            .await,
        Err(CreateIntentError::SchemaChanged)
    ));
}

async fn atomic_creator_intents(backend: &SqliteBackend) {
    let user = backend
        .create(&Entity::new(
            SchemaName::new("User").unwrap(),
            BTreeMap::from([(
                "email".into(),
                DynamicValue::Text("intent-owner@example.org".into()),
            )]),
        ))
        .await
        .unwrap();
    let root = creator_membership::root("intent root");
    let scope = CreateIntentScope {
        principal: user.id.to_string(),
        tenant: String::new(),
        schema: backend
            .load_schema_metadata(&root.schema)
            .await
            .unwrap()
            .unwrap(),
    };
    let fingerprint = CreateFingerprint::parse("c".repeat(64)).unwrap();
    let pending = backend
        .create_intent(&CreateIntentRequest::Reserve {
            scope: scope.clone(),
            fingerprint: fingerprint.clone(),
        })
        .await
        .unwrap();
    let commit = CreateIntentRequest::Commit {
        scope: scope.clone(),
        id: pending.id.clone(),
        fingerprint,
        entity: root.clone(),
    };
    let read = CreateIntentRequest::Read {
        scope,
        id: pending.id,
    };
    let grant = creator_membership::membership(&root, &user);
    // Occupy this membership ID so the failure occurs after inserting the root.
    backend.create(&grant).await.unwrap();
    assert!(backend
        .create_intent_with_membership(&commit, &grant)
        .await
        .is_err());
    assert!(backend.get(&root.schema, &root.id).await.is_err());
    assert!(backend
        .create_intent(&read)
        .await
        .unwrap()
        .entity_id
        .is_none());
    assert_eq!(
        scalar_i64(
            backend,
            "SELECT COUNT(*) FROM \"_schema_entity_revisions\" \
             WHERE \"schema_name\" = ?1 AND \"entity_id\" = ?2",
            &[root.schema.as_str(), root.id.as_str()],
        )
        .await,
        0
    );

    backend.delete(&grant.schema, &grant.id).await.unwrap();
    let receipt = backend
        .create_intent_with_membership(&commit, &grant)
        .await
        .unwrap();
    assert!(receipt.created);
    assert_eq!(receipt.entity_id, Some(root.id.clone()));
    let revision = backend
        .get_versioned(&grant.schema, &grant.id)
        .await
        .unwrap()
        .revision;

    let retry_root = Entity::new(root.schema.clone(), root.fields.clone());
    let retry_grant = creator_membership::membership(&retry_root, &user);
    let mut retry_commit = commit.clone();
    if let CreateIntentRequest::Commit { entity, .. } = &mut retry_commit {
        *entity = retry_root.clone();
    }
    let replay = backend
        .create_intent_with_membership(&retry_commit, &retry_grant)
        .await
        .unwrap();
    assert!(!replay.created);
    assert_eq!(replay.entity_id, receipt.entity_id);
    assert!(backend
        .get(&retry_root.schema, &retry_root.id)
        .await
        .is_err());
    assert!(backend
        .get(&retry_grant.schema, &retry_grant.id)
        .await
        .is_err());
    assert_eq!(
        backend
            .get_versioned(&grant.schema, &grant.id)
            .await
            .unwrap()
            .revision,
        revision
    );
    backend.get_versioned(&root.schema, &root.id).await.unwrap();
}
