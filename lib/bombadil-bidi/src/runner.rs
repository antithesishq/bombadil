use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use bombadil::driver::{InterfaceDriver, RunId, TraceWriter};
use bombadil::runner::{self, RunStrategy};
use bombadil::specification::bundler::bundle;
use bombadil::specification::verifier::Specification;
use bombadil_browser::instrumentation::BlockRegistry;
use url::Url;

use crate::driver::{BidiDriver, BidiSession};
use crate::launch::ConnectOptions;
use crate::options::BidiOptions;

#[allow(clippy::too_many_arguments)]
pub fn launch<
    Strategy: RunStrategy<BidiSession>,
    Writer: TraceWriter<BidiSession>,
>(
    run_id: RunId,
    origin: Url,
    specification: Specification,
    options: BidiOptions,
    connect_options: ConnectOptions,
    blocks: BlockRegistry,
    mut trace_writer: Writer,
    interrupted: Arc<AtomicBool>,
    strategy: &mut Strategy,
) -> Result<Strategy::StopValue> {
    let specification_bundle =
        Arc::from(bundle(".", &specification.module_specifier)?);
    let driver = BidiDriver {
        origin,
        options,
        connect_options,
        specification_bundle,
        blocks,
    };
    let (mut session, verifier) = driver.new_session(run_id)?;
    runner::run(
        &mut session,
        strategy,
        verifier,
        &mut trace_writer,
        interrupted,
    )
}
