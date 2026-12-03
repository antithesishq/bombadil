// HACK: works around a Chrome bug where `HeadlessExperimental.beginFrame`
// never returns once a dedicated worker has called `requestAnimationFrame`.
// Remove when Chrome is fixed.

use std::thread;

use anyhow::Result;
use cdp_protocol::cdp::browser_protocol::target::{self, SessionId};
use cdp_protocol::cdp::js_protocol::runtime;

/// Under frame control, a dedicated worker that calls `requestAnimationFrame`
/// makes Chrome wait on the worker's frame sink forever, so that no
/// `beginFrame` completes again. Timers don't involve the compositor, and the
/// short delay keeps worker rendering from lagging behind our frames.
const ANIMATION_FRAME_SHIM: &str = "
self.requestAnimationFrame = (callback) =>
  setTimeout(() => callback(performance.now()), 1);
self.cancelAnimationFrame = (id) => clearTimeout(id);
";

/// Install the shim in every dedicated worker of the page, before any of the
/// worker's own scripts run.
pub fn shim_animation_frames(
    connection: &cdp::Connection,
    session_id: &SessionId,
) -> Result<()> {
    let attached = connection
        .events
        .subscribe::<target::EventAttachedToTarget>();
    auto_attach(connection, session_id)?;

    let connection = connection.clone();
    thread::spawn(move || {
        let run = || -> Result<()> {
            while let Some(event) = attached.next()? {
                if event.target_info.r#type != "worker" {
                    continue;
                }
                // The worker may already be gone, which is not an error.
                if let Err(error) = shim(&connection, &event.session_id) {
                    log::debug!(
                        "failed to shim worker {}: {error:#}",
                        event.target_info.url
                    );
                }
            }
            Ok(())
        };
        if let Err(error) = run() {
            log::error!("worker shim listener failed: {error:#}");
        }
    });
    Ok(())
}

/// Workers are held at start until `shim` has run and resumes them.
fn auto_attach(
    connection: &cdp::Connection,
    session_id: &SessionId,
) -> Result<()> {
    connection.send(
        target::SetAutoAttachParams {
            auto_attach: true,
            wait_for_debugger_on_start: true,
            flatten: Some(true),
            filter: Some(target::TargetFilter::new(vec![
                target::FilterEntry {
                    exclude: Some(false),
                    r#type: Some("worker".into()),
                },
                target::FilterEntry {
                    exclude: Some(true),
                    r#type: None,
                },
            ])),
        },
        Some(session_id),
    )?;
    Ok(())
}

fn shim(connection: &cdp::Connection, session_id: &SessionId) -> Result<()> {
    let result = (|| {
        connection.send(
            runtime::EvaluateParams::builder()
                .expression(ANIMATION_FRAME_SHIM)
                .build()
                .map_err(anyhow::Error::msg)?,
            Some(session_id),
        )?;
        // Workers can start workers of their own.
        auto_attach(connection, session_id)
    })();
    // Always resume, or the worker never starts.
    connection.post(
        runtime::RunIfWaitingForDebuggerParams::default(),
        Some(session_id),
    )?;
    result
}
