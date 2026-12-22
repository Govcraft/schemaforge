//! Real WAL concurrency, MVCC snapshot isolation, and rebuild cancellation-safety tests.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use schema_forge_backend::{BackendError, Entity, EntityStore, SchemaBackend};
use schema_forge_core::migration::DiffEngine;
use schema_forge_core::query::Query;
use schema_forge_core::types::{
    Cardinality, DefaultValue, DynamicValue, EntityId, FieldDefinition, FieldModifier, FieldName,
    FieldType, IntegerConstraints, SchemaDefinition, SchemaId, SchemaName, TextConstraints,
};
use schema_forge_sqlite::sqlx;
use support::{install_schema, wal_backend};
use tokio::sync::Barrier;

#[tokio::test]
async fn heavy_concurrent_writers_and_wal_readers_never_busy_deadlock() {
    let (_dir, backend) = wal_backend("stress_wal.db").await;
    let backend = Arc::new(backend);

    let schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Job").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("title").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("counter").unwrap(),
                FieldType::Integer(IntegerConstraints::unconstrained()),
            ),
        ],
        vec![],
    )
    .unwrap();
    install_schema(&backend, &schema).await;
    backend
        .prepare_record_revisions(&schema.name)
        .await
        .unwrap();

    let shared = backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([
                ("title".into(), DynamicValue::Text("seed".into())),
                ("counter".into(), DynamicValue::Integer(0)),
            ]),
        ))
        .await
        .unwrap();

    let writer_tasks = 16usize;
    let reader_tasks = 8usize;
    let barrier = Arc::new(Barrier::new(writer_tasks + reader_tasks));
    let mut handles = Vec::new();

    for worker in 0..writer_tasks {
        let backend = backend.clone();
        let schema = schema.clone();
        let shared_id = shared.id.clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            for i in 0..5 {
                let row = backend
                    .create(&Entity::new(
                        schema.name.clone(),
                        BTreeMap::from([
                            ("title".into(), DynamicValue::Text(format!("w{worker}_{i}"))),
                            ("counter".into(), DynamicValue::Integer(i as i64)),
                        ]),
                    ))
                    .await
                    .unwrap();
                backend
                    .update(&Entity::with_id(
                        row.id,
                        schema.name.clone(),
                        BTreeMap::from([(
                            "counter".into(),
                            DynamicValue::Integer((i + 10) as i64),
                        )]),
                    ))
                    .await
                    .unwrap();
            }
            loop {
                let snap = backend
                    .get_versioned(&schema.name, &shared_id)
                    .await
                    .unwrap();
                let current = match snap.entity.field("counter") {
                    Some(DynamicValue::Integer(n)) => *n,
                    other => panic!("unexpected counter {other:?}"),
                };
                let patch = Entity::with_id(
                    shared_id.clone(),
                    schema.name.clone(),
                    BTreeMap::from([("counter".into(), DynamicValue::Integer(current + 1))]),
                );
                match backend.update_if(&patch, &snap.revision).await {
                    Ok(_) => break,
                    Err(schema_forge_backend::conditional::ConditionalMutationError::Conflict) => {
                        continue;
                    }
                    Err(other) => panic!("unexpected error under contention: {other:?}"),
                }
            }
        }));
    }

    for _ in 0..reader_tasks {
        let backend = backend.clone();
        let schema = schema.clone();
        let shared_id = shared.id.clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            for _ in 0..20 {
                let page = backend
                    .query(&Query::new(schema.id.clone()).with_limit(10))
                    .await
                    .unwrap();
                let total = page.total_count.unwrap();
                assert!(page.entities.len() <= total);
                let _ = backend
                    .get_versioned(&schema.name, &shared_id)
                    .await
                    .unwrap();
            }
        }));
    }

    for handle in handles {
        handle.await.unwrap();
    }

    assert_eq!(
        backend.count(&Query::new(schema.id.clone())).await.unwrap(),
        81
    );
    let final_shared = backend.get(&schema.name, &shared.id).await.unwrap();
    assert_eq!(
        final_shared.field("counter"),
        Some(&DynamicValue::Integer(writer_tasks as i64))
    );

    backend.close().await;
}

#[tokio::test]
async fn wal_read_snapshot_is_pinned_across_concurrent_writes_and_ddl_rebuild() {
    let (_dir, backend) = wal_backend("snapshot.db").await;

    let mut schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("SnapshotItem").unwrap(),
        vec![FieldDefinition::new(
            FieldName::new("label").unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )],
        vec![],
    )
    .unwrap();
    install_schema(&backend, &schema).await;
    let row = backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("v1".into()))]),
        ))
        .await
        .unwrap();

    // Open a pinned WAL read transaction; begin_read() acquires the WAL read-mark eagerly.
    let mut pinned = backend.engine().begin_read().await.unwrap();
    let before: String = sqlx::query_scalar("SELECT label FROM \"SnapshotItem\" WHERE id = ?1;")
        .bind(row.id.as_str())
        .fetch_one(&mut *pinned)
        .await
        .unwrap();
    assert_eq!(before, "v1");

    // Concurrently mutate row AND run in-place ALTER TABLE ADD COLUMN on the writer.
    backend
        .update(&Entity::with_id(
            row.id.clone(),
            schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("v2".into()))]),
        ))
        .await
        .unwrap();
    let old = schema.clone();
    schema.fields.push(FieldDefinition::new(
        FieldName::new("extra").unwrap(),
        FieldType::Text(TextConstraints::unconstrained()),
    ));
    backend
        .apply_schema_change(
            &schema.name,
            &DiffEngine::diff(&old, &schema).steps,
            Some(&schema),
        )
        .await
        .unwrap();

    let still_v1: String = sqlx::query_scalar("SELECT label FROM \"SnapshotItem\" WHERE id = ?1;")
        .bind(row.id.as_str())
        .fetch_one(&mut *pinned)
        .await
        .unwrap();
    assert_eq!(still_v1, "v1");
    pinned.commit().await.unwrap();

    let fresh = backend.get(&schema.name, &row.id).await.unwrap();
    assert_eq!(fresh.field("label"), Some(&DynamicValue::Text("v2".into())));
    assert!(fresh.fields.contains_key("extra"));

    // Repeat with a full 12-step shadow table rebuild while a WAL read snapshot is pinned.
    let mut pinned_before_rebuild = backend.engine().begin_read().await.unwrap();
    let old_rebuild = schema.clone();
    schema.fields.push(FieldDefinition::with_modifiers(
        FieldName::new("tier").unwrap(),
        FieldType::Text(TextConstraints {
            max_length: Some(16),
        }),
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::String("gold".into()),
            },
        ],
    ));
    backend
        .apply_schema_change(
            &schema.name,
            &DiffEngine::diff(&old_rebuild, &schema).steps,
            Some(&schema),
        )
        .await
        .unwrap();

    let pre_rebuild_label: String =
        sqlx::query_scalar("SELECT label FROM \"SnapshotItem\" WHERE id = ?1;")
            .bind(row.id.as_str())
            .fetch_one(&mut *pinned_before_rebuild)
            .await
            .unwrap();
    assert_eq!(pre_rebuild_label, "v2");
    pinned_before_rebuild.commit().await.unwrap();

    let post_rebuild = backend.get(&schema.name, &row.id).await.unwrap();
    assert_eq!(
        post_rebuild.field("tier"),
        Some(&DynamicValue::Text("gold".into()))
    );

    backend.close().await;
}

#[tokio::test]
async fn dropped_rebuild_guard_automatically_restores_foreign_keys_on_next_write() {
    let (_dir, backend) = wal_backend("cancel_fk.db").await;

    let parent = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Parent").unwrap(),
        vec![FieldDefinition::new(
            FieldName::new("name").unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )],
        vec![],
    )
    .unwrap();
    let child = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Child").unwrap(),
        vec![FieldDefinition::new(
            FieldName::new("parent").unwrap(),
            FieldType::Relation {
                target: parent.name.clone(),
                cardinality: Cardinality::One,
            },
        )],
        vec![],
    )
    .unwrap();
    for s in [&parent, &child] {
        install_schema(&backend, s).await;
    }

    // Drop `SqliteRebuildTx` abruptly without commit/rollback to simulate task cancellation.
    {
        let mut rtx = backend.engine().begin_rebuild().await.unwrap();
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys;")
            .fetch_one(&mut *rtx)
            .await
            .unwrap();
        assert_eq!(fk, 0);
    }

    // The very next normal write MUST restore PRAGMA foreign_keys = ON before executing.
    let orphan = Entity::new(
        child.name.clone(),
        BTreeMap::from([("parent".into(), DynamicValue::Ref(EntityId::new("parent")))]),
    );
    assert!(matches!(
        backend.create(&orphan).await,
        Err(BackendError::ForeignKeyViolation { .. })
    ));

    backend.close().await;
}
