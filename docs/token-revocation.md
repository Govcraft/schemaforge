# Revoke bearer tokens

`schemaforge serve` stores token revocation in its entity database. It uses the
existing SurrealDB, PostgreSQL, SQLite, or SQL Server connection and initializes
the revocation table before accepting requests (on SQLite, a `STRICT`
`token_revocations` table sharing the entity backend's serialized write engine).
No separate cache server is required.

A platform administrator can revoke an exact subject's older tokens:

```sh
curl -X POST "$FORGE_URL/api/v1/forge/auth/revocations" \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"subject":"user:alice@example.gov","not_before":1791400000}'
```

`not_before` is an inclusive Unix timestamp in seconds. Tokens issued at or
before that time are refused, including tokens without an issuance timestamp.
Tokens issued afterward remain usable. Use the token's exact `sub` value;
login subjects have the `user:` prefix, and service token subjects need not.

The response contains `subject` and the effective `not_before`. Cutoffs only
increase, so repeating a request with an older timestamp cannot restore access.
Cutoffs survive process restarts and apply to every instance sharing the database
and revocation namespace. They remain stored after individual tokens expire.

HTTP and gRPC token authentication check revocation. An existing event stream
closes at its next identity check, using the configured events recheck cadence.
Database failures refuse authenticated requests and close existing streams.
Deleting an account or setting its `active` flag to false through the User
endpoint automatically persists cutoffs for both its canonical `user:{username}`
subject and its legacy bare username before changing the account. Revocation
storage failures prevent that mutation. A failed later deletion leaves the
account intact and its old tokens revoked; a fresh login after the cutoff
second can restore access. Reactivation does not restore old tokens.

The route requires authentication and the `platform_admin` role. Invalid input
returns 422, insufficient privileges return 403, and unavailable revocation
storage returns 502. Successful changes emit `forge.token.subject_revoked` audit
events with the actor, subject, and effective cutoff.

The default revocation namespace is `schemaforge`. On SurrealDB, PostgreSQL, and
SQL Server, an optional acton-service section can select a deployment-specific
namespace whose backend matches the entity database:

```toml
[revocation]
backend = "surrealdb" # or "postgres" or "mssql"
namespace = "my-deployment"
```

On SQLite, omit `[revocation]` to use the default `schemaforge` namespace
(`acton-service` 0.47.0 does not yet define a `sqlite` variant for explicit
`[revocation]` config overrides).

Use the same namespace on every instance of a deployment. Changing it selects
an independent set of cutoffs.
