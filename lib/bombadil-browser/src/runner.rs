use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use bombadil::driver::{InterfaceDriver, RunId, TraceWriter};
use bombadil::runner::{self, RunStrategy};
use bombadil::specification::verifier::Verifier;
use std::time::{Duration, SystemTime};

use crate::strategy::{TestResult, TestStrategy};

pub fn launch<D, Rng, Writer>(
    driver: D,
    verifier: Verifier,
    strategy: &mut TestStrategy<Rng>,
    mut writer: Writer,
    templates: Option<&bombadil::model::TemplateRegistry>,
    interrupted: Arc<AtomicBool>,
    time_limit_after_launch: Option<Duration>,
) -> Result<TestResult>
where
    D: InterfaceDriver,
    TestStrategy<Rng>: RunStrategy<D::Session, StopValue = TestResult>,
    Writer: TraceWriter<D::Session>,
{
    let mut session = driver.new_session(RunId::default())?;
    if let Some(duration) = time_limit_after_launch {
        strategy.deadline = Some(SystemTime::now() + duration);
    }
    runner::run(
        &mut session,
        strategy,
        verifier,
        &mut writer,
        templates,
        None,
        interrupted,
    )
}
