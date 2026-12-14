//! The handover note a process leaves for the one that replaces it.
//!
//! The chat-specific `unfinished` field was deleted with the chat system. What
//! remains is the process identity and published endpoint, written to the
//! engine's own `system_state` when the tunnel comes up so an operator can see
//! which engine answered last.

use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::tunnel::{now_unix, started_at};

/// Where a process leaves its note for the one that replaces it.
pub const HANDOVER_STATE_KEY: &str = "daemon/ready";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handover {
    pub instance: String,
    pub tunnel: String,
    pub version: String,
    pub kernel_started: i64,
    pub engine_started: i64,
    pub at: i64,
}

static PUT_HANDOVER_STATE: RwLock<Option<Arc<dyn aixodia_state::StateStore>>> = RwLock::new(None);

pub fn set_put_handover_state(sink: Option<Arc<dyn aixodia_state::StateStore>>) {
    *PUT_HANDOVER_STATE.write().unwrap() = sink;
}

fn put_handover_state() -> Option<Arc<dyn aixodia_state::StateStore>> {
    PUT_HANDOVER_STATE.read().unwrap().clone()
}

/// Writes the note after the tunnel is published. It never blocks startup: a
/// note is useful, not load-bearing.
pub async fn publish_handover(tunnel_url: &str, version: &str) {
    let note = Handover {
        instance: format!("daemon-{}", started_at()),
        tunnel: tunnel_url.to_string(),
        version: version.to_string(),
        kernel_started: started_at(),
        engine_started: started_at(),
        at: now_unix(),
    };

    let Ok(payload) = serde_json::to_string(&note) else {
        return;
    };
    let Some(sink) = put_handover_state() else {
        tracing::warn!("handover: no state writer is configured");
        return;
    };
    if let Err(err) = sink.put_state(HANDOVER_STATE_KEY, &payload).await {
        tracing::warn!("handover: cannot write the note: {err}");
    }
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use aixodia_state::StateStore;

    fn serial() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct StoredSink {
        stored: Arc<Mutex<String>>,
    }

    #[async_trait::async_trait]
    impl StateStore for StoredSink {
        async fn get_state(&self, _key: &str) -> aixodia_state::Result<Option<String>> {
            Ok(None)
        }

        async fn put_state(&self, key: &str, value: &str) -> aixodia_state::Result<()> {
            assert_eq!(key, HANDOVER_STATE_KEY);
            *self.stored.lock().unwrap() = value.to_string();
            Ok(())
        }
    }

    struct Restore {
        started: i64,
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            crate::tunnel::set_started_at(self.started);
            set_put_handover_state(None);
        }
    }

    #[tokio::test]
    async fn publish_handover_writes_the_note() {
        let _serial = serial();
        let _restore = Restore {
            started: crate::tunnel::started_at(),
        };
        crate::tunnel::set_started_at(1700000000);

        let stored = Arc::new(Mutex::new(String::new()));
        set_put_handover_state(Some(Arc::new(StoredSink {
            stored: Arc::clone(&stored),
        })));

        publish_handover("https://handover.test", "v1").await;

        let written = stored.lock().unwrap().clone();
        assert!(!written.is_empty());
        let note: Handover = serde_json::from_str(&written).expect("note is not JSON");
        assert_eq!(note.tunnel, "https://handover.test");
        assert_eq!(note.version, "v1");
        assert_eq!(note.kernel_started, 1700000000);
    }

    #[tokio::test]
    async fn publish_handover_survives_an_unopened_store() {
        let _serial = serial();
        let _restore = Restore {
            started: crate::tunnel::started_at(),
        };
        set_put_handover_state(None);
        publish_handover("https://handover.test", "v1").await;
    }
}
