//! Live SQLite optimistic concurrency (`record-revision-v1`) integration tests.
//!
//! Runs un-ignored against both `:memory:` and WAL file databases.

mod support;

use std::{collections::BTreeMap, sync::Arc};

use schema_forge_backend::{
    conditional::ConditionalMutationError, Entity, EntityStore, SchemaBackend,
};
use schema_forge_core::{
    migration::DiffEngine,
    types::{
        DynamicValue, FieldDefinition, FieldName, FieldType, SchemaDefinition, SchemaId,
        SchemaName, TextConstraints,
    },
};
use schema_forge_sqlite::SqliteBackend;
use support::{exec_bind, exec_raw, install_schema, wal_backend};
use tokio::sync::Barrier;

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
async fn atomic_record_mutations_and_readiness_memory() {
    let backend = Arc::new(SqliteBackend::connect_in_memory().await.unwrap());
    exercise(backend.clone()).await;
    backend.close().await;
}

#[tokio::test]
async fn atomic_record_mutations_and_readiness_wal_file() {
    let (_dir, backend) = wal_backend("conditional.db").await;
    let backend = Arc::new(backend);
    exercise(backend.clone()).await;
    backend.close().await;
}

#[tokio::test]
async fn readiness_recheck_cross_connection_and_trigger_rollback_wal_file() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("readiness.db").display());
    let backend = Arc::new(SqliteBackend::connect(&url).await.unwrap());
    let external = Arc::new(SqliteBackend::connect(&url).await.unwrap());

    let schema = definition();
    install_schema(&backend, &schema).await;

    let entity = backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("readiness".into())),
                ("detail".into(), DynamicValue::Text("unchanged".into())),
            ]),
        ))
        .await
        .unwrap();

    assert!(matches!(
        backend.get_versioned(&schema.name, &entity.id).await,
        Err(ConditionalMutationError::Unsupported)
    ));

    // Preparation by a separate connection is visible immediately (no negative cache).
    external
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();
    let initial = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    assert_eq!(initial.entity, entity);

    // Clearing readiness while keeping markers intact must still fail closed.
    exec_bind(
        &backend,
        "DELETE FROM \"_schema_revision_ready\" WHERE \"schema_name\" = ?1",
        &[Some(schema.name.as_str())],
    )
    .await;
    assert!(matches!(
        backend.get_versioned(&schema.name, &entity.id).await,
        Err(ConditionalMutationError::Unsupported)
    ));
    assert!(matches!(
        backend
            .update_if(&patch(&entity, "blocked"), &initial.revision)
            .await,
        Err(ConditionalMutationError::Unsupported)
    ));
    assert!(matches!(
        backend
            .delete_if(&schema.name, &entity.id, &initial.revision)
            .await,
        Err(ConditionalMutationError::Unsupported)
    ));
    assert_eq!(backend.get(&schema.name, &entity.id).await.unwrap(), entity);

    // Re-preparing restores readiness and preserves the existing revision marker.
    external
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();
    assert_eq!(
        backend
            .get_versioned(&schema.name, &entity.id)
            .await
            .unwrap()
            .revision,
        initial.revision
    );

    // BEFORE UPDATE trigger refusal inside `update_if` rolls back entity + revision atomically.
    exec_raw(
        &backend,
        "CREATE TRIGGER \"trg_note_reject_bad\" \
         BEFORE UPDATE ON \"Note\" \
         WHEN NEW.\"name\" = 'forbidden' \
         BEGIN \
             SELECT RAISE(ABORT, 'refused by trigger'); \
         END;",
    )
    .await;
    assert!(backend
        .update_if(&patch(&entity, "forbidden"), &initial.revision)
        .await
        .is_err());
    let after_refusal = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    assert_eq!(after_refusal.revision, initial.revision);
    assert_eq!(
        after_refusal.entity.field("name"),
        Some(&DynamicValue::Text("readiness".into()))
    );

    external.close().await;
    backend.close().await;
}

async fn exercise(backend: Arc<SqliteBackend>) {
    assert!(backend.supports_record_revisions());

    let schema = definition();
    install_schema(&backend, &schema).await;
    let entity = backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("original".into())),
                ("detail".into(), DynamicValue::Text("preserved".into())),
            ]),
        ))
        .await
        .unwrap();
    assert!(matches!(
        backend.get_versioned(&schema.name, &entity.id).await,
        Err(ConditionalMutationError::Unsupported)
    ));
    backend
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();
    let initial = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    backend
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();
    assert_eq!(
        backend
            .get_versioned(&schema.name, &entity.id)
            .await
            .unwrap()
            .revision,
        initial.revision
    );

    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = vec![];
    for name in ["first", "second"] {
        let backend = backend.clone();
        let barrier = barrier.clone();
        let change = patch(&entity, name);
        let expected = initial.revision.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            backend.update_if(&change, &expected).await
        }));
    }
    let first = tasks.remove(0).await.unwrap();
    let second = tasks.remove(0).await.unwrap();
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    assert!(
        matches!(first, Err(ConditionalMutationError::Conflict))
            || matches!(second, Err(ConditionalMutationError::Conflict))
    );
    let winner = first.or(second).unwrap();
    assert_eq!(winner.entity.field("detail"), entity.field("detail"));
    assert_ne!(winner.revision, initial.revision);
    assert_eq!(
        winner.entity.fields.len(),
        2,
        "internal markers never become user fields"
    );

    backend
        .update(&patch(&entity, "unconditional"))
        .await
        .unwrap();
    assert!(matches!(
        backend
            .update_if(&patch(&entity, "stale"), &winner.revision)
            .await,
        Err(ConditionalMutationError::Conflict)
    ));
    let baseline = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    let noop = Entity::with_id(entity.id.clone(), schema.name.clone(), BTreeMap::new());
    let accepted = backend.update_if(&noop, &baseline.revision).await.unwrap();
    assert_ne!(accepted.revision, baseline.revision);
    assert!(matches!(
        backend.update_if(&noop, &baseline.revision).await,
        Err(ConditionalMutationError::Conflict)
    ));

    let barrier = Arc::new(Barrier::new(2));
    let deleting = backend.clone();
    let delete_entity = entity.clone();
    let delete_revision = accepted.revision.clone();
    let waiting = barrier.clone();
    let deletion = tokio::spawn(async move {
        waiting.wait().await;
        deleting
            .delete_if(&delete_entity.schema, &delete_entity.id, &delete_revision)
            .await
    });
    barrier.wait().await;
    let update = backend
        .update_if(&patch(&entity, "racing delete"), &accepted.revision)
        .await;
    let deletion = deletion.await.unwrap();
    assert_eq!(
        usize::from(update.is_ok()) + usize::from(deletion.is_ok()),
        1
    );
    if let Ok(updated) = update {
        backend
            .delete_if(&schema.name, &entity.id, &updated.revision)
            .await
            .unwrap();
    }
    backend.create(&entity).await.unwrap();
    assert!(matches!(
        backend
            .delete_if(&schema.name, &entity.id, &accepted.revision)
            .await,
        Err(ConditionalMutationError::Conflict)
    ));

    // A transaction containing data/schema migration invalidates row baselines.
    let before_migration = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    let mut evolved = schema.clone();
    evolved.fields.push(FieldDefinition::new(
        FieldName::new("extra").unwrap(),
        FieldType::Text(TextConstraints::unconstrained()),
    ));
    backend
        .apply_migration(&schema.name, &DiffEngine::diff(&schema, &evolved).steps)
        .await
        .unwrap();
    backend.store_schema_metadata(&evolved).await.unwrap();
    assert!(matches!(
        backend
            .update_if(
                &patch(&entity, "stale migration"),
                &before_migration.revision
            )
            .await,
        Err(ConditionalMutationError::Conflict)
    ));
    let current = backend
        .get_versioned(&schema.name, &entity.id)
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        backend.delete_if(&schema.name, &entity.id, &current.revision),
        backend.delete_if(&schema.name, &entity.id, &current.revision),
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(
        matches!(a, Err(ConditionalMutationError::Conflict))
            || matches!(b, Err(ConditionalMutationError::Conflict))
    );
}
