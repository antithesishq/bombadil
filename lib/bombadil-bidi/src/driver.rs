use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow};
use bombadil::driver::{DriverEvent, InterfaceDriver, InterfaceSession, RunId};
use bombadil::specification::domain::Snapshot;
use bombadil::specification::verifier::Verifier;
use bombadil_browser::browser::actions::{
    BrowserAction, BrowserActionTemplate,
};
use bombadil_browser::instrumentation::js::EDGE_MAP_SIZE;
use bombadil_browser::instrumentation::{BlockRegistry, InstrumentationConfig};
use bombadil_schema::Time;
use url::Url;

use crate::browser::{Browser, BrowserEvent, NAVIGATION_TIMEOUT};
use crate::launch::{ConnectOptions, Launched};
use crate::options::BidiOptions;
use crate::state::BidiState;

pub struct BidiDriver {
    pub origin: Url,
    pub options: BidiOptions,
    pub connect_options: ConnectOptions,
    pub specification_bundle: Arc<str>,
    /// Shared by all sessions.
    pub blocks: BlockRegistry,
}

impl InterfaceDriver for BidiDriver {
    type Session = BidiSession;

    #[hotpath::measure]
    fn new_session(&self, _: RunId) -> Result<(Self::Session, Verifier)> {
        let verifier = Verifier::new(&self.specification_bundle)?;
        let launched = Launched::new(&self.connect_options)?;
        let mut browser = Browser::new(
            &self.origin,
            &self.options,
            launched.connection.clone(),
            self.specification_bundle.clone(),
            &self.blocks,
        )?;
        browser.initiate()?;

        let coverage = (self.options.instrumentation
            != InstrumentationConfig::none())
        .then(|| SessionCoverage {
            edges: vec![0u8; EDGE_MAP_SIZE],
            map_offset: antithesis_fuzzer::init_coverage_module(
                EDGE_MAP_SIZE,
                "bombadil.tsv",
            ),
        });
        Ok((
            BidiSession {
                browser,
                coverage,
                _launched: launched,
            },
            verifier,
        ))
    }
}

struct SessionCoverage {
    // On the heap, as the edge map is 64 KB.
    edges: Vec<u8>,
    map_offset: usize,
}

pub struct BidiSession {
    browser: Browser,
    coverage: Option<SessionCoverage>,
    // Dropping this ends the session and kills a browser we launched.
    _launched: Launched,
}

impl InterfaceSession for BidiSession {
    type Action = BrowserAction;
    type ActionTemplate = BrowserActionTemplate;
    type State = BidiState;

    const STALL_TIMEOUT: Duration = NAVIGATION_TIMEOUT.saturating_mul(2);

    #[hotpath::measure]
    fn terminate(&mut self) -> Result<()> {
        self.browser.terminate()
    }

    #[hotpath::measure]
    fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Option<DriverEvent<BidiState>> {
        match self.browser.next_event(timeout) {
            Ok(BrowserEvent::StateChanged(state)) => {
                if let Some(coverage) = &mut self.coverage {
                    for (index, bucket) in &state.coverage.edges_new {
                        let index = *index as usize;
                        // Report edges seen for the first time to Antithesis.
                        if coverage.edges[index] == 0 {
                            antithesis_fuzzer::notify_coverage(
                                coverage.map_offset + index,
                            );
                        }
                        coverage.edges[index] =
                            coverage.edges[index].max(*bucket);
                    }
                }
                Some(DriverEvent::StateChanged(Arc::from(state)))
            }
            Ok(BrowserEvent::Error(error)) => Some(DriverEvent::Error(error)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                Some(DriverEvent::Timeout)
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => None,
        }
    }

    #[hotpath::measure]
    fn apply(
        &mut self,
        action: BrowserAction,
        state: Arc<BidiState>,
    ) -> Result<()> {
        self.browser.apply(action, state.generation)
    }

    #[hotpath::measure]
    fn extract_snapshots(
        &mut self,
        state: Arc<BidiState>,
        _last_action: Option<&BrowserAction>,
    ) -> Result<Vec<Snapshot>> {
        let partial = state
            .snapshots
            .as_ref()
            .map_err(|error| anyhow!("failed to run extractors: {error}"))?;
        let time = Time::from_system_time(state.timestamp);
        Ok(partial
            .iter()
            .map(|partial| Snapshot {
                index: partial.index,
                name: partial.name.clone(),
                value: partial.value.clone(),
                time,
            })
            .collect())
    }

    fn state_timestamp(state: &BidiState) -> SystemTime {
        state.timestamp
    }
}
