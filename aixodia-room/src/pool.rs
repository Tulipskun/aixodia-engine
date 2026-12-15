//! Punched transports, pooled for the whole session instead of per channel.
//!
//! A room packet already carries its channel in its own header, so which
//! DataChannel delivered it is irrelevant: one punched path can carry rpc,
//! terminal and screen at once. Dialing one path per channel made the
//! busiest channel (rpc) wait on its own handshake, and when it lost the
//! room sat on the WebSocket while the other two channels were direct.
//!
//! The phone is the dialer (the engine answers), so the pool never starts a
//! dial: it answers every offer, keeps every proved path, and sends on the
//! first proved one. A path that stops proving is dropped and the next
//! proved path — the spare — takes over at once; the links are told so they
//! replay their journals over the WebSocket, and the phone dials a
//! replacement in the background.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::hub::Channels;
use crate::link::Event;
use crate::rtc::{self, Attempt};
use crate::wire::{Channel, Control, Packet, WINDOW};
use crate::WebSocketOut;

/// What the pool's task accepts: transport control from the room's read
/// loop, and the `rtc` tasks' reports.
pub(crate) enum Msg {
    Offer {
        slot: Channel,
        attempt: u32,
        sdp: String,
    },
    Candidate {
        slot: Channel,
        attempt: u32,
        candidate: aixodia_p2p::peer::RTCIceCandidateInit,
    },
    Down {
        slot: Channel,
        attempt: u32,
    },
    Event(Event),
}

/// One dialed path and the label it was offered under. The label is what the
/// phone keys its own peer by, and what a `Down` must carry so the phone
/// drops exactly that attempt.
///
/// `number` is the phone's own attempt number, which it counts per label:
/// the rpc slot and the term slot both open at attempt 8. The room therefore
/// keyed candidates by a number two slots shared, and every candidate the
/// phone sent for the second path was handed to the first — which then asked
/// ICE to check a set with no pairs in it and closed. `attempt.id` is the
/// pool's key and is unique; `number` is only ever spoken back to the phone.
struct Slot {
    label: Channel,
    number: u32,
    attempt: Attempt,
}

#[derive(Default)]
struct State {
    slots: Vec<Slot>,
    /// Highest attempt id seen per label, so a late duplicate offer cannot
    /// resurrect an attempt the phone already gave up on.
    last: BTreeMap<u8, u32>,
    /// The key for the next accepted offer. Unique across labels, because
    /// the phone's attempt numbers are not.
    next_key: u32,
    /// The attempt carrying traffic. Every other proved attempt is a spare,
    /// kept warm by its own probes.
    active: Option<u32>,
    /// Traffic moved off the path it was on: the links have to replay.
    moved: bool,
}

impl State {
    /// The attempt to send on: the active one while it keeps proving, else
    /// any other proved attempt (the spare).
    fn current(&self) -> Option<usize> {
        let chosen = pick(
            self.active,
            self.slots
                .iter()
                .filter(|slot| slot.attempt.proved)
                .map(|slot| slot.attempt.id),
        )?;
        self.slots.iter().position(|slot| slot.attempt.id == chosen)
    }

    /// Send on the best proved path, suspending a path that refuses the
    /// packet so the next attempt goes to the spare. Returns whether any
    /// transport took it; the caller falls back to the WebSocket.
    ///
    /// A path punched under this channel's own label is preferred: an app
    /// that still dials one path per channel then keeps its own path, while
    /// an app that dials two pooled paths gets the active one for every
    /// channel. Both are correct because the packet names its own channel.
    async fn send(&mut self, channel: Channel, bytes: &[u8]) -> bool {
        if let Some(index) = self
            .slots
            .iter()
            .position(|slot| slot.label == channel && slot.attempt.proved)
        {
            if self.try_send(index, bytes).await {
                return true;
            }
        }
        let Some(index) = self.current() else {
            return false;
        };
        self.try_send(index, bytes).await
    }

    /// One send attempt on slot `index`, suspending that path when it
    /// refuses the packet so a later send reaches the spare instead.
    async fn try_send(&mut self, index: usize, bytes: &[u8]) -> bool {
        let id = self.slots[index].attempt.id;
        if self.slots[index].attempt.send_binary(bytes).await {
            self.active = Some(id);
            return true;
        }
        self.slots[index].attempt.suspend();
        if self.active == Some(id) {
            self.active = None;
            self.moved = true;
        }
        false
    }

    /// Point `active` at a proved path. Returns whether traffic changed
    /// paths, which is what a journal replay has to follow.
    fn elect(&mut self) -> bool {
        let next = self.current().map(|index| self.slots[index].attempt.id);
        let changed = next != self.active;
        self.active = next;
        std::mem::take(&mut self.moved) || changed && next.is_some()
    }

    /// Close one attempt, telling the phone when asked so both sides drop
    /// the same one.
    async fn remove(&mut self, id: u32, ws: &WebSocketOut, notify: bool) {
        let Some(pos) = self.slots.iter().position(|slot| slot.attempt.id == id) else {
            return;
        };
        let slot = self.slots.remove(pos);
        if self.active == Some(id) {
            self.active = None;
            self.moved = true;
        }
        if notify {
            let _ = ws
                .control(Control::Down {
                    ch: slot.label,
                    attempt: id,
                })
                .await;
        }
        tracing::debug!(
            slot = slot.label.label(),
            attempt = id,
            "room transport closed"
        );
    }
}

/// Which proved attempt carries traffic: the active one while it is still
/// proved, otherwise the first proved attempt — the spare that was punched
/// and kept warm for exactly this moment.
fn pick(active: Option<u32>, proved: impl Iterator<Item = u32>) -> Option<u32> {
    let proved: Vec<u32> = proved.collect();
    match active {
        Some(active) if proved.contains(&active) => Some(active),
        _ => proved.first().copied(),
    }
}

pub(crate) struct Pool {
    state: Mutex<State>,
    inbox: mpsc::Sender<Msg>,
}

impl Pool {
    /// Build the pool and its task. `links` are the room's four channel
    /// queues, one per channel: a packet that arrives on a transport is
    /// routed by its own header, not by the path that carried it.
    pub fn spawn(ws: WebSocketOut, links: Channels, shutdown: CancellationToken) -> Arc<Self> {
        let (inbox, rx) = mpsc::channel(4 * WINDOW);
        let (events, mut from_rtc) = mpsc::channel(4 * WINDOW);
        let pool = Arc::new(Self {
            state: Mutex::new(State::default()),
            inbox: inbox.clone(),
        });
        // `rtc::start` reports through the event type the links used to
        // receive, so bridging the two leaves the dialing code untouched.
        let bridge = inbox.clone();
        tokio::spawn(async move {
            while let Some(event) = from_rtc.recv().await {
                if bridge.send(Msg::Event(event)).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(drive(pool.clone(), rx, ws, links, events, shutdown));
        pool
    }

    /// Transport control from the room's read loop.
    pub async fn control(&self, control: Control) -> Result<()> {
        let msg = match control {
            Control::Offer {
                ch, attempt, sdp, ..
            } => Some(Msg::Offer {
                slot: ch,
                attempt,
                sdp,
            }),
            Control::Ice {
                ch,
                attempt,
                candidate,
            } => Some(Msg::Candidate {
                slot: ch,
                attempt,
                candidate,
            }),
            Control::Down { ch, attempt } => Some(Msg::Down { slot: ch, attempt }),
            _ => None,
        };
        if let Some(msg) = msg {
            self.inbox.send(msg).await?;
        }
        Ok(())
    }

    /// Whether a punched path can take a packet right now.
    pub async fn ready(&self) -> bool {
        self.state.lock().await.current().is_some()
    }

    pub async fn send(&self, channel: Channel, bytes: &[u8]) -> bool {
        self.state.lock().await.send(channel, bytes).await
    }
}

async fn drive(
    pool: Arc<Pool>,
    mut inbox: mpsc::Receiver<Msg>,
    ws: WebSocketOut,
    links: Channels,
    events: mpsc::Sender<Event>,
    shutdown: CancellationToken,
) {
    let mut timer = tokio::time::interval(Duration::from_millis(500));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let moved = tokio::select! {
            Some(msg) = inbox.recv() => {
                let mut state = pool.state.lock().await;
                match msg {
                    Msg::Offer { slot, attempt, sdp } => {
                        let last = state.last.get(&(slot as u8)).copied().unwrap_or(0);
                        // Bounded: an authenticated phone spamming ever-higher
                        // attempt numbers must not leak peer connections.
                        const MAX_SLOTS: usize = 32;
                        if attempt > last
                            && state.slots.len() < MAX_SLOTS
                            && state.next_key != u32::MAX
                        {
                            state.last.insert(slot as u8, attempt);
                            let key = state.next_key;
                            state.next_key += 1;
                            state.slots.push(Slot {
                                label: slot,
                                number: attempt,
                                attempt: rtc::start(
                                    slot,
                                    key,
                                    attempt,
                                    sdp,
                                    ws.clone(),
                                    events.clone(),
                                ),
                            });
                            tracing::debug!(
                                slot = slot.label(),
                                attempt,
                                "room transport: offer accepted"
                            );
                        }
                        state.elect()
                    }
                    Msg::Candidate {
                        slot: label,
                        attempt,
                        candidate,
                    } => {
                        let queued = state
                            .slots
                            .iter()
                            .find(|slot| slot.label == label && slot.number == attempt)
                            .is_some_and(|slot| slot.attempt.candidates.try_send(candidate).is_ok());
                        if !queued {
                            tracing::debug!(
                                slot = label.label(),
                                attempt,
                                "room ICE candidate dropped, no path or queue busy"
                            );
                        }
                        false
                    }
                    Msg::Down {
                        slot: label,
                        attempt,
                    } => {
                        let key = state
                            .slots
                            .iter()
                            .find(|slot| slot.label == label && slot.number == attempt)
                            .map(|slot| slot.attempt.id);
                        if let Some(key) = key {
                            state.remove(key, &ws, false).await;
                        }
                        state.elect()
                    }
                    Msg::Event(event) => dispatch(&mut state, event, &ws, &links).await,
                }
            }
            _ = timer.tick() => {
                let mut state = pool.state.lock().await;
                let mut dead = Vec::new();
                for slot in &mut state.slots {
                    if !slot.attempt.heartbeat().await {
                        dead.push(slot.attempt.id);
                    }
                }
                for id in dead {
                    state.remove(id, &ws, true).await;
                }
                state.elect()
            }
            _ = shutdown.cancelled() => return,
        };
        if moved {
            // Packets already handed to a path that just died may be gone.
            // Each link replays its journal over the WebSocket, where the
            // peer drops what it already saw by sequence number.
            for link in links.all() {
                let _ = link.try_send(Event::PathLost);
            }
        }
    }
}

async fn dispatch(state: &mut State, event: Event, ws: &WebSocketOut, links: &Channels) -> bool {
    match event {
        Event::Open(attempt, dc) => {
            let Some(slot) = state
                .slots
                .iter_mut()
                .find(|slot| slot.attempt.id == attempt)
            else {
                return false;
            };
            slot.attempt.channel = Some(dc);
            if !slot.attempt.heartbeat().await {
                state.remove(attempt, ws, true).await;
            }
            state.elect()
        }
        Event::Direct(attempt, is_text, bytes) => {
            if is_text {
                let Some(slot) = state
                    .slots
                    .iter_mut()
                    .find(|slot| slot.attempt.id == attempt)
                else {
                    return false;
                };
                if !slot.attempt.probe_message(&bytes).await {
                    state.remove(attempt, ws, true).await;
                }
                return state.elect();
            }
            // A punched path carries every channel: the packet's own header
            // says where it belongs.
            let Ok((channel, seq, packet)) = Packet::decode(bytes) else {
                tracing::debug!("room: dropping an undecodable punched packet");
                return false;
            };
            let _ = links[channel as usize].try_send(Event::Packet(seq, packet));
            false
        }
        Event::Closed(attempt) => {
            state.remove(attempt, ws, true).await;
            state.elect()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::pick;

    #[test]
    fn the_proved_path_keeps_carrying_traffic() {
        // While the active path keeps proving, a newly proved spare does not
        // steal traffic from it.
        assert_eq!(pick(Some(8), [8, 9].into_iter()), Some(8));
    }

    #[test]
    fn a_dead_path_hands_over_to_the_spare_at_once() {
        // The spare was punched and kept warm by its own probes, so the
        // handover is a switch, not a redial.
        assert_eq!(pick(Some(8), [9].into_iter()), Some(9));
    }

    #[test]
    fn nothing_proved_means_nothing_to_send_on() {
        assert_eq!(pick(None, [].into_iter()), None);
        // An active id that is no longer proved and no spare left: the
        // links fall back to the WebSocket.
        assert_eq!(pick(Some(8), [].into_iter()), None);
    }

    #[test]
    fn the_first_proved_path_wins_when_none_is_active() {
        assert_eq!(pick(None, [9, 8].into_iter()), Some(9));
    }
}
