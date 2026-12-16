use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use bombadil::driver::{InterfaceDriver, RunId, TraceWriter};
use bombadil::model::TemplateRegistry;
use bombadil::runner;
use bombadil::specification::bundler::bundle;
use bombadil::specification::verifier::{Specification, Verifier};
use url::Url;

pub use bombadil::runner::{ControlFlow, PropertyViolation, RunStrategy};

use crate::browser_options::BrowserOptions;
use crate::driver::{BrowserDriver, BrowserSession, DebuggerOptions};
use crate::instrumentation::BlockRegistry;

#[allow(clippy::too_many_arguments)]
pub fn launch<
    S: RunStrategy<BrowserSession>,
    Writer: TraceWriter<BrowserSession>,
>(
    run_id: RunId,
    origin: Url,
    specification: Specification,
    browser_options: BrowserOptions,
    debugger_options: DebuggerOptions,
    blocks: BlockRegistry,
    mut trace_writer: Writer,
    templates: Option<&TemplateRegistry>,
    interrupted: Arc<AtomicBool>,
    strategy: &mut S,
) -> Result<S::StopValue> {
    let specification_bundle: Arc<str> =
        Arc::from(bundle(".", &specification.module_specifier)?);
    let verifier = Verifier::new(&specification_bundle)?;

    let driver = BrowserDriver {
        origin,
        browser_options,
        debugger_options,
        specification_bundle,
        blocks,
    };

    let mut session = driver.new_session(run_id)?;

    runner::run(
        &mut session,
        strategy,
        verifier,
        &mut trace_writer,
        templates,
        None,
        interrupted,
    )
}
