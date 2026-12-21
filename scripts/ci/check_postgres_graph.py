#!/usr/bin/env python3
"""Validate PostgreSQL backend isolation, extensions, and SQLx's TLS provider."""

from graph_checks import check_extensions, check_no_surrealdb, parse_cargo_tree, run_cli


REQUIRED_PACKAGES = {
    "schema-forge-cli", "schema-forge-acton", "schema-forge-postgres",
    "acton-service", "sqlx", "sqlx-core",
}


def check_graph(text, extensions):
    """Check cargo tree's `{p}|{f}` output, including repeated dependency entries."""
    packages = parse_cargo_tree(text)
    failures = []
    missing = REQUIRED_PACKAGES - packages.keys()
    if missing:
        failures.append("Missing PostgreSQL consumers: " + ", ".join(sorted(missing)))
    failures.extend(check_no_surrealdb(packages))
    failures.extend(check_extensions(packages, extensions))
    for name in ("schema-forge-cli", "schema-forge-acton"):
        if name in packages and "postgres" not in packages[name]:
            failures.append(f"{name}: PostgreSQL feature absent")
    # SQLx prefers Ring when both providers' features are unified. Check the
    # internal driver too, since another dependency can enable it directly.
    for name, required in (("sqlx", "tls-rustls-aws-lc-rs"), ("sqlx-core", "_tls-rustls-aws-lc-rs")):
        features = packages.get(name, set())
        if required not in features:
            failures.append(f"{name}: AWS-LC TLS feature absent")
        competing = {
            feature for feature in features
            if "tls-rustls-ring" in feature
            or feature in {"tls-rustls", "runtime-tokio-rustls", "runtime-async-std-rustls"}
            or "tls-native-tls" in feature
        }
        if competing:
            failures.append(f"{name}: competing TLS provider features {', '.join(sorted(competing))}")
    return failures


if __name__ == "__main__":
    run_cli("PostgreSQL", __doc__, check_graph)
