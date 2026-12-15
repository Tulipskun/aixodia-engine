//! The one capture loop and its viewer accounting guards.

use super::hub::FrameState;
use super::*;

pub(crate) struct CaptureGuard<'a>(pub(crate) &'a ScreenHub);

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        self.0
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leave();
    }
}

/// The capture loop: one frame every `1000 / fps` milliseconds while at least
/// one client is connected.
pub(crate) fn run_capture(hub: Arc<ScreenHub>) {
    let mut state = FrameState::new();
    loop {
        let watched = hub
            .viewers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_capture();
        if !watched {
            break;
        }
        let settings = hub.settings_now();
        let period = Duration::from_millis((1000 / settings.fps.max(1) as u64).max(1));
        let started = std::time::Instant::now();

        hub.announce_cursor(&mut state);

        if let Err(err) = hub.publish(&mut state) {
            // The display went away (the machine's session ended). Stop
            // rather than spinning on a dead handle.
            tracing::warn!(%err, "screen capture stopped");
            hub.viewers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running = false;
            break;
        }

        let spent = started.elapsed();
        if spent < period {
            std::thread::sleep(period - spent);
        }
    }
}

#[cfg(test)]
mod loop_probe {
    //! Why does a 15 fps loop deliver two frames?
    //!
    //! The capture loop and the per-connection sender are separate pieces of
    //! code with a broadcast channel between them, and a slow or absent reader
    //! changes what the loop appears to do. This drives the encoder and a real
    //! broadcast channel with the loop's own timing, so the answer is measured
    //! rather than guessed.

    use super::*;

    #[test]
    fn a_static_screen_sends_one_frame_then_nothing() {
        let width = 128u32;
        let height = 128u32;
        let mut previous = vec![0u8; (width * height * 4) as usize];
        let mut frame = vec![0u8; (width * height * 4) as usize];
        for (index, byte) in frame.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }

        // The first tick sees an empty baseline and must send everything.
        let first = encoder::diff_and_encode(
            &frame,
            width,
            height,
            &mut previous,
            true,
            EncodeSettings::default(),
        );
        assert!(!first.is_empty(), "the first frame establishes the picture");

        // Every tick after it must send nothing while the screen holds still.
        for tick in 0..15 {
            let again = encoder::diff_and_encode(
                &frame,
                width,
                height,
                &mut previous,
                false,
                EncodeSettings::default(),
            );
            assert!(again.is_empty(), "tick {tick} resent an unchanged screen");
        }
    }

    #[test]
    fn a_broadcast_with_no_reader_does_not_stop_the_loop() {
        // The loop sends into a channel that nobody may be reading. Sending must
        // stay cheap and must not block, or the capture stalls and the whole
        // picture goes stale with it.
        let (frames, _) = broadcast::channel::<u32>(8);
        let started = std::time::Instant::now();
        for tick in 0..200u32 {
            let _ = frames.send(tick);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "200 sends took {:?}, which would stall the capture loop",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod viewer_lifetime {
    //! How long the capture loop lives.
    //!
    //! This is the bug that made the app show a still picture: the loop was
    //! started by whichever client connected first and stopped when that client
    //! left, even while others were still watching. Counting viewers is the fix,
    //! and these hold it in place.

    use super::super::hub::CaptureViewers;

    #[test]
    fn one_viewer_keeps_the_capture_running() {
        let mut viewers = CaptureViewers::default();
        viewers.join();
        assert!(viewers.should_capture());
    }

    #[test]
    fn no_viewers_stops_the_capture() {
        let mut viewers = CaptureViewers::default();
        viewers.join();
        viewers.leave();
        assert!(
            !viewers.should_capture(),
            "an engine nobody watches must not encode"
        );
    }

    #[test]
    fn a_second_viewer_does_not_stop_the_first() {
        // The count is what decides. Two viewers are two viewers whatever order
        // they arrived in, and the one that leaves first must not take the
        // loop away from the one that stays.
        let mut viewers = CaptureViewers::default();
        assert_eq!(viewers.count, 0);
        viewers.join(); // first client
        viewers.join(); // second client
        assert!(viewers.should_capture());

        // The first client leaves; the second is still watching.
        viewers.leave();
        assert_eq!(viewers.count, 1);
        assert!(
            viewers.should_capture(),
            "the loop must keep running for the client that stayed"
        );

        // And when the last one leaves, it stops.
        viewers.leave();
        assert_eq!(viewers.count, 0);
        assert!(!viewers.should_capture());
    }

    #[test]
    fn only_the_first_viewer_starts_the_loop() {
        let mut viewers = CaptureViewers::default();
        assert!(viewers.join(), "the first viewer starts the loop");
        assert!(!viewers.join(), "a later viewer reuses the same loop");
        viewers.leave();
        viewers.leave();
        assert!(!viewers.join(), "a quick reopen reuses the loop too");
        viewers.leave();
        assert!(!viewers.should_capture());
        assert!(
            viewers.join(),
            "the next viewer starts a loop after it stopped"
        );
    }
}
