use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow};
use bombadil::driver::{DriverEvent, InterfaceDriver, InterfaceSession, RunId};
use bombadil::specification::domain::Snapshot;
use bombadil_browser::browser::actions::{
    BrowserAction, BrowserActionTemplate,
};
use bombadil_browser::driver::{PartialSnapshot, snapshots};
use bombadil_browser::instrumentation::{BlockRegistry, CoverageReporter};
use url::Url;

use crate::browser::{Browser, BrowserEvent, NAVIGATION_TIMEOUT};
use crate::launch::{ConnectOptions, Launched};
use crate::state::BidiState;
use bombadil_browser::browser_options::BrowserOptions;

pub struct BidiDriver {
    pub origin: Url,
    pub options: BrowserOptions,
    pub connect_options: ConnectOptions,
    pub specification_bundle: Arc<str>,
    /// Shared by all sessions.
    pub blocks: BlockRegistry,
}

impl InterfaceDriver for BidiDriver {
    type Session = BidiSession;

    #[hotpath::measure]
    fn new_session(&self, _: RunId) -> Result<Self::Session> {
        let launched = Launched::new(&self.connect_options)?;
        let mut browser = Browser::new(
            &self.origin,
            &self.options,
            launched.connection.clone(),
            self.specification_bundle.clone(),
            &self.blocks,
        )?;
        browser.initiate()?;

        let coverage = CoverageReporter::new(self.blocks.clone());
        Ok(BidiSession {
            browser,
            coverage,
            _launched: launched,
            snapshots: None,
        })
    }
}

pub struct BidiSession {
    snapshots: Option<Result<Vec<PartialSnapshot>, String>>,
    browser: Browser,
    coverage: CoverageReporter,
    // Dropping this ends the session and kills a browser we launched.
    _launched: Launched,
}

impl InterfaceSession for BidiSession {
    type Action = BrowserAction;
    type ActionTemplate = BrowserActionTemplate;
    type State = BidiState;

    fn stall_timeout(&self) -> Duration {
        NAVIGATION_TIMEOUT.saturating_mul(2)
    }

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
            Ok(BrowserEvent::StateChanged(state, snapshots)) => {
                self.snapshots = Some(snapshots);
                self.coverage.report(&state.captured.coverage.branches);
                Some(DriverEvent::StateChanged(state))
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
        let partial = self
            .snapshots
            .take()
            .ok_or_else(|| anyhow!("no pending extractor snapshots"))?
            .map_err(|error| anyhow!("failed to run extractors: {error}"))?;
        Ok(snapshots(partial, state.captured.timestamp))
    }

    fn state_timestamp(state: &BidiState) -> SystemTime {
        state.captured.timestamp
    }
}
