pub mod bridge;
pub mod matrix_federation;
pub mod stores;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use anyhow::{Context, Result};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::Connection;
use serde_json::{Map, Value as JsonValue};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct Database {
    conn: Arc<StdMutex<Connection>>,
    bridge_migration_report: Arc<Mutex<Option<bridge::BridgeMigrationReport>>>,
    path: PathBuf,
}

fn json_to_sql_value(v: &JsonValue) -> SqlValue {
    match v {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(b) => SqlValue::Integer(i64::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    SqlValue::Integer(u as i64)
                } else {
                    SqlValue::Real(u as f64)
                }
            } else {
                SqlValue::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

fn sql_ref_to_json(val: ValueRef<'_>) -> JsonValue {
    match val {
        ValueRef::Null => JsonValue::Null,
        ValueRef::Integer(i) => JsonValue::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        ValueRef::Text(bytes) => JsonValue::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => {
            use base64::Engine as _;
            JsonValue::String(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
    }
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        let conn = Connection::open(&path_buf)
            .with_context(|| format!("failed to open sqlite db {}", path_buf.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "synchronous", "NORMAL").ok();
        conn.pragma_update(None, "busy_timeout", 10000).ok();
        Ok(Self {
            conn: Arc::new(StdMutex::new(conn)),
            bridge_migration_report: Arc::new(Mutex::new(None)),
            path: path_buf,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn init_all(&self) -> Result<()> {
        self.init_stores().await?;
        self.init_bridge().await?;
        matrix_federation::FederationStore::new(self.clone())
            .init()
            .await?;
        Ok(())
    }

    pub(crate) async fn lock_conn(&self) -> StdMutexGuard<'_, Connection> {
        self.lock_conn_sync()
    }

    pub fn lock_conn_sync(&self) -> StdMutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn exec_raw_sql(&self, sql: &str) -> Result<()> {
        let conn = self.lock_conn_sync();
        conn.execute_batch(sql)?;
        Ok(())
    }

    pub fn query_json_rows(&self, sql: &str, params: &[JsonValue]) -> Result<Vec<JsonValue>> {
        let conn = self.lock_conn_sync();
        let mut stmt = conn.prepare(sql)?;
        let col_names: Vec<String> = stmt.column_names().into_iter().map(ToOwned::to_owned).collect();
        let sql_params: Vec<SqlValue> = params.iter().map(json_to_sql_value).collect();
        let param_refs: Vec<&dyn rusqlite::ToSql> =
            sql_params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let mut rows = stmt.query(param_refs.as_slice())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let mut obj = Map::with_capacity(col_names.len());
            for (idx, name) in col_names.iter().enumerate() {
                obj.insert(name.clone(), sql_ref_to_json(row.get_ref(idx)?));
            }
            out.push(JsonValue::Object(obj));
        }
        Ok(out)
    }

    pub fn run_raw_sql(&self, sql: &str, params: &[JsonValue]) -> Result<(usize, i64)> {
        let conn = self.lock_conn_sync();
        let sql_params: Vec<SqlValue> = params.iter().map(json_to_sql_value).collect();
        let param_refs: Vec<&dyn rusqlite::ToSql> =
            sql_params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let changes = conn.execute(sql, param_refs.as_slice())?;
        let last_id = conn.last_insert_rowid();
        Ok((changes, last_id))
    }
}
