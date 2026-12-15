use std::{borrow::Cow, path::PathBuf};

use anyhow::Result;
use bombadil::{
    driver::{InterfaceSession, OutputWriter, RunId, RunState, TraceWriter},
    model::{Picked, StepError, StepModel, TraceError},
    specification::domain::Snapshot,
    tree::Leaves,
};
use bombadil_schema::browser::BrowserTraceEntry;
use bombadil_trace::{TraceDriver, TraceFileWriter};

use crate::{
    browser::{
        actions::{BrowserAction, BrowserActionTemplate},
        state::{CapturedState, PendingScreenshot},
    },
    convert::ToSchema,
    trace::{PropertyViolation, TraceEntry},
};

pub struct FileOutputWriter {
    pub root_path: PathBuf,
    pub overwrite: bool,
}

impl<S> OutputWriter<S> for FileOutputWriter
where
    S: InterfaceSession<
            Action = BrowserAction,
            ActionTemplate = BrowserActionTemplate,
        >,
    S::State: AsRef<CapturedState>,
{
    type TraceWriter = FileTraceWriter;

    fn trace_writer(&mut self, run_id: RunId) -> Result<Self::TraceWriter> {
        let run_path =
            bombadil_trace::numbered_trace_path(&self.root_path, run_id.0);
        FileTraceWriter::initialize(run_path, self.overwrite)
    }
}

/// Writes a browser trace file: each state's metadata is a
/// [`BrowserTraceEntry`], with the screenshot's format in its
/// `screenshot` field and the screenshot itself as the state's payload.
pub struct FileTraceWriter {
    trace: TraceFileWriter<BrowserTraceEntry>,
}

impl FileTraceWriter {
    /// Creates the trace file at `run_path`, refusing an existing trace
    /// unless `overwrite` is set. Other files are left alone.
    pub fn initialize(run_path: PathBuf, overwrite: bool) -> Result<Self> {
        let trace = TraceFileWriter::create(
            &run_path,
            TraceDriver::Browser,
            overwrite,
        )?;
        Ok(FileTraceWriter { trace })
    }
}

impl<S> TraceWriter<S> for FileTraceWriter
where
    S: InterfaceSession<
            Action = BrowserAction,
            ActionTemplate = BrowserActionTemplate,
        >,
    S::State: AsRef<CapturedState>,
{
    fn write(
        &mut self,
        state: &S::State,
        snapshots: &[Snapshot],
        violations: &[PropertyViolation],
        actions_available: &Leaves<'_, BrowserActionTemplate>,
        action_previous: Option<&Picked<BrowserAction>>,
    ) -> Result<()> {
        let captured = state.as_ref();
        let screenshot = captured
            .screenshot
            .as_deref()
            .map(PendingScreenshot::get)
            .transpose()?;
        let last_action = action_previous.map(|picked| &picked.action);
        let model = StepModel::new(
            actions_available,
            action_previous.map(|picked| picked.template),
        );
        let entry = TraceEntry {
            timestamp: state.timestamp(),
            url: Cow::Borrowed(&captured.url),
            action: last_action.map(Cow::Borrowed),
            screenshot: screenshot
                .map_or("", |screenshot| screenshot.format.extension()),
            snapshots: Cow::Borrowed(snapshots),
            violations: Cow::Borrowed(violations),
            resources: Cow::Borrowed(&captured.resources),
            actions_available: Cow::Borrowed(&model.actions_available),
            action_taken: model.action_taken,
            branches: Cow::Borrowed(&captured.coverage.branches),
        };
        // The screenshot is shared with the state, not copied.
        self.trace.write_state(
            entry.to_schema(),
            screenshot.map(|screenshot| screenshot.data.clone()),
        )
    }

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

    fn finish(&mut self) -> Result<()> {
        self.trace.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bombadil_trace::TRACE_FILE_NAME;

    fn initialize(run_path: &std::path::Path, overwrite: bool) -> Result<()> {
        FileTraceWriter::initialize(run_path.to_path_buf(), overwrite).map(drop)
    }

    #[test]
    fn refuses_an_existing_trace() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(TRACE_FILE_NAME);
        std::fs::write(&path, "previous").unwrap();
        let error = initialize(&path, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "trace already exists at {}. Use \
                 --output-path-overwrite to overwrite, or choose a \
                 different --output-path.",
                path.display()
            )
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous");
    }

    #[test]
    fn overwriting_replaces_binary_trace_and_keeps_other_files() {
        let directory = tempfile::tempdir().unwrap();
        let trace = directory.path().join(TRACE_FILE_NAME);
        std::fs::write(&trace, "previous").unwrap();
        let screenshots = directory.path().join("screenshots");
        std::fs::create_dir(&screenshots).unwrap();
        std::fs::write(screenshots.join("0.jpeg"), "image").unwrap();
        initialize(&trace, true).unwrap();
        assert_eq!(
            bombadil_trace::trace_driver(&trace).unwrap(),
            Some(TraceDriver::Browser)
        );
        assert_eq!(
            std::fs::read(screenshots.join("0.jpeg")).unwrap(),
            b"image"
        );
    }
}
