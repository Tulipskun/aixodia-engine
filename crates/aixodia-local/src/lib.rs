//! The engine's own state, on the machine that runs it.
//!
//! The engine used to keep its configuration in Workers KV and its settings in
//! D1, both reached over the internet with a Cloudflare token. That made a
//! Cloudflare account a prerequisite for a machine to run at all. This crate is
//! the replacement: one SQLite file under the engine's state directory, holding
//! the same two shapes the rest of the code already asks for — a key/value
//! configuration store and a `system_state` store.
//!
//! Nothing here talks to the network. The file is created on first use, and a
//! second engine pointed at another state directory gets its own file, exactly
//! as the old KV namespaces were per deployment.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aixodia_state::{Error, KeyValue, Result, StateStore};
use rusqlite::Connection;

/// The file the engine keeps its own state in, inside its state directory.
pub const DB_FILE: &str = "aixodia-local.db";

/// One SQLite-backed store. Cheap to clone: every clone shares one connection,
/// because the engine's configuration is read on every request and opening a
/// file per call would put the disk in the hot path.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Opens (creating if needed) the store at `path`.
    pub fn open<P: AsRef<std::path::Path>>(path: P) -> anyhow::Result<Store> {
        let path = path.as_ref();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        create_tables(&conn)?;
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// The store this engine owns: `<state dir>/aixodia-local.db`.
    pub fn for_this_engine() -> anyhow::Result<Store> {
        Self::open(aixodia_state::path(DB_FILE))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Reads one configuration value.
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let mut statement = conn
            .prepare("SELECT value FROM config WHERE key = ?1")
            .map_err(sql_error)?;
        let mut rows = statement.query([key]).map_err(sql_error)?;
        match rows.next().map_err(sql_error)? {
            Some(row) => Ok(Some(row.get::<_, String>(0).map_err(sql_error)?)),
            None => Ok(None),
        }
    }

    /// Writes one configuration value, replacing any earlier one.
    pub fn put(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO config (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    /// Removes one configuration value. A missing key is a success.
    pub fn delete(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM config WHERE key = ?1", [key])
            .map_err(sql_error)?;
        Ok(())
    }

    /// Reads one `system_state` value.
    pub fn get_state(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let mut statement = conn
            .prepare("SELECT value FROM system_state WHERE key = ?1")
            .map_err(sql_error)?;
        let mut rows = statement.query([key]).map_err(sql_error)?;
        match rows.next().map_err(sql_error)? {
            Some(row) => Ok(Some(row.get::<_, String>(0).map_err(sql_error)?)),
            None => Ok(None),
        }
    }

    /// Writes one `system_state` value, replacing any earlier one.
    pub fn put_state(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO system_state (key, value, updated_at) VALUES (?1, ?2, unixepoch()) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![key, value],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    /// The path of this engine's store, for a log line that names it.
    pub fn path() -> PathBuf {
        aixodia_state::path(DB_FILE)
    }
}

fn sql_error(err: rusqlite::Error) -> Error {
    Error::Store {
        operation: "local state".to_string(),
        message: err.to_string(),
    }
}

fn create_tables(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS config (
             key TEXT PRIMARY KEY NOT NULL,
             value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS system_state (
             key TEXT PRIMARY KEY NOT NULL,
             value TEXT NOT NULL,
             updated_at INTEGER NOT NULL DEFAULT (unixepoch())
         );",
    )?;
    Ok(())
}

#[async_trait::async_trait]
impl KeyValue for Store {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        Store::get(self, key)
    }
    async fn put(&self, key: &str, value: &str) -> Result<()> {
        Store::put(self, key, value)
    }
    async fn delete(&self, key: &str) -> Result<()> {
        Store::delete(self, key)
    }
}

#[async_trait::async_trait]
impl StateStore for Store {
    async fn get_state(&self, key: &str) -> Result<Option<String>> {
        Store::get_state(self, key)
    }
    async fn put_state(&self, key: &str, value: &str) -> Result<()> {
        Store::put_state(self, key, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_written_is_a_value_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state.db")).unwrap();
        assert_eq!(store.get("client/allowed_users").unwrap(), None);
        store.put("client/allowed_users", "alice").unwrap();
        assert_eq!(
            store.get("client/allowed_users").unwrap().as_deref(),
            Some("alice")
        );
        store.put("client/allowed_users", "bob").unwrap();
        assert_eq!(
            store.get("client/allowed_users").unwrap().as_deref(),
            Some("bob"),
            "a write replaces what was there"
        );
        store.delete("client/allowed_users").unwrap();
        assert_eq!(store.get("client/allowed_users").unwrap(), None);
        store.delete("client/allowed_users").unwrap();
    }

    #[test]
    fn the_two_stores_do_not_share_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state.db")).unwrap();
        store.put("engine/settings", "config").unwrap();
        store.put_state("engine/settings", "state").unwrap();
        assert_eq!(
            store.get("engine/settings").unwrap().as_deref(),
            Some("config")
        );
        assert_eq!(
            store.get_state("engine/settings").unwrap().as_deref(),
            Some("state")
        );
    }

    #[test]
    fn a_second_engine_on_another_file_sees_its_own_state() {
        let dir = tempfile::tempdir().unwrap();
        let one = Store::open(dir.path().join("one.db")).unwrap();
        let two = Store::open(dir.path().join("two.db")).unwrap();
        one.put("k", "1").unwrap();
        assert_eq!(two.get("k").unwrap(), None);
    }

    #[test]
    fn opening_is_idempotent_and_keeps_what_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = Store::open(&path).unwrap();
        store.put_state("daemon/ready", r#"{"ok":true}"#).unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(
            reopened.get_state("daemon/ready").unwrap().as_deref(),
            Some(r#"{"ok":true}"#)
        );
    }
}
