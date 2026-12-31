---
name: schemaforge
description: Use when writing, creating, editing, or reviewing SchemaForge .schema files. Use when defining data models, entity schemas, field types (incl. `duration`, `bytes`, and `map<text, V>`), relations, access control, or multi-tenant hierarchies in the SchemaForge DSL syntax. Use when declaring write-time validation, computed fields, or computed defaults via the CEL rule annotations `@require` / `@compute` / `@default` (in-process, fail-closed, no gRPC), including single-hop cross-entity reads (`related.<field>.<col>`) inside `@require`. Use when declaring `unique` field constraints (per-tenant for `@tenant(parent: ...)` schemas, table-wide for tenant roots and untenanted schemas) and handling the 409 `unique_violation` error path. Use when declaring `file` fields backed by S3-compatible storage (MinIO, AWS S3, R2, Wasabi), configuring `[schema_forge.storage]` backends, or wiring upload/download/scan flows. Use when scaffolding or regenerating the React site with `schema-forge site generate`, wiring the `/app/*` per-entity pages or the runtime-dynamic `/admin/*` shell, or iterating with the `--templates-dir` override loader. Use when querying entities via the REST API, filtering, sorting, pagination, or building query parameters. Use when declaring bulk export with the entity-level `@export(formats, bundle_files, max_rows)` and field-level `@exportable(flatten?)` annotations, hitting `POST .../entities/export` or `GET .../exports/{job_id}`, or running `schemaforge entity export` — the fail-closed, separately-Cedar-authorized (`Export{Entity}`, not `Read`) capability that materializes a query with no page limit to a CSV/NDJSON/XLSX/ZIP file. Use when declaring lifecycle hooks via @hook annotations (including `before_upload`, `after_upload`, `on_scan_complete` for file fields), scaffolding hook gRPC services with `schema-forge hooks generate`, configuring [schema_forge.hooks] bindings, or auditing hooks with `hooks list` / `hooks diff`. Use when hitting `/api/v1/forge/auth/login`, `/auth/refresh`, or `/api/v1/forge/users` for the PASETO bootstrap and user management flows. Use when mapping PASETO custom claims onto Cedar `Forge::Principal` attributes via `[schema_forge.authz.principal_claims]` so hand-written custom Cedar policies can read per-bearer values like `principal.client_org_id`, including the IN-side `source = { user_field = "<f>" }` projection that populates those claims from User columns at login/refresh time. Use whenever a SchemaForge task touches the platform layer underneath the schemas — auth, accounts, sessions, TLS, gRPC transport, rate limiting, resilience, audit, health probes, metrics, caching, or config — because SchemaForge runs on acton-service and most such work is a feature flag plus a config section rather than new code; this skill carries the boundary between what the framework owns and what SchemaForge owns.
---

# SchemaForge — Schema Authoring & CLI Guide

## Overview

SchemaForge is an Adaptive Object Model runtime with a human-readable DSL. One `.schema` file produces database tables, REST API endpoints, migrations, Cedar authorization policies, and OpenAPI specs — no recompilation required.

**Version:** 0.45.0

**Core principle:** Schemas are the single source of truth for the entire entity lifecycle. Authorization is **Cedar-canonical**: every read/write/delete decision flows through the embedded Cedar engine — there are no parallel custom guards.

**Database backends:** SurrealDB (default), PostgreSQL, or Microsoft SQL Server
(feature-gated, mutually exclusive). SQL Server supports connection-string and
integrated SSPI/Kerberos authentication.

**Object storage:** Any S3-compatible backend (MinIO in dev, AWS S3 / R2 / Wasabi / Ceph in prod) for `file` field types.

**Toolchain:** Pinned to `rustc 1.91.1` via `rust-toolchain.toml` (required by `aws-sdk-s3` 1.122).

**Workspace crates:**

| Crate | Version | Purpose |
|-------|---------|---------|
| `schema-forge-core` | 0.18.0 | Core types: schemas, fields (incl. `FieldType::File`, `Duration`, `Bytes`, `Map`), annotations (incl. `@hidden` and the CEL rule annotations `@require`/`@compute`/`@default`), modifiers (incl. `unique`), migrations (incl. `AddUnique`/`RemoveUnique` with per-tenant scope), queries, hook events |
| `schema-forge-cel` | 0.11.0 | First-party CEL evaluator over `DynamicValue` (ADR-0002): lexer/parser, tree-walking evaluator, stdlib (incl. `base64.encode`/`decode`), apply-time type-checker, and the `related_paths` cross-entity-read AST walker. No upstream `cel` dependency; verified against the cel-spec conformance corpus. |
| `schema-forge-dsl` | 0.14.0 | Lexer/parser for `.schema` DSL (logos-based) incl. `file(...)` syntax, size literals, `duration`/`bytes(max)`/`map<text, V>` types, the `@hidden` field annotation, the `unique` modifier with parse-time type-guard, and `@require`/`@compute`/`@default` rule annotations (CEL syntax-validated at parse, type-checked at apply) |
| `schema-forge-backend` | 0.18.0 | Backend trait abstraction (depends on acton-service); owns the `PLATFORM_ADMIN_ROLE` constant, `EntityAuthStore` (the user-mgmt impl over the system `User` schema), and the typed `BackendError::UniqueViolation` discriminator |
| `schema-forge-surrealdb` | 0.13.0 | SurrealDB backend implementation (incl. `DEFINE INDEX ... UNIQUE` codegen, unique-violation reclassification, native `duration`/`bytes` storage, and fail-closed rejection of negative durations) |
| `schema-forge-postgres` | 0.13.0 | PostgreSQL backend implementation (via sqlx), incl. JSONB-backed file/map columns, `BIGINT`-nanosecond durations, `BYTEA` bytes with octet-length CHECK, and SQLSTATE 23505 → typed `UniqueViolation` mapping |
| `schema-forge-mssql` | 0.5.0 | Microsoft SQL Server backend via Tiberius and acton-service pools, including integrated SSPI/Kerberos authentication, JSON document storage, CRUD, filtering, sorting, pagination, and aggregates |
| `schema-forge-acton` | 0.44.0 | Axum/acton-service integration: REST API, unified bearer/mTLS/Windows claims, the write-time rule phases (`@default`→`@compute`→`@require`, incl. tenant-scoped cross-entity reads), Cedar policy store, auth, hook dispatch, S3 storage, and typed HTTP errors |
| `schema-forge-cli` | 0.45.0 | CLI binary (`schemaforge`) with SurrealDB, PostgreSQL, and SQL Server release flavors; routes configuration through `acton_service::Config<SchemaForgeConfig>` and supports trusted-proxy Windows authentication |

## Before You Build: acton-service Owns the Platform Layer

SchemaForge is not a standalone server. It is an **application built on acton-service**, a
production Rust service framework with ~57 feature flags that already ships most of what a
government-grade backend needs: authentication, account lifecycle, sessions and CSRF, Cedar
authorization, gRPC, TLS and mutual TLS, rate limiting, resilience, audit logging, health and
readiness probes, metrics, pagination, and background workers.

This matters because the most common failure when working in this repo is **building something
acton-service already provides**. The symptom is always the same shape: a task looks like it needs
a new subsystem, so a subsystem gets written — when the actual fix was enabling a feature flag and
adding a config section. That mistake is expensive twice over: once to write the code, and again
forever, because a hand-rolled subsystem does not receive the framework's security fixes.

### The check, before writing any platform code

When a task touches auth, sessions, tokens, accounts, authorization, rate limiting, TLS, gRPC
transport, health probes, metrics, audit, caching, pagination, background jobs, or config —
anything that is *infrastructure* rather than *schema semantics* — do this first:

1. **Read the live feature inventory.** Run `cargo info acton-service --verbose`. Treat its output
   as authoritative for the current version, the full feature list, and each feature's dependency
   mapping. It queries the registry, so it cannot go stale the way this file can.
2. **Consult the `acton-service-features` skill** for what those features *mean* and how they
   combine (mutual exclusions, implied features, config sections).
3. **Check what this workspace actually enables.** The pin and feature set live in
   `crates/schema-forge-acton/Cargo.toml` and `crates/schema-forge-cli/Cargo.toml`. A capability
   can be absent simply because its flag is off, not because the framework lacks it.
4. **Only then decide.** If acton-service covers it, the change is a feature flag plus a config
   section — not a module.

### Where the line falls

| acton-service owns | SchemaForge owns |
|---|---|
| Config loading and precedence (`Config<SchemaForgeConfig>`), XDG search, `ACTON_*` env layering | The `[schema_forge.*]` extension (`T`) and its validation |
| PASETO/JWT generation and validation, refresh-token rotation, API keys, key rotation, OAuth/OIDC | Login/refresh route semantics specific to the entity model |
| Account lifecycle (`accounts`), prebuilt `/accounts/*` routes, login lockout, notification hooks | User records *as schema entities*, `EntityAuthStore`, invite/onboard policy |
| Sessions, CSRF, flash messages | — |
| The Cedar *engine integration* (`cedar-authz`): decision caching, middleware, gRPC layer, `[cedar]` config | Cedar **policy generation** from schemas: per-entity schema emission, `role_rank`, tenant scoping, placeholder resources. This part is genuinely SchemaForge's and should stay. |
| gRPC transport (`grpc`): tonic/prost, health, reflection, token auth + Cedar authz on RPCs | Hook *dispatch* semantics and the `@hook` annotation model |
| TLS, mutual TLS, client-cert verification, credential rotation | — |
| Rate limiting, resilience (circuit breaker, bulkhead), security headers, request IDs, CORS | — |
| Audit (BLAKE3 hash chain, syslog export, opt-in OTLP log export via `audit.otlp_logs_enabled`, HTTP audit middleware) | Which domain events are worth auditing |
| Health/readiness probes, app-defined checks, graceful shutdown, metrics (OTLP push and Prometheus scrape) | Schema-apply and migration readiness semantics |
| Pagination primitives, repository/handlers patterns, background worker | Query IR, filter translation, per-backend SQL/SurrealQL codegen |

The rule of thumb: **if it would be true of any service, it belongs to acton-service. If it is true
only because schemas are the source of truth, it belongs to SchemaForge.**

### Signs you are about to reinvent something

- You are about to add a direct dependency that acton-service already re-exports or feature-gates
  (`tonic`, `prost`, `rustls`, `cedar-policy`, `async-graphql`, `redis`, `tower-sessions`). Check
  whether a feature flag brings it in already wired, with the framework's middleware attached.
- You are writing a middleware layer for a cross-cutting concern.
- You are writing a `TODO: remove once acton-service supports …`. Roland maintains acton-service
  (`~/code/active/acton-service`). The correct move is usually to file it there, not to work around
  it here — a workaround in this repo is permanent, and an upstream fix is not.
- The task description contains "we need our own X" where X is a platform noun.

### Keep the pin in view

This workspace pins a specific acton-service version. Because SchemaForge inherits the framework's
**security posture**, a stale pin is not merely missing features — it is missing fixes. When the pin
lags the registry by more than a minor version or two, say so rather than working around the older
behavior, and check the upstream `CHANGELOG.md` for security entries that apply to the features this
workspace enables.

## When to Use

- **Any task touching the platform layer** (auth, accounts, sessions, TLS, gRPC transport, rate limiting, resilience, audit, health probes, metrics, caching, config) — start at "Before You Build" above and check acton-service before writing code
- Writing new `.schema` files for SchemaForge projects
- Adding entities, fields, relations, or annotations to existing schemas
- Reviewing or validating DSL syntax
- Designing multi-tenant data models with access control
- Declaring write-time rules with `@require` (validation), `@compute` (server-derived values), and `@default` (computed insert-time defaults) — CEL expressions evaluated in-process, fail-closed, before any gRPC hook
- Asserting over a single-hop related entity inside a `@require` via the `related.<field>.<col>` cross-entity-read namespace
- Declaring bulk export with `@export` (entity-level) and `@exportable` (field-level), or driving the export endpoints / `schemaforge entity export` — a fail-closed, separately-Cedar-authorized query-with-no-limit materialized to a CSV/NDJSON/XLSX/ZIP file (see [export.md](export.md))
- Running SchemaForge CLI commands (init, parse, apply, serve, migrate, inspect, export, policies, token, hooks, `site generate`, `bootstrap-admin`)
- Scaffolding or regenerating the React site with `schema-forge site generate`
- Wiring `/app/*` per-entity pages (codegen'd, Preserve-mode) or iterating on the runtime-dynamic `/admin/*` admin shell
- Iterating on bundled site templates via the `--templates-dir` override loader
- Declaring lifecycle hooks on schemas with `@hook(event)` annotations
- Scaffolding, implementing, and deploying hook gRPC services generated from annotated schemas
- Configuring `[schema_forge.hooks]` bindings, timeouts, `required` flags, and descriptor paths
- Declaring `file` fields, configuring `[schema_forge.storage.backends.<name>]`, or wiring the three-endpoint upload flow (`/upload-url` → S3 PUT → `/confirm-upload`)
- Plugging in a scanner / AV / OCR pipeline via `@hook(on_scan_complete)` and the `/scan-complete` callback
- Hitting `/api/v1/forge/auth/login`, `/auth/refresh`, or `/api/v1/forge/users` for PASETO bootstrap and user management
- Configuring `[schema_forge.authz.principal_claims]` to expose PASETO custom claims as attributes on `Forge::Principal` so hand-written Cedar policies can compare e.g. `principal.client_org_id` against a resource field — including the **IN-side** `source = { user_field = "<f>" }` declaration that projects a User column into the token at every login/refresh

## CLI Reference

### Global Options

All commands accept these flags:

| Flag | Env Var | Purpose |
|------|---------|---------|
| `-c, --config <PATH>` | `SCHEMA_FORGE_CONFIG` | Config file path |
| `--format <human\|json\|plain>` | — | Output format (default: human) |
| `-v, --verbose` | — | Increase verbosity (-v, -vv, -vvv) |
| `-q, --quiet` | — | Suppress non-error output |
| `--no-color` | `NO_COLOR` | Disable colored output |
| `--db-url <URL>` | `SCHEMA_FORGE_DB_URL` | Database connection URL (auto-detects backend from scheme) |
| `--db-ns <NS>` | `SCHEMA_FORGE_DB_NS` | Database namespace (SurrealDB only) |
| `--db-name <NAME>` | `SCHEMA_FORGE_DB_NAME` | Database name (SurrealDB only) |

**Backend auto-detection:** `postgres://` or `postgresql://` URLs select PostgreSQL. Everything else (ws://, wss://, mem://, http://, https://) selects SurrealDB.

### Commands

#### `schema-forge init <NAME>`

Initialize a new project directory with scaffold files.

```
schema-forge init my-project
schema-forge init my-project -t minimal    # minimal template
schema-forge init my-project -t api-only   # API-only template
schema-forge init my-project -y            # skip prompts, use defaults
schema-forge init my-project -f            # force overwrite existing dir
```

Templates: `full` (default), `minimal`, `api-only`.

Every template writes a `config.toml` for the database this binary was built for (including the `[token]` section `serve` requires), `policies/role_ranks.toml`, and a `.gitignore` covering the generated signing key.

#### `schema-forge parse [PATHS...]`

Parse and validate `.schema` files without applying to a database.

```
schema-forge parse                     # default: schemas/
schema-forge parse src/schemas/
schema-forge parse --print             # show round-trip DSL output
schema-forge parse --debug             # show token-level parse info
schema-forge parse --format json       # JSON output for tooling
```

With `--format json`, each entry under `results[].errors` has `message`, `line`, `column`, `end_line`, `end_column`, `label`, and `suggestion` (the fix, or `null`). Lines and columns count from 1. One run reports every independent mistake in every file, so fix them all before parsing again. The exit code is 3 when a file has a mistake.

#### `schema-forge apply [PATHS...]`

Parse schemas and apply to a running database backend. Computes diffs against stored metadata and runs migrations.

A relation whose target schema is neither registered nor in the applied files is refused before anything is written. `parse` only warns about it, because it cannot see the database.

```
schema-forge apply                              # apply schemas/ to default backend
schema-forge apply --db-url postgres://user:pass@host/db   # PostgreSQL
schema-forge apply --db-url ws://localhost:8000  # SurrealDB
schema-forge apply --dry-run                     # show plan without executing
schema-forge apply --force                       # skip confirmation for destructive changes
schema-forge apply --with-policies               # auto-generate Cedar policies
```

#### `schema-forge migrate [PATHS...]`

Plan and optionally execute schema migrations. Dry-run by default.

```
schema-forge migrate                        # show migration plan (dry-run)
schema-forge migrate --execute              # apply the plan
schema-forge migrate --schema Contact       # plan for a specific schema only
schema-forge migrate --execute --force      # skip destructive change confirmation
```

#### `schemaforge dev`

Run a project locally and follow its files: a saved schema goes live in the running server, and a saved policy or `config.toml` restarts it. Clients can watch `GET /api/v1/forge/schemas/events` for `schemas.changed`. Prefer it to `serve` during development.

```bash
schemaforge dev                              # PostgreSQL build: private in-memory database, no setup
schemaforge dev --keep                       # keep that database in .schemaforge/dev between runs
schemaforge dev --db-url postgres://...      # use another database (loopback only, unless --allow-remote-database)
schemaforge dev --admin-password <password>  # default: generated once per project, printed at start
```

A save that does not validate, or that the database refuses, leaves the last working version running. A save that deletes data waits for `y`; without a terminal, pass `--allow-destructive-migrations`. PostgreSQL refuses to run as root: use a normal user or `--db-url`.

#### `schema-forge serve`

Start the HTTP server with the SchemaForge extension via acton-service.

```
schema-forge serve                                         # default: localhost:3000
schema-forge serve -H 0.0.0.0 -p 8080                     # custom host/port
schema-forge serve --db-url postgres://user:pass@host/db   # PostgreSQL backend
schema-forge serve --db-url ws://localhost:8000             # SurrealDB backend
schema-forge serve --schemas src/schemas/                   # custom schema directory
schema-forge serve --log-level debug                        # log level override
schema-forge serve --admin-user admin --admin-password secret  # bootstrap admin credentials
```

Environment variables for admin: `FORGE_ADMIN_USER`, `FORGE_ADMIN_PASSWORD`.

The HTMX site surface was removed in commit `fdd4976`. The site UI is now a separate React + Vite + Tailwind + shadcn project generated by `schema-forge site generate` (see below). The backend serves only the REST API and auth endpoints — it does not serve HTML.

#### `schema-forge site generate`

Generates a standalone React app that talks to the running `schemaforge serve` instance via `/api/v1/forge/*`:

```
schema-forge site generate -s schemas -o site            # scaffold into ./site
schema-forge site generate --schema Order                # single schema only
schema-forge site generate --check                       # dry-run; exits non-zero on drift
schema-forge site generate --templates-dir ./site-templates  # override bundled .jinja templates
schema-forge site generate --force-user-files            # rare: re-scaffold Preserve shells too
```

Layout:

- `src/app/pages/<kebab>/{list,detail,edit}.tsx` — **Preserve** shells under `/app/*`. Thin files that import schema-driven symbols from their `.generated.tsx` sibling and compose the final page. Users own layout, charts, custom state, mutation intercepts. Scaffolded once; left alone on regen.
- `src/app/pages/<kebab>/{list,detail,edit}.generated.tsx` — **Owned** schema-driven siblings. Carry `columns`, `SORTABLE_FIELDS`, `FILTERABLE_FIELDS`, `ENUM_COLORS`, `<EntityFormFields>`, `<EntityDetailRows>`, `normalize*InitialValues`, `normalize*Payload`. Rewritten on every run so schema edits flow through automatically without touching the preserve shell. This is the #40 split — you should never need `--force-user-files` just to pick up new columns or form fields.
- `src/admin/*` — **Owned** runtime-dynamic admin shell mounted at `/admin/*`. Uses `describeSchema` + `listEntities` to render any schema the user has read access to, without per-entity codegen.
- `src/generated/*` — **Owned** typed API client, entity types, zod schemas, route manifest, formatters. Regenerated every run.
- `src/components/ui/*` — **Owned** vendored shadcn primitives (button, input, card, form, table, relation-select, error-block).
- `src/lib/auth.ts` — **Owned** PASETO token store, login, refresh scheduler.
- `Cargo.toml`-equivalent files (`package.json`, `src/main.tsx`, etc.) are **Owned**. User-land code lives in the per-entity Preserve shells under `src/app/pages/**`.

Use `--force-user-files` only when you deliberately want to reset the preserve shells back to the default scaffold — e.g. after a major template change you want to pick up, or to abandon experimental customizations. The common "I changed a schema" workflow needs no flag.

Use `--templates-dir` to shadow any `.jinja` file in the site templates tree without rebuilding the CLI; files present there override the baked-in templates. Iterate on a template, re-run `schema-forge site generate`, `pnpm dev`, and see the change immediately.

#### `schema-forge inspect [SCHEMA]`

Inspect registered schemas from the backend.

```
schema-forge inspect                    # list all schemas
schema-forge inspect Contact            # show specific schema details
schema-forge inspect Contact --detail   # detailed field information
schema-forge inspect --counts           # include entity counts per schema
schema-forge inspect --format json      # JSON output
```

#### `schema-forge export openapi [PATHS...]`

Export OpenAPI specification from schema files.

```
schema-forge export openapi                              # stdout
schema-forge export openapi -o api.json                  # write to file
schema-forge export openapi --base-path /api             # custom base path
schema-forge export openapi --spec-version 3.1.0         # OpenAPI version
```

#### `schema-forge policies list [SCHEMA]`

List generated Cedar authorization policies.

```
schema-forge policies list              # all schemas
schema-forge policies list Contact      # specific schema
```

#### `schema-forge policies regenerate [SCHEMA]`

Regenerate Cedar policy templates from schema `@access` annotations.

```
schema-forge policies regenerate                          # all schemas
schema-forge policies regenerate Contact                  # specific schema
schema-forge policies regenerate -o policies/generated/   # output directory
schema-forge policies regenerate --force                  # overwrite existing
```

#### `schema-forge policies validate [SCHEMA_PATHS...]`

Compile the full Cedar bundle (generated schema-forge policies + every `*.cedar` file under `--custom-dir`) into a `PolicyStore` and run **strict-mode** validation. Exits non-zero on any error so CI / pre-deploy hooks can gate releases on a passing bundle. This is the same compilation path the runtime uses; passing here means `serve` will mount the store cleanly.

```
schema-forge policies validate                                          # default: schemas/
schema-forge policies validate src/schemas/
schema-forge policies validate --custom-dir policies/custom/            # merge hand-written .cedar files
schema-forge policies validate --role-ranks policies/role_ranks.toml    # default path; missing = empty hierarchy
schema-forge policies validate --format json                            # machine-readable error report
```

Use this in CI before merging schema changes — strict-mode failures here are the same ones the runtime would refuse to hot-swap on `apply`, so catching them at PR time avoids deploys that would roll back automatically.

#### `schema-forge bootstrap-admin`

Seed the initial `platform_admin` user against the configured backend. Idempotent: refuses to run when other users already exist so provisioning pipelines (init containers, ansible playbooks, DR runbooks) can't accidentally double-seed. Reads backend connection settings from the same precedence chain as `serve` (CLI flag → env → config.toml).

```
schema-forge bootstrap-admin --password "$ADMIN_PASSWORD"
schema-forge bootstrap-admin --username root --password "$ADMIN_PASSWORD" --display-name "Root Operator"
SCHEMA_FORGE_BOOTSTRAP_ADMIN_PASSWORD="$ADMIN_PASSWORD" schema-forge bootstrap-admin
```

| Flag | Env Var | Default |
|------|---------|---------|
| `--username` | `SCHEMA_FORGE_BOOTSTRAP_ADMIN_USERNAME` | `admin` |
| `--password` | `SCHEMA_FORGE_BOOTSTRAP_ADMIN_PASSWORD` | (required) |
| `--display-name` | `SCHEMA_FORGE_BOOTSTRAP_ADMIN_DISPLAY_NAME` | `Administrator` |

The created row lands in the system `User` table (the same canonical store `EntityAuthStore` reads); the password is argon2-hashed into the `@hidden` `password_hash` field. Never prompted interactively — operators run this from non-interactive provisioning contexts.

#### `schema-forge hooks generate`

Scaffold a gRPC hook service (an `acton-service` Rust project) from schemas annotated with `@hook(...)`. You never hand-write the protobufs — `build.rs` compiles them and emits a `FileDescriptorSet` that SchemaForge loads at startup.

```
schema-forge hooks generate --all --schema-dir schemas --out-dir hooks-service
schema-forge hooks generate --schema Translation --out-dir translation-hooks
schema-forge hooks generate --all --regenerate     # one-shot: rewrite every Preserve file
```

- `--all` — combined project for every schema with hooks (recommended topology).
- `--schema <Name>` — per-schema project for independently-deployed services.
- `--regenerate` — full-rewrite escape hatch. Clobbers `main.rs`, `build.rs`, `src/hooks/mod.rs`, and `src/hooks/<schema>.rs` back to the default scaffold. Subsumes the legacy `--force-user-files` flag. Use only when you want to abandon customizations.

**Default mode is additive.** Adding a new `@hook`-annotated schema and re-running `schema-forge hooks generate --all` (with no flags) will splice the new schema into `src/main.rs` and `src/hooks/mod.rs` between stable `SCHEMAFORGE_HOOKS_*` marker comments, leaving every byte outside the markers untouched. Custom module imports (`mod api; mod guard;`), env-var validation, per-service constructor wiring, and hand-written `pub mod` lines all survive regen. Legacy projects (generated before the markers existed) are transparently upgraded to the marker-bounded layout on the first run under the new CLI — no user action required.

Per-schema Owned artifacts (proto files and `.prompt.md`) are always rewritten on every run regardless of flags — those are schema-derived and safe to regenerate.

Layout produced:

- **Preserve** — `Cargo.toml`, `build.rs`, `src/main.rs`, `src/hooks/mod.rs`, `src/hooks/<schema>.rs`. Written once, then user-owned. `main.rs` and `mod.rs` carry insertion markers so the generator can splice new schemas in without clobbering them. Keep the markers in place — remove them only if you want to opt out of additive updates.
- **Owned** — `proto/<schema>_hooks.proto`, `src/hooks/<schema>/<event>.prompt.md`. Rewritten on every run.

#### `schema-forge hooks list`

Enumerate every `@hook` annotation across a schema directory.

```
schema-forge hooks list --schema-dir schemas
```

#### `schema-forge hooks diff`

Compare two schema directories and report hook-level additions, removals, and intent changes. Use in CI to gate schema PRs on whether downstream hook services need regeneration.

```
schema-forge hooks diff schemas/old schemas/new
```

Markers: `+` added hook, `-` removed hook, `~` intent changed. The diff engine emits three migration steps — `AddHook`, `RemoveHook`, `ChangeHookIntent` — all **metadata-only** (no on-disk migration). The operator action is regenerating and redeploying the hook service so its proto matches the new schema shape.

#### `schema-forge token init-key`

Generate a 32-byte PASETO V4 symmetric key file.

```
schema-forge token init-key                       # default: ./keys/paseto.key
schema-forge token init-key --output /path/to/key
```

#### `schema-forge token generate`

Generate a PASETO token with specified claims.

```
schema-forge token generate --key ./keys/paseto.key --sub "user:admin" --roles platform_admin
schema-forge token generate --key ./keys/paseto.key --sub "user:jane" --roles sales,member --lifetime 7200
schema-forge token generate --key ./keys/paseto.key --sub "user:admin" --roles platform_admin --tenant-chain '[{"schema":"Organization","entity_id":"org-1"}]'
```

Use `platform_admin` for tokens that need to manage users or hit the file scan-complete endpoint. `admin` (or any other string) is just an application-defined role for use in `@access(...)` annotations and carries no platform-wide privileges.

| Flag | Default | Purpose |
|------|---------|---------|
| `--key <PATH>` | `./keys/paseto.key` | Path to symmetric key file |
| `--sub <SUBJECT>` | (required) | Subject claim, use `user:<id>` format |
| `--roles <ROLES>` | — | Comma-separated roles |
| `--lifetime <SECS>` | 3600 | Token lifetime in seconds |
| `--issuer <ISSUER>` | `schema-forge` | Issuer claim |
| `--tenant-chain <JSON>` | — | Tenant scope as JSON array |

#### `schema-forge completions <SHELL>`

Generate shell completion scripts.

```
schema-forge completions bash > ~/.bash_completion.d/schema-forge
schema-forge completions zsh > ~/.zfunc/_schema-forge
schema-forge completions fish > ~/.config/fish/completions/schema-forge.fish
```

Supported shells: `bash`, `zsh`, `fish`, `powershell`, `elvish`.

## REST API Endpoints

When running `schema-forge serve`, these routes are available:

### Core API

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/health` | Health check |
| GET | `/ready` | Readiness check |
| POST | `/api/v1/forge/schemas` | Create a schema (runtime) |
| GET | `/api/v1/forge/schemas` | List all schemas |
| GET | `/api/v1/forge/schemas/:name` | Get schema by name |
| PUT | `/api/v1/forge/schemas/:name` | Update a schema |
| DELETE | `/api/v1/forge/schemas/:name` | Delete a schema |
| POST | `/api/v1/forge/schemas/:schema/entities` | Create entity |
| GET | `/api/v1/forge/schemas/:schema/entities` | List entities (filter, sort, paginate, `?resolve=false` via query params) |
| POST | `/api/v1/forge/schemas/:schema/entities/query` | Query entities with JSON filter body (body field `resolve: bool`) |
| GET | `/api/v1/forge/schemas/:schema/entities/:id` | Get entity by ID (supports `?resolve=false`) |
| PUT | `/api/v1/forge/schemas/:schema/entities/:id` | Update entity |
| DELETE | `/api/v1/forge/schemas/:schema/entities/:id` | Delete entity |

Entity create/update request body format:
```json
{"fields": {"name": "value", "active": true}}
```

All API routes (except `/health`, `/ready`, and `/api/v1/forge/auth/login`) require a PASETO bearer token in the `Authorization` header.

### File Field Endpoints (`/api/v1/forge/schemas/:schema/entities/:id/fields/:field/*`)

Present for every `file`-typed field. The runtime never handles upload bytes — clients PUT directly to S3 using a presigned URL minted by the runtime. Downloads follow the field's `access` setting (presigned redirect or proxied stream).

| Method | Path | Purpose |
|--------|------|---------|
| POST | `.../upload-url` | Mint a presigned PUT URL. Requires `Write` access. Body: `{ filename, mime, size }`. Response: `{ upload_url, key, headers, expires_at }`. Fires `before_upload` hook (blocking). |
| POST | `.../confirm-upload` | Verify the upload landed via `HeadObject` and persist a `FileAttachment` onto the entity. Body: `{ key, checksum_sha256? }`. Transitions to `scanning` (if `on_scan_complete` hook exists) or `available`. Fires `after_upload` hook (detached). |
| GET | `.../fields/{field}` | Download. Presigned mode: 302 to signed S3 URL (`?redirect=false` returns JSON `{url}`). Proxied mode: streams bytes through the runtime, re-checking authz. Refuses with 409 unless `status == "available"`. |
| POST | `.../scan-complete` | Scanner callback. **Requires `platform_admin` role.** Body: `{ status: "available"\|"quarantined", reason? }`. Only valid from state `scanning`. Fires `on_scan_complete` hook. |

See [storage-reference.md](storage-reference.md) for the full upload flow, state machine, bucket layout, and scanner integration walkthrough.

### Auth (`/api/v1/forge/auth/*`)

| Method | Path | Purpose |
|--------|------|---------|
| POST | `/api/v1/forge/auth/login` | Exchange username+password for a PASETO token. Response body: `{ token, expires_at, roles }`. |
| POST | `/api/v1/forge/auth/refresh` | Exchange a still-valid bearer for a fresh token (same 1-hour expiry). Same response body as login. Returns 401 if no/expired token. |

Optional `oauth` builds add public provider discovery, start/callback redirects, and a
60-second single-use code exchange. `[schema_forge.auth.oauth]` controls signup,
frontend return destinations, and password login. Provider credentials remain in
`[auth.oauth.providers.<name>]`. Linked provider/subject identities appear in
`GET /auth/me`. See [OAuth login](../../docs/oauth-login.md) for the redirect
contract, signed invite grants, passwordless accounts, and configuration.

The React site's `src/lib/auth.ts` stores the token in `sessionStorage`, schedules a silent refresh ~5 minutes before expiry, and retries any 401 once through `/auth/refresh` before bouncing the user back to `/login`.

### Users (`/api/v1/forge/users`)

Schema-forge-native user management backed by `EntityAuthStore` — the user table **is** the system `User` schema, not a parallel `_forge_users` store. Every endpoint routes through Cedar; there are no hand-written role string-matches in the handlers.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/api/v1/forge/users` | List users. Cedar evaluates `Action::"ListUser"` on each row; rows the principal can't read are filtered out before serialization. The `password_hash` field is stripped at the entity layer via `@hidden` regardless of role. |
| POST | `/api/v1/forge/users` | Create a user. Body: `{ username, password, roles, display_name? }`. Cedar evaluates `Action::"CreateUser"` against a synthetic target carrying the requested roles' computed `role_rank` — so a non-platform-admin caller cannot grant `platform_admin` (or any role outranking themselves) because the resulting principal would outrank them. |
| DELETE | `/api/v1/forge/users/:username` | Delete a user. Cedar evaluates `Action::"DeleteUser"` against the target's actual `role_rank`. Additionally refuses to delete the last `platform_admin` with `409 Conflict { error: "conflict", reason: "last_platform_admin", message: "..." }` so the instance can never be left without one. |
| POST | `/api/v1/forge/users/:username/password` | Change password. `platform_admin` may target any user; everyone else may only change their own (`sub` claim must equal `:username`). Body: `{ password }`. |

**No-upward-visibility guard**: list/create/delete are gated by the canonical role-rank rule `principal.role_rank >= resource.role_rank`. `role_rank` is computed server-side as the maximum rank in the user's `roles` list, looked up from `policies/role_ranks.toml` — `platform_admin` is hardcoded to `i64::MAX` and the loader rejects any attempt to redefine it.

**Bootstrap**: use `schema-forge bootstrap-admin --password "$ADMIN_PASSWORD"` for first-run provisioning. The bootstrap user is granted `["platform_admin"]` — not `["admin"]`. Use `schema-forge token generate ... --roles platform_admin` to mint a token with the equivalent permissions.

**Distinction**: `"admin"` is now a free string for application authors. Declaring `@access(write: ["admin"])` on a schema names an in-app role with no platform-wide privileges. Only `platform_admin` bypasses schema-/field-/tenant-level access checks and gates the `/users` endpoints.

## Configuration

### config.toml

Schema-forge does **not** maintain its own config layer. All runtime configuration goes through acton-service's canonical `Config<SchemaForgeConfig>` — schema-forge-specific fields live under `[schema_forge.*]` (the `T` parameter), everything else uses acton-service's standard sections.

**Discovery order**, highest priority first:
1. `--config <PATH>` flag (passes through to `acton_service::Config::load_from`)
2. Acton's XDG search: `./config.toml`, `~/.config/acton-service/schemaforge/config.toml`, `/etc/acton-service/schemaforge/config.toml`
3. `ACTON_*` env vars layer on top of whatever file was loaded (highest priority below the CLI flags)

```toml
# SurrealDB backend — a SurrealDB-flavored URL goes here.
[surrealdb]
url = "ws://localhost:8000"
namespace = "schemaforge"
database = "dev"
# Optional credentials (or set ACTON_SURREALDB__USERNAME / ACTON_SURREALDB__PASSWORD env vars)
# username = "root"
# password = "..."

# PostgreSQL backend — uncomment to switch (mutually exclusive with [surrealdb]).
# [database]
# url = "postgres://user:pass@localhost:5432/schemaforge"
# max_connections = 50
# min_connections = 5

[token]
format = "paseto"
version = "v4"
purpose = "local"
key_path = "./keys/paseto.key"
issuer = "schemaforge"

# Storage backends for `file` field types. Each schema `file(bucket: "NAME")`
# declaration must resolve to a backend declared here, or startup fails.
[schema_forge.storage]
default_presign_ttl_secs = 300

[schema_forge.storage.backends.documents]
endpoint = "http://127.0.0.1:9100"       # MinIO in dev; omit for AWS regional
region = "us-east-1"
bucket = "forge-documents"
access_key_id = "${S3_ACCESS_KEY}"
secret_access_key = "${S3_SECRET_KEY}"
force_path_style = true                   # required for MinIO
presign_ttl_secs = 300

# Principal claim → Cedar attribute mappings. Each subsection name becomes
# an optional attribute on `Forge::Principal`; custom Cedar policies must
# guard reads with `principal has X && ...`. See principal-claims-reference.md.
[schema_forge.authz.principal_claims.client_org_id]
type     = "string"
required = true                           # daemon must populate or refuse login
source   = { user_field = "client_org_id" }   # IN-side: project User column at login

[schema_forge.authz.principal_claims.team_ids]
type   = "set_of_string"
source = { user_field = "team_ids" }      # text[] on User → set_of_string in token

[schema_forge.authz.principal_claims.tier]
type     = "long"
required = true                           # token missing this claim → 401
# no `source` — bearer/CLI supplies it out-of-band
```

**Backend selection** is by section: `[database]` → PostgreSQL, `[surrealdb]` → SurrealDB. Declaring both is a startup error (the operator must remove one or override with `--db-url`). Neither declared falls back to a dev SurrealDB at `ws://localhost:8000` for zero-config development.

**CLI overrides on the canonical config**: `--db-url <URL>` rewrites the matching section in-place (postgres URL → `[database].url`, anything else → `[surrealdb].url`) **and clears the other section** so acton-service can never spawn a leftover pool against a different backend. `--db-ns` / `--db-name` override `[surrealdb].namespace` / `.database`. Pool-sizing knobs the operator set in config.toml (`max_connections`, retries, etc.) survive the URL override — only the URL is rewritten.

### Environment Variables

Acton-service-native overrides use the `ACTON_*` prefix and `__` between table
segments. Single underscores within a field name stay intact, for example
`ACTON_RATE_LIMIT__PER_USER_RPM`. Unambiguous legacy names still work; ambiguous
or unresolved compound names fail with a migration error. Framework tables
reject unknown keys. SchemaForge settings belong under `[schema_forge.*]`.

| Variable | Purpose |
|----------|---------|
| `ACTON_DATABASE__URL` | Override `[database].url` (PostgreSQL) |
| `ACTON_SURREALDB__URL` | Override `[surrealdb].url` |
| `ACTON_SURREALDB__NAMESPACE` | Override `[surrealdb].namespace` |
| `ACTON_SURREALDB__DATABASE` | Override `[surrealdb].database` |
| `ACTON_SURREALDB__USERNAME` | SurrealDB credentials (replaces the removed `SCHEMA_FORGE_DB_USER`) |
| `ACTON_SURREALDB__PASSWORD` | SurrealDB credentials (replaces the removed `SCHEMA_FORGE_DB_PASS`) |

Schema-forge CLI-flag aliases (clap `env = "..."` mappings; equivalent to passing the flag):

| Variable | Equivalent flag | Purpose |
|----------|-----------------|---------|
| `SCHEMA_FORGE_DB_URL` | `--db-url` | Connection URL; backend is auto-detected from the scheme |
| `SCHEMA_FORGE_DB_NS` | `--db-ns` | SurrealDB namespace |
| `SCHEMA_FORGE_DB_NAME` | `--db-name` | SurrealDB database name |
| `SCHEMA_FORGE_CONFIG` | `--config` | Config file path |
| `FORGE_ADMIN_USER` | `--admin-user` | Seed admin username (bootstraps the PASETO login store on first run; user is granted `["platform_admin"]`) |
| `FORGE_ADMIN_PASSWORD` | `--admin-password` | Seed admin password |

> **Migration notes (v0.21.0, breaking)**:
> - The old hybrid `[database] url = "ws://..."` (URL-scheme-detected) layout is gone — move SurrealDB URLs to `[surrealdb]`, leave `[database]` for PostgreSQL.
> - The `[cli]` section (`default_schema_dir` / `default_policy_dir`) was never read at runtime; remove it.
> - `SCHEMA_FORGE_DB_USER` / `SCHEMA_FORGE_DB_PASS` env vars are removed; use `ACTON_SURREALDB__USERNAME` / `ACTON_SURREALDB__PASSWORD`.
> - The bootstrap admin user is now granted `platform_admin` (not `admin`) — see [Users](#users-apiv1forgeusers) for the role split.
>
> **Migration notes (v0.22.0, breaking)**:
> - Authorization is now Cedar-canonical end-to-end. The legacy `Permission` and `Role` system schemas have been removed; their data was never used at runtime once the Cedar engine landed. Drop them from any custom seed scripts.
> - The legacy `_forge_users` parallel store is gone. User accounts live in the canonical system `User` schema and are read through `EntityAuthStore`. First-run provisioning now goes through `schema-forge bootstrap-admin` (or the existing `--admin-user` / `FORGE_ADMIN_USER` seeding on `serve`, which was rewired to `EntityAuthStore`). Existing `_forge_users` rows must be migrated into the `User` table — there is no automatic backfill.
> - Custom Cedar policies (under `policies/custom/`) are now strict-mode-validated on every load. Policies that compiled under the previous lenient mode but reference unknown attributes / actions / entity types will fail validation; run `schema-forge policies validate` to surface every issue at once.
> - Add `policies/role_ranks.toml` with the operator-controlled rank for any custom role you reference in policies. Missing ranks fail the bundle. `platform_admin` is reserved and cannot appear in this file.

### policies/role_ranks.toml

The role-name → numeric-rank map that gates user-mgmt and any policy that compares `principal.role_rank` against `resource.role_rank`. Lives in version control alongside the policies it governs. Missing file is treated as "platform_admin only".

```toml
# policies/role_ranks.toml
#
# Numeric ranks define the no-upward-visibility hierarchy. A principal can
# manage / see another user only when principal.role_rank >= target.role_rank.
# `platform_admin` is hardcoded to i64::MAX and MUST NOT appear here.

[roles]
admin    = 1000
manager  = 500
member   = 100
```

Validate the bundle (policies + ranks) before committing:

```
schema-forge policies validate --custom-dir policies/custom/ --role-ranks policies/role_ranks.toml
```

## Database Backends

### SurrealDB (default feature)

The default backend. Uses WebSocket (ws://) or HTTP connections with namespace/database selection.

```
schema-forge serve --db-url ws://localhost:8000 --db-ns myapp --db-name prod
```

### PostgreSQL (postgres feature)

Available when built with `--features postgres`. Uses connection URL with embedded credentials. Creates real PostgreSQL tables with proper types, CHECK constraints, indexes, and foreign keys.

```
schema-forge serve --db-url postgres://user:pass@host:5432/dbname
```

The two backends are **mutually exclusive** at build time (enforced by acton-service). The binary ships with one or the other.

## Quick Reference — DSL Field Types

| Type | Syntax | Constraints |
|------|--------|-------------|
| Text | `text` or `text(max: N)` | max character length |
| Rich Text | `richtext` | formatted/HTML content |
| Integer | `integer` or `integer(min: M, max: N)` | min/max bounds |
| Float | `float` or `float(precision: N)` | decimal places |
| Boolean | `boolean` | none |
| DateTime | `datetime` | ISO 8601 timestamps |
| Duration | `duration` | time span; signed nanoseconds (≈±292y); negative rejected on SurrealDB |
| Bytes | `bytes` or `bytes(max: N)` | raw binary; `max` = byte length; `base64.encode/decode` in CEL |
| Enum | `enum("a", "b", "c")` | 1+ variants, no duplicates |
| JSON | `json` | flexible unstructured data |
| Map | `map<text, V>` | open-keyed, homogeneous values; key must be `text` |
| File | `file(bucket: "docs", max_size: "25MB", mime: [...], access: "presigned")` | S3-backed attachment; see [storage-reference.md](storage-reference.md) |
| Relation (one) | `-> TargetSchema` | target must be PascalCase |
| Relation (many) | `-> TargetSchema[]` | Derived inverse view if target has `-> Self` FK back (read-only); else stored array of refs. |
| Array | `text[]`, `integer[]`, etc. | `[]` suffix on primitives |
| Composite | `composite { field: type }` | nested field definitions |

## Quick Reference — Modifiers

| Modifier | Syntax | Effect |
|----------|--------|--------|
| Required | `required` | field must have a non-null value |
| Indexed | `indexed` | indexed for fast lookups |
| Unique | `unique` | values must be unique (per-tenant for `@tenant(parent: ...)` schemas, table-wide otherwise) |
| Default | `default(value)` | value when field omitted |

**Default value syntax:** `default("text")`, `default(42)`, `default(3.14)`, `default(true)`

**`unique` rules:**
- Allowed on `text`, `integer`, `float`, `datetime`, `enum`. Other types are a parse error (`UniqueOnUnsupportedType`) — `richtext`, `json`, `boolean`, arrays, `composite`, `relation`, `file`.
- For a `@tenant(parent: "...")` schema the underlying constraint is composite on `(_tenant, field)`; two tenants can hold the same value.
- For a `@tenant(root)` schema it is a plain table-wide constraint on `(field)`. A root's rows *are* the tenants, so there is no outer tenant to scope them by. (Earlier releases scoped them to `(_tenant, field)` like a child, which silently accepted every duplicate — `_tenant` is empty on a platform-level create and SQL treats NULLs as distinct. See #134 and the CHANGELOG migration note if you have a database applied before the fix.)
- Adding `unique` to a column with existing duplicates fails at apply time. The migration step `AddUnique` is classified `review`; clean duplicate data first. This informational class does not require `--force`, and `--force` cannot bypass database constraints.
- A write that collides returns **HTTP 409** with body `{ "error": "unique_violation", "schema": "...", "field": "...", "message": "..." }`. Generated edit forms route this onto the offending field via `react-hook-form`'s `setError`.

## Quick Reference — Annotations

### Schema-Level (before `schema` keyword)

| Annotation | Syntax | Purpose |
|------------|--------|---------|
| Version | `@version(N)` | schema version (positive integer) |
| Display | `@display("field_name")` | primary display field |
| System | `@system` | protected system schema |
| Tenant Root | `@tenant(root)` | multi-tenant root entity |
| Tenant Child | `@tenant(parent: "ParentSchema")` | scoped to parent tenant |
| Access | `@access(read: [...], write: [...], delete: [...])` | role-based access control |
| Dashboard | `@dashboard(widgets: [...], layout: "...", ...)` | dashboard configuration |
| Hook | `@hook(event) """intent"""` | declare a lifecycle hook (see hooks-reference.md) |

### Field-Level (after modifiers on a field line)

| Annotation | Syntax | Purpose |
|------------|--------|---------|
| Owner | `@owner` | record ownership tracking |
| Widget | `@widget("type")` | UI widget hint (closed 17-token vocabulary) |
| Kanban Column | `@kanban_column` | kanban grouping column |
| Format | `@format("type")` | display format (closed 7-token vocabulary) |
| Field Access | `@field_access(read: [...], write: [...])` | field-level access control |
| List Hint | `@list(primary\|column\|hidden)` | list-view column curation |
| Enum Colors | `@enum_colors(variant: "color", ...)` | semantic color tokens per enum variant |
| Require | `@require("cel_expr", "message")` | write-time validation; rejects with `message` (422) unless the CEL predicate is `true`. Fail-closed. |
| Compute | `@compute("cel_expr")` | server-derived value; computed at write time and stored, overwriting client input |
| Default | `@default("cel_expr")` | computed insert-time default; fills an absent/null field on create (distinct from the `default(value)` literal modifier) |
| Hidden | `@hidden` | language-level secret guard — field is invisible to every API surface (REST, GraphQL, list, query, get) and rejected in any client-supplied request body; Cedar policy generation skips it so it never surfaces as a resource attribute. Backend code that legitimately needs the value (e.g. `EntityAuthStore` reading `password_hash`) reads the entity directly, bypassing the API layer. |

**New in v0.17.0:**

- `@list(hint)` drives the generated list page. Resolution ladder: explicit hint wins → the `@display("...")` field auto-promotes to `primary` when no explicit primary is declared → `rich_text`, `composite`, `array`, `relation_one`, `relation_many`, and `json` fields default to `hidden` → everything else defaults to `column`. At most one `@list(primary)` per schema (parse error otherwise). `@list(column)` on a relation field opts it back in to list display and the generator renders the resolved `<field>__display` label as a linked cell.
- `@enum_colors(...)` maps enum variant names to a closed color vocabulary: `neutral`, `gray`, `red`, `amber`, `green`, `blue`, `purple`, `violet`, `teal`, `rose`. Only allowed on enum fields; every key must match an existing variant (parse error otherwise). Drives the generated `EnumBadge` component in `list.tsx` with Tailwind classes per token.

## Quick Reference — Write-Time Rules (`@require` / `@compute` / `@default`)

Field-level annotations carrying a **CEL expression** evaluated at write time by SchemaForge's own pure CEL engine (no upstream `cel` dependency; ADR-0002). They are **in-process and fail-closed** — no gRPC round-trip — and run *before* any hook. The expression is syntax-validated at parse time and **type-checked against the schema's field types at apply time**.

```
schema Booking {
    starts_at: datetime @require("starts_at >= now", "start cannot be in the past")
    seats:     integer  @require("seats >= 1 && seats <= 8", "1–8 seats")
    reference: text     @compute("'BK-' + string(seats)")
    status:    enum("open", "closed") @default("'open'")
    created_at: datetime @default("now")
}
```

| Annotation | Fires | Effect |
|---|---|---|
| `@require("expr", "msg")` | create + update | Rejects the write (422 with `msg`) unless `expr` is exactly `true`. A non-boolean / eval error is a 500 — a broken predicate never lets a write through. |
| `@compute("expr")` | create + update | Stores the computed value, overwriting any client-supplied value. Computes chain in field order. |
| `@default("expr")` | create only | Fills the field when absent/null, before `@compute`. Insert-only; no effect on update/patch. |

**Bindings available in any rule expression:** every field by snake_case name · `now` (request-time `timestamp` — a variable, *not* a `now()` function; the engine is pure) · `principal` (`.sub`, `.email`, `.username`, `.roles`, `.perms`).

**Cross-entity reads (`@require` only):** `related.<F>.<col>` dereferences a single-valued relation field `F` to its committed, **tenant-scoped** related row, e.g. `@require("status != 'closed' || related.approval.state == 'granted'", "...")`. Single hop only; fail-closed if the row is absent/null/tenant-hidden; multi-hop and to-many are rejected with a clear error.

**Evaluation order:** `@default → @compute → @require → before_validate / before_change hooks → PERSIST → { after_* hooks, webhook }`. Rules are pure and cheap, so a `@require` rejection short-circuits the whole write before any hook round-trip and before persistence.

**Rules vs. hooks:** reach for `@require`/`@compute`/`@default` for validation, derived values, and defaults that depend only on the record, `now`, the caller, and a single related row — they need no external service. Reach for a `@hook` when the logic needs **external I/O** (call another API, enrich from a third-party source, publish an event). This is the "reduce reliance on gRPC hooks" split.

See [dsl-reference.md](dsl-reference.md) for full semantics, bindings, and fail-closed details.

## Quick Reference — Lifecycle Hooks

Hooks let schemas call out to an external gRPC service at well-defined lifecycle events. The implementation lives in a separate `acton-service` project — SchemaForge itself only dispatches. Three properties matter:

- **Declared in the schema.** Adding `@hook(event)` is the only change you make inside SchemaForge.
- **Typed per-schema wire format.** `schema-forge hooks generate` emits a proto whose fields match the schema exactly — no untyped JSON envelope.
- **Zero cost when unused.** Schemas without `@hook` annotations pay no dispatcher overhead; read-side hooks early-exit on a per-event check.

### Declaring a hook

```schema
@hook(before_change) """Normalize source_text and call the external translation API"""
@hook(after_change) """Publish a translation.completed event to NATS"""
schema Translation {
    source_text: text required
    translated_text: text
    language: text
    created_at: datetime
}
```

The intent string is natural-language documentation baked into generated stubs and `.prompt.md` files — it is not executed code. A schema may declare multiple `@hook` lines (one per event); declaring the same event twice is a parse error. Hooks are **opt-in per event** — SchemaForge only dispatches for events that appear on the schema.

### Lifecycle events

| Event (DSL) | Fires on | Blocking? | May abort? | May modify? |
|---|---|---|---|---|
| `before_change` | POST/PUT | yes | yes | yes |
| `after_change` | POST/PUT | no (fire-and-forget) | no | no |
| `before_delete` | DELETE | yes | yes | n/a |
| `after_delete` | DELETE | no (fire-and-forget) | no | n/a |
| `before_read` | GET one, GET list, POST query | yes | yes | n/a |
| `after_read` | GET one | yes | yes | yes |
| `before_upload` | `POST /upload-url` (file fields) | yes | yes | n/a |
| `after_upload` | `POST /confirm-upload` (file fields) | no (detached) | no | n/a |
| `on_scan_complete` | `POST /scan-complete` (file fields) | no (detached) | no | n/a |
| `before_validate` | POST/PUT | yes | yes | yes |

`before_validate` is now dispatched: it fires on create/update/patch *after* the write-time rule phases (`@default`/`@compute`/`@require`) and *before* `before_change`, so a hook can mutate or add fields ahead of persistence-side validation. For simple record-local validation prefer a `@require` rule (in-process, no gRPC); use `before_validate`/`before_change` when the check needs external I/O. For async work use the corresponding `after_*` event — fire-and-forget failures are logged, never reach the client, and the entity is already committed when they fire. For file-field scanners, use `after_upload` to run AV/OCR against the presigned `download_url` in the request, then post the verdict back via the `/scan-complete` endpoint (which in turn fires `on_scan_complete`).

### Workflow summary

1. Annotate schemas with `@hook(event) """intent"""`.
2. `schema-forge hooks generate --all --schema-dir schemas --out-dir hooks-service`.
3. Implement each stub in `src/hooks/<schema>.rs`. Return `abort_reason: Some(...)` to reject (becomes a 422 `hook_aborted`); set optional response fields to overwrite the entity before persistence.
4. `cargo run` the hook service on its own port.
5. Configure `[schema_forge.hooks]` with `enabled = true` and a `[[schema_forge.hooks.bindings]]` entry per `(schema, event)` pair (see config fragment below).
6. Restart SchemaForge; startup logs `Hook dispatcher initialized with N binding(s)`.

### Config fragment

```toml
[schema_forge.hooks]
enabled = true
default_timeout_ms = 5000
max_concurrent_async = 100

[[schema_forge.hooks.bindings]]
schema = "Translation"
event = "BeforeChange"              # PascalCase in config, snake_case in DSL
endpoint = "http://hooks-service:9090"
required = true
descriptor_path = "/var/lib/schemaforge/hooks_descriptor.bin"
```

- `required = true`: transport failures (timeout, unreachable) fail the CRUD request (503 `hook_timeout` / `hook_unavailable`).
- `required = false`: transport failures are logged and the operation proceeds.
- **Explicit aborts always propagate** regardless of `required` — a returned `abort_reason` is always a 422.
- `descriptor_path` must point to the `FileDescriptorSet` binary the scaffold's `build.rs` emits (available via `HOOKS_DESCRIPTOR_PATH` build-env). SchemaForge validates bindings at startup and fails fast if descriptors are missing or don't contain the expected `{Schema}Hooks` service.

### Common pitfalls

| Mistake | Fix |
|---|---|
| `@hook(BeforeChange)` in DSL | Use `snake_case` (`before_change`) in `.schema` files |
| `event = "before_change"` in config | Use PascalCase (`BeforeChange`) in `config.toml` |
| Using `--regenerate` to pick up a new schema | Don't. Additive default splices it in — `--regenerate` wipes your customizations |
| Removing the `SCHEMAFORGE_HOOKS_*` marker comments from `main.rs` / `mod.rs` | You'll silently opt out of additive updates and get a "markers missing" warning on the next run |
| Expecting `after_change` to block writes | It's fire-and-forget — use `before_change` for anything load-bearing |
| Deploying schema change without regenerating hooks | Schema field additions change request messages — rerun `hooks generate` and redeploy the hook service before rolling the schema forward |
| Empty response body on fire-and-forget | Correct — `after_*` response messages are empty by design |

For the full walkthrough — dispatch flow diagrams, wire format contract (service/method naming, field tag layout, DSL→proto type mapping), the complete failure-mode matrix, observability/log lines, and hook migration semantics — see [hooks-reference.md](hooks-reference.md).

## Core Pattern — Minimal Schema

```
schema Contact {
    name:    text(max: 255) required indexed
    email:   text required indexed
    phone:   text
    active:  boolean default(true)
}
```

Every schema needs:
- `schema` keyword + PascalCase name + `{ fields }`
- At least one field
- Fields use snake_case names

## What SchemaForge Generates

From a `.schema` file, SchemaForge produces:

1. **Database tables** — DDL matching the backend (PostgreSQL: `CREATE TABLE` with constraints; SurrealDB: `DEFINE TABLE` + `DEFINE FIELD`)
2. **REST API routes** — CRUD endpoints at `/api/v1/forge/schemas/{schema}/entities`
3. **Migrations** — diff-based, atomic steps with safety classification
4. **Cedar policies + a compiled `PolicyStore`** — every `@access` / `@field_access` / `@tenant` / `@owner` annotation lowers into Cedar policy text, gets validated in **strict mode** against a generated Cedar schema, and is mounted as a hot-swappable `PolicyStore` snapshot (via `ArcSwap`) that every authorization check runs against. There is no parallel custom-guard path — Cedar is canonical.
5. **OpenAPI spec** — dynamic generation from schema registry

### Authorization model — Cedar-canonical

- **Single decision path.** Every read/write/delete decision (REST handler, GraphQL resolver, file-field endpoint, user-mgmt route) calls `authz::engine::authorize` and is bound by Cedar's verdict. There are no role string-matches living outside the policy bundle.
- **Atomic hot-recompile.** `POST /api/v1/forge/schemas` and `apply` mutate the registry tentatively, recompile a fresh `PolicyStore` snapshot, validate it strict-mode, and only then atomically swap. Any compile/validate failure reverts the registry mutation — the running server never falls into a state where Cedar can't decide the authz question, and never serves a partially-applied policy bundle.
- **Pre-validate before persistence.** On runtime schema changes the operator's bundle is dry-run *before* the DB migration runs, so a bad policy never produces an orphaned table.
- **Tenant guard policy.** Every multi-tenant schema gets a generated `forbid` policy that rejects access when `resource._tenant` is set and the principal isn't a member (with `platform_admin` as the only escape). Cross-tenant access is enforced at the record level, not just at the query layer.
- **`platform_admin` is hardcoded.** Reserved role name `platform_admin` is rank `i64::MAX`. The `role_ranks.toml` loader rejects any attempt to redefine it. All other role names are application-defined and ranked in the operator-controlled file.
- **Cedar entities exclude `@hidden`.** Hidden fields are stripped before resource attributes are built — Cedar policies cannot reference them, even by mistake.
- **Operator-defined principal attributes.** `[schema_forge.authz.principal_claims]` maps PASETO `custom` claims onto optional `Forge::Principal` attributes (`string`, `long`, `bool`, `set_of_string`). Custom Cedar policies must guard reads with `principal has X && ...`; unguarded references fail strict validation. `required = true` mappings reject tokens missing the claim with 401 before any policy runs. Mappings require a daemon restart — schema mutations recompile against the current mappings, not re-read TOML. See [principal-claims-reference.md](principal-claims-reference.md).
- **IN-side: project User columns into the token at login.** Add `source = { user_field = "<f>" }` to a mapping and the daemon reads that column off the User row at every `/auth/login` and `/auth/refresh`, populating the `custom` claim before the token is signed. Closes the loop with the OUT-side: `required = true` deployments no longer 401 every login. Projection vocabulary: `text → string`, `integer → long`, `boolean → bool`, `text[] → set_of_string`, `-> Target → string` (target id), `-> Target[] → set_of_string`. Other DSL types (richtext/json/file/datetime/enum/composite/integer[]) abort startup with a clear error. `@hidden` source fields are refused at config load. Refresh re-reads on every call — no claim copy-forward, so role/org reassignments take effect on next refresh. Required + null source field → 401. CLI counterpart: `schemaforge token generate --custom-claim-{string,long,bool,set-string} k=v` for out-of-band issuance. See [principal-claims-reference.md](principal-claims-reference.md) §9.

## Common Mistakes

| Mistake | Fix |
|---------|-----|
| `schema contact` (lowercase) | `schema Contact` (PascalCase) |
| `firstName: text` (camelCase) | `first_name: text` (snake_case) |
| `enum()` (empty variants) | `enum("a", "b")` (at least 1 variant) |
| `integer(min: 100, max: 50)` | `integer(min: 50, max: 100)` (min <= max) |
| `@version(0)` | `@version(1)` (must be >= 1) |
| Missing `{}` after schema name | `schema Name { ... }` |
| Field without type | `name: text` (colon + type required) |
| `-> contact` (lowercase relation) | `-> Contact` (PascalCase target) |
| Entity body without `fields` wrapper | `{"fields": {"name": "value"}}` |
| `active: boolean unique` (or `json` / array / relation / file / composite / richtext) | Move `unique` to a `text`/`integer`/`float`/`datetime`/`enum` field — those are the only types it's allowed on |
| Expecting `unique` on a `@tenant(parent: ...)` schema to be table-wide | It's **per-tenant**: different tenants may hold the same value. For cross-tenant uniqueness, drop the `@tenant` annotation or move the field onto the tenant-root entity, where `unique` *is* table-wide |
| Adding `unique` in a migration against a column with existing duplicates | Clean the duplicates first; `AddUnique` is classified `review` and the apply will fail otherwise |

## Additional Resources

For complete details, load these supporting files:

- For **anything on the platform layer** — auth, accounts, sessions, TLS/mTLS, gRPC transport, rate
  limiting, resilience, audit, health checks, metrics, caching, pagination, background workers — use
  the **`acton-service-features` skill**, and run `cargo info acton-service --verbose` for the
  authoritative current feature list. See "Before You Build" above for why this comes first. The
  framework source is at `~/code/active/acton-service`; its `CHANGELOG.md` is the reference for
  which security fixes a given pin does or does not include.
- For **complete syntax reference** including EBNF grammar, all annotation parameters, and constraint details, see [dsl-reference.md](dsl-reference.md)
- For **annotated real-world examples** covering CRM, multi-tenant, project management, and HR domains, see [examples.md](examples.md)
- For **design patterns** including multi-tenancy, access control, dashboards, composites, relations, and widget selection, see [patterns.md](patterns.md)
- For the **React site generator** — `schema-forge site generate` workflow, Preserve vs Owned files, `/app/*` vs `/admin/*` route trees, `--templates-dir` override loader, and the PASETO login flow — see `docs/site-guide.md` in the schemaforge repo
- For **query API** including filtering, sorting, pagination, query-string operators, JSON body queries, type coercion, and access control, see [query-api-reference.md](query-api-reference.md)
- For **bulk export** — the `@export` / `@exportable` annotations, the intersection rule (`@exportable` ∩ readable), the distinct Cedar `Export{Entity}` action vs. `Read`, the sync-stream vs. supervised-async-job routing, the `DynamicValue → cell/value` flatten policy table, the `[schema_forge.export]` row ceiling + per-subject rate limit, the `forge.export.*` AU-2 audit trail, the `POST .../entities/export` / `GET .../exports/{job_id}` endpoints, the `schemaforge entity export` CLI, and the error paths (403 export-denied, 413 over-cap, 422 deferred, 429 rate-limited), see [export.md](export.md)
- For **lifecycle hooks** including the `@hook` annotation, all lifecycle events, dispatch flow diagrams, the hook-service scaffold layout, wire format contract, config bindings, failure-mode matrix, and `hooks list` / `hooks diff` evolution, see [hooks-reference.md](hooks-reference.md)
- For **`file` fields and S3 storage** — DSL syntax (`bucket`, `max_size`, `mime`, `access`), `[schema_forge.storage]` config for MinIO / AWS / R2 / Wasabi, the three-endpoint upload flow, `pending → uploaded → scanning → available|quarantined|rejected` state machine, scanner integration via `before_upload` / `after_upload` / `on_scan_complete` hooks and the `/scan-complete` callback, bucket layout, and operational failure modes, see [storage-reference.md](storage-reference.md)
- For **operator-defined principal attributes** — the `[schema_forge.authz.principal_claims]` config surface, mapping PASETO custom claims onto optional `Forge::Principal` attributes (OUT-side), the `principal has X && ...` guard requirement under Cedar 4.x strict mode, the 401 path for `required = true` mappings, the four-type vocabulary (`string`, `long`, `bool`, `set_of_string`), validation rules, restart-required hot-reload limitation, the **IN-side** `source = { user_field = "<f>" }` projection at login/refresh (full DSL-type → claim-type table, refresh re-read semantics, `@hidden`-rejection rule, startup validation contract), the CLI's `--custom-claim-{string,long,bool,set-string}` flags for out-of-band issuance, and worked per-org file-scoping examples (both bearer-supplied and User-row-driven), see [principal-claims-reference.md](principal-claims-reference.md)

### Audit access (v0.42.0)

Platform administrators can use `/api/v1/forge/audit/status`, `/audit/events` and `/audit/verify` for deployment-wide audit browsing and bounded chain checks. Reuses acton-service 0.42.0 storage, including the 0.40.1 suffix-verification fix. Tenant administrators cannot access these routes. See [audit API reference](../../docs/audit-api-reference.md) for the field projection, fixed upper sequence pagination, limits, permission flags and verification trust boundaries.


### Safe schema changes (v0.45.0)

Use `@renamed_from("old_name")` on a replacement field to preserve values across a rename. Startup refuses destructive migration plans unless `serve --allow-destructive-migrations` is explicit; runtime schema PUT requires `allow_destructive_migrations: true`. Existing tenancy annotations cannot change through automatic migration because ownership and unique constraints need an explicit data migration. PostgreSQL schema administration reconciles legacy missing relation foreign keys and refuses orphaned references. See [safe schema changes](../../docs/migrations/safe-schema-changes.md).

Field write authorization precedes defaults, computed expressions, rules, and hooks. Required fields are validated after server-supplied values; omitted optional fields bind to null in rules. PUT clears omitted writable optional fields, while PATCH retains partial-update semantics. GraphQL mutations share the same write pipeline. See [rule ordering](../../docs/rule-ordering-reference.md) and [GraphQL writes](../../docs/graphql-writes.md).

Authenticated entity streams are opt-in via the `sse` feature and
`[schema_forge.events]`. See [Entity events](../../docs/events.md) for the bearer
fetch reader, active-tenant selection, equality filters, connection bounds,
canonical read projection, and refetch-on-reconnect contract.
