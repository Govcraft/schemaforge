//! Shared backend behavioral contracts + SQLite storage-boundary correctness tests.
//!
//! Runs un-ignored against BOTH `:memory:` and WAL file databases.

mod support;

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use schema_forge_backend::{BackendError, Entity, EntityStore, SchemaBackend};
use schema_forge_core::migration::DiffEngine;
use schema_forge_core::query::{FieldPath, Filter, Query, SortOrder};
use schema_forge_core::types::{
    BytesConstraints, DynamicValue, FieldDefinition, FieldName, FieldType, FileAccess,
    FileConstraints, IntegerConstraints, MimePattern, SchemaDefinition, SchemaId, SchemaName,
    TextConstraints,
};
use schema_forge_sqlite::SqliteBackend;
use support::{exec_bind, exec_raw, wal_backend};

#[path = "../../schema-forge-backend/tests/support/data_correctness.rs"]
mod contract;

#[path = "../../schema-forge-backend/tests/support/creator_membership.rs"]
mod creator_membership;

#[path = "../../schema-forge-backend/tests/support/account_erasure.rs"]
mod account_erasure;

#[path = "../../schema-forge-backend/tests/support/migration_renames.rs"]
mod migration_renames;

#[tokio::test]
async fn data_correctness_contract_in_memory() {
    let backend = SqliteBackend::connect_in_memory().await.unwrap();
    contract::exercise(&backend).await;
    backend.close().await;
}

#[tokio::test]
async fn data_correctness_contract_wal_file() {
    let (_dir, backend) = wal_backend("data_correctness.db").await;
    contract::exercise(&backend).await;
    backend.close().await;
}

#[tokio::test]
async fn creator_membership_is_atomic_in_memory_and_wal() {
    let mem = SqliteBackend::connect_in_memory().await.unwrap();
    creator_membership::exercise(&mem).await;
    mem.close().await;

    let (_dir, wal) = wal_backend("creator_membership.db").await;
    creator_membership::exercise(&wal).await;
    wal.close().await;
}

#[tokio::test]
async fn migration_renames_preserve_data_and_constraints_in_memory_and_wal() {
    let mem = SqliteBackend::connect_in_memory().await.unwrap();
    migration_renames::exercise(&mem).await;
    mem.close().await;

    let (_dir, wal) = wal_backend("migration_renames.db").await;
    migration_renames::exercise(&wal).await;
    wal.close().await;
}

#[tokio::test]
async fn account_erasure_rolls_back_restricted_delete_then_removes_dependants() {
    for is_wal in [false, true] {
        let _dir;
        let backend = if is_wal {
            let (d, b) = wal_backend("account_erasure.db").await;
            _dir = Some(d);
            b
        } else {
            _dir = None;
            SqliteBackend::connect_in_memory().await.unwrap()
        };

        let fixture = account_erasure::setup(&backend).await;
        exec_raw(
            &backend,
            "CREATE TABLE account_delete_guard (\
                 user_id TEXT REFERENCES \"User\"(id) ON DELETE RESTRICT\
             ) STRICT;",
        )
        .await;
        exec_bind(
            &backend,
            "INSERT INTO account_delete_guard VALUES (?1)",
            &[Some(fixture.user.id.as_str())],
        )
        .await;

        let err = backend
            .erase_account(&fixture.user.id)
            .await
            .expect_err("restricted FK must block account erasure");
        assert!(
            matches!(err, BackendError::ForeignKeyViolation { ref constraint, .. } if !constraint.is_empty()),
            "expected ForeignKeyViolation with non-empty constraint, got {err:?}"
        );
        account_erasure::assert_preserved(&backend, &fixture).await;

        exec_raw(&backend, "DELETE FROM account_delete_guard;").await;
        account_erasure::erase(&backend, &fixture).await;
        backend.close().await;
    }
}

#[tokio::test]
async fn strict_boundaries_i64_unicode_chars_bytes_file_and_datetime_ordering() {
    let (_dir, backend) = wal_backend("strict_boundaries.db").await;
    let schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Boundary").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("big").unwrap(),
                FieldType::Integer(IntegerConstraints::with_range(i64::MIN, i64::MAX).unwrap()),
            ),
            FieldDefinition::new(
                FieldName::new("short_text").unwrap(),
                FieldType::Text(TextConstraints::with_max_length(5)),
            ),
            FieldDefinition::new(
                FieldName::new("raw_bytes").unwrap(),
                FieldType::Bytes(BytesConstraints::with_max_size(4)),
            ),
            FieldDefinition::new(
                FieldName::new("doc").unwrap(),
                FieldType::File(FileConstraints {
                    bucket: "docs".into(),
                    max_size_bytes: 1024,
                    mime_allowlist: vec![MimePattern::Exact("text/plain".into())],
                    access: FileAccess::Presigned,
                }),
            ),
            FieldDefinition::new(
                FieldName::new("tags").unwrap(),
                FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
            ),
            FieldDefinition::new(FieldName::new("ts").unwrap(), FieldType::DateTime),
        ],
        vec![],
    )
    .unwrap();
    backend
        .apply_schema_change(
            &schema.name,
            &DiffEngine::create_new(&schema).steps,
            Some(&schema),
        )
        .await
        .unwrap();

    // 1. i64::MIN / i64::MAX round-trip + Unicode char length vs UTF-8 byte length.
    let cjk_5 = "日本語語語";
    assert_eq!(cjk_5.chars().count(), 5);
    assert_eq!(cjk_5.len(), 15);
    let min_row = backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([
                ("big".into(), DynamicValue::Integer(i64::MIN)),
                ("short_text".into(), DynamicValue::Text(cjk_5.into())),
                ("raw_bytes".into(), DynamicValue::Bytes(vec![1, 2, 3, 4])),
                (
                    "doc".into(),
                    DynamicValue::Json(serde_json::json!({
                        "key": "k1",
                        "status": "available",
                        "size": 4,
                        "mime": "text/plain"
                    })),
                ),
            ]),
        ))
        .await
        .unwrap();
    let loaded = backend.get(&schema.name, &min_row.id).await.unwrap();
    assert_eq!(loaded.field("big"), Some(&DynamicValue::Integer(i64::MIN)));
    assert_eq!(
        loaded.field("short_text"),
        Some(&DynamicValue::Text(cjk_5.into()))
    );
    assert_eq!(
        loaded.field("raw_bytes"),
        Some(&DynamicValue::Bytes(vec![1, 2, 3, 4]))
    );

    let max_row = backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([("big".into(), DynamicValue::Integer(i64::MAX))]),
        ))
        .await
        .unwrap();
    assert_eq!(
        backend
            .get(&schema.name, &max_row.id)
            .await
            .unwrap()
            .field("big"),
        Some(&DynamicValue::Integer(i64::MAX))
    );

    // Invalid length (including embedded NUL), byte size, File structure, and non-JSON text
    // all fail CHECK -> ValidationFailed.
    for (field, bad_val) in [
        ("short_text", DynamicValue::Text("日本語語語a".into())),
        ("short_text", DynamicValue::Text("ab\0long".into())),
        ("raw_bytes", DynamicValue::Bytes(vec![0; 5])),
        (
            "doc",
            DynamicValue::Json(serde_json::json!({"key": "only-key"})),
        ),
        ("doc", DynamicValue::Text("not-json".into())),
        ("tags", DynamicValue::Text("not-json".into())),
    ] {
        let err = backend
            .create(&Entity::new(
                schema.name.clone(),
                BTreeMap::from([(field.into(), bad_val)]),
            ))
            .await
            .expect_err("invalid constraint value must fail");
        assert!(
            matches!(err, BackendError::ValidationFailed { .. }),
            "expected ValidationFailed for '{field}', got {err:?}"
        );
    }

    // Even a raw SQL insert bypassing `value.rs` must fail the `Text(max)` CHECK on embedded NUL.
    {
        let mut tx = backend.engine().begin_write().await.unwrap();
        let raw_nul = schema_forge_sqlite::sqlx::query(
            "INSERT INTO \"Boundary\" (\"id\", \"short_text\") VALUES ('boundary_raw', ?1)",
        )
        .bind("ab\0long")
        .execute(&mut *tx)
        .await;
        assert!(
            raw_nul.is_err(),
            "SQLite CHECK must reject embedded NUL bypassing Text(max) length()"
        );
        tx.rollback().await.unwrap();
    }

    // 2. DateTime canonical UTC ordering across fractional seconds and timezone offsets.
    let timestamps = [
        ("t0_whole", "2026-06-01T12:00:00Z"),
        ("t1_nano", "2026-06-01T12:00:00.000000001Z"),
        ("t2_half_offset", "2026-06-01T14:00:00.5+02:00"),
        ("t3_end_sec", "2026-06-01T07:00:00.999999999-05:00"),
        ("t4_next_sec", "2026-06-01T12:00:01Z"),
    ];
    for idx in [4, 1, 3, 0, 2] {
        let (label, raw) = timestamps[idx];
        let dt = DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc);
        backend
            .create(&Entity::new(
                schema.name.clone(),
                BTreeMap::from([
                    ("short_text".into(), DynamicValue::Text(label[..2].into())),
                    ("ts".into(), DynamicValue::DateTime(dt)),
                ]),
            ))
            .await
            .unwrap();
    }

    let ordered = backend
        .query(
            &Query::new(schema.id.clone())
                .with_filter(Filter::ne(FieldPath::single("ts"), DynamicValue::Null))
                .with_sort(FieldPath::single("ts"), SortOrder::Ascending),
        )
        .await
        .unwrap();
    let labels: Vec<&str> = ordered
        .entities
        .iter()
        .map(|e| match e.field("short_text") {
            Some(DynamicValue::Text(s)) => s.as_str(),
            other => panic!("unexpected label {other:?}"),
        })
        .collect();
    assert_eq!(labels, vec!["t0", "t1", "t2", "t3", "t4"]);

    let boundary_dt = DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let after_whole = backend
        .query(
            &Query::new(schema.id.clone())
                .with_filter(Filter::gt(
                    FieldPath::single("ts"),
                    DynamicValue::DateTime(boundary_dt),
                ))
                .with_sort(FieldPath::single("ts"), SortOrder::Ascending),
        )
        .await
        .unwrap();
    assert_eq!(after_whole.entities.len(), 4);
    assert_eq!(
        after_whole.entities[0].field("short_text"),
        Some(&DynamicValue::Text("t1".into()))
    );

    backend.close().await;
}
