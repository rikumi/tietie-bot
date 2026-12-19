pub mod bridge;
pub mod matrix_federation;
pub mod stores;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::Connection;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    bridge_migration_report: Arc<Mutex<Option<bridge::BridgeMigrationReport>>>,
    path: PathBuf,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        let conn = Connection::open(&path_buf)
            .with_context(|| format!("failed to open sqlite db {}", path_buf.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.pragma_update(None, "busy_timeout", 5000).ok();
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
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

    pub(crate) async fn lock_conn(&self) -> tokio::sync::MutexGuard<'_, Connection> {
        self.conn.lock().await
    }
}
