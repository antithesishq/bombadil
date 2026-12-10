use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use bombadil::driver::{OutputWriter, RunId, RunState, TraceWriter};
use bombadil::model::{Picked, Recorded, StepError, StepModel, TraceError};
use bombadil::runner::PropertyViolation;
use bombadil::shrink::TraceActions;
use bombadil::specification::convert::ToSchema;
use bombadil::specification::domain::Snapshot;
use bombadil::tree::Leaves;
pub use bombadil_schema::external::{ExternalCoverage, ExternalTraceEntry};
use bombadil_schema::{ActionKey, Time};
use bombadil_trace::{TraceDriver, TraceFileWriter, open_trace};
use serde::Serialize;
use serde_json::{self as json, value::RawValue};

use crate::action::{ExternalAction, ExternalActionTemplate};
use crate::driver::{ExternalSession, ExternalState};

/// Shared handle to raw state JSON so the trace writer can emit the bytes
/// verbatim without cloning or re-serializing a `serde_json::Value` tree.
struct RawJson(Arc<Box<RawValue>>);

impl Serialize for RawJson {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        (**self.0).serialize(serializer)
    }
}

/// Wire-identical to [`ExternalTraceEntry`], without `#[serde(flatten)]` so
/// `RawValue` streams directly through `serde_json::to_writer`.
#[derive(Serialize)]
struct RawExternalTraceEntry {
    timestamp: Time,
    action: Option<json::Value>,
    state: RawJson,
    snapshots: Vec<bombadil_schema::Snapshot>,
    violations: Vec<bombadil_schema::PropertyViolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_applied: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actions_available: Option<Vec<(ActionKey, f64)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    action_taken: Option<ActionKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<ExternalCoverage>,
}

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
    file: TraceFileWriter<RawExternalTraceEntry>,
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
    #[hotpath::measure]
    fn write(
        &mut self,
        state: &ExternalState,
        snapshots: &[Snapshot],
        violations: &[PropertyViolation],
        actions_available: &Leaves<'_, ExternalActionTemplate>,
        action_previous: Option<&Picked<ExternalAction>>,
    ) -> Result<()> {
        let last_action = action_previous.map(|picked| &picked.action);
        let model = hotpath::measure_block!("trace::step_model_new", {
            StepModel::new(
                actions_available,
                action_previous.map(|picked| picked.template),
            )
        });
        hotpath::measure_block!("trace::enqueue_state", {
            let entry = RawExternalTraceEntry {
                timestamp: state.timestamp(),
                action: last_action.map(|action| action.0.clone()),
                state: RawJson(Arc::clone(&state.value)),
                snapshots: snapshots.iter().map(ToSchema::to_schema).collect(),
                violations: violations
                    .iter()
                    .map(ToSchema::to_schema)
                    .collect(),
                settled: (!state.settled).then_some(false),
                not_applied: state.not_applied.clone(),
                actions_available: Some(model.actions_available),
                action_taken: model.action_taken,
                coverage: state.coverage.as_ref().map(|coverage| {
                    ExternalCoverage {
                        edges: coverage.edges.clone(),
                        blocks: coverage.blocks.clone(),
                    }
                }),
            };
            self.file.write_state(entry, state.screenshot_png.clone())
        })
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
