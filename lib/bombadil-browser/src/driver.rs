use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use bombadil::driver::RunId;
use bombadil::{
    driver::{DriverEvent, InterfaceDriver, InterfaceSession},
    specification::domain::Snapshot,
};
use bombadil_schema::Time;
use serde::{Deserialize, Serialize};
use serde_json as json;
use url::Url;

use crate::browser::actions::BrowserAction;
use crate::browser::actions::BrowserActionTemplate;
use crate::browser::state::{
    BrowserState, ConsoleEntry, Exception, MediaQuery, NavigationHistory,
    Resources,
};
use crate::browser::{Browser, BrowserEvent, NAVIGATION_TIMEOUT};
use crate::browser_options::BrowserOptions;
use crate::chromium;
use crate::chromium::Chromium;
use crate::instrumentation::{BlockRegistry, CoverageReporter};
use crate::js_action::JsAction;

pub enum DebuggerOptions {
    External {
        remote_debugger: Url,
    },
    Managed {
        launch_options: chromium::LaunchOptions,
    },
}

pub struct BrowserDriver {
    pub origin: Url,
    pub browser_options: BrowserOptions,
    pub debugger_options: DebuggerOptions,
    pub specification_bundle: Arc<str>,
    /// Shared by all sessions.
    pub blocks: BlockRegistry,
}

impl InterfaceDriver for BrowserDriver {
    type Session = BrowserSession;

    fn new_session(&self, _: RunId) -> Result<Self::Session> {
        let chromium = match &self.debugger_options {
            DebuggerOptions::External { remote_debugger } => {
                Chromium::connect(remote_debugger)?
            }
            DebuggerOptions::Managed { launch_options } => {
                Chromium::launch(launch_options)?
            }
        };
        let mut browser = Browser::new(
            &self.origin,
            &self.browser_options,
            &chromium,
            &self.blocks,
        )?;
        browser.ensure_script_evaluated(&self.specification_bundle)?;

        browser.initiate()?;

        Ok(BrowserSession {
            _chromium: chromium,
            browser,
            specification_bundle: self.specification_bundle.clone(),
            coverage: CoverageReporter::new(self.blocks.clone()),
        })
    }
}

pub struct BrowserSession {
    // We need to own this throughout the lifecycle, becausing
    // dropping a managed Chromium value terminates the spawned
    // browser process.
    _chromium: Chromium,
    coverage: CoverageReporter,
    browser: Browser,
    specification_bundle: Arc<str>,
}

impl BrowserSession {
    /// A crash fails whatever was using the page, so the crash is the error
    /// to report.
    fn crash_or(&self, error: anyhow::Error) -> anyhow::Error {
        match self.browser.crashed() {
            Some(crash) => {
                log::debug!("failed as the page crashed: {error:#}");
                anyhow!("{crash}")
            }
            None => error,
        }
    }
}

impl InterfaceSession for BrowserSession {
    type Action = BrowserAction;
    type ActionTemplate = BrowserActionTemplate;
    type State = BrowserState;

    fn stall_timeout(&self) -> Duration {
        NAVIGATION_TIMEOUT.saturating_mul(2)
    }

    fn terminate(&mut self) -> Result<()> {
        self.browser.terminate()
    }

    fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Option<DriverEvent<BrowserState>> {
        match self.browser.next_event(timeout) {
            Ok(BrowserEvent::StateChanged(state)) => {
                self.coverage.report(&state.captured.coverage.branches);
                // Then forward the event.
                Some(DriverEvent::StateChanged(Arc::new(state)))
            }
            Ok(BrowserEvent::Error(error)) => {
                Some(DriverEvent::Error(match self.browser.crashed() {
                    Some(crash) => Arc::new(anyhow!("{crash}")),
                    None => error,
                }))
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                Some(DriverEvent::Timeout)
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => None,
        }
    }

    fn apply(
        &mut self,
        action: BrowserAction,
        state: Arc<BrowserState>,
    ) -> Result<()> {
        self.browser
            .apply(action, state)
            .map_err(|error| self.crash_or(error))
    }

    fn extract_snapshots(
        &mut self,
        state: Arc<BrowserState>,
        last_action: Option<&BrowserAction>,
    ) -> Result<Vec<Snapshot>> {
        let extract = || {
            // The bundle is defined in all but freshly loaded documents, so we
            // only wait for it when the extractors turn out to be missing.
            if let Some(snapshots) = run_extractors(&state, last_action)? {
                return Ok(snapshots);
            }
            if !await_bundle_defined(&state)
                .context("failed to run extractors")?
            {
                log::warn!("specification bundle not defined, reevaluating...");
                let bundle: &str = &self.specification_bundle;
                state.evaluate_script(bundle)?;
            }
            run_extractors(&state, last_action)?
                .ok_or_else(|| anyhow!("specification bundle not defined"))
        };
        extract().map_err(|error| self.crash_or(error))
    }

    fn state_timestamp(state: &BrowserState) -> SystemTime {
        state.captured.timestamp
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractorState<'a> {
    pub errors: ExtractorErrors<'a>,
    #[serde(serialize_with = "serialize_console")]
    pub console: &'a [ConsoleEntry],
    pub navigation_history: &'a NavigationHistory,
    pub last_action: Option<&'a JsAction<String>>,
    pub resources: Option<&'a Resources>,
    pub media_queries: Option<&'a [MediaQuery]>,
}

fn serialize_console<S: serde::Serializer>(
    entries: &[ConsoleEntry],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(entries.iter().map(ConsoleEntry::to_json))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractorErrors<'a> {
    pub uncaught_exceptions: &'a [Exception],
}

#[derive(Debug, Deserialize)]
pub struct PartialSnapshot {
    index: usize,
    name: Option<String>,
    value: json::Value,
    excluded: bool,
}

pub fn snapshots(
    partial: Vec<PartialSnapshot>,
    timestamp: SystemTime,
) -> Vec<Snapshot> {
    let time = Time::from_system_time(timestamp);
    partial
        .into_iter()
        .map(|partial| Snapshot {
            index: partial.index,
            name: partial.name,
            value: partial.value,
            time,
            excluded: partial.excluded,
        })
        .collect()
}

/// Runs the extractors in the page, or returns `None` when the specification
/// bundle is not defined there yet.
fn run_extractors(
    state: &BrowserState,
    last_action: Option<&BrowserAction>,
) -> Result<Option<Vec<Snapshot>>> {
    let captured = &state.captured;
    let state_partial = json::to_value(ExtractorState {
        errors: ExtractorErrors {
            uncaught_exceptions: &captured.exceptions,
        },
        console: &captured.console_entries,
        navigation_history: &captured.navigation_history,
        last_action: last_action.map(JsAction::from).as_ref(),
        resources: Some(&captured.resources),
        media_queries: Some(&state.media_queries),
    })?;

    let Some(partial_snapshots): Option<Vec<PartialSnapshot>> = state
        .evaluate_function_call(
            "(state) => typeof globalThis.__bombadilRequire === 'function' \
             ? __bombadilRequire('@antithesishq/bombadil')\
             .runtime.runExtractors({ ...state, document, window }) \
             : null",
            vec![state_partial],
        )?
    else {
        return Ok(None);
    };

    Ok(Some(snapshots(partial_snapshots, captured.timestamp)))
}

/// Ensure __bombadilRequire is available (wait for bundle script to execute
/// after reload/navigation).
fn await_bundle_defined(state: &BrowserState) -> Result<bool> {
    for n in 1..5 {
        thread::sleep(Duration::from_millis(200 * n as u64));
        let defined = state.evaluate_function_call::<bool>(
            r#"() => typeof globalThis.__bombadilRequire === 'function'"#,
            vec![],
        )?;
        if defined {
            return Ok(true);
        }
    }
    Ok(false)
}
