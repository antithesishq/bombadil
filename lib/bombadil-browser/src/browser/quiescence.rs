use anyhow::{Context, Result, anyhow, bail};
use cdp_protocol::cdp::{
    browser_protocol::{performance, target::SessionId},
    js_protocol::runtime::{self},
};
use std::{
    sync::{Mutex, Once},
    thread,
    time::{Duration, Instant},
};

use crate::browser::{
    screenshots::{FrameControl, Screencast},
    state::Exception,
};

pub struct QuiescedState {
    pub elapsed: Duration,
    pub has_frame: bool,
}

/// Where a document's `performance.now()` clock starts on Chrome's monotonic
/// clock, the one screencast frames are stamped with.
#[derive(Clone, Copy, Debug)]
pub struct TimeOrigin {
    /// The document's `performance.timeOrigin`, identifying the document.
    epoch_millis: f64,
    monotonic_seconds: f64,
}

/// How long to wait for a frame, as an action without a visible effect
/// produces none.
const FRAME_WAIT: Duration = Duration::from_millis(40);

/// Slack when comparing a frame time to the reference, as page clocks are
/// coarsened to 100 microseconds.
const TOLERANCE_SECONDS: f64 = 0.001;

const RAF_EXPRESSION: &str = "new Promise((resolve) => requestAnimationFrame((time) => resolve([time, performance.timeOrigin])))";

/// Await the next quiesced browser state. This tries to be as fast as
/// possible and only await pending work in the JS event queue, and
/// the subsequent rendered frame.
pub fn next_state<F: FnOnce(Result<QuiescedState>) + Send + 'static>(
    connection: cdp::Connection,
    session_id: SessionId,
    frame_control: Option<FrameControl>,
    screencast: Option<Screencast>,
    page_clock_virtual: bool,
    on_quiesced: F,
) -> Result<()> {
    if let Some(frame_control) = frame_control {
        return next_state_frame_control(frame_control, on_quiesced);
    }

    let start = Instant::now();
    let frames = match screencast {
        Some(cast) => Some((cast.frame_times()?, cast.time_origin)),
        None => None,
    };

    thread::spawn(move || {
        let run = || -> Result<QuiescedState> {
            let (raf_millis, origin_epoch_millis): (f64, f64) = hotpath::measure_block!(
                "quiescence::raf",
                evaluate(&connection, &session_id, RAF_EXPRESSION)
            )?;
            let Some((frames_rx, time_origin)) = frames else {
                return Ok(QuiescedState {
                    elapsed: start.elapsed(),
                    has_frame: false,
                });
            };

            // Under virtual time the page's clock runs ahead of Chrome's.
            let reference = if page_clock_virtual {
                None
            } else {
                time_origin_monotonic(
                    &connection,
                    &session_id,
                    &time_origin,
                    origin_epoch_millis,
                )
                .map(|origin| origin + raf_millis / 1000.0)
            };

            let mut frames_before = frames_rx.len();
            let deadline = Instant::now() + FRAME_WAIT;
            let has_frame = hotpath::measure_block!(
                "quiescence::screencast_wait",
                frame_arrives(|| {
                    let frame = frames_rx.recv_deadline(deadline).ok()?;
                    let before = frames_before > 0;
                    frames_before = frames_before.saturating_sub(1);
                    let seconds = seconds_after(reference, frame, before);
                    log::trace!(
                        "screencast frame {:.1}ms after reference",
                        seconds * 1000.0
                    );
                    Some(seconds)
                })
            );

            Ok(QuiescedState {
                elapsed: start.elapsed(),
                has_frame,
            })
        };

        on_quiesced(run());
    });
    Ok(())
}

fn evaluate<T: serde::de::DeserializeOwned>(
    connection: &cdp::Connection,
    session_id: &SessionId,
    expression: &str,
) -> Result<T> {
    let evaluation = runtime::EvaluateParams::builder()
        .await_promise(true)
        .return_by_value(true)
        .timeout(runtime::TimeDelta::new(50))
        .expression(expression)
        .build()
        .map_err(|_| anyhow!("failed building evaluate method call"))?;
    let result = connection.send(evaluation, Some(session_id))?;
    if let Some(exception_details) = result.exception_details {
        bail!(
            "quiescence timer evaluation failed: {:?}",
            Exception::from_exception_details(exception_details, None)
        );
    }
    let value = result
        .result
        .value
        .ok_or(anyhow!("quiescence timer evaluation returned no value"))?;
    serde_json::from_value(value)
        .context("parsing quiescence timer evaluation result")
}

/// Seconds from the reference until the frame, or without both times, whether
/// the frame arrived before the reference was taken, which lets a frame
/// rendered before the action through.
fn seconds_after(
    reference: Option<f64>,
    frame: Option<f64>,
    arrived_before: bool,
) -> f64 {
    static FALLBACK: Once = Once::new();
    if let (Some(reference), Some(frame)) = (reference, frame) {
        return frame - reference;
    }
    FALLBACK.call_once(|| {
        log::debug!(
            "no monotonic time for screencast frames, going by their arrival"
        )
    });
    if arrived_before {
        f64::NEG_INFINITY
    } else {
        0.0
    }
}

/// The document's time origin in seconds on Chrome's monotonic clock, read
/// once per document.
fn time_origin_monotonic(
    connection: &cdp::Connection,
    session_id: &SessionId,
    cache: &Mutex<Option<TimeOrigin>>,
    epoch_millis: f64,
) -> Option<f64> {
    if let Some(origin) = *cache.lock().ok()?
        && origin.epoch_millis == epoch_millis
    {
        return Some(origin.monotonic_seconds);
    }
    let read = || -> Result<f64> {
        let navigation_start = connection
            .send(performance::GetMetricsParams {}, Some(session_id))?
            .metrics
            .iter()
            .find(|metric| metric.name == "NavigationStart")
            .map(|metric| metric.value)
            .filter(|seconds| *seconds > 0.0)
            .ok_or(anyhow!("no NavigationStart metric"))?;
        // The metric is not tied to a document, so check that the page
        // did not navigate in the meantime.
        let epoch_millis_after: f64 =
            evaluate(connection, session_id, "performance.timeOrigin")?;
        if epoch_millis_after != epoch_millis {
            bail!("document changed");
        }
        Ok(navigation_start)
    };
    match read() {
        Ok(monotonic_seconds) => {
            *cache.lock().ok()? = Some(TimeOrigin {
                epoch_millis,
                monotonic_seconds,
            });
            Some(monotonic_seconds)
        }
        Err(error) => {
            log::debug!("failed reading time origin: {error:#}");
            None
        }
    }
}

/// Whether a frame from the reference or later arrives, given frames in
/// seconds after the reference until `next` returns `None`.
fn frame_arrives(mut next: impl FnMut() -> Option<f64>) -> bool {
    loop {
        match next() {
            None => return false,
            Some(seconds) if seconds >= -TOLERANCE_SECONDS => return true,
            Some(_) => {}
        }
    }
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
    let start = Instant::now();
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
                elapsed: start.elapsed(),
                has_frame: false,
            })
        };
        on_quiesced(run());
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        TestCase,
        generators::{floats, vecs},
    };

    #[hegel::composite]
    fn seconds(tc: &TestCase) -> f64 {
        tc.draw(floats::<f64>().min_value(-1.0).max_value(1.0))
    }

    /// Stops reading at the first frame at or after the reference.
    #[hegel::test]
    fn arrives_with_first_fresh_frame(tc: TestCase) {
        let frames = tc.draw(vecs(seconds()));
        let mut remaining = frames.iter().copied();
        let arrives = frame_arrives(|| remaining.next());
        let read = frames.len() - remaining.len();
        let fresh = frames
            .iter()
            .position(|seconds| *seconds >= -TOLERANCE_SECONDS);
        assert_eq!(arrives, fresh.is_some());
        assert_eq!(read, fresh.map_or(frames.len(), |index| index + 1));
    }
}
