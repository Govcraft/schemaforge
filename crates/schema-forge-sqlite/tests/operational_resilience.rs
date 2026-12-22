//! Operational resilience, multi-process WAL coordination, checkpoint/reopen
//! durability, hostile filesystem error paths, and complex relation/tenancy
//! graph stress tests for `SqliteBackend`.

mod support;

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use schema_forge_backend::auth::CedarReadScope;
use schema_forge_backend::conditional::ConditionalMutationError;
use schema_forge_backend::create_intent::{
    CreateFingerprint, CreateIntentRequest, CreateIntentScope,
};
use schema_forge_backend::{BackendError, Entity, EntityStore, SchemaBackend};
use schema_forge_core::migration::DiffEngine;
use schema_forge_core::query::{AggregateOp, AggregateQuery, FieldPath, Filter, Query, SortOrder};
use schema_forge_core::types::{
    Annotation, Cardinality, DefaultValue, DynamicValue, EntityId, EnumVariants, FieldDefinition,
    FieldModifier, FieldName, FieldType, IntegerConstraints, SchemaDefinition, SchemaId,
    SchemaName, TenantKind, TextConstraints,
};
use schema_forge_sqlite::sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions,
};
use schema_forge_sqlite::{sqlx, SqliteBackend};
use support::{exec_raw, install_schema, scalar_i64, scalar_string, wal_backend};
use tokio::sync::{Barrier, Notify};

fn text_field(name: &str, modifiers: Vec<FieldModifier>) -> FieldDefinition {
    FieldDefinition::with_modifiers(
        FieldName::new(name).unwrap(),
        FieldType::Text(TextConstraints::unconstrained()),
        modifiers,
    )
}

fn int_field(name: &str, modifiers: Vec<FieldModifier>) -> FieldDefinition {
    FieldDefinition::with_modifiers(
        FieldName::new(name).unwrap(),
        FieldType::Integer(IntegerConstraints::unconstrained()),
        modifiers,
    )
}

fn rel_one(name: &str, target: &str) -> FieldDefinition {
    FieldDefinition::new(
        FieldName::new(name).unwrap(),
        FieldType::Relation {
            target: SchemaName::new(target).unwrap(),
            cardinality: Cardinality::One,
        },
    )
}

struct SignalDone(Arc<AtomicBool>);

impl Drop for SignalDone {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn set_file_readonly(path: &Path, readonly: bool) {
    #[cfg(unix)]
    {
        let mode = if readonly { 0o444 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(path, perms).unwrap();
    }
}

async fn close_raw_pool(pool: &sqlx::SqlitePool) {
    for attempt in 0..64u32 {
        pool.close().await;
        if pool.size() == 0 {
            return;
        }
        if pool.num_idle() == 0 {
            if attempt < 8 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
    pool.close().await;
}

async fn apply_schema_def(backend: &SqliteBackend, definition: &SchemaDefinition) {
    let existing = backend
        .load_schema_metadata(&definition.name)
        .await
        .unwrap();
    let plan = existing.as_ref().map_or_else(
        || DiffEngine::create_new(definition),
        |old| DiffEngine::diff(old, definition),
    );
    backend
        .apply_schema_change(&definition.name, &plan.steps, Some(definition))
        .await
        .unwrap();
}

async fn assert_sqlite_healthy(backend: &SqliteBackend, label: &str) {
    let mut rtx = backend.engine().begin_read().await.unwrap();
    let integrity: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check;")
        .fetch_all(&mut *rtx)
        .await
        .unwrap();
    assert_eq!(
        integrity,
        vec!["ok".to_owned()],
        "{label}: PRAGMA integrity_check failed: {integrity:?}"
    );
    let fk_rows = sqlx::query("PRAGMA foreign_key_check;")
        .fetch_all(&mut *rtx)
        .await
        .unwrap();
    assert!(
        fk_rows.is_empty(),
        "{label}: PRAGMA foreign_key_check found {} violation(s)",
        fk_rows.len()
    );
    rtx.commit().await.unwrap();
}

/// Test 1: Dual independent `SqliteBackend` instances operating against the
/// exact same WAL database file, simulating a live `schemaforge serve`
/// instance (`instance_a`) while an out-of-process CLI migrator (`instance_b`)
/// runs in-place DDL, 12-step shadow rebuilds, `finalize_schema_migrations`,
/// `prepare_record_revisions`, and installs a brand-new related schema.
#[tokio::test]
async fn dual_instance_concurrent_traffic_and_out_of_process_migrations_on_shared_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("shared_dual_wal.db");
    let url = format!("sqlite://{}", db_path.display());

    let instance_a = Arc::new(SqliteBackend::connect(&url).await.unwrap());
    let instance_b = Arc::new(SqliteBackend::connect(&url).await.unwrap());

    assert_eq!(
        scalar_string(&instance_a, "PRAGMA journal_mode;", &[])
            .await
            .to_ascii_lowercase(),
        "wal"
    );

    // Instance B bootstraps initial schema + revisions + seed rows.
    let item_v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Item").unwrap(),
        vec![
            text_field("title", vec![FieldModifier::Required]),
            int_field("count", vec![]),
            FieldDefinition::new(
                FieldName::new("status").unwrap(),
                FieldType::Enum(EnumVariants::new(vec!["open".into(), "closed".into()]).unwrap()),
            ),
        ],
        vec![],
    )
    .unwrap();
    apply_schema_def(&instance_b, &item_v1).await;
    instance_b
        .prepare_record_revisions(&item_v1.name)
        .await
        .unwrap();

    let mut seeded_ids = Vec::new();
    for i in 0..8 {
        let created = instance_b
            .create(&Entity::new(
                item_v1.name.clone(),
                BTreeMap::from([
                    ("title".into(), DynamicValue::Text(format!("seed-{i}"))),
                    ("count".into(), DynamicValue::Integer(i)),
                    ("status".into(), DynamicValue::Enum("open".into())),
                ]),
            ))
            .await
            .unwrap();
        seeded_ids.push(created.id);
    }
    let cas_target_id = seeded_ids[0].clone();

    // Warm Instance A's schema metadata cache with `Item` v1 BEFORE Instance B migrates.
    let initial_meta = instance_a.list_schema_metadata().await.unwrap();
    assert_eq!(initial_meta.len(), 1);
    assert_eq!(initial_meta[0].name, item_v1.name);
    let warmed = instance_a
        .query(&Query::new(item_v1.id.clone()).with_total_count(true))
        .await
        .unwrap();
    assert_eq!(warmed.total_count, Some(8));

    let migrations_done = Arc::new(AtomicBool::new(false));
    let start_barrier = Arc::new(Barrier::new(7)); // 4 readers + 2 writers + 1 migrator

    // 4 concurrent WAL readers on Instance A.
    let mut handles = Vec::new();
    for reader_idx in 0..4usize {
        let backend = instance_a.clone();
        let schema_id = item_v1.id.clone();
        let schema_name = item_v1.name.clone();
        let probe_id = seeded_ids[reader_idx % seeded_ids.len()].clone();
        let done = migrations_done.clone();
        let barrier = start_barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let mut iterations = 0usize;
            while !done.load(Ordering::Acquire) || iterations < 25 {
                let entity = backend.get(&schema_name, &probe_id).await.unwrap();
                assert_eq!(entity.id, probe_id);

                let page = backend
                    .query(
                        &Query::new(schema_id.clone())
                            .with_limit(5)
                            .with_total_count(true)
                            .with_sort(FieldPath::single("title"), SortOrder::Ascending),
                    )
                    .await
                    .unwrap();
                assert!(page.total_count.unwrap() >= 8);

                let total = backend.count(&Query::new(schema_id.clone())).await.unwrap();
                assert!(total >= 8);

                let metas = backend.list_schema_metadata().await.unwrap();
                assert!(!metas.is_empty());

                iterations += 1;
                tokio::task::yield_now().await;
            }
        }));
    }

    // 2 concurrent writers on Instance A (create, update, update_if CAS, create_intent).
    for writer_idx in 0..2usize {
        let backend = instance_a.clone();
        let schema_v1 = item_v1.clone();
        let target_id = cas_target_id.clone();
        let done = migrations_done.clone();
        let barrier = start_barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let mut seq = 0usize;
            while !done.load(Ordering::Acquire) || seq < 12 {
                // Direct create + update on an owned row.
                let created = backend
                    .create(&Entity::new(
                        schema_v1.name.clone(),
                        BTreeMap::from([
                            (
                                "title".into(),
                                DynamicValue::Text(format!("a-w{writer_idx}-{seq}")),
                            ),
                            ("count".into(), DynamicValue::Integer(seq as i64)),
                            ("status".into(), DynamicValue::Enum("open".into())),
                        ]),
                    ))
                    .await
                    .unwrap();
                backend
                    .update(&Entity::with_id(
                        created.id,
                        schema_v1.name.clone(),
                        BTreeMap::from([("count".into(), DynamicValue::Integer((seq + 100) as i64))]),
                    ))
                    .await
                    .unwrap();

                // Optimistic CAS update on the shared seeded row: retry cleanly on Conflict
                // (expected both from sibling writer contention AND Instance B DDL invalidation).
                let mut cas_succeeded = false;
                for _attempt in 0..32 {
                    let versioned = backend
                        .get_versioned(&schema_v1.name, &target_id)
                        .await
                        .unwrap();
                    let cur = match versioned.entity.field("count") {
                        Some(DynamicValue::Integer(v)) => *v,
                        other => panic!("unexpected count during CAS: {other:?}"),
                    };
                    let patch = Entity::with_id(
                        target_id.clone(),
                        schema_v1.name.clone(),
                        BTreeMap::from([("count".into(), DynamicValue::Integer(cur + 1))]),
                    );
                    match backend.update_if(&patch, &versioned.revision).await {
                        Ok(_) => {
                            cas_succeeded = true;
                            break;
                        }
                        Err(ConditionalMutationError::Conflict) => continue,
                        Err(other) => {
                            panic!("unexpected CAS failure under dual-instance load: {other:?}")
                        }
                    }
                }
                assert!(
                    cas_succeeded,
                    "writer {writer_idx} seq {seq} exhausted update_if CAS retries"
                );

                // Durable create_intent Reserve -> Commit -> idempotent Read.
                // Instance B may evolve `Item` concurrently, in which case `create_intent`
                // legitimately returns `CreateIntentError::SchemaChanged`; reload the
                // latest schema metadata and retry cleanly.
                let fp_hex = format!("{writer_idx:02x}{seq:062x}");
                let fingerprint = CreateFingerprint::parse(fp_hex).unwrap();
                let mut intent_succeeded = false;
                for _attempt in 0..8 {
                    let current_schema = backend
                        .load_schema_metadata(&schema_v1.name)
                        .await
                        .unwrap()
                        .expect("Item schema must remain present");
                    let scope = CreateIntentScope {
                        principal: format!("worker-{writer_idx}"),
                        tenant: "dual-wal".into(),
                        schema: current_schema,
                    };
                    let reserved = match backend
                        .create_intent(&CreateIntentRequest::Reserve {
                            scope: scope.clone(),
                            fingerprint: fingerprint.clone(),
                        })
                        .await
                    {
                        Ok(r) => r,
                        Err(schema_forge_backend::create_intent::CreateIntentError::SchemaChanged) => {
                            continue;
                        }
                        Err(other) => {
                            panic!("unexpected create_intent Reserve error under dual-instance load: {other:?}");
                        }
                    };
                    let intent_entity = Entity::new(
                        schema_v1.name.clone(),
                        BTreeMap::from([
                            (
                                "title".into(),
                                DynamicValue::Text(format!("intent-w{writer_idx}-{seq}")),
                            ),
                            ("count".into(), DynamicValue::Integer(seq as i64)),
                            ("status".into(), DynamicValue::Enum("closed".into())),
                        ]),
                    );
                    let committed = match backend
                        .create_intent(&CreateIntentRequest::Commit {
                            scope: scope.clone(),
                            id: reserved.id.clone(),
                            fingerprint: fingerprint.clone(),
                            entity: intent_entity.clone(),
                        })
                        .await
                    {
                        Ok(c) => c,
                        Err(schema_forge_backend::create_intent::CreateIntentError::SchemaChanged) => {
                            continue;
                        }
                        Err(other) => {
                            panic!("unexpected create_intent Commit error under dual-instance load: {other:?}");
                        }
                    };
                    assert_eq!(committed.entity_id, Some(intent_entity.id.clone()));
                    match backend
                        .create_intent(&CreateIntentRequest::Read {
                            scope,
                            id: reserved.id,
                        })
                        .await
                    {
                        Ok(readback) => {
                            assert_eq!(readback.entity_id, Some(intent_entity.id));
                            intent_succeeded = true;
                            break;
                        }
                        Err(schema_forge_backend::create_intent::CreateIntentError::SchemaChanged) => {
                            continue;
                        }
                        Err(other) => {
                            panic!("unexpected create_intent Read error under dual-instance load: {other:?}");
                        }
                    }
                }
                assert!(
                    intent_succeeded,
                    "writer {writer_idx} seq {seq} exhausted create_intent retries"
                );

                seq += 1;
            }
        }));
    }

    // Out-of-process migrator on Instance B running in-place DDL, 12-step shadow
    // rebuild, finalize_schema_migrations, prepare_record_revisions, and a new schema.
    let item_v3_holder: Arc<tokio::sync::Mutex<Option<(SchemaDefinition, SchemaDefinition)>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let migrator_handle = {
        let backend_b = instance_b.clone();
        let item_v1 = item_v1.clone();
        let seed_ref_id = seeded_ids[1].clone();
        let done = migrations_done.clone();
        let barrier = start_barrier.clone();
        let holder = item_v3_holder.clone();
        tokio::spawn(async move {
            let _done_guard = SignalDone(done);
            barrier.wait().await;
            // Give Instance A tasks a brief head start so migrations run mid-traffic.
            tokio::time::sleep(Duration::from_millis(15)).await;

            // Migration 1 (in-place): add nullable Boolean, Array(Text), and index on title.
            let mut item_v2 = item_v1.clone();
            item_v2.fields[0].modifiers.push(FieldModifier::Indexed);
            item_v2.fields.push(FieldDefinition::new(
                FieldName::new("active").unwrap(),
                FieldType::Boolean,
            ));
            item_v2.fields.push(FieldDefinition::new(
                FieldName::new("tags").unwrap(),
                FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
            ));
            apply_schema_def(&backend_b, &item_v2).await;

            tokio::time::sleep(Duration::from_millis(15)).await;

            // Migration 2 (12-step shadow rebuild): make `count` Required with default 0,
            // widen `status` enum to include "archived", and add required `note` with default.
            let mut item_v3 = item_v2.clone();
            item_v3.fields[1].modifiers = vec![
                FieldModifier::Required,
                FieldModifier::Default {
                    value: DefaultValue::Integer(0),
                },
            ];
            item_v3.fields[2].field_type = FieldType::Enum(
                EnumVariants::new(vec!["open".into(), "closed".into(), "archived".into()]).unwrap(),
            );
            item_v3.fields.push(text_field(
                "note",
                vec![
                    FieldModifier::Required,
                    FieldModifier::Default {
                        value: DefaultValue::String("migrated-v3".into()),
                    },
                ],
            ));
            apply_schema_def(&backend_b, &item_v3).await;

            // Migration 2b (adversarial failing 12-step rebuild mid-traffic):
            // Attempt to narrow `status` to `["closed"]` while making it `Required`
            // even though active `"open"` rows exist. Must fail & roll back atomically
            // without leaving stray `__forge_rebuild_*` tables or disabling FKs.
            let mut bad_item = item_v3.clone();
            bad_item.fields[2].field_type =
                FieldType::Enum(EnumVariants::new(vec!["closed".into()]).unwrap());
            bad_item.fields[2].modifiers = vec![
                FieldModifier::Required,
                FieldModifier::Default {
                    value: DefaultValue::String("closed".into()),
                },
            ];
            let bad_plan = DiffEngine::diff(&item_v3, &bad_item);
            assert!(
                backend_b
                    .apply_schema_change(&item_v3.name, &bad_plan.steps, Some(&bad_item))
                    .await
                    .is_err(),
                "narrowing required enum over live 'open' rows must fail and roll back"
            );
            assert_eq!(
                scalar_i64(
                    &backend_b,
                    "SELECT COUNT(*) FROM sqlite_schema WHERE name GLOB '__forge_rebuild_*';",
                    &[],
                )
                .await,
                0,
                "rolled-back rebuild must leave zero shadow tables behind"
            );

            // Migration 3: install brand-new schema `Invoice` referencing `Item`,
            // finalize FKs, and prepare record revisions.
            let invoice = SchemaDefinition::new(
                SchemaId::new(),
                SchemaName::new("Invoice").unwrap(),
                vec![
                    text_field("code", vec![FieldModifier::Required, FieldModifier::Unique]),
                    rel_one("item", "Item"),
                ],
                vec![],
            )
            .unwrap();
            apply_schema_def(&backend_b, &invoice).await;
            backend_b.finalize_schema_migrations().await.unwrap();
            backend_b
                .prepare_record_revisions(&invoice.name)
                .await
                .unwrap();

            backend_b
                .create(&Entity::new(
                    invoice.name.clone(),
                    BTreeMap::from([
                        ("code".into(), DynamicValue::Text("INV-001".into())),
                        ("item".into(), DynamicValue::Ref(seed_ref_id)),
                    ]),
                ))
                .await
                .unwrap();

            *holder.lock().await = Some((item_v3, invoice));
        })
    };

    // Await migrator first: `SignalDone` ensures workers always exit even if the
    // migrator panics, surfacing the root panic immediately instead of hanging.
    migrator_handle.await.unwrap();
    for handle in handles {
        handle.await.unwrap();
    }

    let (item_v3, invoice) = item_v3_holder.lock().await.clone().unwrap();

    // Post-migration cross-process schema cache coherence verification!
    // Instance B writes an entity exercising every newly migrated field (`active`, `tags`,
    // widened `status = "archived"`, default `note`). Instance A has performed ZERO local DDL,
    // yet MUST observe both the evolved `Item` definition and the brand-new `Invoice` schema.
    let v3_row = instance_b
        .create(&Entity::new(
            item_v3.name.clone(),
            BTreeMap::from([
                (
                    "title".into(),
                    DynamicValue::Text("post-rebuild-probe".into()),
                ),
                ("count".into(), DynamicValue::Integer(777)),
                ("status".into(), DynamicValue::Enum("archived".into())),
                ("active".into(), DynamicValue::Boolean(true)),
                (
                    "tags".into(),
                    DynamicValue::Array(vec![
                        DynamicValue::Text("urgent".into()),
                        DynamicValue::Text("wal".into()),
                    ]),
                ),
            ]),
        ))
        .await
        .unwrap();

    // 1. Instance A's `list_schema_metadata()` must see BOTH `Invoice` AND updated `Item`.
    let a_schemas = instance_a.list_schema_metadata().await.unwrap();
    let a_names: Vec<&str> = a_schemas.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        a_names,
        vec!["Invoice", "Item"],
        "Instance A list_schema_metadata returned stale cache after Instance B added Invoice: {a_names:?}"
    );
    let a_item_meta = a_schemas
        .iter()
        .find(|s| s.name.as_str() == "Item")
        .unwrap();
    assert!(
        a_item_meta.field("active").is_some()
            && a_item_meta.field("tags").is_some()
            && a_item_meta.field("note").is_some(),
        "Instance A list_schema_metadata returned stale Item v1 definition: {:?}",
        a_item_meta
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
    );

    // 2. Instance A's `query()` on existing `Item` SchemaId must use the evolved schema
    //    (array `json_each` filter on newly added `tags`, Boolean decode on `active`,
    //    Array decode on `tags`, Enum decode on `status`, and backfilled `note`).
    let queried = instance_a
        .query(
            &Query::new(item_v3.id.clone())
                .with_filter(Filter::contains(FieldPath::single("tags"), "urgent"))
                .with_total_count(true),
        )
        .await
        .unwrap();
    assert_eq!(queried.total_count, Some(1));
    assert_eq!(queried.entities.len(), 1);
    let probed = &queried.entities[0];
    assert_eq!(probed.id, v3_row.id);
    assert_eq!(probed.field("active"), Some(&DynamicValue::Boolean(true)));
    assert_eq!(
        probed.field("tags"),
        Some(&DynamicValue::Array(vec![
            DynamicValue::Text("urgent".into()),
            DynamicValue::Text("wal".into()),
        ]))
    );
    assert_eq!(
        probed.field("status"),
        Some(&DynamicValue::Enum("archived".into()))
    );
    assert_eq!(
        probed.field("note"),
        Some(&DynamicValue::Text("migrated-v3".into()))
    );

    // 3. Instance A can query the brand-new `Invoice` schema immediately.
    let inv_res = instance_a
        .query(&Query::new(invoice.id.clone()).with_total_count(true))
        .await
        .unwrap();
    assert_eq!(inv_res.total_count, Some(1));
    assert_eq!(
        inv_res.entities[0].field("code"),
        Some(&DynamicValue::Text("INV-001".into()))
    );

    // 4. Seeded rows got the default `note` backfilled during the 12-step rebuild.
    let seed_read = instance_a.get(&item_v3.name, &seeded_ids[1]).await.unwrap();
    assert_eq!(
        seed_read.field("note"),
        Some(&DynamicValue::Text("migrated-v3".into()))
    );

    assert_sqlite_healthy(&instance_a, "dual-wal instance_a").await;
    assert_sqlite_healthy(&instance_b, "dual-wal instance_b").await;

    instance_a.close().await;
    instance_b.close().await;
}

/// Test 2: Sustained write burst (300 creates, 150 updates, 50 deletes,
/// revisions, 20 create intents, mid-burst 12-step rebuild) + WAL checkpoint
/// (`PRAGMA wal_checkpoint(TRUNCATE)`) + full close & reopen durability
/// verification of data, revisions, create-intent replay, custom trigger,
/// custom partial unique index, and FK `ON DELETE RESTRICT`.
#[tokio::test]
async fn sustained_write_burst_wal_checkpoint_and_reopen_durability() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("burst_durability.db");
    let url = format!("sqlite://{}", db_path.display());

    let category = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Category").unwrap(),
        vec![text_field(
            "name",
            vec![FieldModifier::Required, FieldModifier::Unique],
        )],
        vec![],
    )
    .unwrap();

    let ledger_v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Ledger").unwrap(),
        vec![
            text_field("code", vec![FieldModifier::Required]),
            int_field("amount", vec![FieldModifier::Required]),
            FieldDefinition::new(FieldName::new("active").unwrap(), FieldType::Boolean),
            rel_one("category", "Category"),
        ],
        vec![],
    )
    .unwrap();

    let mut ledger_v2 = ledger_v1.clone();
    ledger_v2.fields.push(text_field(
        "currency",
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::String("USD".into()),
            },
        ],
    ));

    let cat_ids: Vec<EntityId>;
    let surviving_ids: Vec<EntityId>;
    let sample_updated_id: EntityId;
    let saved_intents: Vec<(
        schema_forge_backend::create_intent::CreateIntentId,
        CreateFingerprint,
        EntityId,
    )>;
    let pre_reopen_audit_count: i64;

    {
        let backend = SqliteBackend::connect(&url).await.unwrap();
        apply_schema_def(&backend, &category).await;
        apply_schema_def(&backend, &ledger_v1).await;
        backend.finalize_schema_migrations().await.unwrap();
        backend
            .prepare_record_revisions(&ledger_v1.name)
            .await
            .unwrap();

        // Install a custom audit table + trigger and a custom partial unique index.
        exec_raw(
            &backend,
            "CREATE TABLE \"_ledger_audit\" (\
                \"seq\" INTEGER PRIMARY KEY AUTOINCREMENT, \
                \"ledger_id\" TEXT NOT NULL\
             ) STRICT;",
        )
        .await;
        exec_raw(
            &backend,
            "CREATE TRIGGER \"trg_ledger_audit_insert\" AFTER INSERT ON \"Ledger\" \
             BEGIN INSERT INTO \"_ledger_audit\" (\"ledger_id\") VALUES (NEW.\"id\"); END;",
        )
        .await;
        exec_raw(
            &backend,
            "CREATE UNIQUE INDEX \"uq_Ledger_active_code\" ON \"Ledger\" (\"code\") WHERE \"active\" = 1;",
        )
        .await;

        // Seed 5 categories.
        let mut cids = Vec::new();
        for i in 0..5 {
            let cat = backend
                .create(&Entity::new(
                    category.name.clone(),
                    BTreeMap::from([("name".into(), DynamicValue::Text(format!("cat-{i}")))]),
                ))
                .await
                .unwrap();
            cids.push(cat.id);
        }
        cat_ids = cids;

        // Burst: 300 creates (first 50 active with unique codes; remaining 250 inactive
        // intentionally reusing codes to validate partial unique index semantics).
        let mut created_ids = Vec::with_capacity(300);
        for i in 0..300usize {
            let active = i < 50;
            let code = if active {
                format!("ACT-{i:04}")
            } else {
                format!("INACT-{}", i % 25)
            };
            let row = backend
                .create(&Entity::new(
                    ledger_v1.name.clone(),
                    BTreeMap::from([
                        ("code".into(), DynamicValue::Text(code)),
                        ("amount".into(), DynamicValue::Integer(i as i64)),
                        ("active".into(), DynamicValue::Boolean(active)),
                        (
                            "category".into(),
                            DynamicValue::Ref(cat_ids[i % cat_ids.len()].clone()),
                        ),
                    ]),
                ))
                .await
                .unwrap();
            created_ids.push(row.id);
        }

        // Mid-burst 12-step shadow rebuild on `Ledger` adding required `currency` default `"USD"`.
        // Custom trigger + custom partial unique index + FK must all survive this rebuild!
        apply_schema_def(&backend, &ledger_v2).await;

        // 150 updates (75 direct `update`, 75 conditional `update_if`).
        for (idx, id) in created_ids.iter().take(150).enumerate() {
            let new_amount = (idx as i64) * 10 + 1;
            if idx % 2 == 0 {
                backend
                    .update(&Entity::with_id(
                        id.clone(),
                        ledger_v2.name.clone(),
                        BTreeMap::from([("amount".into(), DynamicValue::Integer(new_amount))]),
                    ))
                    .await
                    .unwrap();
            } else {
                let ver = backend.get_versioned(&ledger_v2.name, id).await.unwrap();
                let updated = backend
                    .update_if(
                        &Entity::with_id(
                            id.clone(),
                            ledger_v2.name.clone(),
                            BTreeMap::from([("amount".into(), DynamicValue::Integer(new_amount))]),
                        ),
                        &ver.revision,
                    )
                    .await
                    .unwrap();
                assert_ne!(updated.revision, ver.revision);
            }
        }
        sample_updated_id = created_ids[10].clone();

        // 50 deletes from the tail (25 direct `delete`, 25 conditional `delete_if`).
        for (i, id) in created_ids[250..300].iter().enumerate() {
            if i % 2 == 0 {
                backend.delete(&ledger_v2.name, id).await.unwrap();
            } else {
                let ver = backend.get_versioned(&ledger_v2.name, id).await.unwrap();
                backend
                    .delete_if(&ledger_v2.name, id, &ver.revision)
                    .await
                    .unwrap();
            }
        }
        surviving_ids = created_ids[0..250].to_vec();

        // 20 durable create intents (Reserve -> Commit).
        let mut intents = Vec::with_capacity(20);
        let scope = CreateIntentScope {
            principal: "burst-actor".into(),
            tenant: "burst-tenant".into(),
            schema: ledger_v2.clone(),
        };
        for i in 0..20usize {
            let fp = CreateFingerprint::parse(format!("{i:064x}")).unwrap();
            let reserved = backend
                .create_intent(&CreateIntentRequest::Reserve {
                    scope: scope.clone(),
                    fingerprint: fp.clone(),
                })
                .await
                .unwrap();
            let entity = Entity::new(
                ledger_v2.name.clone(),
                BTreeMap::from([
                    ("code".into(), DynamicValue::Text(format!("INTENT-{i:02}"))),
                    ("amount".into(), DynamicValue::Integer(9000 + i as i64)),
                    ("active".into(), DynamicValue::Boolean(true)),
                    (
                        "category".into(),
                        DynamicValue::Ref(cat_ids[i % cat_ids.len()].clone()),
                    ),
                ]),
            );
            let committed = backend
                .create_intent(&CreateIntentRequest::Commit {
                    scope: scope.clone(),
                    id: reserved.id.clone(),
                    fingerprint: fp.clone(),
                    entity: entity.clone(),
                })
                .await
                .unwrap();
            assert!(committed.created);
            assert_eq!(committed.entity_id, Some(entity.id.clone()));
            intents.push((reserved.id, fp, entity.id));
        }
        saved_intents = intents;

        pre_reopen_audit_count =
            scalar_i64(&backend, "SELECT COUNT(*) FROM \"_ledger_audit\";", &[]).await;
        assert!(
            pre_reopen_audit_count >= 320,
            "expected >= 320 audit rows from 300 creates + 20 intents, got {pre_reopen_audit_count}"
        );

        // Verify WAL sidecar exists before checkpointing, then execute PRAGMA wal_checkpoint(TRUNCATE)
        // outside an active transaction (SQLite forbids checkpointing inside BEGIN..COMMIT).
        let wal_path = dir.path().join("burst_durability.db-wal");
        assert!(
            wal_path.exists(),
            "expected WAL sidecar at {}",
            wal_path.display()
        );

        let ckpt_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(false)
                    .busy_timeout(Duration::from_secs(5)),
            )
            .await
            .unwrap();
        let (busy, log_frames, checkpointed): (i64, i64, i64) =
            sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE);")
                .fetch_one(&ckpt_pool)
                .await
                .unwrap();
        close_raw_pool(&ckpt_pool).await;
        assert_eq!(busy, 0, "wal_checkpoint(TRUNCATE) must not be busy");
        assert_eq!(
            checkpointed, log_frames,
            "all WAL frames must checkpoint cleanly (checkpointed={checkpointed}, log={log_frames})"
        );
        assert_eq!(
            fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0),
            0,
            "WAL file should be truncated to 0 bytes after TRUNCATE checkpoint"
        );

        assert_sqlite_healthy(&backend, "pre-reopen burst").await;
        backend.close().await;
    }

    // Reopen from scratch on a brand-new `SqliteBackend` instance.
    let reopened = SqliteBackend::connect(&url).await.unwrap();
    assert_sqlite_healthy(&reopened, "post-reopen burst").await;

    // 1. Exact entity count (250 surviving + 20 create intents = 270) and updated/backfilled values.
    assert_eq!(
        reopened
            .count(&Query::new(ledger_v2.id.clone()))
            .await
            .unwrap(),
        270
    );
    let sample = reopened
        .get(&ledger_v2.name, &sample_updated_id)
        .await
        .unwrap();
    assert_eq!(sample.field("amount"), Some(&DynamicValue::Integer(101)));
    assert_eq!(
        sample.field("currency"),
        Some(&DynamicValue::Text("USD".into()))
    );

    // 2. Revisions persisted across close/reopen without re-running `prepare_record_revisions`.
    for id in [&surviving_ids[0], &surviving_ids[125], &surviving_ids[249]] {
        let ver = reopened.get_versioned(&ledger_v2.name, id).await.unwrap();
        let next = reopened
            .update_if(
                &Entity::with_id(
                    (*id).clone(),
                    ledger_v2.name.clone(),
                    BTreeMap::from([("amount".into(), DynamicValue::Integer(4242))]),
                ),
                &ver.revision,
            )
            .await
            .unwrap();
        assert_ne!(next.revision, ver.revision);
    }

    // 3. All 20 create intents replay idempotently across reopen.
    let scope = CreateIntentScope {
        principal: "burst-actor".into(),
        tenant: "burst-tenant".into(),
        schema: ledger_v2.clone(),
    };
    for (intent_id, fp, expected_entity_id) in &saved_intents {
        let readback = reopened
            .create_intent(&CreateIntentRequest::Read {
                scope: scope.clone(),
                id: intent_id.clone(),
            })
            .await
            .unwrap();
        assert_eq!(readback.entity_id.as_ref(), Some(expected_entity_id));

        let replayed = reopened
            .create_intent(&CreateIntentRequest::Commit {
                scope: scope.clone(),
                id: intent_id.clone(),
                fingerprint: fp.clone(),
                entity: Entity::new(
                    ledger_v2.name.clone(),
                    BTreeMap::from([
                        ("code".into(), DynamicValue::Text("REPLAY-IGNORED".into())),
                        ("amount".into(), DynamicValue::Integer(1)),
                        ("active".into(), DynamicValue::Boolean(false)),
                        ("category".into(), DynamicValue::Ref(cat_ids[0].clone())),
                    ]),
                ),
            })
            .await
            .unwrap();
        assert!(!replayed.created, "replayed commit must be idempotent");
        assert_eq!(replayed.entity_id.as_ref(), Some(expected_entity_id));
    }
    assert_eq!(
        reopened
            .count(&Query::new(ledger_v2.id.clone()))
            .await
            .unwrap(),
        270,
        "idempotent create-intent replays must not insert duplicate rows"
    );

    // 4. Custom partial unique index survived rebuild + reopen.
    let dup_active = reopened
        .create(&Entity::new(
            ledger_v2.name.clone(),
            BTreeMap::from([
                ("code".into(), DynamicValue::Text("ACT-0000".into())),
                ("amount".into(), DynamicValue::Integer(1)),
                ("active".into(), DynamicValue::Boolean(true)),
                ("category".into(), DynamicValue::Ref(cat_ids[0].clone())),
            ]),
        ))
        .await;
    assert!(
        matches!(dup_active, Err(BackendError::UniqueViolation { .. })),
        "custom partial unique index must reject duplicate active code: {dup_active:?}"
    );
    // Inactive duplicate code still succeeds AND fires the surviving custom audit trigger!
    reopened
        .create(&Entity::new(
            ledger_v2.name.clone(),
            BTreeMap::from([
                ("code".into(), DynamicValue::Text("ACT-0000".into())),
                ("amount".into(), DynamicValue::Integer(2)),
                ("active".into(), DynamicValue::Boolean(false)),
                ("category".into(), DynamicValue::Ref(cat_ids[0].clone())),
            ]),
        ))
        .await
        .unwrap();
    let post_reopen_audit_count =
        scalar_i64(&reopened, "SELECT COUNT(*) FROM \"_ledger_audit\";", &[]).await;
    assert_eq!(
        post_reopen_audit_count,
        pre_reopen_audit_count + 1,
        "custom audit trigger must survive rebuild + checkpoint + reopen"
    );

    // 5. FK `ON DELETE RESTRICT` survived rebuild + checkpoint + reopen with actionable constraint name.
    let del_cat = reopened.delete(&category.name, &cat_ids[0]).await;
    assert!(
        matches!(
            del_cat,
            Err(BackendError::ForeignKeyViolation { ref constraint, .. })
                if constraint == "fk_Ledger_category"
        ),
        "expected fk_Ledger_category violation after reopen, got: {del_cat:?}"
    );

    assert_sqlite_healthy(&reopened, "final post-reopen burst").await;
    reopened.close().await;
}

/// Test 3: Hostile filesystem & external database locking error paths:
/// 1. Corrupt non-SQLite file header fails closed on both `connect` and
///    `connect_read_only` with sanitized error messages (no filesystem path leak).
/// 2. Read-only (`0o444`) database file succeeds on `connect_read_only` across
///    `list_schema_metadata`, `get`, `query`, `count`, `aggregate`, and
///    `query_cedar_compatible`, and cleanly rejects mutations.
/// 3. External raw `sqlx::SqlitePool` holding `BEGIN IMMEDIATE` and
///    `BEGIN EXCLUSIVE` (~250ms) verifies `busy_timeout(5s)` retries succeed
///    with zero `SQLITE_BUSY` errors AND WAL readers remain non-blocking under
///    `BEGIN IMMEDIATE`.
#[tokio::test]
async fn hostile_filesystem_corrupt_header_readonly_file_and_external_lock_busy_retry() {
    let dir = tempfile::tempdir().unwrap();

    // --- 1. Corrupt non-SQLite file header ---
    let secret_dir = dir.path().join("secret_corrupt_subdir");
    fs::create_dir_all(&secret_dir).unwrap();
    let corrupt_path = secret_dir.join("broken_payload.db");
    fs::write(
        &corrupt_path,
        b"THIS_IS_NOT_A_VALID_SQLITE_3_DATABASE_HEADER_PAYLOAD_1234567890",
    )
    .unwrap();
    let corrupt_url = format!("sqlite://{}", corrupt_path.display());

    for (label, res) in [
        ("connect", SqliteBackend::connect(&corrupt_url).await),
        (
            "connect_read_only",
            SqliteBackend::connect_read_only(&corrupt_url).await,
        ),
    ] {
        let err = res.expect_err(&format!("{label} must fail closed on corrupt header"));
        let msg = err.to_string();
        assert!(
            !msg.contains("secret_corrupt_subdir") && !msg.contains("broken_payload.db"),
            "{label} leaked filesystem path in error: {msg}"
        );
    }

    // --- 2. Read-only (`0o444`) database file ---
    let ro_path = dir.path().join("readonly_fixture.db");
    let ro_url = format!("sqlite://{}", ro_path.display());
    let metric = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Metric").unwrap(),
        vec![
            text_field("name", vec![FieldModifier::Required]),
            int_field("score", vec![FieldModifier::Required]),
        ],
        vec![],
    )
    .unwrap();

    let first_metric_id: EntityId;
    {
        let writer = SqliteBackend::connect(&ro_url).await.unwrap();
        apply_schema_def(&writer, &metric).await;
        let mut first = None;
        for (name, score) in [("alpha", 10), ("beta", 20), ("gamma", 30), ("delta", 40)] {
            let row = writer
                .create(&Entity::new(
                    metric.name.clone(),
                    BTreeMap::from([
                        ("name".into(), DynamicValue::Text(name.into())),
                        ("score".into(), DynamicValue::Integer(score)),
                    ]),
                ))
                .await
                .unwrap();
            if first.is_none() {
                first = Some(row.id);
            }
        }
        first_metric_id = first.unwrap();

        // Close writer, then checkpoint & switch to DELETE mode outside a transaction
        // before freezing file permissions so SQLite needs no `-shm`/`-wal` sidecars
        // when opened read-only.
        writer.close().await;
        drop(writer);

        let switch = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&ro_path)
                    .create_if_missing(false)
                    .journal_mode(SqliteJournalMode::Delete),
            )
            .await
            .unwrap();
        let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE);")
            .fetch_one(&switch)
            .await
            .unwrap();
        assert_eq!(busy, 0);
        sqlx::query("PRAGMA journal_mode = DELETE;")
            .execute(&switch)
            .await
            .unwrap();
        close_raw_pool(&switch).await;
    }

    set_file_readonly(&ro_path, true);

    let ro = SqliteBackend::connect_read_only(&ro_url).await.unwrap();
    let schemas = ro.list_schema_metadata().await.unwrap();
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0].name, metric.name);

    let loaded = ro
        .load_schema_metadata(&metric.name)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.id, metric.id);

    let got = ro.get(&metric.name, &first_metric_id).await.unwrap();
    assert_eq!(got.field("name"), Some(&DynamicValue::Text("alpha".into())));

    let page = ro
        .query(
            &Query::new(metric.id.clone())
                .with_filter(Filter::gt(
                    FieldPath::single("score"),
                    DynamicValue::Integer(15),
                ))
                .with_sort(FieldPath::single("score"), SortOrder::Ascending)
                .with_total_count(true),
        )
        .await
        .unwrap();
    assert_eq!(page.total_count, Some(3));
    assert_eq!(page.entities.len(), 3);

    assert_eq!(ro.count(&Query::new(metric.id.clone())).await.unwrap(), 4);

    let agg = ro
        .aggregate(
            &AggregateQuery::new(metric.id.clone())
                .with_op(AggregateOp::Count)
                .with_op(AggregateOp::Sum {
                    field: FieldPath::single("score"),
                })
                .with_op(AggregateOp::Avg {
                    field: FieldPath::single("score"),
                }),
        )
        .await
        .unwrap();
    assert_eq!(
        agg.iter().map(|a| a.value).collect::<Vec<_>>(),
        vec![4.0, 100.0, 25.0]
    );

    let cedar = ro
        .query_cedar_compatible(
            &metric,
            &Query::new(metric.id.clone()).with_total_count(true),
            &CedarReadScope::Unrestricted,
        )
        .await
        .unwrap()
        .expect("read-only STRICT table must pass Cedar storage proof");
    assert_eq!(cedar.total_count, Some(4));

    // Read-only backend must reject every write/DDL operation cleanly.
    assert!(ro
        .create(&Entity::new(
            metric.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("blocked".into())),
                ("score".into(), DynamicValue::Integer(99)),
            ]),
        ))
        .await
        .is_err());
    assert!(ro.delete(&metric.name, &first_metric_id).await.is_err());
    assert!(ro.store_schema_metadata(&metric).await.is_err());
    ro.close().await;

    // If not running as root, a writable `connect()` on a `0o444` file must also fail cleanly.
    if std::env::var("USER").as_deref() != Ok("root") {
        let rw_err = SqliteBackend::connect(&ro_url)
            .await
            .expect_err("writable connect on 0o444 file must fail for non-root");
        assert!(
            !rw_err.to_string().contains("readonly_fixture.db"),
            "writable connect error on 0o444 leaked path: {rw_err}"
        );
    }

    // Restore permissions so TempDir cleanup always succeeds.
    set_file_readonly(&ro_path, false);

    // Also test a `0o444` WAL-mode file (writable parent dir for `-shm`, read-only `.db` file):
    // `connect_read_only` must read cleanly without attempting any write to the `.db` header.
    let ro_wal_path = dir.path().join("readonly_wal_fixture.db");
    let ro_wal_url = format!("sqlite://{}", ro_wal_path.display());
    {
        let writer = SqliteBackend::connect(&ro_wal_url).await.unwrap();
        apply_schema_def(&writer, &metric).await;
        writer
            .create(&Entity::new(
                metric.name.clone(),
                BTreeMap::from([
                    ("name".into(), DynamicValue::Text("wal-ro".into())),
                    ("score".into(), DynamicValue::Integer(55)),
                ]),
            ))
            .await
            .unwrap();
        writer.close().await;
    }
    set_file_readonly(&ro_wal_path, true);
    let ro_wal = SqliteBackend::connect_read_only(&ro_wal_url).await.unwrap();
    assert_eq!(
        ro_wal.count(&Query::new(metric.id.clone())).await.unwrap(),
        1
    );
    assert!(ro_wal
        .create(&Entity::new(
            metric.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("blocked".into())),
                ("score".into(), DynamicValue::Integer(1)),
            ]),
        ))
        .await
        .is_err());
    ro_wal.close().await;
    set_file_readonly(&ro_wal_path, false);

    // --- 3. External raw sqlx::SqlitePool lock contention & busy_timeout retry ---
    let lock_path = dir.path().join("external_lock.db");
    let lock_url = format!("sqlite://{}", lock_path.display());
    let backend = Arc::new(SqliteBackend::connect(&lock_url).await.unwrap());
    let lock_schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("LockItem").unwrap(),
        vec![text_field("label", vec![FieldModifier::Required])],
        vec![],
    )
    .unwrap();
    install_schema(&backend, &lock_schema).await;
    backend
        .create(&Entity::new(
            lock_schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("seed".into()))]),
        ))
        .await
        .unwrap();

    let ext_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&lock_path)
                .create_if_missing(false)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .unwrap();

    // 3a. External `BEGIN IMMEDIATE` held for 250ms:
    //     - WAL reader MUST finish non-blockingly while the lock is held.
    //     - `SqliteBackend::create` MUST wait via busy_timeout(5s) and succeed after release.
    let lock_acquired = Arc::new(Notify::new());
    let reader_finished = Arc::new(Notify::new());
    let hold_immediate = {
        let pool = ext_pool.clone();
        let acquired = lock_acquired.clone();
        let reader_done = reader_finished.clone();
        tokio::spawn(async move {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query("BEGIN IMMEDIATE;")
                .execute(&mut *conn)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO \"LockItem\" (\"id\", \"label\") VALUES ('ext_imm', 'from-ext-imm');",
            )
            .execute(&mut *conn)
            .await
            .unwrap();
            acquired.notify_waiters();
            // Hold write lock long enough to prove concurrent WAL reader doesn't wait,
            // AND concurrent backend writer hits SQLITE_BUSY and retries cleanly.
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _ = tokio::time::timeout(Duration::from_millis(500), reader_done.notified()).await;
            sqlx::query("COMMIT;").execute(&mut *conn).await.unwrap();
        })
    };

    lock_acquired.notified().await;

    let read_start = Instant::now();
    let read_res = backend
        .query(&Query::new(lock_schema.id.clone()).with_total_count(true))
        .await
        .unwrap();
    let read_elapsed = read_start.elapsed();
    reader_finished.notify_one();
    assert_eq!(
        read_res.total_count,
        Some(1),
        "WAL reader must see pre-commit snapshot while external BEGIN IMMEDIATE is open"
    );
    assert!(
        read_elapsed < Duration::from_millis(180),
        "WAL reader should not block on external BEGIN IMMEDIATE (took {read_elapsed:?})"
    );

    let write_start = Instant::now();
    let created_after_imm = backend
        .create(&Entity::new(
            lock_schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("after-imm".into()))]),
        ))
        .await
        .unwrap();
    let write_elapsed = write_start.elapsed();
    hold_immediate.await.unwrap();
    assert_eq!(
        created_after_imm.field("label"),
        Some(&DynamicValue::Text("after-imm".into()))
    );
    assert!(
        write_elapsed < Duration::from_secs(4),
        "writer took unexpectedly long after external lock release: {write_elapsed:?}"
    );

    // 3b. External `BEGIN EXCLUSIVE` held for 250ms: backend writer must retry via busy_timeout.
    let excl_acquired = Arc::new(Notify::new());
    let hold_exclusive = {
        let pool = ext_pool.clone();
        let acquired = excl_acquired.clone();
        tokio::spawn(async move {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query("BEGIN EXCLUSIVE;")
                .execute(&mut *conn)
                .await
                .unwrap();
            sqlx::query("INSERT INTO \"LockItem\" (\"id\", \"label\") VALUES ('ext_excl', 'from-ext-excl');")
                .execute(&mut *conn)
                .await
                .unwrap();
            acquired.notify_waiters();
            tokio::time::sleep(Duration::from_millis(250)).await;
            sqlx::query("COMMIT;").execute(&mut *conn).await.unwrap();
        })
    };

    excl_acquired.notified().await;
    backend
        .create(&Entity::new(
            lock_schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("after-excl".into()))]),
        ))
        .await
        .unwrap();
    hold_exclusive.await.unwrap();

    assert_eq!(
        backend
            .count(&Query::new(lock_schema.id.clone()))
            .await
            .unwrap(),
        5,
        "expected seed + 2 external inserts + 2 retried backend inserts"
    );
    assert_sqlite_healthy(&backend, "external lock stress").await;

    close_raw_pool(&ext_pool).await;
    backend.close().await;
}

/// Test 4: Complex relation & tenancy graph stress:
/// 1. 4-node diamond FK graph (`A -> B`, `A -> C`, `B -> D`, `C -> D`) applied
///    in reverse topological order + `finalize_schema_migrations`, live 12-step
///    shadow rebuilds on root `D` and intermediate `B` while referencing rows
///    exist, FK violation checks, and topological deletion.
/// 2. 4-level self-referential tree (`OrgNode.parent -> OrgNode`) with derived
///    inverse relation (`children` derived from `parent`), live 12-step rebuild,
///    and bottom-up deletion.
/// 3. Multi-tenant `Workspace` (`TenantKind::Root`) + `Project` (`TenantKind::Child`)
///    with per-tenant unique `slug`, user-defined indexed field literally named
///    `"tenant"` alongside system `"_tenant"`, live 12-step rebuild, and exact
///    per-tenant `query_cedar_compatible` totals.
#[tokio::test]
async fn diamond_fk_graph_self_referential_tree_inverse_relations_and_tenancy_stress() {
    let (_dir, backend) = wal_backend("graph_and_tenancy.db").await;

    // --- 1. Diamond FK graph (A -> B, A -> C, B -> D, C -> D) in reverse topological order ---
    let node_a = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("DiamondA").unwrap(),
        vec![
            text_field("label", vec![FieldModifier::Required]),
            rel_one("b", "DiamondB"),
            rel_one("c", "DiamondC"),
        ],
        vec![],
    )
    .unwrap();
    let node_b = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("DiamondB").unwrap(),
        vec![
            text_field("label", vec![FieldModifier::Required]),
            rel_one("d", "DiamondD"),
        ],
        vec![],
    )
    .unwrap();
    let node_c = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("DiamondC").unwrap(),
        vec![
            text_field("label", vec![FieldModifier::Required]),
            rel_one("d", "DiamondD"),
        ],
        vec![],
    )
    .unwrap();
    let node_d = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("DiamondD").unwrap(),
        vec![text_field("label", vec![FieldModifier::Required])],
        vec![],
    )
    .unwrap();

    // Reverse topological install order: A -> B -> C -> D, then finalize.
    for schema in [&node_a, &node_b, &node_c, &node_d] {
        install_schema(&backend, schema).await;
    }
    backend.finalize_schema_migrations().await.unwrap();

    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('DiamondA');",
            &[]
        )
        .await,
        2
    );
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('DiamondB');",
            &[]
        )
        .await,
        1
    );
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('DiamondC');",
            &[]
        )
        .await,
        1
    );

    let d1 = backend
        .create(&Entity::new(
            node_d.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("root-d".into()))]),
        ))
        .await
        .unwrap();
    let b1 = backend
        .create(&Entity::new(
            node_b.name.clone(),
            BTreeMap::from([
                ("label".into(), DynamicValue::Text("mid-b".into())),
                ("d".into(), DynamicValue::Ref(d1.id.clone())),
            ]),
        ))
        .await
        .unwrap();
    let c1 = backend
        .create(&Entity::new(
            node_c.name.clone(),
            BTreeMap::from([
                ("label".into(), DynamicValue::Text("mid-c".into())),
                ("d".into(), DynamicValue::Ref(d1.id.clone())),
            ]),
        ))
        .await
        .unwrap();
    let a1 = backend
        .create(&Entity::new(
            node_a.name.clone(),
            BTreeMap::from([
                ("label".into(), DynamicValue::Text("leaf-a".into())),
                ("b".into(), DynamicValue::Ref(b1.id.clone())),
                ("c".into(), DynamicValue::Ref(c1.id.clone())),
            ]),
        ))
        .await
        .unwrap();

    // Live 12-step shadow rebuild on root `DiamondD` while B and C actively reference `d1`.
    let mut node_d_v2 = node_d.clone();
    node_d_v2.fields[0].modifiers.push(FieldModifier::Unique);
    node_d_v2.fields.push(text_field(
        "tier",
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::String("gold".into()),
            },
        ],
    ));
    apply_schema_def(&backend, &node_d_v2).await;

    // Live 12-step shadow rebuild on intermediate `DiamondB` while A references `b1` and B references `d1`.
    let mut node_b_v2 = node_b.clone();
    node_b_v2.fields.push(int_field(
        "weight",
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::Integer(10),
            },
        ],
    ));
    apply_schema_def(&backend, &node_b_v2).await;

    assert_sqlite_healthy(&backend, "after diamond root+intermediate rebuilds").await;
    assert_eq!(
        backend
            .get(&node_d.name, &d1.id)
            .await
            .unwrap()
            .field("tier"),
        Some(&DynamicValue::Text("gold".into()))
    );
    assert_eq!(
        backend
            .get(&node_b.name, &b1.id)
            .await
            .unwrap()
            .field("weight"),
        Some(&DynamicValue::Integer(10))
    );

    // FKs must remain strictly enforced across both rebuilt tables.
    assert!(matches!(
        backend.delete(&node_d.name, &d1.id).await,
        Err(BackendError::ForeignKeyViolation { ref constraint, .. })
            if constraint == "fk_DiamondB_d" || constraint == "fk_DiamondC_d"
    ));
    assert!(matches!(
        backend.delete(&node_b.name, &b1.id).await,
        Err(BackendError::ForeignKeyViolation { ref constraint, .. }) if constraint == "fk_DiamondA_b"
    ));
    assert!(matches!(
        backend
            .create(&Entity::new(
                node_a.name.clone(),
                BTreeMap::from([
                    ("label".into(), DynamicValue::Text("bad-c".into())),
                    ("b".into(), DynamicValue::Ref(b1.id.clone())),
                    ("c".into(), DynamicValue::Ref(EntityId::new("missing_c"))),
                ]),
            ))
            .await,
        Err(BackendError::ForeignKeyViolation { ref constraint, .. }) if constraint == "fk_DiamondA_c"
    ));

    // Topological deletion succeeds cleanly once dependents are removed.
    backend.delete(&node_a.name, &a1.id).await.unwrap();
    backend.delete(&node_b.name, &b1.id).await.unwrap();
    backend.delete(&node_c.name, &c1.id).await.unwrap();
    backend.delete(&node_d.name, &d1.id).await.unwrap();

    // --- 2. 4-level self-referential tree + derived inverse relation ---
    let mut children_field = FieldDefinition::new(
        FieldName::new("children").unwrap(),
        FieldType::Relation {
            target: SchemaName::new("OrgNode").unwrap(),
            cardinality: Cardinality::Many,
        },
    );
    children_field.derived_from = Some(FieldName::new("parent").unwrap());
    let org_v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("OrgNode").unwrap(),
        vec![
            text_field("name", vec![FieldModifier::Required]),
            rel_one("parent", "OrgNode"),
            children_field,
        ],
        vec![],
    )
    .unwrap();
    apply_schema_def(&backend, &org_v1).await;
    backend.finalize_schema_migrations().await.unwrap();

    // Derived inverse `children` must have NO physical storage column.
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_table_info('OrgNode') WHERE name = 'children';",
            &[]
        )
        .await,
        0
    );
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('OrgNode') WHERE \"table\" = 'OrgNode' AND \"from\" = 'parent';",
            &[]
        )
        .await,
        1
    );

    let root = backend
        .create(&Entity::new(
            org_v1.name.clone(),
            BTreeMap::from([("name".into(), DynamicValue::Text("HQ".into()))]),
        ))
        .await
        .unwrap();
    let div = backend
        .create(&Entity::new(
            org_v1.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("Engineering".into())),
                ("parent".into(), DynamicValue::Ref(root.id.clone())),
            ]),
        ))
        .await
        .unwrap();
    let team = backend
        .create(&Entity::new(
            org_v1.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("Storage".into())),
                ("parent".into(), DynamicValue::Ref(div.id.clone())),
            ]),
        ))
        .await
        .unwrap();
    let leaf = backend
        .create(&Entity::new(
            org_v1.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("SQLite".into())),
                ("parent".into(), DynamicValue::Ref(team.id.clone())),
            ]),
        ))
        .await
        .unwrap();

    // Live 12-step shadow rebuild on self-referential tree while 4 levels exist,
    // including renaming `name` -> `title` + indexing `parent` + required default `depth`.
    let mut org_v2 = org_v1.clone();
    org_v2.fields[0].name = FieldName::new("title").unwrap();
    org_v2.fields[0]
        .annotations
        .push(schema_forge_core::types::FieldAnnotation::RenamedFrom {
            name: FieldName::new("name").unwrap(),
        });
    org_v2.fields[1].modifiers.push(FieldModifier::Indexed);
    org_v2.fields.push(int_field(
        "depth",
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::Integer(0),
            },
        ],
    ));
    apply_schema_def(&backend, &org_v2).await;
    assert_sqlite_healthy(&backend, "after OrgNode self-FK rebuild").await;
    assert_eq!(
        backend
            .get(&org_v2.name, &leaf.id)
            .await
            .unwrap()
            .field("title"),
        Some(&DynamicValue::Text("SQLite".into()))
    );
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_table_info('OrgNode') WHERE name = 'children';",
            &[]
        )
        .await,
        0,
        "derived inverse `children` must remain virtual after self-FK rebuild"
    );

    // Deleting non-leaf nodes must report self-referential `fk_OrgNode_parent`.
    for non_leaf in [&root.id, &div.id, &team.id] {
        let err = backend.delete(&org_v2.name, non_leaf).await;
        assert!(
            matches!(
                err,
                Err(BackendError::ForeignKeyViolation { ref constraint, .. })
                    if constraint == "fk_OrgNode_parent"
            ),
            "expected fk_OrgNode_parent when deleting non-leaf, got {err:?}"
        );
    }

    // Query direct children via the indexed `parent` relation column.
    let div_children = backend
        .query(&Query::new(org_v2.id.clone()).with_filter(Filter::eq(
            FieldPath::single("parent"),
            DynamicValue::Ref(div.id.clone()),
        )))
        .await
        .unwrap();
    assert_eq!(div_children.entities.len(), 1);
    assert_eq!(div_children.entities[0].id, team.id);

    // Bottom-up deletion succeeds cleanly.
    for id in [&leaf.id, &team.id, &div.id, &root.id] {
        backend.delete(&org_v2.name, id).await.unwrap();
    }

    // --- 3. Multi-tenant Workspace + Project with user field `tenant` & Cedar counts ---
    let workspace = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Workspace").unwrap(),
        vec![text_field("name", vec![FieldModifier::Required])],
        vec![Annotation::Tenant(TenantKind::Root)],
    )
    .unwrap();
    let project_v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Project").unwrap(),
        vec![
            text_field("slug", vec![FieldModifier::Required, FieldModifier::Unique]),
            // User-defined indexed field literally named "tenant" alongside system "_tenant"!
            text_field("tenant", vec![FieldModifier::Indexed]),
            text_field("title", vec![FieldModifier::Required]),
        ],
        vec![Annotation::Tenant(TenantKind::Child {
            parent: workspace.name.clone(),
        })],
    )
    .unwrap();

    apply_schema_def(&backend, &workspace).await;
    apply_schema_def(&backend, &project_v1).await;
    backend.finalize_schema_migrations().await.unwrap();

    let ws_alpha = backend
        .create(&Entity::new(
            workspace.name.clone(),
            BTreeMap::from([("name".into(), DynamicValue::Text("Alpha".into()))]),
        ))
        .await
        .unwrap();
    let ws_beta = backend
        .create(&Entity::new(
            workspace.name.clone(),
            BTreeMap::from([("name".into(), DynamicValue::Text("Beta".into()))]),
        ))
        .await
        .unwrap();

    // Same slug "core" across different tenants succeeds.
    let p_alpha_1 = backend
        .create(&Entity::new(
            project_v1.name.clone(),
            BTreeMap::from([
                (
                    "_tenant".into(),
                    DynamicValue::Text(ws_alpha.id.to_string()),
                ),
                ("slug".into(), DynamicValue::Text("core".into())),
                ("tenant".into(), DynamicValue::Text("alpha-custom".into())),
                ("title".into(), DynamicValue::Text("Alpha Core".into())),
            ]),
        ))
        .await
        .unwrap();
    backend
        .create(&Entity::new(
            project_v1.name.clone(),
            BTreeMap::from([
                (
                    "_tenant".into(),
                    DynamicValue::Text(ws_alpha.id.to_string()),
                ),
                ("slug".into(), DynamicValue::Text("edge".into())),
                ("tenant".into(), DynamicValue::Text("alpha-edge".into())),
                ("title".into(), DynamicValue::Text("Alpha Edge".into())),
            ]),
        ))
        .await
        .unwrap();
    let p_beta_1 = backend
        .create(&Entity::new(
            project_v1.name.clone(),
            BTreeMap::from([
                ("_tenant".into(), DynamicValue::Text(ws_beta.id.to_string())),
                ("slug".into(), DynamicValue::Text("core".into())),
                ("tenant".into(), DynamicValue::Text("beta-custom".into())),
                ("title".into(), DynamicValue::Text("Beta Core".into())),
            ]),
        ))
        .await
        .unwrap();

    // Duplicate (_tenant, slug) within the SAME tenant fails with UniqueViolation.
    assert!(matches!(
        backend
            .create(&Entity::new(
                project_v1.name.clone(),
                BTreeMap::from([
                    ("_tenant".into(), DynamicValue::Text(ws_alpha.id.to_string())),
                    ("slug".into(), DynamicValue::Text("core".into())),
                    ("tenant".into(), DynamicValue::Text("dup".into())),
                    ("title".into(), DynamicValue::Text("Dup".into())),
                ]),
            ))
            .await,
        Err(BackendError::UniqueViolation { ref field, .. }) if field == "slug"
    ));

    // Live 12-step shadow rebuild on tenanted `Project` (add required `priority` + index `title`).
    let mut project_v2 = project_v1.clone();
    project_v2.fields[2].modifiers.push(FieldModifier::Indexed);
    project_v2.fields.push(int_field(
        "priority",
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::Integer(1),
            },
        ],
    ));
    apply_schema_def(&backend, &project_v2).await;

    // Both system `idx_Project__tenant` and user `idx_Project_tenant` must coexist after rebuild!
    for idx_name in [
        "idx_Project__tenant",
        "idx_Project_tenant",
        "idx_Project_title",
        "uq_Project_slug",
    ] {
        assert_eq!(
            scalar_i64(
                &backend,
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = ?1;",
                &[idx_name],
            )
            .await,
            1,
            "index {idx_name} missing after tenanted rebuild"
        );
    }

    // Per-tenant composite unique `(_tenant, slug)` must still hold after rebuild.
    assert!(matches!(
        backend
            .create(&Entity::new(
                project_v2.name.clone(),
                BTreeMap::from([
                    ("_tenant".into(), DynamicValue::Text(ws_beta.id.to_string())),
                    ("slug".into(), DynamicValue::Text("core".into())),
                    ("tenant".into(), DynamicValue::Text("beta-dup".into())),
                    ("title".into(), DynamicValue::Text("Beta Dup".into())),
                ]),
            ))
            .await,
        Err(BackendError::UniqueViolation { .. })
    ));
    // Rebuilt user `tenant` column + backfilled `priority` survived intact.
    let alpha_check = backend.get(&project_v2.name, &p_alpha_1.id).await.unwrap();
    assert_eq!(
        alpha_check.field("tenant"),
        Some(&DynamicValue::Text("alpha-custom".into()))
    );
    assert_eq!(
        alpha_check.field("priority"),
        Some(&DynamicValue::Integer(1))
    );
    let beta_check = backend.get(&project_v2.name, &p_beta_1.id).await.unwrap();
    assert_eq!(
        beta_check.field("tenant"),
        Some(&DynamicValue::Text("beta-custom".into()))
    );

    // Cedar read pushdown must certify the rebuilt tenanted table and return exact per-tenant counts.
    let alpha_cedar = backend
        .query_cedar_compatible(
            &project_v2,
            &Query::new(project_v2.id.clone()).with_total_count(true),
            &CedarReadScope::TenantMembers(vec![ws_alpha.id.to_string()]),
        )
        .await
        .unwrap()
        .expect("rebuilt tenanted Project must pass Cedar storage certification");
    assert_eq!(alpha_cedar.total_count, Some(2));
    assert_eq!(alpha_cedar.entities.len(), 2);

    let beta_cedar = backend
        .query_cedar_compatible(
            &project_v2,
            &Query::new(project_v2.id.clone()).with_total_count(true),
            &CedarReadScope::TenantMembers(vec![ws_beta.id.to_string()]),
        )
        .await
        .unwrap()
        .expect("rebuilt tenanted Project must pass Cedar storage certification");
    assert_eq!(beta_cedar.total_count, Some(1));
    assert_eq!(beta_cedar.entities.len(), 1);
    assert_eq!(beta_cedar.entities[0].id, p_beta_1.id);

    assert_sqlite_healthy(&backend, "final graph & tenancy stress").await;
    backend.close().await;
}
