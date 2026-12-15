//! The HTTP surface the phone and the operator console talk to.
//!
//! After the chat removal this is the operator surface: health, restart, the
//! root-capable file manager, the log tail and the machine's local settings. The WebSocket endpoints (`/room`, `/terminal`,
//! `/api/screen`) are mounted by the binary, because they are the only routes
//! that need the connection itself rather than a request and a response.

pub mod api;
pub mod files;
pub mod gateway;
pub(crate) mod metrics;
pub mod restart;

pub use gateway::{require_token, Gateway, StateStore, VERSION};

pub use aixodia_auth::{AuthError, GitHubAuth};
