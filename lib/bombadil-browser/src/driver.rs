use std::cmp::max;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use bombadil::driver::RunId;
use bombadil::specification::verifier::Verifier;
use bombadil::{
    driver::{DriverEvent, InterfaceDriver, InterfaceSession},
    specification::domain::Snapshot,
};
use bombadil_schema::Time;
use serde::Deserialize;
use serde_json as json;
use url::Url;

use crate::browser::actions::BrowserAction;
use crate::browser::actions::BrowserActionTemplate;
use crate::browser::state::{BrowserState, ConsoleEntry, Coverage};
use crate::browser::{Browser, BrowserEvent, NAVIGATION_TIMEOUT};
use crate::browser_options::BrowserOptions;
use crate::chromium;
use crate::chromium::Chromium;
use crate::instrumentation::js::EDGE_MAP_SIZE;
use crate::instrumentation::{BlockRegistry, InstrumentationConfig};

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

    fn new_session(&self, _: RunId) -> Result<(Self::Session, Verifier)> {
        let verifier = Verifier::new(&self.specification_bundle)?;

        let coverage = if self.browser_options.instrumentation
            == InstrumentationConfig::none()
        {
            None
        } else {
            // TODO: write coverage file with real data
            let coverage_map_offset = antithesis_fuzzer::init_coverage_module(
                EDGE_MAP_SIZE,
                "bombadil.tsv",
            );
            Some(BrowserSessionCoverage {
                edges: vec![0u8; EDGE_MAP_SIZE],
                coverage_map_offset,
            })
        };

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

        Ok((
            BrowserSession {
                _chromium: chromium,
                browser,
                specification_bundle: self.specification_bundle.clone(),
                coverage,
            },
            verifier,
        ))
    }
}

pub struct BrowserSessionCoverage {
    // Heap-allocated so the 64 KB edge map doesn't blow the stack.
    edges: Vec<u8>,
    coverage_map_offset: usize,
}

pub struct BrowserSession {
    // We need to own this throughout the lifecycle, becausing
    // dropping a managed Chromium value terminates the spawned
    // browser process.
    _chromium: Chromium,
    coverage: Option<BrowserSessionCoverage>,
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

    const STALL_TIMEOUT: Duration = NAVIGATION_TIMEOUT.saturating_mul(2);

    fn terminate(&mut self) -> Result<()> {
        self.browser.terminate()
    }

    fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Option<DriverEvent<BrowserState>> {
        match self.browser.next_event(timeout) {
            Ok(BrowserEvent::StateChanged(state)) => {
                if let Some(coverage) = &mut self.coverage {
                    for (index, bucket) in &state.coverage.edges_new {
                        let index = *index as usize;
                        // Report coverage changes to Antithesis.
                        if coverage.edges[index] == 0 {
                            assert!(
                                coverage.coverage_map_offset
                                    < (usize::MAX - EDGE_MAP_SIZE),
                                "offset + index overflows usize"
                            );
                            antithesis_fuzzer::notify_coverage(
                                coverage.coverage_map_offset + index,
                            );
                        }
                        // Update main edge coverage map.
                        coverage.edges[index] =
                            max(coverage.edges[index], *bucket);
                    }
                    log_coverage_stats_increment(&state.coverage);
                    log_coverage_stats_total(&coverage.edges);
                }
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
        state.timestamp
    }
}

#[derive(Debug, Clone, Deserialize)]
struct PartialSnapshot {
    index: usize,
    name: Option<String>,
    value: json::Value,
    excluded: bool,
}

/// Runs the extractors in the page, or returns `None` when the specification
/// bundle is not defined there yet.
fn run_extractors(
    state: &BrowserState,
    last_action: Option<&BrowserAction>,
) -> Result<Option<Vec<Snapshot>>> {
    let console_entries: Vec<json::Value> = state
        .console_entries
        .iter()
        .map(ConsoleEntry::to_json)
        .collect();

    let state_partial = json::json!({
        "errors": {
            "uncaughtExceptions": &state.exceptions,
        },
        "console": console_entries,
        "navigationHistory": &state.navigation_history,
        "lastAction": json::to_value(last_action)?,
        "resources": &state.resources,
        "mediaQueries": &state.media_queries,
    });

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

    let time = Time::from_system_time(state.timestamp);
    let results: Vec<Snapshot> = partial_snapshots
        .into_iter()
        .map(|partial| Snapshot {
            index: partial.index,
            name: partial.name,
            value: partial.value,
            time,
            excluded: partial.excluded,
        })
        .collect();

    Ok(Some(results))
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

fn log_coverage_stats_increment(coverage: &Coverage) {
    if log::log_enabled!(log::Level::Debug) {
        let (added, removed) = coverage.edges_new.iter().fold(
            (0usize, 0usize),
            |(added, removed), (_, bucket)| {
                if *bucket > 0 {
                    (added + 1, removed)
                } else {
                    (added, removed + 1)
                }
            },
        );
        log::debug!("edge delta: +{}/-{}", added, removed);
    }
}

fn log_coverage_stats_total(edges: &[u8]) {
    if log::log_enabled!(log::Level::Debug) {
        let mut buckets = [0u64; 8];
        let mut hits_total: u64 = 0;
        for bucket in edges {
            if *bucket > 0 {
                buckets[*bucket as usize - 1] += 1;
                hits_total += 1;
            }
        }
        log::debug!("total hits: {}", hits_total);
        log::debug!(
            "total edges (max bucket): {:04} {:04} {:04} {:04} {:04} {:04} {:04} {:04}",
            buckets[0],
            buckets[1],
            buckets[2],
            buckets[3],
            buckets[4],
            buckets[5],
            buckets[6],
            buckets[7],
        );
    }
}
