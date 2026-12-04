use std::borrow::Cow;
use std::path::PathBuf;

use anyhow::Result;
use bombadil::driver::{OutputWriter, RunId, TraceWriter};
use bombadil::model::{Picked, StepError, StepModel, TraceError};
use bombadil::runner::PropertyViolation;
use bombadil::specification::domain::Snapshot;
use bombadil::tree::Leaves;
use bombadil_browser::browser::actions::{
    BrowserAction, BrowserActionTemplate,
};
use bombadil_browser::browser::state::PendingScreenshot;
use bombadil_browser::convert::ToSchema;
use bombadil_browser::trace::TraceEntry;
use bombadil_schema::browser::BrowserTraceEntry;
use bombadil_trace::{TraceDriver, TraceFileWriter};

use crate::driver::BidiSession;
use crate::state::BidiState;

pub struct FileOutputWriter {
    pub root_path: PathBuf,
    pub overwrite: bool,
}

impl OutputWriter<BidiSession> for FileOutputWriter {
    type TraceWriter = FileTraceWriter;

    fn trace_writer(&mut self, run_id: RunId) -> Result<Self::TraceWriter> {
        let run_path =
            bombadil_trace::numbered_trace_path(&self.root_path, run_id.0);
        FileTraceWriter::initialize(run_path, self.overwrite)
    }
}

/// Writes the same trace file as the browser driver, so the same tools read
/// it.
pub struct FileTraceWriter {
    trace: TraceFileWriter<BrowserTraceEntry>,
}

impl FileTraceWriter {
    #[hotpath::measure]
    pub fn initialize(run_path: PathBuf, overwrite: bool) -> Result<Self> {
        let trace = TraceFileWriter::create(
            &run_path,
            TraceDriver::Browser,
            overwrite,
        )?;
        Ok(FileTraceWriter { trace })
    }
}

impl TraceWriter<BidiSession> for FileTraceWriter {
    #[hotpath::measure]
    fn write(
        &mut self,
        state: &BidiState,
        snapshots: &[Snapshot],
        violations: &[PropertyViolation],
        actions_available: &Leaves<'_, BrowserActionTemplate>,
        action_previous: Option<&Picked<BrowserAction>>,
    ) -> Result<()> {
        let screenshot = state
            .screenshot
            .as_ref()
            .map(PendingScreenshot::get)
            .transpose()?;
        let model = StepModel::new(
            actions_available,
            action_previous.map(|picked| picked.template),
        );
        let entry = TraceEntry {
            timestamp: state.timestamp,
            url: Cow::Borrowed(&state.url),
            action: action_previous.map(|picked| Cow::Borrowed(&picked.action)),
            screenshot: screenshot
                .map_or("", |screenshot| screenshot.format.extension()),
            snapshots: Cow::Borrowed(snapshots),
            violations: Cow::Borrowed(violations),
            resources: Cow::Borrowed(&state.resources),
            actions_available: Cow::Borrowed(&model.actions_available),
            action_taken: model.action_taken,
            branches: Cow::Borrowed(&state.coverage.branches),
        };
        self.trace.write_state(
            entry.to_schema(),
            screenshot.map(|screenshot| screenshot.data.clone()),
        )
    }

    #[hotpath::measure]
    fn write_error(
        &mut self,
        error: StepError,
        action: Option<&Picked<BrowserAction>>,
    ) -> Result<()> {
        self.trace.write_error(&TraceError {
            action: action.map(|picked| picked.action.to_schema()),
            action_template_key: action.map(|picked| picked.template),
            error,
        })
    }

    #[hotpath::measure]
    fn finish(&mut self) -> Result<()> {
        self.trace.finish()
    }
}
