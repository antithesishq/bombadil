use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use bombadil::driver::{OutputWriter, RunId, RunState, TraceWriter};
use bombadil::model::{Picked, Recorded, StepError, StepModel, TraceError};
use bombadil::runner::PropertyViolation;
use bombadil::shrink::TraceActions;
use bombadil::specification::convert::ToSchema;
use bombadil::specification::domain::Snapshot;
use bombadil::tree::Leaves;
use bombadil_schema::TraceEntry;
pub use bombadil_schema::external::ExternalTraceEntry;
use bombadil_trace::{TraceDriver, TraceFileWriter, open_trace};
use serde_json as json;

use crate::action::{ExternalAction, ExternalActionTemplate};
use crate::driver::{ExternalSession, ExternalState};

pub struct ExternalOutputWriter {
    pub root_path: PathBuf,
    pub overwrite: bool,
}

impl OutputWriter<ExternalSession> for ExternalOutputWriter {
    type TraceWriter = ExternalTraceWriter;

    fn trace_writer(&mut self, run_id: RunId) -> Result<Self::TraceWriter> {
        let run_path =
            bombadil_trace::numbered_trace_path(&self.root_path, run_id.0);
        ExternalTraceWriter::initialize(run_path, self.overwrite)
    }
}

/// Writes a trace file, one [`ExternalTraceEntry`] per state.
pub struct ExternalTraceWriter {
    file: TraceFileWriter<ExternalTraceEntry>,
}

impl ExternalTraceWriter {
    pub fn initialize(run_path: PathBuf, overwrite: bool) -> Result<Self> {
        let file = TraceFileWriter::create(
            &run_path,
            TraceDriver::External,
            overwrite,
        )?;
        Ok(Self { file })
    }
}

impl TraceWriter<ExternalSession> for ExternalTraceWriter {
    fn write(
        &mut self,
        state: &ExternalState,
        snapshots: &[Snapshot],
        violations: &[PropertyViolation],
        actions_available: &Leaves<'_, ExternalActionTemplate>,
        action_previous: Option<&Picked<ExternalAction>>,
    ) -> Result<()> {
        let last_action = action_previous.map(|picked| &picked.action);
        let model = StepModel::new(
            actions_available,
            action_previous.map(|picked| picked.template),
        );
        let entry = ExternalTraceEntry {
            entry: TraceEntry {
                timestamp: state.timestamp(),
                action: last_action.map(|action| action.0.clone()),
                state: state.value.clone(),
                snapshots: snapshots.iter().map(ToSchema::to_schema).collect(),
                violations: violations
                    .iter()
                    .map(ToSchema::to_schema)
                    .collect(),
            },
            settled: (!state.settled).then_some(false),
            not_applied: state.not_applied.clone(),
            actions_available: Some(model.actions_available),
            action_taken: model.action_taken,
        };
        self.file.write_state(entry, state.screenshot_png.clone())
    }

    fn write_error(
        &mut self,
        error: StepError,
        action: Option<&Picked<ExternalAction>>,
    ) -> Result<()> {
        self.file.write_error(&TraceError {
            action: action.map(|picked| picked.action.0.clone()),
            action_template_key: action.map(|picked| picked.template),
            error,
        })
    }

    fn finish(&mut self) -> Result<()> {
        self.file.finish()
    }
}

pub fn load_trace_actions(path: &Path) -> Result<TraceActions<ExternalAction>> {
    let mut trace = TraceActions {
        actions: Vec::new(),
        violations_earliest: BTreeMap::new(),
    };
    let mut states = 0;
    let mut reader = open_trace::<ExternalTraceEntry>(path)?
        .expect_driver(TraceDriver::External)?
        .without_payloads();
    for state in reader.by_ref() {
        let entry = state?.metadata;
        states += 1;
        if let Some(action) = entry.entry.action {
            trace.actions.push(Recorded {
                action: ExternalAction(action),
                template: entry.action_taken,
            });
        }
        for violation in entry.entry.violations {
            trace
                .violations_earliest
                .entry(violation.name)
                .or_insert(trace.actions.len());
        }
    }
    if states == 0 {
        bail!("{} holds no states", path.display());
    }
    let error = reader.error::<TraceError<json::Value>>()?;
    trace.actions.extend(
        error
            .and_then(TraceError::recorded)
            .map(|recorded| recorded.map(ExternalAction)),
    );
    Ok(trace)
}
