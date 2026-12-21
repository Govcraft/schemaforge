# Safe schema changes

## Rename a field without losing its values

Declare the previous field name on the replacement field:

```schema
schema Line {
    business_number: text required @renamed_from("number")
}
```

`apply`, `migrate`, and `serve` use the hint to rename the existing column.
It remains valid after the rename and can stay in signed schema artifacts.
The old name must identify exactly one removed field. A source and destination
that both already exist, a missing source and destination, duplicate sources,
and self-renames are rejected before migration. PostgreSQL also renames generated indexes and CHECK/foreign-key constraints,
allowing later modifier and enum changes. SQLite folds renames and paired
constraint/type/default changes into a single coalesced 12-step shadow-table
rebuild inside one transaction, recreating canonical index, unique, and `CHECK`
constraint names, preserving existing table triggers, and validating foreign
keys with `PRAGMA foreign_key_check` before commit. SurrealDB preserves the
full field definition during its transactional copy. SQL Server renames keys in
its tagged JSON payloads; all steps execute in one transaction and destination
collisions roll back the whole plan. Context-free SurrealDB SQL generation
refuses renames because preserving constraints requires stored schema metadata.

Without this declaration, changing a field name means removing one field and
adding another. `apply` and `migrate --execute` require confirmation for that
operation. `serve` refuses destructive startup plans before applying any of the
user's schema plans. After reviewing the plan, use
`serve --allow-destructive-migrations` to explicitly accept data loss.
Admin schema PUT requests must include `"allow_destructive_migrations": true`
for destructive changes. Omitted or false values refuse the operation. Lossy
type conversions and enum variant removal also count as destructive.

Runtime requests preserve omitted schema and field annotations. Explicit
annotation arrays replace them; declared tenancy transitions are rejected.
Creating or deleting tenanted schemas and changing their parent-reference
structure require offline apply and restart, because the actor and HTTP
middleware must activate the same tenant configuration together. Invalid
combined hierarchies are rejected before schema writes.

Runtime schema changes validate the complete Cedar bundle before storage and
install that exact immutable bundle after storage succeeds. Concurrent changes
with an outdated preflight return HTTP 409 and must be retried. Runtime changes
commit DDL, metadata, and constraint reconciliation in one backend transaction.
Storage failures preserve the prior database state, active registry, and policy
bundle. Backends without atomic schema-change support refuse the operation.
CLI batches can still commit each schema separately; use a maintenance window
for migrations.

## PostgreSQL and SQLite relation integrity

To-one relations use foreign keys to the target table's `id`, with restrictive
deletion behavior (`ON DELETE RESTRICT`). Table creation and later relation
additions follow the same policy. Constraint installation is deferred until the
referenced table exists, so file order and cyclic schemas work. Schema
administration finishes with an idempotent reconciliation pass over stored
metadata. `apply`, `migrate --execute`, and startup also repair legacy missing
constraints even when the schema text has no changes (PostgreSQL via validated
`ALTER TABLE` constraints; SQLite via `PRAGMA foreign_key_list` diffing,
coalesced 12-step shadow rebuild, and `PRAGMA foreign_key_check` across the
rebuilt table and every referencing table). Read commands and connections do not
run this repair. Dry runs do not install constraints; they do not inspect
existing rows for orphan references.

Finalization fails if a target table is missing. An orphaned value makes
constraint installation fail with the source schema and field; repair or remove
that orphan and rerun the operation. Already completed migrations are not
rolled back across the whole batch. Run migrations during a maintenance window:
adding a validated foreign key scans existing rows and takes PostgreSQL locks
(or serializes writers during the SQLite rebuild transaction).

Writing a nonexistent related ID or deleting a referenced record returns HTTP
409 `foreign_key_violation`, with schema and constraint names. It does not
return raw SQL or row values. Existing PostgreSQL foreign keys with default
`NO ACTION` remain valid: these are nondeferrable and prevent referenced
deletions as well.

## Changing tenancy requires an explicit data migration

Adding, removing, or changing `@tenant` on a stored schema is rejected before
automatic DDL or metadata replacement. `--force` and the destructive startup
opt-in do not bypass this check. A schema annotation cannot establish which
tenant owns each existing row. Leaving old rows unattributed or guessing an
owner would change authorization and unique constraints without a sound data
mapping.

For PostgreSQL, use this procedure with the service and other writers offline.
If a systemd restart policy is configured, mask the service for the maintenance
window. Take a database backup and test the procedure against a restored copy.
Perform tenancy changes separately from field changes.

1. Apply the complete desired schema set to an empty staging database. Start the staging server once to validate the desired hierarchy. The staging
   database provides canonical metadata and DDL.
   Compare the staging table's columns, indexes, and constraints with production.
2. Prepare an explicit mapping from every affected row ID to a valid tenant ID
   in the desired hierarchy. Verify completeness and tenant existence. `_tenant`
   stores the tenant entity ID, without a schema-name prefix. Update token tenant
   chains and related tables when changing the hierarchy.
3. In one production transaction, lock affected tables, change the physical
   columns/constraints, backfill ownership, verify all invariants, and copy only
   the desired annotation array into the existing metadata row. Preserve the
   production schema ID and fields. Roll back on any failed check.
4. Unmask any service masked for maintenance, then restart using the matching
   desired schema files. Verify tenant-isolated reads
   and writes with real tenant principals, and only then restore normal service.

The following example converts a global `Contact.phone unique` schema to
`@tenant(parent: "Org")`. It assumes Org already exists as a tenant root and
all Contact rows belong to **one explicitly chosen Org**. For multiple tenants,
replace the UPDATE with a join against your reviewed row-to-tenant mapping.

First export the canonical annotations from the staging database that has the
desired definition:

```sh
psql "$STAGING_DATABASE_URL" -X -Atc \
  "SELECT definition::jsonb->'annotations' FROM \"_schema_metadata\" WHERE name = 'Contact'" \
  > contact-annotations.json
psql "$PRODUCTION_DATABASE_URL" -X -v ON_ERROR_STOP=1 \
  --set=annotations="$(cat contact-annotations.json)" \
  --set=tenant_id='REPLACE_WITH_VERIFIED_ORG_ID' -f contact-tenancy.sql
```

Contents of `contact-tenancy.sql`:

```sql
BEGIN;
LOCK TABLE "Contact", "Org", "_schema_metadata" IN ACCESS EXCLUSIVE MODE;
ALTER TABLE "Contact" ADD COLUMN "_tenant" TEXT;
UPDATE "Contact" SET "_tenant" = :'tenant_id';
DO $$ BEGIN
  IF EXISTS (
    SELECT 1 FROM "Contact" c LEFT JOIN "Org" o ON c."_tenant" = o.id
    WHERE c."_tenant" IS NULL OR o.id IS NULL
  ) THEN RAISE EXCEPTION 'tenant attribution incomplete or invalid'; END IF;
END $$;
ALTER TABLE "Contact" DROP CONSTRAINT "uq_Contact_phone";
CREATE INDEX "idx_Contact_tenant" ON "Contact" ("_tenant");
CREATE UNIQUE INDEX "uq_Contact_phone" ON "Contact" ("_tenant", "phone");
UPDATE "_schema_metadata"
SET definition = jsonb_set(definition::jsonb, '{annotations}', :'annotations'::jsonb)
WHERE name = 'Contact';
COMMIT;
```

Check that exactly one metadata row was updated. The annotation file must come
from the validated desired staging schema, not a hand-invented serialization.
Repeat the unique-constraint conversion for every unique field.

Other transitions have different requirements:

- **Adding a root:** add `_tenant` and its index, then set `_tenant = id` on
  every root row. Root unique fields stay global.
  Establish a valid single-root hierarchy and reviewed ownership values; root
  rows represent tenant boundaries and must not be assigned to arbitrary roots.
- **Removing tenancy from a child:** verify and resolve duplicate values across
  tenants, drop each composite unique index, create global unique constraints,
  then drop `_tenant` (its supporting index is dropped with the column). Removing
  isolation changes who can read records; review the resulting policies before
  accepting the change. Removing a root also requires updating its descendants.
- **Changing child parent:** keep `_tenant` and composite unique indexes, but
  remap every affected row to a valid entity in the new hierarchy. Update
  descendants and principal tenant chains together.
- **Root to child:** establish a different valid root, backfill parent ownership,
  and replace global unique constraints with composite indexes.
- **Child to root:** establish a valid single-root hierarchy, set `_tenant = id`
  on every root row, resolve cross-tenant duplicates, and replace composite
  indexes with global unique constraints.

For every case, commit physical changes, validated ownership, and the canonical
annotation update together. Other database backends require equivalent native
DDL and metadata changes; the PostgreSQL SQL above is not portable.

## Read-only PostgreSQL and SQLite planning

`apply --dry-run`, `migrate` without `--execute`, and `inspect` connect without
creating PostgreSQL or SQLite bookkeeping tables. A fresh database is treated
as an empty schema registry. On PostgreSQL, an inspection role needs schema
`USAGE` and `SELECT` on existing bookkeeping tables, but does not need `CREATE`.
On SQLite, read-only connections open with `PRAGMA query_only = ON` without
mutating WAL headers or creating files on disk when the target database path
does not yet exist. Normal write commands initialize bookkeeping as before.

## Review classifications and batch preflight

Migration safety has three displayed values: `safe`, `review`, and
`destructive`. `review` is informational across `apply`, `migrate`, `serve`, and
runtime schema PUT. It warns that existing rows can prevent a constraint or
conversion from succeeding; it does not request confirmation. Clean conflicting
data before applying. `--force` permits destructive changes but cannot override
database constraints. The Rust enum retains `RequiresConfirmation` for source
compatibility; serialization emits `Review` and accepts the legacy spelling.

Unique constraints created with a new table are `safe`, and the CLI labels the
plan `CREATE` even when it includes additional constraint steps. Adding a unique
constraint to an existing table is `review`.

Before a noninteractive `apply` or `migrate --execute` writes any schema,
metadata, or record-revision state, it plans the complete selected batch. Any
destructive plan refuses the whole batch unless `--force` is present. Dry runs
remain available without force. Interactive users can still approve or skip
individual destructive schemas. Backend failures during execution can still
leave earlier schemas committed; preflight is not a transaction for the batch.

## Required fields and existing rows

PostgreSQL and SQLite apply literal `default(...)` values to existing rows when
adding optional or required columns, and backfill `NULL` values before
enforcing `NOT NULL` when changing an optional field to required; non-NULL
values remain unchanged. On SQLite, multi-step changes such as narrowing an
enum and adding a default or `NOT NULL` constraint coalesce into one atomic
shadow-table projection so newly added defaults never resurrect removed enum
variants.

For an existing schema, adding a required field or making an optional field
required needs a usable literal default compatible with the declared field type
and constraints. Planning refuses the change otherwise, even if the table is
currently empty or all rows already have values. Fresh schema creation and
unchanged required fields remain valid without defaults. This is a conservative
schema-only preflight; it does not inspect existing data.

CEL `@default("...")` rules run during entity writes and are not evaluated for
migration backfill, including constant expressions such as `@default("0")`.
Use `default(0)` for an integer migration default instead. If no literal is
appropriate, add the field as optional and perform a reviewed manual data,
constraint, and schema-metadata migration. Destructive approval does not bypass
this refusal.

## Inverse collections and storage changes

A collection `Team.members: -> Person[]` is stored when Person has no to-one
relation back to Team. Exactly one such relation makes it a derived collection;
two or more are ambiguous and rejected by `parse` as well as write commands.

Adding or removing a child foreign key can therefore change the parent's
storage even when the parent's source text is unchanged. Plans now include a
destructive `REMOVE RELATION` for the affected parent field. Stored-to-derived
removes the unused column and its IDs; it does not translate those IDs into
child foreign keys. Derived-to-stored removes any legacy orphan column and
creates an empty stored column. Changing a derived collection's inverse key or
target is also destructive. Migrate relationships explicitly before approving
these changes if their membership must be retained.

The usual destructive gates apply to CLI batches and startup. Direct runtime
startup refuses unresolved storage transitions in persisted metadata. REST
single-schema changes that would alter a sibling schema's pairing are refused;
apply the complete schema batch during a maintenance window, review the parent
and child plans, then restart. Batch preflight is not a transaction across all
schemas, so keep concurrent writers offline for the migration.
