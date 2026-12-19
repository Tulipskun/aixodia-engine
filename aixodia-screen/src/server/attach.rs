//! Per-viewer attach: hello, cursor, input pump, and picture streaming.

use super::capture::{run_capture, CaptureGuard};
use super::hub::{Hello, ViewerInput};
use super::*;

/// Serves an authenticated viewer over either screen transport.
pub async fn attach<S, R, E>(hub: Arc<ScreenHub>, query: &str, mut sink: S, mut source: R)
where
    S: futures_util::Sink<Message> + Unpin,
    R: futures_util::Stream<Item = Result<Message, E>> + Unpin,
{
    hub.update(&ClientMessage::Settings {
        width: query_param(query, "width"),
        height: query_param(query, "height"),
        fps: query_param(query, "fps"),
        tile: query_param(query, "tile"),
        quality: query_param::<u32>(query, "quality").map(|v| v as u8),
        codec: query_param(query, "codec"),
    });
    if let Err(reason) = hub.ensure_screen() {
        // Nothing to show. Say why once and stop, rather than streaming a black
        // rectangle the client cannot tell from a broken socket.
        let message = serde_json::json!({ "type": "error", "reason": reason });
        let _ = sink.send(Message::Text(message.to_string().into())).await;
        return;
    }

    let (width, height, shm) = hub.describe();
    let settings = hub.settings_now();
    let hello = Hello {
        kind: "hello",
        width,
        height,
        fps: settings.fps,
        tile: settings.encode.tile,
        quality: settings.encode.quality,
        shm,
        codec: settings.codec.as_str(),
    };
    if sink
        .send(Message::Text(
            serde_json::to_string(&hello).unwrap_or_default().into(),
        ))
        .await
        .is_err()
    {
        return;
    }

    // The pointer's cursor, before the picture: a newcomer would otherwise show
    // an arrow until the cursor happened to change, and a hand over a link can
    // stand still for a minute.
    if let Some(cursor) = hub.cursor_now() {
        // The greeting's width and height are the picture this client is about to
        // be shown, so the shape arrives with a place in those same pixels.
        let message = cursor_message(&cursor, hub.cursor_position());
        if sink
            .send(Message::Text(message.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }

    // Input is read independently of the loop that sends pictures.
    //
    // One loop served both at first, and the pointer then arrived at the speed
    // the pictures left: measured from the phone, a 200-pixel drag went on
    // moving the desktop's pointer for five seconds after the finger had left,
    // because sixty small messages sat behind a few hundred kilobytes of frames
    // in the same task. A mouse cannot be slower than the picture it moves on.
    let viewer = ViewerInput {
        hub: Arc::clone(&hub),
        id: hub.next_viewer_id.fetch_add(1, Ordering::Relaxed),
    };
    let input = async move {
        while let Some(message) = source.next().await {
            let Ok(message) = message else { break };
            match message {
                Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                    Ok(parsed) => viewer.hub.apply(viewer.id, parsed),
                    Err(err) => tracing::debug!(%err, "screen: unreadable input"),
                },
                Message::Binary(_) => {}
                Message::Close(_) => break,
                // Ping and pong are answered by the transport.
                _ => {}
            }
        }
    };

    tokio::select! {
        _ = input => {}
        _ = pictures(hub, sink, settings) => {}
    }
}

async fn pictures<S>(hub: Arc<ScreenHub>, mut sink: S, settings: Settings)
where
    S: futures_util::Sink<Message> + Unpin,
{
    // Subscribe before the first frame, not after it.
    //
    // The capture loop publishes a diff against the previous frame and moves its
    // baseline on in the same step. A diff published between the full frame and
    // the subscribe would never reach this client, while the loop had already
    // moved on — so that tile stayed stale until it happened to change again,
    // which is a ghost of an old window on the phone. Joined first, every diff
    // is either in this receiver or already covered by the full frame that
    // follows it.
    let mut frames = hub.frames.subscribe();

    // The whole screen once: everything after this is a diff, and a diff means
    // nothing to a client with no picture yet.
    //
    // In video mode there is nothing to send: a tile frame is not a frame that
    // client can read, and the encoder's next keyframe carries the whole picture
    // anyway. Sending one would hand it a message it must throw away.
    if settings.codec == Codec::Jpeg {
        if let Ok(first) = hub.full_frame() {
            if sink.send(first).await.is_err() {
                return;
            }
        }
    } else {
        // A video viewer that joins mid-stream has nothing to predict from, so
        // the next access unit is forced to stand on its own. This is what makes
        // a second viewer see a picture instead of waiting for a keyframe the
        // encoder had no reason to send.
        hub.keyframe_wanted.store(true, Ordering::SeqCst);
    }

    // The loop runs while anybody is watching and stops when the last viewer
    // goes, so an idle engine is not encoding a screen nobody sees. Counting
    // viewers rather than letting the first connection own the loop is what
    // keeps it alive for the others when that first connection leaves.
    let start_capture = hub.viewers.lock().unwrap_or_else(|e| e.into_inner()).join();
    let _viewing = CaptureGuard(&hub);
    if start_capture {
        let capture_hub = Arc::clone(&hub);
        tokio::task::spawn_blocking(move || run_capture(capture_hub));
    }

    loop {
        match frames.recv().await {
            Ok(message) => {
                if sink.send((*message).clone()).await.is_err() {
                    break;
                }
            }
            // Drop the backlog and let the capture loop send a whole frame.
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(skipped, "screen: client lagged, requesting a whole frame");
                frames = frames.resubscribe();
                hub.keyframe_wanted.store(true, Ordering::SeqCst);
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::hub::{button_from, ScreenInput};
    use super::*;

    #[test]
    fn a_cursor_shape_says_where_it_was_read() {
        // The phone drew an I-beam over a tab strip because the shape arrived
        // without the place it belonged to, and the client put it wherever its
        // own arrow happened to be. The two numbers are what stop that.
        let shape = cursor::Now {
            serial: 7,
            width: 9,
            height: 16,
            hot_x: 4,
            hot_y: 8,
            rgba: vec![0; 9 * 16 * 4],
        };
        let message = cursor_message(&shape, Some((120, 40)));
        assert_eq!(message["x"], serde_json::json!(120));
        assert_eq!(message["y"], serde_json::json!(40));
        // An unreadable pointer is not a place of zero zero: a client that read
        // that would draw every cursor in the corner.
        let unknown = cursor_message(&shape, None);
        assert!(unknown["x"].is_null());
        assert!(unknown["y"].is_null());
    }

    #[test]
    fn a_wheel_notch_says_which_way_it_turns() {
        // Two fingers moving sideways must arrive as a horizontal notch: X
        // reports it on buttons 6 and 7, and a vertical button there would
        // scroll the wrong list.
        let sideways: ClientMessage =
            serde_json::from_str(r#"{"type":"wheel","x":1,"y":2,"delta":-1,"axis":"horizontal"}"#)
                .expect("a horizontal notch parses");
        match sideways {
            ClientMessage::Wheel { axis, delta, .. } => {
                assert_eq!(axis, Scroll::Horizontal);
                assert_eq!(delta, -1);
            }
            other => panic!("expected a wheel message, got {other:?}"),
        }
    }

    #[test]
    fn a_wheel_notch_without_an_axis_is_vertical() {
        // An older client sends no axis at all, and must keep scrolling pages.
        let plain: ClientMessage =
            serde_json::from_str(r#"{"type":"wheel","x":1,"y":2,"delta":3}"#)
                .expect("a plain notch parses");
        match plain {
            ClientMessage::Wheel { axis, .. } => assert_eq!(axis, Scroll::Vertical),
            other => panic!("expected a wheel message, got {other:?}"),
        }
    }

    #[test]
    fn settings_from_a_client_are_clamped_not_trusted() {
        let hub = ScreenHub::new("test-token");
        hub.update(&ClientMessage::Settings {
            codec: None,
            width: Some(99_999),
            height: Some(1),
            fps: Some(1000),
            tile: Some(4),
            quality: Some(0),
        });
        let settings = hub.settings_now();
        assert_eq!(settings.width, 3840);
        assert_eq!(settings.height, 240);
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.encode.tile, 16);
        assert_eq!(settings.encode.quality, 10);
    }

    #[test]
    fn a_configured_rate_is_clamped_like_a_client_rate() {
        let hub = ScreenHub::new("test-token");
        hub.set_fps(1000);
        assert_eq!(hub.fps(), 60);
        hub.set_fps(0);
        assert_eq!(hub.fps(), 1);
        hub.set_fps(8);
        assert_eq!(hub.fps(), 8);
    }

    #[test]
    fn settings_keep_what_the_client_did_not_mention() {
        let hub = ScreenHub::new("test-token");
        hub.update(&ClientMessage::Settings {
            codec: None,
            width: None,
            height: None,
            fps: Some(30),
            tile: None,
            quality: Some(80),
        });
        let settings = hub.settings_now();
        assert_eq!(settings.fps, 30);
        assert_eq!(settings.encode.quality, 80);
        // Untouched fields keep their defaults.
        assert_eq!(settings.width, Settings::default().width);
        assert_eq!(settings.encode.tile, EncodeSettings::default().tile);
    }

    #[test]
    fn a_new_size_request_keeps_input_in_the_open_panes_pixels() {
        let hub = ScreenHub::new("test-token");
        let pane = Arc::new(crate::wayland::Pane::open(640, 480).unwrap());
        *hub.screen.lock().unwrap() = Some(pane::Backend::Wayland(Arc::clone(&pane)));
        *hub.input.lock().unwrap() = Some(ScreenInput::new(pane::Backend::Wayland(pane)));

        hub.apply(
            0,
            serde_json::from_str(r#"{"type":"settings","width":320,"height":240}"#).unwrap(),
        );
        hub.apply(0, ClientMessage::Move { x: 200, y: 150 });

        assert_eq!(hub.describe(), (640, 480, true));
        assert_eq!(hub.cursor_position(), Some((200, 150)));
    }

    #[test]
    fn a_button_name_that_is_not_known_is_the_left_button() {
        assert_eq!(button_from("left"), Button::Left);
        assert_eq!(button_from(""), Button::Left);
        assert_eq!(button_from("nonsense"), Button::Left);
        assert_eq!(button_from("right"), Button::Right);
        assert_eq!(button_from("middle"), Button::Middle);
    }
}
