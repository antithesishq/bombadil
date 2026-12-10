use serde::{Deserialize, Serialize};
use serde_json as json;

use crate::schema::{ActionKey, TraceEntry};

/// Code coverage reported by an external driver for a state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalCoverage {
    /// Edge identifiers hit since the previous state (or during startup).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<u32>,
    /// Block identifiers hit since the previous state (or during startup).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<u32>,
}

/// A trace entry of an external driver: its actions and states are JSON,
/// and it records what the driver said about the state besides the state
/// itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExternalTraceEntry {
    #[serde(flatten)]
    pub entry: TraceEntry<json::Value, json::Value>,
    /// Present, and `false`, only if the driver reported the state before
    /// the app settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
    /// Why the driver didn't perform `action`, if it didn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_applied: Option<String>,
    /// Keys of the action templates available in this state, with their
    /// spec probabilities (see `bombadil::model::StepModel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions_available: Option<Vec<(ActionKey, f64)>>,
    /// Key of the action template that led to this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_taken: Option<ActionKey>,
    /// Code coverage reported by the driver for this state, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<ExternalCoverage>,
}

#[cfg(test)]
mod tests {
    use super::{ExternalCoverage, ExternalTraceEntry};
    use crate::schema::{ActionKey, Time, TraceEntry};
    use hegel::{
        TestCase,
        generators::{booleans, floats, integers, optional, text, vecs},
        tuples,
    };
    use serde_json as json;

    #[hegel::test]
    fn external_trace_entry_round_trips(tc: TestCase) {
        let actions_available = tc
            .draw(optional(vecs(tuples!(
                integers::<u64>(),
                floats::<f64>().min_value(0.0).max_value(1.0)
            ))))
            .map(|actions| {
                actions
                    .into_iter()
                    .map(|(key, probability)| (ActionKey(key), probability))
                    .collect()
            });
        let coverage = tc
            .draw(optional(tuples!(
                vecs(integers::<u32>()).max_size(8),
                vecs(integers::<u32>()).max_size(8)
            )))
            .map(|(edges, blocks)| ExternalCoverage { edges, blocks });
        let entry = ExternalTraceEntry {
            entry: TraceEntry {
                timestamp: Time::from_micros(tc.draw(integers::<u64>())),
                action: tc
                    .draw(optional(text().max_size(16)))
                    .map(json::Value::String),
                state: json::json!({ "count": tc.draw(integers::<i64>()) }),
                snapshots: Vec::new(),
                violations: Vec::new(),
            },
            settled: tc.draw(booleans()).then_some(false),
            not_applied: tc.draw(optional(text().max_size(32))),
            actions_available,
            action_taken: tc.draw(optional(integers::<u64>())).map(ActionKey),
            coverage,
        };
        let written = json::to_value(&entry).unwrap();
        let parsed: ExternalTraceEntry =
            json::from_value(written.clone()).unwrap();
        assert_eq!(parsed, entry);
        for (field, present) in [
            ("settled", entry.settled.is_some()),
            ("not_applied", entry.not_applied.is_some()),
            ("actions_available", entry.actions_available.is_some()),
            ("action_taken", entry.action_taken.is_some()),
            ("coverage", entry.coverage.is_some()),
        ] {
            assert_eq!(written.get(field).is_some(), present, "{field}");
        }
    }
}
