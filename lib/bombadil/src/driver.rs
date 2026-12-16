use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{fmt::Debug, hash::Hasher};

use anyhow::Result;
use bombadil_schema::Time;
use serde::{Serialize, de::DeserializeOwned};
use serde_json as json;

use crate::runner::PropertyViolation;
use crate::{
    model::{Picked, StepError},
    render::Format,
    specification::domain::Snapshot,
    tree::Leaves,
};

/// Convert a JSON value produced by a specification's action generator
/// into a validated action.
pub trait FromGeneratedAction: Sized {
    fn from_generated(value: json::Value) -> Result<Self>;
}

/// Identity conversion.
impl FromGeneratedAction for json::Value {
    fn from_generated(value: json::Value) -> Result<Self> {
        Ok(value)
    }
}

#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Default)]
pub struct RunId(pub u64);

impl Display for RunId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A driver runs a user interface of some sort (the system under test).
pub trait InterfaceDriver {
    type Session: InterfaceSession;
    fn new_session(&self, run_id: RunId) -> Result<Self::Session>;

    /// Drivers with a blocking handshake can bound it by the run budget.
    fn new_session_until(
        &self,
        run_id: RunId,
        _deadline: std::time::Instant,
    ) -> Result<Self::Session> {
        self.new_session(run_id)
    }
}

/// The enclosing command ran out of time, not the driver's own handshake.
#[derive(Debug)]
pub struct SessionDeadline;

impl Display for SessionDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("time limit reached during session initialization")
    }
}

impl std::error::Error for SessionDeadline {}

pub trait RunState {
    fn timestamp(&self) -> Time;

    fn hashes(&self) -> &BTreeMap<String, u64> {
        static NONE: BTreeMap<String, u64> = BTreeMap::new();
        &NONE
    }
}

pub trait ActionTemplate<Action> {
    fn generate<Rng: rand::TryRng + rand::RngExt>(
        &self,
        rng: &mut Rng,
    ) -> Action;

    fn accepts(&self, original: &Action) -> bool;

    fn category_hash<H: Hasher>(&self, hasher: &mut H);

    /// Whether this template generates every action that `other` does. It may
    /// return false when it does, but never true when it doesn't. Learned
    /// weights for a finer template are served through a template that contains
    /// it.
    fn contains(&self, other: &Self) -> bool;
}

pub trait OutputWriter<Session: InterfaceSession> {
    type TraceWriter: TraceWriter<Session>;
    fn trace_writer(&mut self, run_id: RunId) -> Result<Self::TraceWriter>;
}

pub trait TraceWriter<Session: InterfaceSession> {
    /// `action_previous` led to `state`; `None` for the first state only.
    fn write(
        &mut self,
        state: &Session::State,
        snapshots: &[Snapshot],
        violations: &[PropertyViolation],
        actions_available: &Leaves<'_, Session::ActionTemplate>,
        action_previous: Option<&Picked<Session::Action>>,
    ) -> Result<()>;

    /// Records that the run ended in `error` instead of with a state.
    /// `action` is the last action, if no state followed it.
    fn write_error(
        &mut self,
        _error: StepError,
        _action: Option<&Picked<Session::Action>>,
    ) -> Result<()> {
        Ok(())
    }

    /// Completes the trace after the last state, reporting any failure to
    /// write it. Called once by the runner when a run ends.
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

impl<Session: InterfaceSession> TraceWriter<Session>
    for Box<dyn TraceWriter<Session>>
{
    fn write(
        &mut self,
        state: &Session::State,
        snapshots: &[Snapshot],
        violations: &[PropertyViolation],
        actions_available: &Leaves<'_, Session::ActionTemplate>,
        action_previous: Option<&Picked<Session::Action>>,
    ) -> Result<()> {
        (**self).write(
            state,
            snapshots,
            violations,
            actions_available,
            action_previous,
        )
    }

    fn write_error(
        &mut self,
        error: StepError,
        action: Option<&Picked<Session::Action>>,
    ) -> Result<()> {
        (**self).write_error(error, action)
    }

    fn finish(&mut self) -> Result<()> {
        (**self).finish()
    }
}

pub struct NoopOutputWriter;

impl<Session: InterfaceSession> OutputWriter<Session> for NoopOutputWriter {
    type TraceWriter = NoopTraceWriter;

    fn trace_writer(&mut self, _: RunId) -> Result<Self::TraceWriter> {
        Ok(NoopTraceWriter)
    }
}

pub struct NoopTraceWriter;

impl<Session: InterfaceSession> TraceWriter<Session> for NoopTraceWriter {
    fn write(
        &mut self,
        _state: &Session::State,
        _snapshots: &[Snapshot],
        _violations: &[PropertyViolation],
        _actions_available: &Leaves<'_, Session::ActionTemplate>,
        _action_previous: Option<&Picked<Session::Action>>,
    ) -> Result<()> {
        Ok(())
    }
}

pub trait InterfaceSession {
    type Action: Clone + Debug + Serialize + DeserializeOwned + Format;
    type ActionTemplate: Clone
        + Debug
        + Serialize
        + DeserializeOwned
        + Format
        + FromGeneratedAction
        + PartialEq
        + ActionTemplate<Self::Action>;
    type State: RunState + Debug;

    /// Amount of time we'll wait for `next_event` to return an event
    /// before considering the driver stalled.
    fn stall_timeout(&self) -> Duration;

    fn terminate(&mut self) -> Result<()>;

    fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Option<DriverEvent<Self::State>>;

    fn apply(
        &mut self,
        action: Self::Action,
        state: Arc<Self::State>,
    ) -> Result<()>;

    fn extract_snapshots(
        &mut self,
        state: Arc<Self::State>,
        last_action: Option<&Self::Action>,
    ) -> Result<Vec<Snapshot>>;

    fn state_timestamp(state: &Self::State) -> SystemTime;
}

#[derive(Debug, Clone)]
pub enum DriverEvent<S> {
    StateChanged(Arc<S>),
    Error(Arc<anyhow::Error>),
    Timeout,
}
