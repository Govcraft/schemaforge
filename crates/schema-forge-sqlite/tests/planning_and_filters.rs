//! Side-effect-free read-only planning and exact SQLite query/filter/sort/aggregate coverage.
//!
//! Mirrors `crates/schema-forge-postgres/tests/planning_and_filters.rs` plus SQLite-specific
//! edge cases (literal case-sensitive `Contains`, Unicode `StartsWith`, `IS NOT`, array
//! `Contains`/`In`, dotted `FieldPath`, `OFFSET` without `LIMIT`, `NULLS LAST/FIRST`,
//! non-WAL read-only files, and absent read-only planning).

mod support;

use std::collections::BTreeMap;

use schema_forge_backend::{Entity, EntityStore, SchemaBackend};
use schema_forge_core::query::{AggregateOp, AggregateQuery, FieldPath, Filter, Query, SortOrder};
use schema_forge_core::types::{
    Cardinality, DynamicValue, EntityId, FieldDefinition, FieldModifier, FieldName, FieldType,
    IntegerConstraints, SchemaDefinition, SchemaId, SchemaName, TextConstraints,
};
use schema_forge_sqlite::sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions,
};
use schema_forge_sqlite::{sqlx, SqliteBackend};
use support::{install_schema, wal_backend};

#[tokio::test]
async fn connection_errors_do_not_expose_credentials_or_raw_url() {
    for url in [
        "",
        "postgres://private-user:private-password@localhost/db",
        "sqlite://",
        "ws://private-user:private-password@localhost:8000",
    ] {
        for result in [
            SqliteBackend::connect(url).await,
            SqliteBackend::connect_read_only(url).await,
        ] {
            let error = result.expect_err("invalid URL must fail").to_string();
            assert!(!error.contains("private-password"), "{error}");
            assert!(!error.contains("private-user"), "{error}");
            if !url.is_empty() {
                assert!(!error.contains(url), "{error}");
            }
        }
    }
}

#[tokio::test]
async fn planning_read_only_absent_and_existing_non_wal_databases_have_zero_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let absent_path = dir.path().join("never_created.db");
    let absent_url = format!("sqlite://{}", absent_path.display());

    // 1. Absent file: read-only planning creates ZERO files on disk and treats registry as empty.
    let planning = SqliteBackend::connect_read_only(&absent_url).await.unwrap();
    assert!(planning.list_schema_metadata().await.unwrap().is_empty());
    assert!(planning
        .load_schema_metadata(&SchemaName::new("Example").unwrap())
        .await
        .unwrap()
        .is_none());
    assert!(
        !absent_path.exists(),
        "connect_read_only must not create missing database files"
    );
    assert!(planning
        .apply_migration(&SchemaName::new("Example").unwrap(), &[])
        .await
        .is_ok());
    let schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Example").unwrap(),
        vec![FieldDefinition::new(
            FieldName::new("name").unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )],
        vec![],
    )
    .unwrap();
    assert!(planning.store_schema_metadata(&schema).await.is_err());

    // 2. Existing empty DELETE-mode file: read-only planning creates no tables or WAL sidecars.
    let existing_path = dir.path().join("existing_empty.db");
    let existing_url = format!("sqlite://{}", existing_path.display());
    let setup_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&existing_path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Delete),
        )
        .await
        .unwrap();
    sqlx::query("CREATE TABLE unrelated (id TEXT PRIMARY KEY NOT NULL) STRICT;")
        .execute(&setup_pool)
        .await
        .unwrap();
    setup_pool.close().await;

    let ro = SqliteBackend::connect_read_only(&existing_url)
        .await
        .unwrap();
    assert!(ro.list_schema_metadata().await.unwrap().is_empty());
    assert!(ro
        .load_schema_metadata(&schema.name)
        .await
        .unwrap()
        .is_none());
    assert!(ro.store_schema_metadata(&schema).await.is_err());
    ro.close().await;

    let verify_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&existing_path)
                .create_if_missing(false)
                .read_only(true),
        )
        .await
        .unwrap();
    let table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*';",
    )
    .fetch_one(&verify_pool)
    .await
    .unwrap();
    assert_eq!(
        table_count, 1,
        "planning must not create bookkeeping tables"
    );
    assert!(
        !dir.path().join("existing_empty.db-wal").exists(),
        "read-only planning must not create WAL sidecar files"
    );
    verify_pool.close().await;
}

#[tokio::test]
async fn sqlite_text_array_dotted_offset_nulls_and_aggregate_filters_match_contract() {
    let (_dir, backend) = wal_backend("filters.db").await;

    let schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Article").unwrap(),
        vec![
            FieldDefinition::with_modifiers(
                FieldName::new("code").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Required, FieldModifier::Indexed],
            ),
            FieldDefinition::new(
                FieldName::new("note").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("score").unwrap(),
                FieldType::Integer(IntegerConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("tags").unwrap(),
                FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
            ),
            FieldDefinition::new(
                FieldName::new("refs").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("Tag").unwrap(),
                    cardinality: Cardinality::Many,
                },
            ),
            FieldDefinition::new(FieldName::new("meta").unwrap(), FieldType::Json),
        ],
        vec![],
    )
    .unwrap();
    install_schema(&backend, &schema).await;

    let tag_a = EntityId::new("tag");
    let tag_b = EntityId::new("tag");
    let max_unicode = "\u{10FFFF}tail".to_string();

    for (code, note, score, tags, refs, meta) in [
        (
            "A%_\\tail",
            Some("beta"),
            Some(10),
            vec!["rust", "sqlite"],
            vec![tag_a.clone()],
            serde_json::json!({"priority": 3, "nested": {"label": "alpha"}}),
        ),
        (
            "aXXtail",
            None,
            Some(20),
            vec!["postgres"],
            vec![tag_b.clone()],
            serde_json::json!({"priority": 1, "nested": {"label": "beta"}}),
        ),
        (
            "Azzztail",
            Some("alpha"),
            Some(30),
            vec!["sqlite", "embedded"],
            vec![tag_a.clone(), tag_b.clone()],
            serde_json::json!({"priority": 5, "nested": {"label": "gamma"}}),
        ),
        (
            max_unicode.as_str(),
            None,
            None,
            vec!["edge"],
            vec![],
            serde_json::json!({"priority": 2, "nested": {"label": "max"}}),
        ),
    ] {
        let mut fields = BTreeMap::from([
            ("code".into(), DynamicValue::Text(code.into())),
            (
                "tags".into(),
                DynamicValue::Array(
                    tags.into_iter()
                        .map(|t| DynamicValue::Text(t.into()))
                        .collect(),
                ),
            ),
            ("refs".into(), DynamicValue::RefArray(refs)),
            ("meta".into(), DynamicValue::Json(meta)),
        ]);
        if let Some(note) = note {
            fields.insert("note".into(), DynamicValue::Text(note.into()));
        }
        if let Some(score) = score {
            fields.insert("score".into(), DynamicValue::Integer(score));
        }
        backend
            .create(&Entity::new(schema.name.clone(), fields))
            .await
            .unwrap();
    }

    let query_codes = |filter: Filter| {
        let backend = backend.clone();
        let schema_id = schema.id.clone();
        async move {
            backend
                .query(
                    &Query::new(schema_id)
                        .with_filter(filter)
                        .with_sort(FieldPath::single("code"), SortOrder::Ascending),
                )
                .await
                .unwrap()
                .entities
                .into_iter()
                .map(|e| match e.field("code") {
                    Some(DynamicValue::Text(s)) => s.clone(),
                    other => panic!("unexpected code {other:?}"),
                })
                .collect::<Vec<_>>()
        }
    };

    // Literal & case-sensitive Contains / StartsWith (catches SQLite's case-insensitive LIKE!).
    assert_eq!(
        query_codes(Filter::contains(FieldPath::single("code"), "%_\\")).await,
        vec!["A%_\\tail"]
    );
    assert_eq!(
        query_codes(Filter::starts_with(FieldPath::single("code"), "A%_\\")).await,
        vec!["A%_\\tail"]
    );
    assert!(
        query_codes(Filter::contains(FieldPath::single("code"), "axx"))
            .await
            .is_empty()
    );
    assert!(
        query_codes(Filter::starts_with(FieldPath::single("code"), "a%_\\"))
            .await
            .is_empty()
    );
    assert_eq!(
        query_codes(Filter::starts_with(FieldPath::single("code"), ""))
            .await
            .len(),
        4
    );
    assert_eq!(
        query_codes(Filter::starts_with(FieldPath::single("code"), "\u{10FFFF}")).await,
        vec![max_unicode.clone()]
    );

    // Ne must include NULL rows (SQLite `IS NOT`).
    assert_eq!(
        query_codes(Filter::ne(
            FieldPath::single("note"),
            DynamicValue::Text("alpha".into()),
        ))
        .await
        .len(),
        3
    );

    // Array & Relation(Many) Contains via json_each.
    assert_eq!(
        query_codes(Filter::contains(FieldPath::single("tags"), "sqlite")).await,
        vec!["A%_\\tail", "Azzztail"]
    );
    assert_eq!(
        query_codes(Filter::contains(FieldPath::single("refs"), tag_a.as_str())).await,
        vec!["A%_\\tail", "Azzztail"]
    );

    // Dotted JSON FieldPath (numeric comparison + nested string equality).
    assert_eq!(
        query_codes(Filter::gt(
            FieldPath::parse("meta.priority").unwrap(),
            DynamicValue::Integer(2),
        ))
        .await,
        vec!["A%_\\tail", "Azzztail"]
    );
    assert_eq!(
        query_codes(Filter::eq(
            FieldPath::parse("meta.nested.label").unwrap(),
            DynamicValue::Text("beta".into()),
        ))
        .await,
        vec!["aXXtail"]
    );

    // OFFSET without LIMIT (SQLite requires LIMIT -1 OFFSET N).
    let offset_only = backend
        .query(
            &Query::new(schema.id.clone())
                .with_sort(FieldPath::single("code"), SortOrder::Ascending)
                .with_offset(2),
        )
        .await
        .unwrap();
    assert_eq!(offset_only.entities.len(), 2);
    assert_eq!(offset_only.total_count, Some(4));

    // ORDER BY nullable column: ASC -> NULLS LAST, DESC -> NULLS FIRST (Postgres parity).
    for (order, expected) in [
        (
            SortOrder::Ascending,
            vec![Some("alpha"), Some("beta"), None, None],
        ),
        (
            SortOrder::Descending,
            vec![None, None, Some("beta"), Some("alpha")],
        ),
    ] {
        let res = backend
            .query(&Query::new(schema.id.clone()).with_sort(FieldPath::single("note"), order))
            .await
            .unwrap();
        let notes: Vec<Option<&str>> = res
            .entities
            .iter()
            .map(|e| match e.field("note") {
                Some(DynamicValue::Text(s)) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notes, expected);
    }

    // Aggregates on populated set and empty set (COALESCE -> 0.0).
    let ops = |q: AggregateQuery| {
        q.with_op(AggregateOp::Count)
            .with_op(AggregateOp::Sum {
                field: FieldPath::single("score"),
            })
            .with_op(AggregateOp::Avg {
                field: FieldPath::single("score"),
            })
    };
    let agg = backend
        .aggregate(&ops(AggregateQuery::new(schema.id.clone())))
        .await
        .unwrap();
    assert_eq!(
        agg.iter().map(|a| a.value).collect::<Vec<_>>(),
        vec![4.0, 60.0, 20.0]
    );

    let empty_agg = backend
        .aggregate(&ops(AggregateQuery::new(schema.id.clone()).with_filter(
            Filter::eq(
                FieldPath::single("code"),
                DynamicValue::Text("no-such-row".into()),
            ),
        )))
        .await
        .unwrap();
    assert_eq!(
        empty_agg.iter().map(|a| a.value).collect::<Vec<_>>(),
        vec![0.0, 0.0, 0.0]
    );

    backend.close().await;
}
