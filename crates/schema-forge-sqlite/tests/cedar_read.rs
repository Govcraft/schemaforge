//! Live SQLite Cedar storage certification (`query_cedar_compatible`) tests.
//!
//! Runs un-ignored against WAL file (and `:memory:`) databases, mirroring the
//! full PostgreSQL Cedar certification contract plus SQLite-specific `STRICT`
//! and hidden/generated-column fail-closed guards.

mod support;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use schema_forge_backend::auth::CedarReadScope;
use schema_forge_backend::{Entity, EntityStore, SchemaBackend};
use schema_forge_core::query::{FieldPath, Filter, Query, SortOrder};
use schema_forge_core::types::{
    Annotation, Cardinality, DefaultValue, DynamicValue, EntityId, EnumVariants, FieldAnnotation,
    FieldDefinition, FieldModifier, FieldName, FieldType, SchemaDefinition, SchemaId, SchemaName,
    TenantKind, TextConstraints,
};
use schema_forge_sqlite::SqliteBackend;
use support::{exec_bind, exec_raw, install_schema, scalar_string, wal_backend};

fn field(name: &str, field_type: FieldType) -> FieldDefinition {
    FieldDefinition::new(FieldName::new(name).unwrap(), field_type)
}

fn definition() -> SchemaDefinition {
    SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("CountProof").unwrap(),
        vec![field(
            "label",
            FieldType::Text(TextConstraints::unconstrained()),
        )],
        vec![],
    )
    .unwrap()
}

async fn insert(backend: &SqliteBackend, schema: &SchemaDefinition, label: &str) -> Entity {
    backend
        .create(&Entity::new(
            schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text(label.into()))]),
        ))
        .await
        .unwrap()
}

async fn with_database<Test, Pending>(test: Test)
where
    Test: FnOnce(Arc<SqliteBackend>) -> Pending,
    Pending: Future<Output = ()> + Send + 'static,
{
    let (_dir, backend) = wal_backend("cedar_read.db").await;
    let backend = Arc::new(backend);
    test(backend.clone()).await;
    backend.close().await;
}

#[tokio::test]
async fn exact_tenant_totals_preserve_filter_sort_page_and_count_opt_out() {
    let mem = Arc::new(SqliteBackend::connect_in_memory().await.unwrap());
    exercise_exact_tenant_totals(mem.clone()).await;
    mem.close().await;

    with_database(exercise_exact_tenant_totals).await;
}

async fn exercise_exact_tenant_totals(backend: Arc<SqliteBackend>) {
    let schema = definition();
    install_schema(&backend, &schema).await;
    exec_raw(
        &backend,
        "ALTER TABLE \"CountProof\" ADD COLUMN \"_tenant\" TEXT",
    )
    .await;
    for (label, tenant) in [
        ("a", None),
        ("b", Some("tenant_one")),
        ("c", Some("tenant_two")),
        ("d", Some("tenant_one")),
    ] {
        let entity = insert(&backend, &schema, label).await;
        exec_bind(
            &backend,
            "UPDATE \"CountProof\" SET \"_tenant\" = ?1 WHERE \"id\" = ?2",
            &[tenant, Some(entity.id.as_str())],
        )
        .await;
    }

    let scope = CedarReadScope::TenantMembers(vec!["tenant_one".into()]);
    let mut query = Query::new(schema.id.clone()).with_limit(1).with_offset(1);
    query.sort = vec![(FieldPath::single("label"), SortOrder::Descending)];
    let result = backend
        .query_cedar_compatible(&schema, &query, &scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.total_count, Some(3));
    assert_eq!(
        result.entities[0].fields["label"],
        DynamicValue::Text("b".into())
    );

    query.filter = Some(Filter::ne(
        FieldPath::single("label"),
        DynamicValue::Text("a".into()),
    ));
    assert_eq!(
        backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .unwrap()
            .total_count,
        Some(2)
    );

    query.include_total = false;
    assert_eq!(
        backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .unwrap()
            .total_count,
        None
    );

    query.include_total = true;
    query.offset = Some(99);
    let result = backend
        .query_cedar_compatible(&schema, &query, &scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.total_count, Some(2));
    assert!(result.entities.is_empty());

    assert_eq!(
        backend
            .query_cedar_compatible(
                &schema,
                &Query::new(schema.id.clone()),
                &CedarReadScope::Unrestricted,
            )
            .await
            .unwrap()
            .unwrap()
            .total_count,
        Some(4)
    );
    assert_eq!(
        backend
            .query_cedar_compatible(
                &schema,
                &Query::new(schema.id.clone()),
                &CedarReadScope::TenantMembers(vec![]),
            )
            .await
            .unwrap()
            .unwrap()
            .total_count,
        Some(1)
    );
}

#[tokio::test]
async fn absent_tenant_and_schema_or_physical_drift_are_rechecked() {
    with_database(|backend| async move {
        let schema = definition();
        install_schema(&backend, &schema).await;
        insert(&backend, &schema, "first").await;
        let query = Query::new(schema.id.clone());
        let scope = CedarReadScope::TenantMembers(vec![]);
        assert_eq!(
            backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .unwrap()
                .total_count,
            Some(1)
        );

        let mut projected = query.clone();
        projected.projection = Some(vec!["label".into()]);
        assert!(backend
            .query_cedar_compatible(&schema, &projected, &scope)
            .await
            .unwrap()
            .is_none());

        for (add_sql, drop_sql) in [
            (
                "ALTER TABLE \"CountProof\" ADD COLUMN \"stale_tenant\" TEXT",
                "ALTER TABLE \"CountProof\" DROP COLUMN \"stale_tenant\"",
            ),
            (
                "ALTER TABLE \"CountProof\" ADD COLUMN \"_tenant\" INTEGER",
                "ALTER TABLE \"CountProof\" DROP COLUMN \"_tenant\"",
            ),
        ] {
            exec_raw(&backend, add_sql).await;
            assert!(backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .is_none());
            exec_raw(&backend, drop_sql).await;
        }

        let mut changed = schema.clone();
        changed.fields[0].modifiers.extend([
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::String("fallback".into()),
            },
        ]);
        backend.store_schema_metadata(&changed).await.unwrap();
        assert!(backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .is_none());
        assert!(backend
            .query_cedar_compatible(&changed, &query, &scope)
            .await
            .unwrap()
            .is_some());

        exec_raw(&backend, "UPDATE \"CountProof\" SET \"label\" = NULL").await;
        assert!(backend
            .query_cedar_compatible(&changed, &query, &scope)
            .await
            .unwrap()
            .is_none());
    })
    .await;
}

#[tokio::test]
async fn ordinary_rich_types_are_certified_but_unsafe_arrays_dates_and_tenants_fall_back() {
    with_database(|backend| async move {
        let mut schema = definition();
        schema.fields[0]
            .annotations
            .push(FieldAnnotation::FieldAccess {
                read: vec!["reader".into()],
                write: vec!["editor".into()],
            });
        schema.fields.extend([
            field(
                "status",
                FieldType::Enum(EnumVariants::new(vec!["active".into(), "closed".into()]).unwrap()),
            ),
            field(
                "tags",
                FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
            ),
            field("payload", FieldType::Json),
            field("amount", FieldType::Integer(Default::default())),
            field("enabled", FieldType::Boolean),
            field("created", FieldType::DateTime),
            field(
                "parent",
                FieldType::Relation {
                    target: schema.name.clone(),
                    cardinality: Cardinality::One,
                },
            ),
        ]);
        install_schema(&backend, &schema).await;
        let entity = insert(&backend, &schema, "rich").await;

        exec_bind(
            &backend,
            "UPDATE \"CountProof\" \
             SET \"status\" = 'active', \"tags\" = '[\"one\",\"two\"]', \
                 \"payload\" = '{\"nested\": [1,true]}', \"amount\" = 42, \
                 \"enabled\" = 1, \"created\" = '2026-01-01T00:00:00.000000000Z', \
                 \"parent\" = ?1",
            &[Some(entity.id.as_str())],
        )
        .await;

        let query = Query::new(schema.id.clone());
        let scope = CedarReadScope::Unrestricted;
        let result = backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.total_count, Some(1));
        assert!(matches!(
            result.entities[0].fields["parent"],
            DynamicValue::Ref(_)
        ));

        for unsafe_update in [
            "UPDATE \"CountProof\" SET \"tags\" = '[\"one\",null]'",
            "UPDATE \"CountProof\" SET \"tags\" = '[[\"one\"],[\"two\"]]'",
            "UPDATE \"CountProof\" SET \"tags\" = '[]', \"created\" = 'infinity'",
            "UPDATE \"CountProof\" SET \"created\" = '2025-02-29T00:00:00Z'",
        ] {
            exec_raw(&backend, unsafe_update).await;
            assert!(backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .is_none());
        }

        exec_raw(
            &backend,
            "UPDATE \"CountProof\" SET \"created\" = NULL; \
             ALTER TABLE \"CountProof\" ADD COLUMN \"_tenant\" TEXT; \
             UPDATE \"CountProof\" SET \"_tenant\" = 'has\"quote';",
        )
        .await;
        assert!(backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .is_none());

        exec_raw(&backend, "UPDATE \"CountProof\" SET \"_tenant\" = NULL").await;
        assert!(backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .is_some());
    })
    .await;
}

#[tokio::test]
async fn non_strict_and_generated_column_tables_fall_back_to_none() {
    with_database(|backend| async move {
        let schema = definition();
        install_schema(&backend, &schema).await;
        let entity = insert(&backend, &schema, "strict-row").await;
        let query = Query::new(schema.id.clone());
        let scope = CedarReadScope::Unrestricted;
        assert!(backend
            .query_cedar_compatible(&schema, &query, &scope)
            .await
            .unwrap()
            .is_some());

        exec_raw(
            &backend,
            "DROP TABLE \"CountProof\"; \
             CREATE TABLE \"CountProof\" (\"id\" TEXT PRIMARY KEY NOT NULL, \"label\" TEXT);",
        )
        .await;
        exec_bind(
            &backend,
            "INSERT INTO \"CountProof\" (\"id\", \"label\") VALUES (?1, 'unstrict')",
            &[Some(entity.id.as_str())],
        )
        .await;
        assert!(
            backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .is_none(),
            "non-STRICT tables must never be certified for Cedar pushdown"
        );

        exec_raw(
            &backend,
            "DROP TABLE \"CountProof\"; \
             CREATE TABLE \"CountProof\" (\
                 \"id\" TEXT PRIMARY KEY NOT NULL, \
                 \"label\" TEXT, \
                 \"gen\" TEXT GENERATED ALWAYS AS (\"label\") VIRTUAL\
             ) STRICT;",
        )
        .await;
        assert!(
            backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .is_none(),
            "tables with generated/hidden columns must fail closed"
        );
    })
    .await;
}

#[tokio::test]
async fn unselected_json_decoder_errors_do_not_disable_exact_authorized_totals() {
    with_database(|backend| async move {
        let mut schema = definition();
        schema.fields.push(field("payload", FieldType::Json));
        install_schema(&backend, &schema).await;
        insert(&backend, &schema, "a_valid").await;
        let invalid = insert(&backend, &schema, "z_invalid").await;

        let mut query = Query::new(schema.id.clone()).with_limit(1);
        query.sort = vec![(FieldPath::single("label"), SortOrder::Ascending)];
        let scope = CedarReadScope::Unrestricted;
        assert_eq!(
            backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .unwrap()
                .total_count,
            Some(2)
        );

        for json in [
            "1e400".to_string(),
            format!("{}0{}", "[".repeat(150), "]".repeat(150)),
        ] {
            exec_bind(
                &backend,
                "UPDATE \"CountProof\" SET \"payload\" = ?1 WHERE \"id\" = ?2",
                &[Some(&json), Some(invalid.id.as_str())],
            )
            .await;
            let rendered = scalar_string(
                &backend,
                "SELECT \"payload\" FROM \"CountProof\" WHERE \"id\" = ?1",
                &[invalid.id.as_str()],
            )
            .await;
            assert!(serde_json::from_str::<serde_json::Value>(&rendered).is_err());

            assert_eq!(backend.query(&query).await.unwrap().entities.len(), 1);
            assert!(backend.query(&Query::new(schema.id.clone())).await.is_err());
            let result = backend
                .query_cedar_compatible(&schema, &query, &scope)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.total_count, Some(2));
            assert_eq!(result.entities.len(), 1);
            assert!(backend
                .query_cedar_compatible(&schema, &query.clone().with_offset(1), &scope)
                .await
                .is_err());
        }
    })
    .await;
}

#[tokio::test]
async fn identifier_boundaries_preserve_decoder_compatibility() {
    with_database(|backend| async move {
        let schema = definition();
        install_schema(&backend, &schema).await;
        let entity = insert(&backend, &schema, "id-boundaries").await;
        let suffix = entity.id.as_str().rsplit_once('_').unwrap().1;
        let cases = [
            (format!("a_{suffix}"), true),
            (suffix.to_string(), true),
            (format!("{}_{suffix}", "a".repeat(63)), true),
            (format!("a_b_{suffix}"), true),
            (format!("{}_{suffix}", "a".repeat(64)), false),
            (format!("_a_{suffix}"), false),
            (format!("a__{suffix}"), false),
            (format!("1_{suffix}"), false),
            (format!("a_8{}", &suffix[1..]), false),
            (format!("a_{}i", &suffix[..25]), false),
            (format!("a_{}", &suffix[..25]), false),
            (format!("a_{suffix}0"), false),
            (String::new(), false),
        ];
        let mut previous = entity.id.to_string();
        let query = Query::new(schema.id.clone());
        for (id, accepted) in cases {
            if accepted {
                assert!(
                    EntityId::parse(&id).is_ok(),
                    "accepted SQL shape must decode: {id}"
                );
            }
            exec_bind(
                &backend,
                "UPDATE \"CountProof\" SET \"id\" = ?1 WHERE \"id\" = ?2",
                &[Some(&id), Some(&previous)],
            )
            .await;
            let result = backend
                .query_cedar_compatible(&schema, &query, &CedarReadScope::Unrestricted)
                .await
                .unwrap();
            assert_eq!(result.is_some(), accepted, "identifier: {id}");
            previous = id;
        }
    })
    .await;
}

#[tokio::test]
async fn broad_json_and_quoted_delimiters_or_digits_remain_certified() {
    with_database(|backend| async move {
        let mut schema = definition();
        schema.fields.push(field("payload", FieldType::Json));
        install_schema(&backend, &schema).await;
        insert(&backend, &schema, "broad").await;
        let array = (0..300)
            .map(|index| serde_json::json!({"index": index, "nested": [true, null]}))
            .collect::<Vec<_>>();
        let object = (0..300)
            .map(|index| {
                (
                    format!("field_{index}"),
                    serde_json::json!({"value": index}),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let query = Query::new(schema.id.clone());
        for json in [
            serde_json::json!(array),
            serde_json::Value::Object(object),
            serde_json::json!({
                "delimiters": "[{}]".repeat(500),
                "digits": "9".repeat(600),
                "numeric_text": "1e400",
                "quoted": "\\\"[".repeat(100),
            }),
        ] {
            let text = json.to_string();
            exec_bind(
                &backend,
                "UPDATE \"CountProof\" SET \"payload\" = ?1",
                &[Some(&text)],
            )
            .await;
            let rendered =
                scalar_string(&backend, "SELECT \"payload\" FROM \"CountProof\"", &[]).await;
            assert!(serde_json::from_str::<serde_json::Value>(&rendered).is_ok());
            assert!(backend.query(&query).await.is_ok());
            let result = backend
                .query_cedar_compatible(&schema, &query, &CedarReadScope::Unrestricted)
                .await
                .unwrap();
            assert_eq!(result.unwrap().total_count, Some(1));
        }
    })
    .await;
}

#[tokio::test]
async fn required_and_hidden_json_cannot_change_tenant_visibility() {
    with_database(|backend| async move {
        let mut schema = definition();
        let mut required = field("payload", FieldType::Json);
        required.modifiers.push(FieldModifier::Required);
        let mut hidden = field("secret", FieldType::Json);
        hidden.annotations.push(FieldAnnotation::Hidden);
        schema.fields.extend([required, hidden]);
        install_schema(&backend, &schema).await;
        exec_raw(
            &backend,
            "ALTER TABLE \"CountProof\" ADD COLUMN \"_tenant\" TEXT",
        )
        .await;
        for label in ["a_valid", "z_invalid"] {
            backend
                .create(&Entity::new(
                    schema.name.clone(),
                    BTreeMap::from([
                        ("label".into(), DynamicValue::Text(label.into())),
                        ("payload".into(), DynamicValue::Json(serde_json::json!({}))),
                        ("secret".into(), DynamicValue::Json(serde_json::json!({}))),
                    ]),
                ))
                .await
                .unwrap();
        }
        let deep = format!("{}0{}", "[".repeat(150), "]".repeat(150));
        exec_bind(
            &backend,
            "UPDATE \"CountProof\" \
             SET \"payload\" = '1e400', \"secret\" = ?1, \"_tenant\" = 'foreign' \
             WHERE \"label\" = 'z_invalid'",
            &[Some(&deep)],
        )
        .await;

        let mut query = Query::new(schema.id.clone()).with_limit(1);
        query.sort = vec![(FieldPath::single("label"), SortOrder::Ascending)];
        assert_eq!(
            backend
                .query_cedar_compatible(&schema, &query, &CedarReadScope::Unrestricted)
                .await
                .unwrap()
                .unwrap()
                .total_count,
            Some(2)
        );

        let tenant_scope = CedarReadScope::TenantMembers(vec!["own".into()]);
        let result = backend
            .query_cedar_compatible(&schema, &query, &tenant_scope)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.total_count, Some(1));
        assert_eq!(
            result.entities[0].fields["label"],
            DynamicValue::Text("a_valid".into())
        );
        assert!(backend
            .query_cedar_compatible(
                &schema,
                &query.with_offset(1),
                &CedarReadScope::Unrestricted
            )
            .await
            .is_err());
    })
    .await;
}

#[tokio::test]
async fn tenanted_children_exclude_null_and_roots_scope_by_identity() {
    for kind in [
        TenantKind::Root,
        TenantKind::Child {
            parent: SchemaName::new("Org").unwrap(),
        },
    ] {
        with_database(|backend| async move {
            let mut schema = definition();
            schema.annotations.push(Annotation::Tenant(kind.clone()));
            install_schema(&backend, &schema).await;
            let own = insert(&backend, &schema, "own").await;
            let _foreign = insert(&backend, &schema, "foreign").await;
            let _unstamped = insert(&backend, &schema, "unstamped").await;
            let scope = CedarReadScope::TenantMembers(vec![own.id.to_string()]);
            if matches!(kind, TenantKind::Child { .. }) {
                exec_bind(
                    &backend,
                    "UPDATE \"CountProof\" SET \"_tenant\" = \"id\" WHERE \"id\" = ?1",
                    &[Some(own.id.as_str())],
                )
                .await;
            }
            let result = backend
                .query_cedar_compatible(&schema, &Query::new(schema.id.clone()), &scope)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.total_count, Some(1));
            assert_eq!(result.entities.len(), 1);
            assert_eq!(result.entities[0].id, own.id);

            // Drop supporting `_tenant` index first so SQLite allows dropping the column.
            exec_raw(
                &backend,
                "DROP INDEX IF EXISTS \"idx_CountProof__tenant\"; \
                 ALTER TABLE \"CountProof\" DROP COLUMN \"_tenant\";",
            )
            .await;
            assert!(backend
                .query_cedar_compatible(&schema, &Query::new(schema.id.clone()), &scope)
                .await
                .unwrap()
                .is_none());
        })
        .await;
    }
}
