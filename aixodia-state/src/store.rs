//! The two shapes the engine asks of wherever its state lives.
//!
//! The store is local SQLite (`aixodia-local`). The vocabulary stays abstract
//! because the rest of the code — the gateway's settings, the handover note —
//! never asked where a value was kept, only that it could be read and written.
//!
//! It lives here, beside the state directory, because that is what it is about:
//! one engine's own state, on one machine.

use thiserror::Error;

/// What can go wrong in a store.
///
/// A store only fails for reasons the caller can do nothing about — the file it
/// lives in is unreadable, the disk is full, a row is not what it claims — so
/// the error carries the operation for a log line and the message for a reader.
#[derive(Debug, Error)]
pub enum Error {
    #[error("state: {operation} failed: {message}")]
    Store { operation: String, message: String },
}

pub type Result<T> = std::result::Result<T, Error>;

/// A key/value configuration store: the engine's settings, one key each.
#[async_trait::async_trait]
pub trait KeyValue: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<String>>;
    async fn put(&self, key: &str, value: &str) -> Result<()>;
    /// Remove `key`. Required, not defaulted: defaulting it to `put(key, "")`
    /// left `get` returning `Some("")` for a deleted key, a tombstone every
    /// caller had to know to interpret.
    async fn delete(&self, key: &str) -> Result<()>;
}

/// The `system_state` key/value store the gateway speaks to.
///
/// A separate trait from [`KeyValue`] because the two tables are separate in the
/// store as well: a setting and a piece of runtime state can share a name — the
/// engine's own test asserts exactly that — without either overwriting the
/// other.
#[async_trait::async_trait]
pub trait StateStore: Send + Sync {
    async fn get_state(&self, key: &str) -> Result<Option<String>>;
    async fn put_state(&self, key: &str, value: &str) -> Result<()>;
}
