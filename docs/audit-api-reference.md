# Audit browsing and scoped verification

SchemaForge v0.43.0 extends administrator audit access under `/api/v1/forge/audit` with filtered newest-first investigation, using the active acton-service v0.43.0 audit store. The original ascending sequence API and bounded verification remain available.

Paths below are relative to `/api/v1/forge`. Deployment rate limits also apply and may return 429.

Every endpoint requires an authenticated `platform_admin`. Access is **deployment-wide**, including events from all tenants. Tenant administrators, ordinary users, anonymous callers and schema-level Cedar grants do not receive audit access. Missing authentication returns 401; insufficient privileges return 403. The `/api/v1/forge/permissions` response includes `admin.audit_read` and `admin.audit_verify` using the same dedicated gate.

## Availability and collection

`GET /audit/status` returns:

- `availability`: `disabled`, `unavailable`, `empty` or `available`.
- `scope: "deployment"` and `required_role: "platform_admin"`.
- `retained_range`: inclusive `from_sequence` and `to_sequence`, or null when unavailable/empty. These are observed storage boundaries, not proof of complete collection.
- `collection`: whether collection is configured, whether the logger is active, HTTP/auth/config collection flags, included and excluded route patterns, and `mutation_success_acknowledges_persistence: false`.
- `retention_days`, `observed_at`, supported query parameters, ordering, page/verification limits and `verification_trust: "local_stored_anchor_only"`.

An explicit `[audit] enabled = false` means disabled collection. An absent `[audit]` section uses the framework defaults, which enable collection. An enabled configuration without a queryable persistent store means unavailable. An enabled, reachable store containing no events means empty. SQL Server, PostgreSQL and SurrealDB release flavors use the storage initialized by acton-service. SQLite runs acton-service's audit logger (in-memory chain plus syslog/OTLP forwarding when configured) without a persistent queryable audit store because `acton-service` 0.47.0 does not yet provide a SQLite or custom audit-storage registration hook, so `GET /audit/status` reports `availability: "unavailable"` on SQLite. No separate audit database is created by these routes.

HTTP request collection defaults to `audit_all_requests = false` with an empty `audited_routes` list, so enabling audit storage alone does not record completed HTTP requests. Set `[audit] audit_all_requests = true`, or configure matching `audited_routes`, to collect method, path, response status and duration. Excluded routes still apply. Authentication and domain events remain separate records; use `request_id` to correlate them with the completed HTTP request.

Audit records are written to the audit store and, when `[audit.syslog]` is configured, to syslog. They reach ordinary process logs only with `[audit] otlp_logs_enabled = true` (default `false`). That setting emits a structured `audit.event` record per event, carrying the subject, source IP, request ID, method and path but not event metadata, to every configured tracing subscriber, including the console, journald and OTLP log exporters. Leave it off unless those log pipelines may hold that data.

SchemaForge v0.44.0 uses acton-service v0.43.1 to establish request context before authentication and audit middleware. With request-ID generation enabled (the default), clients do not need to supply an `X-Request-ID` header for correlation. Successful token validation records method and path; response status and duration belong to the completed HTTP event. This change does not fill missing historical fields.

Events are emitted asynchronously. A successful application mutation does not acknowledge that its audit event reached persistent storage. Route exclusions, selective capture, dropped events, storage failures, retention and process failure can limit coverage. Status describes configuration and observed storage, not delivery guarantees or historical collection coverage.

## Browse a stable sequence snapshot

Start with `GET /audit/events?limit=100`. The response contains:

```json
{
  "events": [],
  "through_sequence": 0,
  "next_after_sequence": null,
  "retained_range": null,
  "observed_at": "2026-09-09T23:00:00Z"
}
```

This example is an empty store. With events, the first response fixes `through_sequence` to the observed last sequence. Continue with the returned cursor and **the same upper bound**:

```text
GET /audit/events?after_sequence=100&through_sequence=425&limit=100
```

`after_sequence` is exclusive; `through_sequence` is inclusive. Ordering is ascending sequence. Page size defaults to 100 and must be 1 through 200. A cursor requires an explicit upper bound. `next_after_sequence: null` means the snapshot is exhausted. Later appends are excluded. A supplied upper bound can also restrict a first page to an earlier prefix.

Legacy ascending browsing accepts `after_sequence`, `through_sequence` and `limit`. Investigation filters require `order=newest`. Unknown filters, invalid bounds and invalid limits return 400. Sequence values are JSON integers; clients must preserve 64-bit precision.

Each event exposes `id`, `sequence`, `timestamp`, `kind`, `severity`, `service_name`, `hash` and `previous_hash`. The ID is an `audit_` TypeID generated by `mti` with a UUIDv7 payload. Historical UUID IDs preserve their original bits and hashes.

The approved evidence projection additionally exposes nullable `subject`, `request_id`, `method`, `path`, `status_code`, `duration_ms`, `schema`, `entity_id`, `user`, `actor`, `target`, `reason` and `tenant_id`, plus `changed_fields` (an array, empty if unrecorded). Paths exclude query strings and fragments. Domain metadata comes only from explicitly recognized forge event producers; reasons are restricted to known codes. Source IPs, user agents, bodies, field values and arbitrary metadata remain excluded. `subject` describes the source's recorded subject, which may be a target for some authentication events; it is not automatically labeled as an initiating actor. User-update events additionally expose nullable `previous_roles` and `new_roles` arrays; an empty array means no roles, while null means unrecorded. Active-toggle events expose nullable `active`, and password-change events expose nullable `self_service`. Account-deletion events additionally expose nullable nonnegative `identities`, `memberships` and `invitations` counts. Subject-revocation events expose a nullable nonnegative Unix-second `not_before` cutoff. These fields are restricted to their specific known event producer and JSON types. Missing historical fields remain null. Clients cannot recompute full event hashes from this projection.

If retention or missing sequences prevents a complete requested page, the API returns 409 with reason `audit_snapshot_incomplete`. Restart browsing to observe the new retained boundary or investigate the gap. The fixed upper bound protects against concurrent appends, but does not preserve deleted rows or create a database transaction across requests. Storage failures or the five-second deadline return 502 with a generic error; connection details are not disclosed.

## Investigate newest events

```text
GET /audit/events?order=newest&actor=user:operator&schema=Record&limit=100
```

The response adds `order: "newest"` and `next_cursor` (exclusive sequence, null at exhaustion); `next_after_sequence` is null. Continue with the same filters, returned `cursor`, and fixed `through_sequence`. Later appends are excluded. Filtered sequence gaps are expected and do not themselves imply missing audit entries. Browsing is not integrity verification. Retention can still remove rows between requests.

Supported exact filters are `kind` (event wire name such as `custom.forge.entity.patched`), `severity` (`INFO`, `NOTICE`, `WARNING`, `ERROR`, `CRITICAL`, `ALERT`, `EMERGENCY`, `DEBUG`, case insensitive), `subject`, `actor`, `request_id`, `schema`, `entity_id`, and HTTP `status_code` (100 through 599). `from` and `to` are inclusive RFC3339 timestamp bounds. Filters combine with AND; `actor` matches the recorded source subject or the recognized producer's `actor` or `user`. Metadata predicates are restricted to the same known producers as projection. Unknown custom events cannot supply matching actor/schema/entity metadata. `cursor` requires `through_sequence`; `after_sequence` cannot be used in newest mode. Page size remains 1 through 200.

`GET /audit/status` advertises `investigation_available`, `investigation_order` and `investigation_filters`. This declares API capability, while `availability` separately describes storage. A custom storage adapter without filtered-query support returns unavailable for investigation.

Entity mutation events capture persisted changed field names, actor, request ID when available, and validated tenant scope when present. Read/schema access refusals emit domain denial entries. Framework HTTP capture records configured route responses, including refusals. Silent row/field filtering is not a separate denial event. Authentication handlers reuse the resolved request context. These additions affect new events only and retain asynchronous delivery semantics.

## Verify an inclusive range

```text
POST /audit/verify
Content-Type: application/json

{"from_sequence": 1, "to_sequence": 425}
```

Both bounds are required. Genesis is sequence 1. The range must contain 1 through 1,000 requested events. The verifier fetches at most those events plus the immediate predecessor. Invalid ranges, unknown fields and malformed JSON return 400. Storage work has a five-second deadline.

The response includes `outcome`, `requested_range`, `checked_range`, `anchor`, `broken_sequence`, `observed_at` and `establishes`:

| Outcome | Meaning | HTTP status |
|---|---|---|
| `valid` | All requested event hashes, consecutive sequences and links agree with the checked genesis or stored predecessor. | 200 |
| `broken` | An event hash, sequence or link failed; `broken_sequence` identifies the failure, which can be the predecessor. | 200 |
| `incomplete` | The requested start, end or predecessor is missing, or the range is empty. | 200 |
| `unavailable` | Audit is disabled, storage is missing/unsupported/unreachable, or the deadline expired. | 503 |

For a valid result, `checked_range` is the requested range. For a broken result it ends at the failed sequence; it is null when the predecessor itself failed. Incomplete/unavailable results have a null checked range and make no affirmative verification claim. Interior sequence gaps produce a broken result. The `anchor` identifies the required genesis (sequence 0) or immediate stored predecessor; in incomplete/unavailable responses it describes the required anchor, not an assertion that it was available. `independently_trusted` is always false.

A suffix check validates the predecessor's content hash and its link into the requested range. It does not validate history before that predecessor. After prefix retention, checking the first retained event is incomplete unless its predecessor still exists; this API has no trusted retention-checkpoint facility. Checking the next retained event can establish local consistency against its retained predecessor.

Verification establishes local chain consistency only. It cannot establish capture completeness, prove that a successful mutation was logged, detect all truncation or coherent rewriting without an independently trusted chain-head anchor, or strengthen legacy v1 hashes to v2 coverage. It does not attest the projected browser fields independently of the server. Preserve a separately trusted chain head when that stronger assurance is required.

New events are sealed at millisecond timestamp precision so their hashes survive the timestamp precision supported across the built-in storage adapters. Earlier releases could seal finer precision that a database later discarded. Such historical rows can fail verification even without malicious alteration; the original precision cannot be reconstructed from the stored timestamp. This release does not rewrite those rows or reinterpret their hashes as valid.
