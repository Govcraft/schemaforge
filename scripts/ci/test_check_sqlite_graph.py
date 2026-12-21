"""Regression coverage for SQLite backend and extension compilation boundaries."""

import unittest

from check_sqlite_graph import check_graph


def graph(extensions=False):
    features = ",oauth,sse" if extensions else ""
    return "\n".join((
        f"schema-forge-cli v0.52.5 (/workspace/cli)|server,sqlite{features}",
        f"schema-forge-acton v0.50.4 (/workspace/acton)|sqlite{features}",
        "schema-forge-sqlite v0.18.1 (/workspace/sqlite)|",
        f"acton-service v0.47.0|audit,auth,crypto-aws-lc-rs,http{features}",
        "sqlx v0.8.6|_rt-tokio,_sqlite,chrono,json,runtime-tokio,sqlite,sqlx-sqlite,uuid",
        "sqlx-core v0.8.6|_rt-tokio,chrono,json,tokio,uuid",
        "sqlx-sqlite v0.8.6|bundled,chrono,json,serde,uuid",
        "libsqlite3-sys v0.30.1|bundled,bundled_bindings,cc,pkg-config,unlock_notify,vcpkg",
        "[build-dependencies]",
        "prost-build v0.14.0|default",
        "[dev-dependencies]",
        "tokio v1.0.0|full (*)",
    ))


class SqliteGraphTests(unittest.TestCase):
    def test_enabled_and_disabled_graphs_pass(self):
        self.assertEqual(check_graph(graph(), False), [])
        self.assertEqual(check_graph(graph(True), True), [])

    def test_other_backends_cannot_enter_either_graph(self):
        for extensions in (False, True):
            for name in (
                "surrealdb", "surrealdb-core", "schema-forge-surrealdb",
                "schema-forge-postgres", "sqlx-postgres", "acton-service-postgres",
                "schema-forge-mssql", "tiberius", "acton-service-mssql",
                "acton-service-surrealdb", "sqlx-mysql",
            ):
                with self.subTest(extensions=extensions, name=name):
                    self.assertTrue(check_graph(graph(extensions) + f"\n{name} v1.0.0|", extensions))

    def test_competing_backend_features_are_rejected(self):
        for feature in ("surrealdb", "test-surrealdb", "postgres", "mssql"):
            with self.subTest(feature=feature):
                self.assertTrue(check_graph(graph() + f"\nschema-forge-acton v0.50.4|{feature}", False))
        for feature in ("database", "surrealdb", "mssql", "turso"):
            with self.subTest(acton_feature=feature):
                self.assertTrue(check_graph(graph() + f"\nacton-service v0.47.0|{feature}", False))
        for feature in ("postgres", "mysql", "any"):
            with self.subTest(sqlx_feature=feature):
                self.assertTrue(check_graph(graph() + f"\nsqlx v0.8.6|{feature}", False))

    def test_feature_unification_cannot_enable_extensions_indirectly(self):
        for package in ("schema-forge-cli", "schema-forge-acton", "acton-service"):
            for feature in ("oauth", "sse", "graphql"):
                with self.subTest(package=package, feature=feature):
                    self.assertTrue(check_graph(graph() + f"\n{package} v0.1.0|{feature} (*)", False))

    def test_enabled_graph_must_exercise_both_extensions(self):
        for feature in ("oauth", "sse"):
            self.assertTrue(check_graph(graph(True).replace("," + feature, ""), True))

    def test_missing_consumers_bundled_sqlite_or_backend_feature_fail_closed(self):
        for name in (
            "schema-forge-cli", "schema-forge-acton", "schema-forge-sqlite",
            "acton-service", "sqlx", "sqlx-core", "sqlx-sqlite", "libsqlite3-sys",
        ):
            with self.subTest(name=name):
                text = "\n".join(line for line in graph().splitlines() if not line.startswith(name + " "))
                self.assertTrue(check_graph(text, False))
        self.assertTrue(check_graph(graph().replace("server,sqlite", "server"), False))
        self.assertTrue(check_graph(graph().replace(",crypto-aws-lc-rs", ""), False))
        self.assertTrue(check_graph(graph().replace("sqlx-sqlite v0.8.6|bundled,", "sqlx-sqlite v0.8.6|"), False))
        self.assertTrue(check_graph(graph().replace("libsqlite3-sys v0.30.1|bundled,", "libsqlite3-sys v0.30.1|"), False))

    def test_empty_or_invalid_output_fails(self):
        self.assertTrue(check_graph("", False))
        with self.assertRaises(ValueError):
            check_graph("cargo tree failed", False)

    def test_sqlx_cannot_pull_competing_tls_or_ring_providers(self):
        for feature in (
            "ring", "tls-rustls", "tls-rustls-ring", "tls-rustls-ring-native-roots",
            "tls-rustls-ring-webpki", "tls-rustls-aws-lc-rs",
            "runtime-tokio-rustls", "runtime-async-std-rustls", "tls-native-tls",
        ):
            with self.subTest(feature=feature):
                self.assertTrue(check_graph(graph() + f"\nsqlx v0.8.6|{feature} (*)", False))
        for feature in (
            "ring", "_tls-rustls", "_tls-rustls-ring-native-roots",
            "_tls-rustls-ring-webpki", "_tls-rustls-aws-lc-rs", "_tls-native-tls",
        ):
            with self.subTest(core_feature=feature):
                self.assertTrue(check_graph(graph() + f"\nsqlx-core v0.8.6|{feature} (*)", False))

    def test_other_consumers_can_keep_ring_without_affecting_sqlx(self):
        self.assertEqual(check_graph(graph() + "\nrustls v0.23.0|ring (*)", False), [])


if __name__ == "__main__":
    unittest.main()
