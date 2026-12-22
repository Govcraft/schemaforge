#!/usr/bin/env python3
"""Validate SQLite backend isolation, bundled driver, extensions, and SQLx TLS."""

from graph_checks import check_extensions, check_no_surrealdb, parse_cargo_tree, run_cli


REQUIRED_PACKAGES = {
    "schema-forge-cli", "schema-forge-acton", "schema-forge-sqlite",
    "acton-service", "sqlx", "sqlx-core", "sqlx-sqlite", "libsqlite3-sys",
}
FORBIDDEN_BACKEND_PACKAGES = {
    "schema-forge-postgres", "schema-forge-mssql", "sqlx-postgres", "sqlx-mysql",
    "tiberius", "acton-service-postgres", "acton-service-mssql",
}
REQUIRED_FEATURES = (
    ("schema-forge-cli", "sqlite", "SQLite feature absent"),
    ("schema-forge-acton", "sqlite", "SQLite feature absent"),
    ("acton-service", "crypto-aws-lc-rs", "AWS-LC crypto feature absent"),
    ("sqlx", "sqlite", "sqlite feature absent"),
    ("sqlx-sqlite", "bundled", "bundled SQLite feature absent"),
    ("libsqlite3-sys", "bundled", "bundled SQLite feature absent"),
)
FORBIDDEN_FEATURES = (
    ("schema-forge-cli", {"postgres", "mssql", "surrealdb"}, "competing backend features"),
    ("schema-forge-acton", {"postgres", "mssql", "surrealdb"}, "competing backend features"),
    ("acton-service", {"database", "surrealdb", "mssql", "turso"}, "unexpected database features"),
    ("sqlx", {"postgres", "mysql", "any"}, "competing database driver features"),
)


def check_graph(text, extensions):
    """Check cargo tree's `{p}|{f}` output, including repeated dependency entries."""
    packages = parse_cargo_tree(text)
    failures = []
    missing = REQUIRED_PACKAGES - packages.keys()
    if missing:
        failures.append("Missing SQLite consumers: " + ", ".join(sorted(missing)))
    failures.extend(check_no_surrealdb(packages))
    failures.extend(check_extensions(packages, extensions))
    for name in sorted(FORBIDDEN_BACKEND_PACKAGES & packages.keys()):
        failures.append(f"Other backend dependency: {name}")
    for name, feature, message in REQUIRED_FEATURES:
        if name in packages and feature not in packages[name]:
            failures.append(f"{name}: {message}")
    for name, forbidden, label in FORBIDDEN_FEATURES:
        leaked = packages.get(name, set()) & forbidden
        if leaked:
            failures.append(f"{name}: {label} {', '.join(sorted(leaked))}")
    # SQLite is embedded and requires no SQLx network TLS stack. Reject any
    # competing or accidental SQLx TLS/Ring provider unification.
    for name in ("sqlx", "sqlx-core"):
        competing = {
            feature for feature in packages.get(name, set())
            if "tls-rustls" in feature
            or feature in {"ring", "runtime-tokio-rustls", "runtime-async-std-rustls"}
            or "tls-native-tls" in feature
        }
        if competing:
            failures.append(f"{name}: competing TLS provider features {', '.join(sorted(competing))}")
    return failures


if __name__ == "__main__":
    run_cli("SQLite", __doc__, check_graph)
