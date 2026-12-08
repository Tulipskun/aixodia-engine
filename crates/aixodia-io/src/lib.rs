//! The HTTP gateway: the routes the phone talks to.
//!
//! The engine serves one HTTP surface on `127.0.0.1:8787`: health, restart,
//! the log tail, the filesystem API and backup. Chat, sessions and providers
//! are gone with the chat feature; the WebSocket endpoints (`/terminal`,
//! `/screen`) are mounted by the binary, because they are the only routes
//! that need the connection itself rather than a request and a response.

pub mod api;
pub mod auto_backup;
pub mod backup;
pub mod capacity;
pub mod files;
pub mod gateway;
pub mod restart;

pub use gateway::{Gateway, LogReader, StateStore, VERSION};
