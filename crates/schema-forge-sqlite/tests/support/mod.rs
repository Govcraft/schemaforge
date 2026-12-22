#![allow(dead_code)]

use schema_forge_backend::SchemaBackend;
use schema_forge_core::migration::DiffEngine;
use schema_forge_core::types::SchemaDefinition;
use schema_forge_sqlite::{sqlx, SqliteBackend};
use tempfile::TempDir;

pub async fn wal_backend(filename: &str) -> (TempDir, SqliteBackend) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join(filename).display());
    let backend = SqliteBackend::connect(&url).await.unwrap();
    (dir, backend)
}

pub async fn install_schema(backend: &SqliteBackend, schema: &SchemaDefinition) {
    backend
        .apply_migration(&schema.name, &DiffEngine::create_new(schema).steps)
        .await
        .unwrap();
    backend.store_schema_metadata(schema).await.unwrap();
}

pub async fn exec_raw(backend: &SqliteBackend, sql: &str) {
    backend.engine().execute_raw_write_sql(sql).await.unwrap();
}

pub async fn exec_bind(backend: &SqliteBackend, sql: &str, binds: &[Option<&str>]) {
    let mut tx = backend.engine().begin_write().await.unwrap();
    let mut q = sqlx::query(sql);
    for bind in binds {
        q = q.bind(*bind);
    }
    q.execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

pub async fn scalar_i64(backend: &SqliteBackend, sql: &str, binds: &[&str]) -> i64 {
    let mut rtx = backend.engine().begin_read().await.unwrap();
    let mut q = sqlx::query_scalar::<_, i64>(sql);
    for bind in binds {
        q = q.bind(*bind);
    }
    let value = q.fetch_one(&mut *rtx).await.unwrap();
    rtx.commit().await.unwrap();
    value
}

pub async fn scalar_string(backend: &SqliteBackend, sql: &str, binds: &[&str]) -> String {
    let mut rtx = backend.engine().begin_read().await.unwrap();
    let mut q = sqlx::query_scalar::<_, String>(sql);
    for bind in binds {
        q = q.bind(*bind);
    }
    let value = q.fetch_one(&mut *rtx).await.unwrap();
    rtx.commit().await.unwrap();
    value
}
