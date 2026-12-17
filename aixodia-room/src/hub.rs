//! What outlives a session: the direct socket, the live session's queues, and
//! who is holding the room.
//!
//! This state used to be five public fields on `Config`, constructed by the
//! caller with `OnceCell::new()` and `AtomicBool::new(false)`. It was never
//! configuration — nothing outside this crate read it — and the caller had to
//! spell out five empty values that could only be wrong, never right. It lives
//! in one owner now, with the three tuple shapes it used to be written as
//! given names.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, Notify, RwLock};
use tokio_util::sync::CancellationToken;

use crate::link::Event;
use crate::udp::{self, DirectUdp};
use crate::wire::{CHANNELS, WINDOW};

/// The direct UDP socket, bound once for the life of the process, and the
/// endpoint the phone is told to dial.
#[derive(Clone)]
pub(crate) struct Direct {
    pub(crate) socket: DirectUdp,
    pub(crate) endpoint: SocketAddr,
}

/// One queue per channel, in channel order.
///
/// The order is the point: a packet carries its channel in its header, so
/// routing one is an index, never a search. The name is so that an index is
/// not mistaken for an arbitrary slot.
#[derive(Clone)]
pub(crate) struct Channels([mpsc::Sender<Event>; CHANNELS]);

impl Channels {
    /// Build the queues the channel links drain, newest event at the back.
    pub(crate) fn new() -> (Self, [mpsc::Receiver<Event>; CHANNELS]) {
        let queues: [(mpsc::Sender<Event>, mpsc::Receiver<Event>); CHANNELS] =
            std::array::from_fn(|_| mpsc::channel(4 * WINDOW));
        let mut senders = Vec::with_capacity(CHANNELS);
        let mut receivers = Vec::with_capacity(CHANNELS);
        for (sender, receiver) in queues {
            senders.push(sender);
            receivers.push(receiver);
        }
        let senders = senders.try_into().expect("one queue per channel");
        let receivers = receivers.try_into().expect("one queue per channel");
        (Self(senders), receivers)
    }

    /// All four queues, for the pool, which routes by packet header and has to
    /// be able to reach any of them.
    pub(crate) fn all(&self) -> &[mpsc::Sender<Event>] {
        &self.0
    }
}

impl std::ops::Index<usize> for Channels {
    type Output = mpsc::Sender<Event>;

    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

/// The queues of the session that is live right now.
///
/// Tagged with the generation that published it so a session that is closing
/// cannot clear the routes of the session that replaced it — the two overlap
/// for as long as the evicted one takes to notice.
pub(crate) struct Active {
    pub(crate) generation: u64,
    pub(crate) channels: Channels,
}

/// Read by the UDP receive loop, written by whichever session is live. `None`
/// means no session: DATA is dropped, but probes still get answered.
pub(crate) type Routes = Arc<Mutex<Option<Active>>>;

/// The session holding the room.
pub(crate) struct Occupant {
    /// Wakes the holder's writer so it tells its own phone it was replaced.
    pub(crate) replaced: Arc<Notify>,
    pub(crate) cancel: CancellationToken,
}

/// The answer to "may this session hold the room".
pub(crate) enum Admission {
    /// Taken. `replaced` is the session that was holding it.
    Granted { replaced: Option<Occupant> },
    /// Refused: another device is live and its user has not confirmed a
    /// takeover.
    Occupied,
}

pub(crate) struct ReceiverTasks {
    recv: tokio::task::JoinHandle<()>,
    keepalive: tokio::task::JoinHandle<()>,
}

impl ReceiverTasks {
    fn abort(self) {
        self.recv.abort();
        self.keepalive.abort();
    }
}

pub(crate) struct Hub {
    /// Bound on first use and then reused while the session token it was
    /// sealed with is unchanged: the engine's NAT is port-preserving, so the
    /// mapped endpoint stays valid for the process. A failed bind is NOT
    /// cached (a transient STUN outage used to disable direct UDP forever),
    /// and a rotated session token rebinds instead of sealing with a stale key.
    direct: RwLock<Option<([u8; 32], Direct)>>,
    routes: Routes,
    /// The socket is read by one task for the whole process. Tying that task
    /// to the first session made it die with it and left the socket unread.
    receiver_tasks: Mutex<Option<ReceiverTasks>>,
    generation: AtomicU64,
    occupant: Mutex<Option<Occupant>>,
}

impl Hub {
    pub(crate) fn new() -> Self {
        Self {
            direct: RwLock::new(None),
            routes: Arc::new(Mutex::new(None)),
            receiver_tasks: Mutex::new(None),
            generation: AtomicU64::new(0),
            occupant: Mutex::new(None),
        }
    }

    /// The direct socket for this session, bound on first use.
    ///
    /// A new session starts with no peer: the socket learns the phone's
    /// address from its first authenticated datagram, and a stale address from
    /// the previous session would send packets to a phone that has gone.
    pub(crate) async fn direct(&self, session_token: &str) -> Option<Direct> {
        let key = udp::derive_key(session_token);
        {
            let cached = self.direct.read().await;
            if let Some((_, direct)) = cached.as_ref().filter(|(k, _)| *k == key) {
                direct.socket.clear_peer();
                return Some(direct.clone());
            }
        }
        let bound = DirectUdp::bind(key)
            .await
            .map(|(socket, endpoint)| Direct { socket, endpoint })?;
        bound.socket.clear_peer();
        let mut slot = self.direct.write().await;
        let entry = slot.get_or_insert_with(|| (key, bound.clone()));
        if entry.0 != key {
            *entry = (key, bound);
            if let Some(old) = self
                .receiver_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                old.abort();
            }
        }
        Some(entry.1.clone())
    }

    /// Take the room, or report that someone else has it.
    pub(crate) fn admit(&self, takeover: bool, occupant: Occupant) -> Admission {
        let mut held = self.occupant.lock().unwrap_or_else(|e| e.into_inner());
        let live = held
            .as_ref()
            .is_some_and(|current| !current.cancel.is_cancelled());
        if live && !takeover {
            return Admission::Occupied;
        }
        Admission::Granted {
            replaced: held.replace(occupant),
        }
    }

    pub(crate) fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Point the UDP receive loop at this session's queues.
    pub(crate) fn publish(&self, generation: u64, channels: Channels) {
        // Recover a poisoned lock instead of silently never routing again.
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        *routes = Some(Active {
            generation,
            channels,
        });
    }

    /// Stop routing to a session that is over, unless a newer one took over.
    pub(crate) fn retire(&self, generation: u64) {
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        if routes
            .as_ref()
            .is_some_and(|active| active.generation == generation)
        {
            *routes = None;
        }
    }

    /// Start the process-lifetime socket readers, once.
    pub(crate) fn start_receiver(&self, direct: &Direct, shutdown: CancellationToken) {
        let mut tasks = self
            .receiver_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if tasks.is_some() {
            return;
        }
        let recv = direct
            .socket
            .clone()
            .spawn_recv(self.routes.clone(), shutdown.clone());
        let keepalive = direct.socket.clone().spawn_keepalive(shutdown);
        *tasks = Some(ReceiverTasks { recv, keepalive });
    }
}
