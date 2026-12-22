//! Migration parity, cyclic/deferred FK reconciliation, legacy FK repair,
//! coalesced 12-step shadow rebuilds, and tenancy transition safeguards on SQLite.
//!
//! Mirrors `crates/schema-forge-postgres/tests/migration_safety.rs` un-ignored.

mod support;

use std::collections::BTreeMap;

use schema_forge_backend::{BackendError, Entity, EntityStore, SchemaBackend};
use schema_forge_core::migration::{DiffEngine, MigrationStep};
use schema_forge_core::types::{
    Annotation, Cardinality, DefaultValue, DynamicValue, EntityId, EnumVariants, FieldAnnotation,
    FieldDefinition, FieldModifier, FieldName, FieldType, SchemaDefinition, SchemaId, SchemaName,
    TenantKind, TextConstraints,
};
use schema_forge_sqlite::{sqlx, SqliteBackend};
use support::{exec_raw, scalar_i64, scalar_string, wal_backend};

fn definition(name: &str, relation: Option<(&str, &str)>) -> SchemaDefinition {
    let mut fields = vec![FieldDefinition::new(
        FieldName::new("label").unwrap(),
        FieldType::Text(TextConstraints::unconstrained()),
    )];
    if let Some((field, target)) = relation {
        fields.push(FieldDefinition::new(
            FieldName::new(field).unwrap(),
            FieldType::Relation {
                target: SchemaName::new(target).unwrap(),
                cardinality: Cardinality::One,
            },
        ));
    }
    SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new(name).unwrap(),
        fields,
        vec![],
    )
    .unwrap()
}

async fn apply(backend: &SqliteBackend, definition: &SchemaDefinition) {
    let old = backend
        .load_schema_metadata(&definition.name)
        .await
        .unwrap();
    let plan = old.as_ref().map_or_else(
        || DiffEngine::create_new(definition),
        |old| DiffEngine::diff(old, definition),
    );
    backend
        .apply_migration(&definition.name, &plan.steps)
        .await
        .unwrap();
    backend.store_schema_metadata(definition).await.unwrap();
}

async fn rebuild_raw(backend: &SqliteBackend, stmts: &[&str]) {
    let mut rtx = backend.engine().begin_rebuild().await.unwrap();
    for stmt in stmts {
        sqlx::query(stmt).execute(&mut *rtx).await.unwrap();
    }
    rtx.commit().await.unwrap();
}

#[tokio::test]
async fn relations_have_consistent_integrity_and_legacy_constraints_are_repaired() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}",
        dir.path().join("migration_safety.db").display()
    );
    let backend = SqliteBackend::connect(&url).await.unwrap();

    defaults_populate_existing_rows_before_required_constraints(&backend).await;
    inverse_transitions_drop_and_recreate_storage(&backend).await;
    atomic_schema_failure_preserves_data_and_metadata(&backend).await;

    // Pet precedes Owner, and both reference each other (cyclic FKs).
    let mut pet = definition("Pet", Some(("owner", "Owner")));
    pet.fields[0].modifiers.push(FieldModifier::Unique);
    let owner = definition("Owner", Some(("pet", "Pet")));
    apply(&backend, &pet).await;
    assert!(matches!(
        backend.finalize_schema_migrations().await,
        Err(BackendError::MigrationFailed { .. })
    ));
    apply(&backend, &owner).await;
    backend.finalize_schema_migrations().await.unwrap();

    let owner_row = backend
        .create(&Entity::new(
            owner.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("owner".into()))]),
        ))
        .await
        .unwrap();
    let pet_row = backend
        .create(&Entity::new(
            pet.name.clone(),
            BTreeMap::from([
                ("owner".into(), DynamicValue::Ref(owner_row.id.clone())),
                ("label".into(), DynamicValue::Text("kept".into())),
            ]),
        ))
        .await
        .unwrap();

    let deletion = backend.delete(&owner.name, &owner_row.id).await;
    assert!(
        matches!(deletion, Err(BackendError::ForeignKeyViolation { ref constraint, .. }) if !constraint.is_empty()),
        "unexpected deletion outcome: {deletion:?}"
    );
    let missing = Entity::new(
        pet.name.clone(),
        BTreeMap::from([("owner".into(), DynamicValue::Ref(EntityId::new("owner")))]),
    );
    assert!(matches!(
        backend.create(&missing).await,
        Err(BackendError::ForeignKeyViolation { ref constraint, .. }) if !constraint.is_empty()
    ));
    assert!(matches!(
        backend
            .update(&Entity::with_id(
                pet_row.id.clone(),
                pet.name.clone(),
                BTreeMap::new()
            ))
            .await,
        Err(BackendError::ValidationFailed { .. })
    ));

    // A later added relation gets identical integrity behavior.
    let mut changed = pet.clone();
    changed.fields.push(FieldDefinition::new(
        FieldName::new("vet").unwrap(),
        FieldType::Relation {
            target: owner.name.clone(),
            cardinality: Cardinality::One,
        },
    ));
    apply(&backend, &changed).await;
    let patch = Entity::with_id(
        pet_row.id.clone(),
        pet.name.clone(),
        BTreeMap::from([("vet".into(), DynamicValue::Ref(EntityId::new("owner")))]),
    );
    assert!(matches!(
        backend.update(&patch).await,
        Err(BackendError::ForeignKeyViolation { .. })
    ));

    // Simulate a legacy table missing its FK constraints, reconnect, and repair.
    rebuild_raw(
        &backend,
        &[
            "CREATE TABLE \"__legacy_Pet\" (\"id\" TEXT PRIMARY KEY NOT NULL, \"label\" TEXT, \"owner\" TEXT, \"vet\" TEXT) STRICT;",
            "INSERT INTO \"__legacy_Pet\" (id, label, owner, vet) SELECT id, label, owner, vet FROM \"Pet\";",
            "DROP TABLE \"Pet\";",
            "ALTER TABLE \"__legacy_Pet\" RENAME TO \"Pet\";",
            "CREATE UNIQUE INDEX \"uq_Pet_label\" ON \"Pet\" (\"label\");",
        ],
    )
    .await;

    let repaired = SqliteBackend::connect(&url).await.unwrap();
    repaired.finalize_schema_migrations().await.unwrap();
    assert!(matches!(
        repaired.delete(&owner.name, &owner_row.id).await,
        Err(BackendError::ForeignKeyViolation { .. })
    ));

    // Reconciliation is idempotent and leaves exactly 2 FKs on Pet.
    apply(&repaired, &changed).await;
    assert_eq!(
        scalar_i64(
            &repaired,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('Pet');",
            &[]
        )
        .await,
        2
    );

    // Renaming a populated unique field preserves values and renames uq_Pet_title.
    let mut renamed = changed.clone();
    renamed.fields[0].name = FieldName::new("title").unwrap();
    renamed.fields[0]
        .annotations
        .push(FieldAnnotation::RenamedFrom {
            name: FieldName::new("label").unwrap(),
        });
    apply(&repaired, &renamed).await;
    assert_eq!(
        scalar_string(
            &repaired,
            "SELECT title FROM \"Pet\" WHERE id = ?1",
            &[pet_row.id.as_str()]
        )
        .await,
        "kept"
    );
    assert_eq!(
        scalar_i64(
            &repaired,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = 'uq_Pet_title';",
            &[]
        )
        .await,
        1
    );

    // Removing unique modifier drops the unique index cleanly.
    let mut without_unique = renamed.clone();
    without_unique.fields[0].modifiers.clear();
    apply(&repaired, &without_unique).await;
    assert_eq!(
        scalar_i64(
            &repaired,
            "SELECT COUNT(*) FROM pragma_index_list('Pet') WHERE \"unique\" = 1 AND origin = 'c';",
            &[]
        )
        .await,
        0
    );

    // Renamed enum renames its CHECK constraint so later widening allows new variants.
    let mut enum_schema = definition("EnumProbe", None);
    enum_schema.fields[0].field_type =
        FieldType::Enum(EnumVariants::new(vec!["old".into()]).unwrap());
    apply(&repaired, &enum_schema).await;
    let enum_row = repaired
        .create(&Entity::new(
            enum_schema.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Enum("old".into()))]),
        ))
        .await
        .unwrap();
    let mut renamed_enum = enum_schema.clone();
    renamed_enum.fields[0].name = FieldName::new("status").unwrap();
    renamed_enum.fields[0]
        .annotations
        .push(FieldAnnotation::RenamedFrom {
            name: FieldName::new("label").unwrap(),
        });
    apply(&repaired, &renamed_enum).await;
    renamed_enum.fields[0].field_type =
        FieldType::Enum(EnumVariants::new(vec!["old".into(), "new".into()]).unwrap());
    apply(&repaired, &renamed_enum).await;
    let updated = repaired
        .update(&Entity::with_id(
            enum_row.id,
            renamed_enum.name,
            BTreeMap::from([("status".into(), DynamicValue::Enum("new".into()))]),
        ))
        .await
        .unwrap();
    assert_eq!(
        updated.fields.get("status"),
        Some(&DynamicValue::Enum("new".into()))
    );

    exercise_manual_tenancy(&repaired).await;

    // Legacy orphan value in a specific FK column ('vet') must fail finalize visibly naming 'vet'.
    rebuild_raw(
        &repaired,
        &[
            "CREATE TABLE \"__orphan_Pet\" (\"id\" TEXT PRIMARY KEY NOT NULL, \"title\" TEXT, \"owner\" TEXT, \"vet\" TEXT) STRICT;",
            "INSERT INTO \"__orphan_Pet\" (id, title, owner, vet) SELECT id, title, owner, 'orphan_vet' FROM \"Pet\";",
            "DROP TABLE \"Pet\";",
            "ALTER TABLE \"__orphan_Pet\" RENAME TO \"Pet\";",
        ],
    )
    .await;
    let err = repaired.finalize_schema_migrations().await.unwrap_err();
    match err {
        BackendError::MigrationFailed { step, reason } => {
            assert!(
                step.contains("vet") || reason.contains("vet"),
                "expected exact offending FK column 'vet' in error: step={step} reason={reason}"
            );
        }
        other => panic!("expected MigrationFailed on orphan FK, got {other:?}"),
    }

    repaired.close().await;
    backend.close().await;
}

async fn exercise_manual_tenancy(backend: &SqliteBackend) {
    let mut root = definition("TenantOrg", None);
    root.annotations.push(Annotation::Tenant(TenantKind::Root));
    apply(backend, &root).await;
    let tenant = backend
        .create(&Entity::new(
            root.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("first".into()))]),
        ))
        .await
        .unwrap();

    let mut old = definition("TenantContact", None);
    old.fields[0].modifiers.push(FieldModifier::Unique);
    apply(backend, &old).await;
    let original = backend
        .create(&Entity::new(
            old.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("retained".into()))]),
        ))
        .await
        .unwrap();

    let mut child = old.clone();
    child
        .annotations
        .push(Annotation::Tenant(TenantKind::Child {
            parent: root.name.clone(),
        }));
    assert!(DiffEngine::plan_update(&old, &child).is_err());
    assert!(backend.store_schema_metadata(&child).await.is_err());
    assert_eq!(
        scalar_i64(
            backend,
            "SELECT COUNT(*) FROM pragma_table_info('TenantContact') WHERE name = '_tenant';",
            &[]
        )
        .await,
        0
    );

    let mut tx = backend.engine().begin_write().await.unwrap();
    for stmt in [
        "ALTER TABLE \"TenantContact\" ADD COLUMN \"_tenant\" TEXT;",
        "DROP INDEX \"uq_TenantContact_label\";",
        "CREATE INDEX \"idx_TenantContact__tenant\" ON \"TenantContact\" (\"_tenant\");",
        "CREATE UNIQUE INDEX \"uq_TenantContact_label\" ON \"TenantContact\" (\"_tenant\", \"label\");",
    ] {
        sqlx::query(stmt).execute(&mut *tx).await.unwrap();
    }
    sqlx::query("UPDATE \"TenantContact\" SET \"_tenant\" = ?1")
        .bind(tenant.id.as_str())
        .execute(&mut *tx)
        .await
        .unwrap();
    let invalid: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM \"TenantContact\" c LEFT JOIN \"TenantOrg\" o ON c.\"_tenant\" = o.id \
         WHERE c.\"_tenant\" IS NULL OR o.id IS NULL;",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(invalid, 0);
    let updated = sqlx::query(
        "UPDATE \"_schema_metadata\" SET definition = ?1 WHERE name = 'TenantContact';",
    )
    .bind(serde_json::to_string(&child).unwrap())
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    tx.commit().await.unwrap();

    backend.store_schema_metadata(&child).await.unwrap();
    let stored = backend
        .load_schema_metadata(&child.name)
        .await
        .unwrap()
        .unwrap();
    assert!(DiffEngine::plan_update(&stored, &child).unwrap().is_empty());
    assert_eq!(
        backend
            .get(&child.name, &original.id)
            .await
            .unwrap()
            .fields
            .get("label"),
        Some(&DynamicValue::Text("retained".into()))
    );

    let other = backend
        .create(&Entity::new(
            root.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("second".into()))]),
        ))
        .await
        .unwrap();
    backend
        .create(&Entity::new(
            child.name.clone(),
            BTreeMap::from([
                ("label".into(), DynamicValue::Text("retained".into())),
                ("_tenant".into(), DynamicValue::Text(other.id.to_string())),
            ]),
        ))
        .await
        .unwrap();
    let duplicate = Entity::new(
        child.name.clone(),
        BTreeMap::from([
            ("label".into(), DynamicValue::Text("retained".into())),
            ("_tenant".into(), DynamicValue::Text(tenant.id.to_string())),
        ]),
    );
    assert!(matches!(
        backend.create(&duplicate).await,
        Err(BackendError::UniqueViolation { ref field, .. }) if field == "label"
    ));

    let mut tx = backend.engine().begin_write().await.unwrap();
    sqlx::query("DROP INDEX \"uq_TenantContact_label\";")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(sqlx::query(
        "CREATE UNIQUE INDEX \"uq_TenantContact_label\" ON \"TenantContact\" (\"label\");"
    )
    .execute(&mut *tx)
    .await
    .is_err());
    tx.rollback().await.unwrap();
    assert!(matches!(
        backend.create(&duplicate).await,
        Err(BackendError::UniqueViolation { .. })
    ));
}

async fn atomic_schema_failure_preserves_data_and_metadata(backend: &SqliteBackend) {
    let original = definition("AtomicSchema", None);
    backend
        .apply_schema_change(
            &original.name,
            &DiffEngine::create_new(&original).steps,
            Some(&original),
        )
        .await
        .unwrap();
    let row = Entity {
        id: EntityId::new("atomic"),
        schema: original.name.clone(),
        fields: BTreeMap::from([("label".into(), DynamicValue::Text("retained".into()))]),
    };
    backend.create(&row).await.unwrap();

    let mut proposed = definition("AtomicSchema", Some(("owner", "AbsentAtomicOwner")));
    proposed.id = original.id.clone();
    proposed.fields.remove(0);
    let plan = DiffEngine::plan_update(&original, &proposed).unwrap();
    assert!(backend
        .apply_schema_change(&original.name, &plan.steps, Some(&proposed))
        .await
        .is_err());
    assert_eq!(
        backend.load_schema_metadata(&original.name).await.unwrap(),
        Some(original.clone())
    );
    assert_eq!(backend.get(&original.name, &row.id).await.unwrap(), row);

    backend
        .apply_schema_change(&original.name, &[], None)
        .await
        .unwrap();
    assert!(backend
        .load_schema_metadata(&original.name)
        .await
        .unwrap()
        .is_none());
}

async fn defaults_populate_existing_rows_before_required_constraints(backend: &SqliteBackend) {
    let original = definition("DefaultMigration", None);
    backend
        .apply_schema_change(
            &original.name,
            &DiffEngine::create_new(&original).steps,
            Some(&original),
        )
        .await
        .unwrap();
    let row = backend
        .create(&Entity::new(
            original.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("kept".into()))]),
        ))
        .await
        .unwrap();

    let mut proposed = original.clone();
    for (name, required) in [("required_status", true), ("optional_status", false)] {
        let mut field = FieldDefinition::new(
            FieldName::new(name).unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        );
        field.modifiers.push(FieldModifier::Default {
            value: DefaultValue::String("draft".into()),
        });
        if required {
            field.modifiers.push(FieldModifier::Required);
        }
        proposed.fields.push(field);
    }
    let plan = DiffEngine::plan_update(&original, &proposed).unwrap();
    backend
        .apply_schema_change(&original.name, &plan.steps, Some(&proposed))
        .await
        .unwrap();

    let read = backend.get(&original.name, &row.id).await.unwrap();
    assert_eq!(
        read.fields["required_status"],
        DynamicValue::Text("draft".into())
    );
    assert_eq!(
        read.fields["optional_status"],
        DynamicValue::Text("draft".into())
    );

    exec_raw(
        backend,
        "UPDATE \"DefaultMigration\" SET optional_status = NULL;",
    )
    .await;
    let kept = backend
        .create(&Entity::new(
            original.name.clone(),
            BTreeMap::from([
                ("label".into(), DynamicValue::Text("other".into())),
                ("required_status".into(), DynamicValue::Text("live".into())),
                ("optional_status".into(), DynamicValue::Text("live".into())),
            ]),
        ))
        .await
        .unwrap();

    let before = proposed.clone();
    proposed.fields[2].modifiers.push(FieldModifier::Required);
    let plan = DiffEngine::plan_update(&before, &proposed).unwrap();
    backend
        .apply_schema_change(&original.name, &plan.steps, Some(&proposed))
        .await
        .unwrap();
    assert_eq!(
        backend.get(&original.name, &row.id).await.unwrap().fields["optional_status"],
        DynamicValue::Text("draft".into())
    );
    assert_eq!(
        backend.get(&original.name, &kept.id).await.unwrap().fields["optional_status"],
        DynamicValue::Text("live".into())
    );
    assert!(backend
        .engine()
        .execute_raw_write_sql("UPDATE \"DefaultMigration\" SET optional_status = NULL;")
        .await
        .is_err());
}

async fn inverse_transitions_drop_and_recreate_storage(backend: &SqliteBackend) {
    let mut person = definition("InversePerson", None);
    let mut team = definition("InverseTeam", None);
    team.fields.push(FieldDefinition::new(
        FieldName::new("members").unwrap(),
        FieldType::Relation {
            target: person.name.clone(),
            cardinality: Cardinality::Many,
        },
    ));
    for schema in [&person, &team] {
        backend
            .apply_schema_change(
                &schema.name,
                &DiffEngine::create_new(schema).steps,
                Some(schema),
            )
            .await
            .unwrap();
    }
    exec_raw(
        backend,
        "INSERT INTO \"InverseTeam\" (id, members) VALUES ('team_saved', '[\"person_saved\"]');",
    )
    .await;

    let old_person = person.clone();
    person.fields.push(FieldDefinition::new(
        FieldName::new("team").unwrap(),
        FieldType::Relation {
            target: team.name.clone(),
            cardinality: Cardinality::One,
        },
    ));
    backend
        .apply_schema_change(
            &person.name,
            &DiffEngine::plan_update(&old_person, &person).unwrap().steps,
            Some(&person),
        )
        .await
        .unwrap();

    let stored_team = team.clone();
    team.fields[1].derived_from = Some(FieldName::new("team").unwrap());
    let plan = DiffEngine::plan_update(&stored_team, &team).unwrap();
    assert!(plan.has_destructive_steps());
    backend
        .apply_schema_change(&team.name, &plan.steps, Some(&team))
        .await
        .unwrap();
    assert_eq!(
        scalar_i64(
            backend,
            "SELECT COUNT(*) FROM pragma_table_info('InverseTeam') WHERE name = 'members';",
            &[]
        )
        .await,
        0
    );

    backend
        .apply_schema_change(
            &person.name,
            &DiffEngine::plan_update(&person, &old_person).unwrap().steps,
            Some(&old_person),
        )
        .await
        .unwrap();
    let plan = DiffEngine::plan_update(&team, &stored_team).unwrap();
    assert!(plan.has_destructive_steps());
    backend
        .apply_schema_change(&team.name, &plan.steps, Some(&stored_team))
        .await
        .unwrap();

    let mut rtx = backend.engine().begin_read().await.unwrap();
    let old_ids: Option<String> =
        sqlx::query_scalar("SELECT members FROM \"InverseTeam\" WHERE id = 'team_saved';")
            .fetch_one(&mut *rtx)
            .await
            .unwrap();
    assert_eq!(
        old_ids, None,
        "returning to stored semantics must not resurrect discarded IDs"
    );
    rtx.commit().await.unwrap();
}

#[tokio::test]
async fn coalesced_multi_step_rebuild_preserves_triggers_and_rolls_back_on_required_failure() {
    let backend = SqliteBackend::connect_in_memory().await.unwrap();
    let old = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Coalesced").unwrap(),
        vec![FieldDefinition::with_modifiers(
            FieldName::new("phase").unwrap(),
            FieldType::Enum(EnumVariants::new(vec!["draft".into(), "live".into()]).unwrap()),
            vec![
                FieldModifier::Unique,
                FieldModifier::Indexed,
                FieldModifier::Default {
                    value: DefaultValue::String("draft".into()),
                },
            ],
        )],
        vec![],
    )
    .unwrap();
    backend
        .apply_schema_change(&old.name, &DiffEngine::create_new(&old).steps, Some(&old))
        .await
        .unwrap();
    exec_raw(
        &backend,
        "CREATE TRIGGER guard_coalesced BEFORE INSERT ON \"Coalesced\" \
         WHEN NEW.id = 'forbidden' \
         BEGIN SELECT RAISE(ABORT, 'trigger preserved'); END;",
    )
    .await;

    let draft_row = backend
        .create(&Entity::new(
            old.name.clone(),
            BTreeMap::from([("phase".into(), DynamicValue::Enum("draft".into()))]),
        ))
        .await
        .unwrap();
    let live_row = backend
        .create(&Entity::new(
            old.name.clone(),
            BTreeMap::from([("phase".into(), DynamicValue::Enum("live".into()))]),
        ))
        .await
        .unwrap();

    // Narrowing a REQUIRED enum when an active row holds the removed variant must fail & roll back.
    let mut bad_next = old.clone();
    bad_next.fields[0].name = FieldName::new("state").unwrap();
    bad_next.fields[0]
        .annotations
        .push(FieldAnnotation::RenamedFrom {
            name: FieldName::new("phase").unwrap(),
        });
    bad_next.fields[0].field_type =
        FieldType::Enum(EnumVariants::new(vec!["live".into(), "archived".into()]).unwrap());
    bad_next.fields[0].modifiers = vec![
        FieldModifier::Required,
        FieldModifier::Unique,
        FieldModifier::Indexed,
        FieldModifier::Default {
            value: DefaultValue::String("live".into()),
        },
    ];
    assert!(backend
        .apply_schema_change(
            &old.name,
            &DiffEngine::diff(&old, &bad_next).steps,
            Some(&bad_next)
        )
        .await
        .is_err());
    assert_eq!(
        backend.load_schema_metadata(&old.name).await.unwrap(),
        Some(old.clone())
    );
    assert_eq!(
        backend
            .get(&old.name, &draft_row.id)
            .await
            .unwrap()
            .field("phase"),
        Some(&DynamicValue::Enum("draft".into()))
    );

    // Same coalesced rename + enum narrowing + default change WITHOUT required succeeds.
    let mut ok_next = bad_next.clone();
    ok_next.fields[0]
        .modifiers
        .retain(|m| !matches!(m, FieldModifier::Required));
    backend
        .apply_schema_change(
            &old.name,
            &DiffEngine::diff(&old, &ok_next).steps,
            Some(&ok_next),
        )
        .await
        .unwrap();

    assert_eq!(
        backend
            .get(&old.name, &draft_row.id)
            .await
            .unwrap()
            .field("state"),
        Some(&DynamicValue::Null)
    );
    assert_eq!(
        backend
            .get(&old.name, &live_row.id)
            .await
            .unwrap()
            .field("state"),
        Some(&DynamicValue::Enum("live".into()))
    );

    for (obj_type, obj_name) in [
        ("index", "idx_Coalesced_state"),
        ("index", "uq_Coalesced_state"),
        ("trigger", "guard_coalesced"),
    ] {
        assert_eq!(
            scalar_i64(
                &backend,
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = ?1 AND name = ?2;",
                &[obj_type, obj_name],
            )
            .await,
            1,
            "expected {obj_type} '{obj_name}' after rebuild"
        );
    }
    backend.close().await;
}

#[tokio::test]
async fn back_to_back_standalone_apply_migration_preserves_in_place_constraints_across_rebuild() {
    let (_dir, backend) = wal_backend("standalone.db").await;
    let initial = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Standalone").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("code").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("tag").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("obsolete").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
        ],
        vec![],
    )
    .unwrap();
    apply(&backend, &initial).await;

    backend
        .create(&Entity::new(
            initial.name.clone(),
            BTreeMap::from([
                ("code".into(), DynamicValue::Text("A1".into())),
                ("tag".into(), DynamicValue::Text("alpha".into())),
                ("obsolete".into(), DynamicValue::Text("drop-me".into())),
            ]),
        ))
        .await
        .unwrap();

    // 1. Pure in-place index + unique without updating `_schema_metadata`.
    backend
        .apply_migration(
            &initial.name,
            &[
                MigrationStep::AddIndex {
                    field: FieldName::new("tag").unwrap(),
                },
                MigrationStep::AddUnique {
                    field: FieldName::new("code").unwrap(),
                    per_tenant: false,
                },
            ],
        )
        .await
        .unwrap();

    // 2. Rebuild adding NOT NULL must preserve live in-place indexes from step 1.
    backend
        .apply_migration(
            &initial.name,
            &[MigrationStep::AddRequired {
                field: FieldName::new("code").unwrap(),
            }],
        )
        .await
        .unwrap();

    // 3. Rebuild dropping a column while metadata lags must preserve NOT NULL + both indexes.
    backend
        .apply_migration(
            &initial.name,
            &[MigrationStep::RemoveField {
                name: FieldName::new("obsolete").unwrap(),
            }],
        )
        .await
        .unwrap();

    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT \"notnull\" FROM pragma_table_info('Standalone') WHERE name = 'code';",
            &[]
        )
        .await,
        1
    );
    for index_name in ["idx_Standalone_tag", "uq_Standalone_code"] {
        assert_eq!(
            scalar_i64(
                &backend,
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = ?1;",
                &[index_name],
            )
            .await,
            1,
            "index '{index_name}' must survive rebuild"
        );
    }

    assert!(matches!(
        backend
            .create(&Entity::new(
                initial.name.clone(),
                BTreeMap::from([("code".into(), DynamicValue::Text("A1".into()))]),
            ))
            .await,
        Err(BackendError::UniqueViolation { .. })
    ));
    assert!(matches!(
        backend
            .create(&Entity::new(
                initial.name.clone(),
                BTreeMap::from([("tag".into(), DynamicValue::Text("missing-code".into()))]),
            ))
            .await,
        Err(BackendError::RequiredFieldMissing { .. })
    ));

    backend.close().await;
}

#[tokio::test]
async fn self_referential_fk_rebuild_and_drop_schema_dangling_fk_cleanup() {
    let (_dir, backend) = wal_backend("self_fk.db").await;
    let mut category = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Category").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("name").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("status").unwrap(),
                FieldType::Enum(EnumVariants::new(vec!["draft".into(), "active".into()]).unwrap()),
            ),
            FieldDefinition::new(
                FieldName::new("parent").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("Category").unwrap(),
                    cardinality: Cardinality::One,
                },
            ),
        ],
        vec![],
    )
    .unwrap();
    apply(&backend, &category).await;

    let root = backend
        .create(&Entity::new(
            category.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("root".into())),
                ("status".into(), DynamicValue::Enum("active".into())),
            ]),
        ))
        .await
        .unwrap();
    let child = backend
        .create(&Entity::new(
            category.name.clone(),
            BTreeMap::from([
                ("name".into(), DynamicValue::Text("child".into())),
                ("status".into(), DynamicValue::Enum("draft".into())),
                ("parent".into(), DynamicValue::Ref(root.id.clone())),
            ]),
        ))
        .await
        .unwrap();

    // 12-step rebuild on self-referential table (narrow enum + add required defaulted column).
    let old = category.clone();
    category.fields[1].field_type =
        FieldType::Enum(EnumVariants::new(vec!["active".into(), "archived".into()]).unwrap());
    category.fields.push(FieldDefinition::with_modifiers(
        FieldName::new("tier").unwrap(),
        FieldType::Text(TextConstraints::with_max_length(16)),
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::String("standard".into()),
            },
        ],
    ));
    backend
        .apply_schema_change(
            &category.name,
            &DiffEngine::diff(&old, &category).steps,
            Some(&category),
        )
        .await
        .unwrap();

    let loaded_child = backend.get(&category.name, &child.id).await.unwrap();
    assert_eq!(
        loaded_child.field("parent"),
        Some(&DynamicValue::Ref(root.id.clone()))
    );
    assert_eq!(loaded_child.field("status"), Some(&DynamicValue::Null));
    assert_eq!(
        loaded_child.field("tier"),
        Some(&DynamicValue::Text("standard".into()))
    );

    assert!(matches!(
        backend.delete(&category.name, &root.id).await,
        Err(BackendError::ForeignKeyViolation { .. })
    ));
    assert!(matches!(
        backend
            .create(&Entity::new(
                category.name.clone(),
                BTreeMap::from([
                    ("name".into(), DynamicValue::Text("orphan".into())),
                    ("tier".into(), DynamicValue::Text("standard".into())),
                    (
                        "parent".into(),
                        DynamicValue::Ref(EntityId::new("category"))
                    ),
                ]),
            ))
            .await,
        Err(BackendError::ForeignKeyViolation { .. })
    ));

    backend.delete(&category.name, &child.id).await.unwrap();
    backend.delete(&category.name, &root.id).await.unwrap();

    // DropSchema with live referencing rows fails closed; after clearing rows & stale
    // metadata, finalize_schema_migrations cleans up any dangling physical FK cleanly.
    let target = definition("DropTarget", None);
    let holder = definition("DropHolder", Some(("target", "DropTarget")));
    apply(&backend, &target).await;
    apply(&backend, &holder).await;
    let t_row = backend
        .create(&Entity::new(
            target.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("t".into()))]),
        ))
        .await
        .unwrap();
    let h_row = backend
        .create(&Entity::new(
            holder.name.clone(),
            BTreeMap::from([("target".into(), DynamicValue::Ref(t_row.id.clone()))]),
        ))
        .await
        .unwrap();

    // Dropping referenced table with live referencing row fails closed.
    assert!(backend
        .apply_migration(
            &target.name,
            &[MigrationStep::DropSchema {
                name: target.name.clone()
            }]
        )
        .await
        .is_err());

    // Delete referencing row, drop target table, and leave a dangling physical FK on holder
    // while updating holder metadata to drop the relation: finalize strips the dangling FK.
    backend.delete(&holder.name, &h_row.id).await.unwrap();
    backend
        .apply_migration(
            &target.name,
            &[MigrationStep::DropSchema {
                name: target.name.clone(),
            }],
        )
        .await
        .unwrap();
    let mut holder_no_rel = holder.clone();
    holder_no_rel.fields.retain(|f| f.name.as_str() != "target");
    backend.store_schema_metadata(&holder_no_rel).await.unwrap();
    backend.finalize_schema_migrations().await.unwrap();
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('DropHolder');",
            &[]
        )
        .await,
        0,
        "dangling FK to dropped table must be cleaned up on finalize"
    );

    backend.close().await;
}

#[tokio::test]
async fn codex_review_edge_cases_collisions_enum_backfill_bytes_triggers_custom_indexes_defaults_and_sqlite_prefix(
) {
    use schema_forge_core::types::{BytesConstraints, IntegerConstraints};

    let (_dir, backend) = wal_backend("codex_edges.db").await;

    // 1. Case-insensitive schema/table collision (ApiKey vs APIKey) rejected cleanly.
    let api_key = definition("ApiKey", None);
    let api_key_upper = definition("APIKey", None);
    backend
        .apply_schema_change(
            &api_key.name,
            &DiffEngine::create_new(&api_key).steps,
            Some(&api_key),
        )
        .await
        .unwrap();
    assert!(matches!(
        backend
            .apply_schema_change(
                &api_key_upper.name,
                &DiffEngine::create_new(&api_key_upper).steps,
                Some(&api_key_upper),
            )
            .await,
        Err(BackendError::MigrationFailed { .. })
    ));
    assert!(matches!(
        backend.store_schema_metadata(&api_key_upper).await,
        Err(BackendError::MigrationFailed { .. })
    ));

    // 2. BackfillRequired must NOT silently rewrite removed enum variants to the new default
    //    (tested WITHOUT any UNIQUE index).
    let enum_v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("Workflow").unwrap(),
        vec![FieldDefinition::new(
            FieldName::new("phase").unwrap(),
            FieldType::Enum(EnumVariants::new(vec!["draft".into(), "live".into()]).unwrap()),
        )],
        vec![],
    )
    .unwrap();
    apply(&backend, &enum_v1).await;
    let draft_wf = backend
        .create(&Entity::new(
            enum_v1.name.clone(),
            BTreeMap::from([("phase".into(), DynamicValue::Enum("draft".into()))]),
        ))
        .await
        .unwrap();
    let live_wf = backend
        .create(&Entity::new(
            enum_v1.name.clone(),
            BTreeMap::from([("phase".into(), DynamicValue::Enum("live".into()))]),
        ))
        .await
        .unwrap();
    let null_wf = backend
        .create(&Entity::new(enum_v1.name.clone(), BTreeMap::new()))
        .await
        .unwrap();

    let mut enum_v2 = enum_v1.clone();
    enum_v2.fields[0].name = FieldName::new("state").unwrap();
    enum_v2.fields[0]
        .annotations
        .push(FieldAnnotation::RenamedFrom {
            name: FieldName::new("phase").unwrap(),
        });
    enum_v2.fields[0].field_type =
        FieldType::Enum(EnumVariants::new(vec!["live".into(), "archived".into()]).unwrap());
    enum_v2.fields[0].modifiers = vec![
        FieldModifier::Required,
        FieldModifier::Default {
            value: DefaultValue::String("live".into()),
        },
    ];
    assert!(
        backend
            .apply_schema_change(
                &enum_v1.name,
                &DiffEngine::diff(&enum_v1, &enum_v2).steps,
                Some(&enum_v2),
            )
            .await
            .is_err(),
        "removed enum variant 'draft' must be rejected by NOT NULL, never silently rewritten to 'live'"
    );
    // Deleting only the removed-variant row lets the same migration succeed and backfill the NULL row.
    backend.delete(&enum_v1.name, &draft_wf.id).await.unwrap();
    backend
        .apply_schema_change(
            &enum_v1.name,
            &DiffEngine::diff(&enum_v1, &enum_v2).steps,
            Some(&enum_v2),
        )
        .await
        .unwrap();
    assert_eq!(
        backend
            .get(&enum_v1.name, &live_wf.id)
            .await
            .unwrap()
            .field("state"),
        Some(&DynamicValue::Enum("live".into()))
    );
    assert_eq!(
        backend
            .get(&enum_v1.name, &null_wf.id)
            .await
            .unwrap()
            .field("state"),
        Some(&DynamicValue::Enum("live".into()))
    );

    // 3. Bytes -> Text (`ToString`) converts invalid UTF-8 blobs to `\x...` hex (PG parity).
    let bytes_v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("BlobDoc").unwrap(),
        vec![FieldDefinition::new(
            FieldName::new("raw").unwrap(),
            FieldType::Bytes(BytesConstraints::unconstrained()),
        )],
        vec![],
    )
    .unwrap();
    apply(&backend, &bytes_v1).await;
    let bin_row = backend
        .create(&Entity::new(
            bytes_v1.name.clone(),
            BTreeMap::from([("raw".into(), DynamicValue::Bytes(vec![0xFF, 0x00, 0xFE]))]),
        ))
        .await
        .unwrap();
    let mut bytes_v2 = bytes_v1.clone();
    bytes_v2.fields[0].field_type = FieldType::Text(TextConstraints::unconstrained());
    backend
        .apply_schema_change(
            &bytes_v1.name,
            &DiffEngine::diff(&bytes_v1, &bytes_v2).steps,
            Some(&bytes_v2),
        )
        .await
        .unwrap();
    assert_eq!(
        backend
            .get(&bytes_v1.name, &bin_row.id)
            .await
            .unwrap()
            .field("raw"),
        Some(&DynamicValue::Text("\\xff00fe".into()))
    );

    // 4. Custom trigger referencing a renamed/dropped column fails rebuild cleanly (no dead triggers).
    let trig_schema = definition("TrigTable", None);
    apply(&backend, &trig_schema).await;
    exec_raw(
        &backend,
        "CREATE TRIGGER trg_watch_label BEFORE UPDATE OF label ON \"TrigTable\" \
         BEGIN SELECT RAISE(ABORT, 'locked'); END;",
    )
    .await;
    let mut trig_renamed = trig_schema.clone();
    trig_renamed.fields[0].name = FieldName::new("title").unwrap();
    trig_renamed.fields[0]
        .annotations
        .push(FieldAnnotation::RenamedFrom {
            name: FieldName::new("label").unwrap(),
        });
    assert!(
        matches!(
            backend
                .apply_schema_change(
                    &trig_schema.name,
                    &DiffEngine::diff(&trig_schema, &trig_renamed).steps,
                    Some(&trig_renamed),
                )
                .await,
            Err(BackendError::MigrationFailed { .. })
        ),
        "rebuild must refuse silently breaking a trigger that references a renamed column"
    );

    // 5. Custom partial unique index (even with `uq_{table}_` prefix) survives rebuild
    //    without being promoted to an unconditional `uq_{table}_{col}` index.
    let idx_schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("CustomIdx").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("code").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(FieldName::new("active").unwrap(), FieldType::Boolean),
        ],
        vec![],
    )
    .unwrap();
    apply(&backend, &idx_schema).await;
    exec_raw(
        &backend,
        "CREATE UNIQUE INDEX \"uq_CustomIdx_active_code\" ON \"CustomIdx\" (\"code\") WHERE \"active\" = 1;",
    )
    .await;
    // Trigger a rebuild by adding a column with i64::MIN default (also verifies item 12!).
    let existing_row = backend
        .create(&Entity::new(
            idx_schema.name.clone(),
            BTreeMap::from([
                ("code".into(), DynamicValue::Text("K1".into())),
                ("active".into(), DynamicValue::Boolean(true)),
            ]),
        ))
        .await
        .unwrap();
    let mut idx_v2 = idx_schema.clone();
    idx_v2.fields.push(FieldDefinition::with_modifiers(
        FieldName::new("floor").unwrap(),
        FieldType::Integer(IntegerConstraints::unconstrained()),
        vec![
            FieldModifier::Required,
            FieldModifier::Default {
                value: DefaultValue::Integer(i64::MIN),
            },
        ],
    ));
    backend
        .apply_schema_change(
            &idx_schema.name,
            &DiffEngine::diff(&idx_schema, &idx_v2).steps,
            Some(&idx_v2),
        )
        .await
        .unwrap();
    assert_eq!(
        backend
            .get(&idx_schema.name, &existing_row.id)
            .await
            .unwrap()
            .field("floor"),
        Some(&DynamicValue::Integer(i64::MIN))
    );
    // Custom partial unique index survived rebuild without promoting `code` to unconditional unique.
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = 'uq_CustomIdx_active_code';",
            &[]
        )
        .await,
        1
    );
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = 'uq_CustomIdx_code';",
            &[]
        )
        .await,
        0,
        "custom partial index must NOT be promoted into unconditional uq_CustomIdx_code"
    );
    assert!(matches!(
        backend
            .create(&Entity::new(
                idx_schema.name.clone(),
                BTreeMap::from([
                    ("code".into(), DynamicValue::Text("K1".into())),
                    ("active".into(), DynamicValue::Boolean(true)),
                    ("floor".into(), DynamicValue::Integer(0)),
                ]),
            ))
            .await,
        Err(BackendError::UniqueViolation { .. })
    ));
    // Multiple inactive rows with identical `code` remain permitted, and default floor is i64::MIN.
    for _ in 0..2 {
        let inactive = backend
            .create(&Entity::new(
                idx_schema.name.clone(),
                BTreeMap::from([
                    ("code".into(), DynamicValue::Text("K1".into())),
                    ("active".into(), DynamicValue::Boolean(false)),
                ]),
            ))
            .await
            .unwrap();
        assert_eq!(
            inactive.field("floor"),
            Some(&DynamicValue::Integer(i64::MIN))
        );
    }

    // 6. Live `dflt_value` preserved across back-to-back standalone `apply_migration` calls.
    let dflt_schema = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("DfltKeep").unwrap(),
        vec![
            FieldDefinition::new(
                FieldName::new("label").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
            FieldDefinition::new(
                FieldName::new("drop_me").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
        ],
        vec![],
    )
    .unwrap();
    apply(&backend, &dflt_schema).await;
    backend
        .apply_migration(
            &dflt_schema.name,
            &[MigrationStep::SetDefault {
                field: FieldName::new("label").unwrap(),
                value: DefaultValue::String("preserved_default".into()),
            }],
        )
        .await
        .unwrap();
    // Second standalone migration forces rebuild before metadata is updated.
    backend
        .apply_migration(
            &dflt_schema.name,
            &[MigrationStep::RemoveField {
                name: FieldName::new("drop_me").unwrap(),
            }],
        )
        .await
        .unwrap();
    let dflt_row = backend
        .create(&Entity::new(dflt_schema.name.clone(), BTreeMap::new()))
        .await
        .unwrap();
    assert_eq!(
        dflt_row.field("label"),
        Some(&DynamicValue::Text("preserved_default".into()))
    );

    // 7. Schema named `SqliteJob` is NOT excluded by internal `sqlite_*` table prefix filter.
    let sqlite_job = definition("SqliteJob", None);
    let job_ref = definition("JobRef", Some(("job", "SqliteJob")));
    apply(&backend, &sqlite_job).await;
    apply(&backend, &job_ref).await;
    backend.finalize_schema_migrations().await.unwrap();
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_foreign_key_list('JobRef');",
            &[]
        )
        .await,
        1
    );

    // 8. User field literally named `tenant` with Indexed coexists with `_tenant` index across rebuild.
    let mut org = definition("OrgRoot", None);
    org.annotations.push(Annotation::Tenant(TenantKind::Root));
    apply(&backend, &org).await;
    let mut user_tenant = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("TenantFieldUser").unwrap(),
        vec![
            FieldDefinition::with_modifiers(
                FieldName::new("tenant").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Indexed],
            ),
            FieldDefinition::new(
                FieldName::new("drop_col").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
        ],
        vec![Annotation::Tenant(TenantKind::Child {
            parent: org.name.clone(),
        })],
    )
    .unwrap();
    apply(&backend, &user_tenant).await;
    let prev = user_tenant.clone();
    user_tenant.fields.pop();
    backend
        .apply_schema_change(
            &user_tenant.name,
            &DiffEngine::diff(&prev, &user_tenant).steps,
            Some(&user_tenant),
        )
        .await
        .unwrap();
    for idx in ["idx_TenantFieldUser__tenant", "idx_TenantFieldUser_tenant"] {
        assert_eq!(
            scalar_i64(
                &backend,
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = ?1;",
                &[idx],
            )
            .await,
            1,
            "index '{idx}' must coexist and survive rebuild"
        );
    }

    backend.close().await;
}

/// Regression test for Bug #3: widening/tightening constraints on `Integer`,
/// `Text`, and `Bytes` must preserve existing values (`ValueTransform::Identity`,
/// NEVER wiping to `NULL`) while regenerating SQLite `CHECK` constraints so
/// widened writes succeed and tightening fails atomically when existing rows
/// violate the narrower bounds.
#[tokio::test]
async fn constraint_widening_and_tightening_preserve_values_and_enforce_new_bounds() {
    use schema_forge_core::migration::{MigrationSafety, ValueTransform};
    use schema_forge_core::types::{BytesConstraints, IntegerConstraints};

    let (_dir, backend) = wal_backend("constraint_widening.db").await;

    let v1 = SchemaDefinition::new(
        SchemaId::new(),
        SchemaName::new("BoundedRecord").unwrap(),
        vec![
            FieldDefinition::with_modifiers(
                FieldName::new("score").unwrap(),
                FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
                vec![FieldModifier::Required],
            ),
            FieldDefinition::with_modifiers(
                FieldName::new("code").unwrap(),
                FieldType::Text(TextConstraints::with_max_length(8)),
                vec![FieldModifier::Required],
            ),
            FieldDefinition::new(
                FieldName::new("payload").unwrap(),
                FieldType::Bytes(BytesConstraints::with_max_size(8)),
            ),
        ],
        vec![],
    )
    .unwrap();
    backend
        .apply_schema_change(&v1.name, &DiffEngine::create_new(&v1).steps, Some(&v1))
        .await
        .unwrap();

    let row_a = backend
        .create(&Entity::new(
            v1.name.clone(),
            BTreeMap::from([
                ("score".into(), DynamicValue::Integer(42)),
                ("code".into(), DynamicValue::Text("alpha".into())),
                ("payload".into(), DynamicValue::Bytes(b"hello".to_vec())),
            ]),
        ))
        .await
        .unwrap();
    let row_b = backend
        .create(&Entity::new(
            v1.name.clone(),
            BTreeMap::from([
                ("score".into(), DynamicValue::Integer(100)),
                ("code".into(), DynamicValue::Text("12345678".into())),
                ("payload".into(), DynamicValue::Bytes(b"12345678".to_vec())),
            ]),
        ))
        .await
        .unwrap();

    // Out-of-range insert is rejected under v1 CHECK constraints.
    assert!(backend
        .create(&Entity::new(
            v1.name.clone(),
            BTreeMap::from([
                ("score".into(), DynamicValue::Integer(150)),
                ("code".into(), DynamicValue::Text("ok".into())),
            ]),
        ))
        .await
        .is_err());

    // 1. Widen Integer(0..=100 -> 0..=1000), Text(max 8 -> 32), Bytes(max 8 -> 32).
    let mut v2 = v1.clone();
    v2.fields[0].field_type = FieldType::Integer(IntegerConstraints::with_range(0, 1000).unwrap());
    v2.fields[1].field_type = FieldType::Text(TextConstraints::with_max_length(32));
    v2.fields[2].field_type = FieldType::Bytes(BytesConstraints::with_max_size(32));

    let widen_plan = DiffEngine::plan_update(&v1, &v2).unwrap();
    assert!(
        !widen_plan.has_destructive_steps(),
        "constraint widening must never be destructive: {:?}",
        widen_plan.steps
    );
    assert_eq!(widen_plan.steps.len(), 3);
    for step in &widen_plan.steps {
        assert_eq!(
            step.safety(),
            MigrationSafety::Safe,
            "widening step should be Safe: {step:?}"
        );
        assert!(
            matches!(
                step,
                MigrationStep::ChangeType {
                    transform: ValueTransform::Identity,
                    ..
                }
            ),
            "widening step must use ValueTransform::Identity: {step:?}"
        );
    }

    backend
        .apply_schema_change(&v1.name, &widen_plan.steps, Some(&v2))
        .await
        .unwrap();

    // Every existing value must survive intact (never cleared to NULL).
    let got_a = backend.get(&v2.name, &row_a.id).await.unwrap();
    assert_eq!(got_a.field("score"), Some(&DynamicValue::Integer(42)));
    assert_eq!(
        got_a.field("code"),
        Some(&DynamicValue::Text("alpha".into()))
    );
    assert_eq!(
        got_a.field("payload"),
        Some(&DynamicValue::Bytes(b"hello".to_vec()))
    );

    let got_b = backend.get(&v2.name, &row_b.id).await.unwrap();
    assert_eq!(got_b.field("score"), Some(&DynamicValue::Integer(100)));
    assert_eq!(
        got_b.field("code"),
        Some(&DynamicValue::Text("12345678".into()))
    );
    assert_eq!(
        got_b.field("payload"),
        Some(&DynamicValue::Bytes(b"12345678".to_vec()))
    );

    // Wider bounds are now accepted, and values beyond the new bounds remain rejected.
    let row_wide = backend
        .create(&Entity::new(
            v2.name.clone(),
            BTreeMap::from([
                ("score".into(), DynamicValue::Integer(750)),
                (
                    "code".into(),
                    DynamicValue::Text("longer-code-value".into()),
                ),
                (
                    "payload".into(),
                    DynamicValue::Bytes(b"0123456789abcdef".to_vec()),
                ),
            ]),
        ))
        .await
        .unwrap();
    assert_eq!(row_wide.field("score"), Some(&DynamicValue::Integer(750)));
    assert!(backend
        .create(&Entity::new(
            v2.name.clone(),
            BTreeMap::from([
                ("score".into(), DynamicValue::Integer(1001)),
                ("code".into(), DynamicValue::Text("ok".into())),
            ]),
        ))
        .await
        .is_err());

    // 2. Tightening Integer(0..=1000 -> 0..=500) must be `RequiresConfirmation` (Identity),
    //    reject and roll back atomically while `row_wide` (score=750) violates the new bound,
    //    and succeed once `row_wide` is removed while preserving `row_a` and `row_b`.
    let mut v3 = v2.clone();
    v3.fields[0].field_type = FieldType::Integer(IntegerConstraints::with_range(0, 500).unwrap());
    let tighten_plan = DiffEngine::plan_update(&v2, &v3).unwrap();
    assert!(!tighten_plan.has_destructive_steps());
    assert_eq!(tighten_plan.steps.len(), 1);
    assert_eq!(
        tighten_plan.steps[0].safety(),
        MigrationSafety::RequiresConfirmation
    );
    assert!(matches!(
        tighten_plan.steps[0],
        MigrationStep::ChangeType {
            transform: ValueTransform::Identity,
            ..
        }
    ));

    assert!(
        backend
            .apply_schema_change(&v2.name, &tighten_plan.steps, Some(&v3))
            .await
            .is_err(),
        "tightening score max to 500 must fail while row with score=750 exists"
    );
    // Atomic rollback preserved v2 metadata and all rows.
    assert_eq!(
        backend.load_schema_metadata(&v2.name).await.unwrap(),
        Some(v2.clone())
    );
    assert_eq!(
        backend
            .get(&v2.name, &row_wide.id)
            .await
            .unwrap()
            .field("score"),
        Some(&DynamicValue::Integer(750))
    );

    backend.delete(&v2.name, &row_wide.id).await.unwrap();
    backend
        .apply_schema_change(&v2.name, &tighten_plan.steps, Some(&v3))
        .await
        .unwrap();
    assert_eq!(
        backend
            .get(&v3.name, &row_a.id)
            .await
            .unwrap()
            .field("score"),
        Some(&DynamicValue::Integer(42))
    );
    assert_eq!(
        backend
            .get(&v3.name, &row_b.id)
            .await
            .unwrap()
            .field("score"),
        Some(&DynamicValue::Integer(100))
    );
    assert!(backend
        .create(&Entity::new(
            v3.name.clone(),
            BTreeMap::from([
                ("score".into(), DynamicValue::Integer(501)),
                ("code".into(), DynamicValue::Text("ok".into())),
            ]),
        ))
        .await
        .is_err());

    backend.close().await;
}

/// Regression test for Bug #4: `apply_schema_change_deferred` commits DDL and
/// metadata in ONE atomic transaction while deferring cross-schema FK
/// finalization until `finalize_schema_migrations`, supporting forward/cyclic
/// schema batches and rolling back both DDL and metadata together on failure.
#[tokio::test]
async fn apply_schema_change_deferred_handles_cyclic_fks_and_rolls_back_atomically() {
    let (_dir, backend) = wal_backend("deferred_atomic_batch.db").await;

    let parent = definition("CycleParent", Some(("child", "CycleChild")));
    let child = definition("CycleChild", Some(("parent", "CycleParent")));

    // Eager `apply_schema_change` rejects forward FK when target does not exist yet
    // and leaves neither table nor metadata behind.
    assert!(backend
        .apply_schema_change(
            &parent.name,
            &DiffEngine::create_new(&parent).steps,
            Some(&parent),
        )
        .await
        .is_err());
    assert!(backend
        .load_schema_metadata(&parent.name)
        .await
        .unwrap()
        .is_none());

    // Deferred atomic batch succeeds for both cyclic schemas, then finalization
    // installs both FKs.
    backend
        .apply_schema_change_deferred(
            &parent.name,
            &DiffEngine::create_new(&parent).steps,
            Some(&parent),
        )
        .await
        .unwrap();
    assert_eq!(
        backend.load_schema_metadata(&parent.name).await.unwrap(),
        Some(parent.clone())
    );

    backend
        .apply_schema_change_deferred(
            &child.name,
            &DiffEngine::create_new(&child).steps,
            Some(&child),
        )
        .await
        .unwrap();
    backend.finalize_schema_migrations().await.unwrap();

    for table in ["CycleParent", "CycleChild"] {
        assert_eq!(
            scalar_i64(
                &backend,
                &format!("SELECT COUNT(*) FROM pragma_foreign_key_list('{table}');"),
                &[],
            )
            .await,
            1,
            "expected finalized FK on {table}"
        );
    }

    // Seed two rows with identical `label` so adding Unique during a coalesced
    // rename + unique deferred change fails inside the same transaction.
    let p1 = backend
        .create(&Entity::new(
            parent.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("dup".into()))]),
        ))
        .await
        .unwrap();
    backend
        .create(&Entity::new(
            parent.name.clone(),
            BTreeMap::from([("label".into(), DynamicValue::Text("dup".into()))]),
        ))
        .await
        .unwrap();
    let c1 = backend
        .create(&Entity::new(
            child.name.clone(),
            BTreeMap::from([
                ("label".into(), DynamicValue::Text("child-row".into())),
                ("parent".into(), DynamicValue::Ref(p1.id.clone())),
            ]),
        ))
        .await
        .unwrap();
    assert!(matches!(
        backend.delete(&parent.name, &p1.id).await,
        Err(BackendError::ForeignKeyViolation { ref constraint, .. })
            if constraint == "fk_CycleChild_parent"
    ));

    // Failing `apply_schema_change_deferred` (rename `label` -> `title` + Unique over
    // duplicate rows) must roll back BOTH the rename DDL and the metadata update.
    let mut bad_parent = parent.clone();
    bad_parent.fields[0].name = FieldName::new("title").unwrap();
    bad_parent.fields[0]
        .annotations
        .push(FieldAnnotation::RenamedFrom {
            name: FieldName::new("label").unwrap(),
        });
    bad_parent.fields[0].modifiers.push(FieldModifier::Unique);

    assert!(
        backend
            .apply_schema_change_deferred(
                &parent.name,
                &DiffEngine::diff(&parent, &bad_parent).steps,
                Some(&bad_parent),
            )
            .await
            .is_err(),
        "deferred rename + unique over duplicate values must fail"
    );
    // Physical column is still `label` (NOT `title`) and metadata is untouched!
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_table_info('CycleParent') WHERE name = 'label';",
            &[],
        )
        .await,
        1
    );
    assert_eq!(
        scalar_i64(
            &backend,
            "SELECT COUNT(*) FROM pragma_table_info('CycleParent') WHERE name = 'title';",
            &[],
        )
        .await,
        0
    );
    assert_eq!(
        backend.load_schema_metadata(&parent.name).await.unwrap(),
        Some(parent.clone())
    );
    assert_eq!(
        backend
            .get(&child.name, &c1.id)
            .await
            .unwrap()
            .field("label"),
        Some(&DynamicValue::Text("child-row".into()))
    );

    backend.close().await;
}
