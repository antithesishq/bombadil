use anyhow::{Result, anyhow, bail};
use cdp_protocol::cdp::{
    browser_protocol::target::SessionId,
    js_protocol::runtime::{self},
};
use std::{
    thread,
    time::{Duration, SystemTime},
};

use crate::browser::{
    screenshots::{FrameControl, screencast_frames},
    state::Exception,
};

pub struct QuiescedState {
    pub elapsed: Duration,
    pub has_frame: bool,
}

/// Await the next quiesced browser state. This tries to be as fast as
/// possible and only await pending work in the JS event queue, and
/// the subsequent rendered frame.
pub fn next_state<F: FnOnce(Result<QuiescedState>) + Send + 'static>(
    connection: cdp::Connection,
    session_id: SessionId,
    frame_control: Option<FrameControl>,
    on_quiesced: F,
) -> Result<()> {
    if let Some(frame_control) = frame_control {
        return next_state_frame_control(frame_control, on_quiesced);
    }

    let start = SystemTime::now();
    let frames_rx = screencast_frames(&connection)?;

    thread::spawn(move || {
        let run = || -> Result<QuiescedState> {
            let evaluation = runtime::EvaluateParams::builder()
                .await_promise(true)
                .return_by_value(true)
                .timeout(runtime::TimeDelta::new(50))
                .expression(
                    r#"new Promise((resolve) => requestAnimationFrame(() => resolve()))"#,
                )
                .build().map_err(|_| anyhow!( "failed building evaluate method call for"))?;

            let result = hotpath::measure_block!(
                "quiescence::raf",
                connection.send(evaluation, Some(&session_id))
            )?;

            if let Some(exception_details) = result.exception_details {
                bail!(
                    "quiescence timer evaluation failed: {:?}",
                    Exception::from_exception_details(exception_details, None)
                );
            }

            let after_raf = SystemTime::now();
            let mut has_frame = false;
            while let Ok(timestamp) = frames_rx.try_recv() {
                if timestamp.duration_since(after_raf).is_ok() {
                    has_frame = true;
                }
            }
            if !has_frame {
                has_frame = hotpath::measure_block!(
                    "quiescence::screencast_wait",
                    frames_rx.recv_timeout(Duration::from_millis(20)).is_ok()
                );
            }

            let elapsed =
                SystemTime::now().duration_since(start).unwrap_or_default();
            Ok(QuiescedState { elapsed, has_frame })
        };

        on_quiesced(run());
    });
    Ok(())
}

/// Upper bound on frames driven while settling, as pages with continuous
/// animations never stop producing damage.
const SETTLE_FRAMES_MAX: usize = 3;

/// Drive frames until one has no damage, i.e. rendering has settled. A
/// screenshot frame always has damage, and leaves damage behind for the
/// next frame too, so these frames are not captured.
fn settle(frame_control: &FrameControl) -> Result<()> {
    for frames in 1..=SETTLE_FRAMES_MAX {
        if !frame_control.frame()? {
            log::debug!("settled after {frames} frame(s)");
            return Ok(());
        }
    }
    log::debug!(
        "not settled after {SETTLE_FRAMES_MAX} frames, capturing anyway"
    );
    Ok(())
}

fn next_state_frame_control<
    F: FnOnce(Result<QuiescedState>) + Send + 'static,
>(
    frame_control: FrameControl,
    on_quiesced: F,
) -> Result<()> {
    let start = SystemTime::now();
    thread::spawn(move || {
        let run = || -> Result<QuiescedState> {
            // In the case we can't produce a new frame, we still
            // report quiescence to keep going.
            frame_control.paused(|| {
                if let Err(error) = settle(&frame_control) {
                    log::error!("begin frame failed: {error:#}");
                }
            });
            Ok(QuiescedState {
                elapsed: SystemTime::now()
                    .duration_since(start)
                    .unwrap_or_default(),
                has_frame: false,
            })
        };
        on_quiesced(run());
    });
    Ok(())
}
