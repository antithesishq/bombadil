use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bombadil::driver::{
    DriverEvent, InterfaceDriver, InterfaceSession, OutputWriter, RunId,
    TraceWriter,
};
use bombadil::model::{Recorded, StepError, TemplateRegistry, TraceError};
use bombadil::runner;
use bombadil::specification::bundler::bundle;
use bombadil::specification::verifier::Verifier;
use bombadil_rpc::action::ExternalAction;
use bombadil_rpc::driver::ExternalDriver;
use bombadil_rpc::protocol::Coverage;
use bombadil_rpc::trace::{
    ExternalCoverage, ExternalOutputWriter, ExternalTraceEntry,
    ExternalTraceWriter, load_trace_actions,
};
use bombadil_rpc::{ExitReason, ExternalStrategy, ExternalTestMode};
use bombadil_schema::ActionKey;
use bombadil_trace::{TraceDriver, TraceFileWriter, open_trace};
use hegel::{
    TestCase,
    generators::{integers, vecs},
};
use rand::{SeedableRng, rngs::StdRng};
use serde_json::{self as json, json};
use tempfile::NamedTempFile;

const SPECIFICATION: &str = r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract, integer } from "@antithesishq/bombadil/external";

const count = extract((state: { count: number }) => state.count);

export const countAtMostThree = always(() => count.current <= 3);

export const counter = actions(() => [
  { Increment: { by: integer([1, 2]) } },
  "Reset",
]);
"#;

fn driver_with_spec(
    specification_source: &str,
    env: &[&str],
) -> (ExternalDriver, Arc<str>, NamedTempFile) {
    let mut specification = NamedTempFile::with_suffix(".ts").unwrap();
    specification
        .write_all(specification_source.as_bytes())
        .unwrap();
    let specification_bundle: Arc<str> =
        bundle(".", &specification.path().display().to_string())
            .unwrap()
            .into();
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/counter-driver.sh");
    let driver = ExternalDriver {
        specification_bundle: specification_bundle.clone(),
        program: "env".to_string(),
        arguments: env
            .iter()
            .map(|assignment| assignment.to_string())
            .chain(["sh".to_string(), script.display().to_string()])
            .collect(),
    };
    (driver, specification_bundle, specification)
}

/// The counter driver, run with the given environment variable assignments.
fn driver(env: &[&str]) -> (ExternalDriver, Arc<str>, NamedTempFile) {
    driver_with_spec(SPECIFICATION, env)
}

/// A file holding a screenshot for the counter driver to send.
fn screenshot_file(content: &[u8]) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(content).unwrap();
    file
}

#[test]
fn rejects_driver_with_other_protocol_version() {
    let (driver, _, _specification) = driver(&["PROTOCOL=7"]);
    let error = match driver.new_session(RunId::default()) {
        Ok(_) => panic!("session started despite protocol mismatch"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("protocol version 7"), "{error}");
}

#[test]
fn reports_driver_error_during_handshake() {
    let (driver, _, _specification) =
        driver(&["INIT_ERROR=emulator not found"]);
    let error = match driver.new_session(RunId::default()) {
        Ok(_) => panic!("session started despite handshake error"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("emulator not found"), "{error}");
}

#[test]
fn stops_when_driver_exceeds_its_declared_stall_timeout() {
    let (driver, specification_bundle, _specification) =
        driver(&["STALL_MS=300", "STALL_AFTER_ACTION=1"]);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("trace.bin");
    let mut trace_writer =
        ExternalTraceWriter::initialize(path.clone(), false).unwrap();
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(1),
        mode: ExternalTestMode::RandomWalk,
        test_start: None,
        violations_count: 0,
        exit_on_violation: true,
        deadline: None,
        quiet: true,
    };
    let started = std::time::Instant::now();
    let mut session = driver.new_session(RunId::default()).unwrap();
    let exit_reason = runner::run(
        &mut session,
        &mut strategy,
        Verifier::new(&specification_bundle).unwrap(),
        &mut trace_writer,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    drop(trace_writer);
    assert!(matches!(exit_reason, ExitReason::Stalled));
    // Far below the default stall timeout of 30 seconds.
    assert!(started.elapsed() < Duration::from_secs(10));

    let mut reader = open_trace::<ExternalTraceEntry>(&path)
        .unwrap()
        .expect_driver(TraceDriver::External)
        .unwrap();
    let states: Vec<_> = reader.by_ref().map(|state| state.unwrap()).collect();
    assert_eq!(states.len(), 1);
    let error = reader.error::<TraceError<json::Value>>().unwrap().unwrap();
    assert_eq!(error.error, StepError::Stalled);
    assert!(error.action.is_some());
    assert!(error.action_template_key.is_some());

    let loaded = load_trace_actions(&path).unwrap();
    assert_eq!(loaded.actions.len(), 1);
    assert_eq!(loaded.actions[0].action.0, error.action.unwrap());
    assert_eq!(loaded.actions[0].template, error.action_template_key);
}

#[test]
fn stops_when_all_properties_are_definite() {
    let spec = r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/external";

const count = extract((state: { count: number }) => state.count);

export const reachesTwo = eventually(() => count.current >= 2);

export const increment = actions(() => [{ Increment: { by: 1 } }]);
"#;
    let (driver, specification_bundle, _specification) =
        driver_with_spec(spec, &[]);
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(1),
        mode: ExternalTestMode::RandomWalk,
        test_start: None,
        violations_count: 0,
        exit_on_violation: true,
        deadline: None,
        quiet: true,
    };
    let mut session = driver.new_session(RunId::default()).unwrap();
    let exit_reason = runner::run(
        &mut session,
        &mut strategy,
        Verifier::new(&specification_bundle).unwrap(),
        &mut bombadil::driver::NoopTraceWriter,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(matches!(exit_reason, ExitReason::AllDefinite));
    assert_eq!(strategy.violations_count, 0);
}

#[test]
fn terminating_a_session_stops_what_its_driver_started() {
    let pidfile = NamedTempFile::new().unwrap();
    let assignment = format!("CHILD_PIDFILE={}", pidfile.path().display());
    let (driver, _specification_bundle, _specification) =
        driver(&[&assignment]);
    let mut session = driver.new_session(RunId::default()).unwrap();
    let child: libc::pid_t = std::fs::read_to_string(pidfile.path())
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: `kill` has no memory safety requirements.
    assert_eq!(unsafe { libc::kill(child, 0) }, 0, "child is running");
    session.terminate().unwrap();
    // The driver exits on `terminate`, but its child would live on.
    assert_ne!(unsafe { libc::kill(child, 0) }, 0, "child is stopped");
}

#[hegel::test(test_cases = 50)]
fn counter_runs_match_the_model(tc: TestCase) {
    // Bytes that are neither UTF-8 nor free of newlines, as in a real PNG.
    let png = b"\x89PNG\r\n\x1a\nexternal\n\xff\x00 screenshot fixture\n";
    let screenshot_file = screenshot_file(png);
    let screenshot =
        format!("SCREENSHOT_FILE={}", screenshot_file.path().display());
    let epoch = tc.draw(
        integers::<u64>()
            .min_value(1_000_000)
            .max_value(2_000_000_000_000_000),
    );
    let increments = tc.draw(vecs(integers::<u64>().max_value(2)).max_size(30));
    let (driver, specification_bundle, _specification) =
        driver(&[&format!("EXTRAS={epoch}"), &screenshot]);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("trace.bin");
    let mut trace_writer =
        ExternalTraceWriter::initialize(path.clone(), false).unwrap();
    let mut count = 0;
    let mut expected = Vec::new();
    let mut actions = Vec::new();
    for (step, increment) in std::iter::once(None)
        .chain(increments.iter().copied().map(Some))
        .enumerate()
    {
        let action = increment.map(|by| {
            if by == 0 {
                json!("Reset")
            } else {
                json!({"Increment": {"by": by}})
            }
        });
        let not_applied =
            (increment == Some(0) && count == 0).then_some("already zero");
        count = match increment {
            None | Some(0) => 0,
            Some(by) => count + by,
        };
        expected.push((
            json!({"count": count}),
            json!(action),
            epoch + step as u64 * 1000,
            increment.filter(|&by| by > 0).map(|_| false),
            not_applied,
        ));
        if let Some(action) = action {
            actions.push(Recorded {
                action: ExternalAction(action),
                template: None,
            });
        }
        if count > 3 {
            break;
        }
    }
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(0),
        mode: ExternalTestMode::Reproduce(actions.clone().into()),
        test_start: None,
        violations_count: 0,
        exit_on_violation: true,
        deadline: None,
        quiet: true,
    };
    let (templates, template_rows) = TemplateRegistry::with_channel();
    let mut session = driver.new_session(RunId::default()).unwrap();
    let exit = runner::run(
        &mut session,
        &mut strategy,
        Verifier::new(&specification_bundle).unwrap(),
        &mut trace_writer,
        Some(&templates),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    templates.close();
    let registered_keys: BTreeSet<ActionKey> = template_rows
        .iter()
        .map(|row| {
            let entry: json::Value = json::from_slice(&row).unwrap();
            json::from_value(entry["key"].clone()).unwrap()
        })
        .collect();
    assert_eq!(registered_keys.len(), 2);
    assert_eq!(matches!(exit, ExitReason::ExitOnViolation), count > 3);
    assert!(matches!(
        exit,
        ExitReason::ExitOnViolation | ExitReason::Reproduced
    ));
    drop(trace_writer);

    let mut reader = open_trace::<json::Value>(&path).unwrap();
    assert_eq!(reader.driver, TraceDriver::External);
    let states: Vec<_> = reader.by_ref().map(|state| state.unwrap()).collect();
    assert!(reader.finished());
    assert_eq!(states.len(), expected.len());
    for (index, (state, (value, action, timestamp, settled, not_applied))) in
        states.iter().zip(expected).enumerate()
    {
        assert_eq!(state.metadata["state"], value);
        assert_eq!(state.metadata["action"], action);
        assert_eq!(state.metadata["timestamp"], json!(timestamp));
        assert_eq!(state.metadata["settled"], json!(settled));
        assert_eq!(state.metadata["not_applied"], json!(not_applied));
        assert!(state.metadata.get("blobs").is_none());
        assert!(state.metadata.get("coverage").is_none());
        let available: Vec<(ActionKey, f64)> =
            json::from_value(state.metadata["actions_available"].clone())
                .unwrap();
        assert_eq!(available.len(), 2);
        for (key, _) in &available {
            assert!(registered_keys.contains(key));
        }
        let action_taken: Option<ActionKey> = state
            .metadata
            .get("action_taken")
            .cloned()
            .map(|value| json::from_value(value).unwrap());
        assert_eq!(action_taken.is_some(), index > 0);
        if let Some(key) = action_taken {
            assert!(registered_keys.contains(&key));
        }
        assert_eq!(
            state.payload.as_deref(),
            (value["count"] == 0).then_some(png.as_slice())
        );
    }
    let trace = load_trace_actions(&path).unwrap();
    assert_eq!(trace.actions.len(), actions.len());
    for (loaded, expected) in trace.actions.iter().zip(&actions) {
        assert_eq!(loaded.action, expected.action);
        assert!(
            loaded
                .template
                .is_some_and(|key| registered_keys.contains(&key))
        );
    }
    assert_eq!(
        trace.violations_earliest.get("countAtMostThree").copied(),
        (count > 3).then_some(actions.len())
    );
    assert_eq!(strategy.violations_count, u64::from(count > 3));
}

#[test]
fn accepts_jpeg_screenshots() {
    let jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";
    let screenshot_file = screenshot_file(jpeg);
    let file = format!("SCREENSHOT_FILE={}", screenshot_file.path().display());
    let (driver, _, _specification) =
        driver(&[&file, "SCREENSHOT_TYPE=image/jpeg"]);
    let mut session = driver.new_session(RunId::default()).unwrap();
    let Some(DriverEvent::StateChanged(state)) =
        session.next_event(Duration::from_secs(10))
    else {
        panic!("JPEG screenshot rejected");
    };
    assert_eq!(
        state.screenshot_png.as_deref().map(Vec::as_slice),
        Some(jpeg.as_slice())
    );
    session.terminate().unwrap();
}

#[test]
fn rejects_invalid_screenshots() {
    let png = b"\x89PNG\r\n\x1a\nexternal screenshot fixture";
    let too_large = format!("SCREENSHOT_BYTES={}", u64::MAX);
    for (content, declared, expected) in [
        (b"not png".as_slice(), "X=", "not a PNG"),
        (
            png.as_slice(),
            too_large.as_str(),
            "exceeds the trace payload limit",
        ),
        (png.as_slice(), "SCREENSHOT_BYTES=-1", "invalid message"),
        (
            png.as_slice(),
            "SCREENSHOT_TYPE=image/webp",
            "only allows image/png or image/jpeg",
        ),
        (png.as_slice(), "SCREENSHOT_TYPE=image/jpeg", "not a JPEG"),
        (png.as_slice(), "SCREENSHOT_TWICE=1", "allows at most 1"),
    ] {
        let screenshot_file = screenshot_file(content);
        let file =
            format!("SCREENSHOT_FILE={}", screenshot_file.path().display());
        let (driver, _, _specification) = driver(&[&file, declared]);
        let mut session = driver.new_session(RunId::default()).unwrap();
        let Some(DriverEvent::Error(error)) =
            session.next_event(Duration::from_secs(10))
        else {
            panic!("invalid screenshot accepted");
        };
        assert!(error.to_string().contains(expected), "{error}");
        session.terminate().unwrap();
    }
}

#[test]
fn refuses_other_drivers_and_empty_traces() {
    for driver in [
        TraceDriver::Browser,
        TraceDriver::Terminal,
        TraceDriver::External,
    ] {
        let output = tempfile::tempdir().unwrap();
        let mut writer = TraceFileWriter::<json::Value>::create(
            &output.path().join("trace.bin"),
            driver,
            false,
        )
        .unwrap();
        writer.finish().unwrap();
        let error = load_trace_actions(&output.path().join("trace.bin"))
            .unwrap_err()
            .to_string();
        if driver == TraceDriver::External {
            assert!(error.contains("holds no states"), "{error}");
        } else {
            assert!(error.contains("external"), "{error}");
        }
    }
}

#[hegel::test]
fn outputs_use_the_run_number(tc: TestCase) {
    let run = tc.draw(integers::<u64>());
    let output = tempfile::tempdir().unwrap();
    let mut writer = ExternalOutputWriter {
        root_path: output.path().join("campaign.custom"),
        overwrite: false,
    };
    writer.trace_writer(RunId(run)).unwrap().finish().unwrap();
    let path = output.path().join(format!("campaign-{run}.custom"));
    assert_eq!(
        open_trace::<json::Value>(&path).unwrap().driver,
        TraceDriver::External
    );
    assert!(writer.trace_writer(RunId(run)).is_err());
}

#[test]
fn external_driver_surfaces_and_records_coverage() {
    let (driver, specification_bundle, _specification) =
        driver(&["COVERAGE=dynamic"]);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("trace.bin");
    let mut trace_writer =
        ExternalTraceWriter::initialize(path.clone(), false).unwrap();
    let actions = vec![
        Recorded {
            action: ExternalAction(json!({"Increment": {"by": 1}})),
            template: None,
        },
        Recorded {
            action: ExternalAction(json!({"Increment": {"by": 2}})),
            template: None,
        },
    ];
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(0),
        mode: ExternalTestMode::Reproduce(actions.into()),
        test_start: None,
        violations_count: 0,
        exit_on_violation: true,
        deadline: None,
        quiet: true,
    };
    let mut session = driver.new_session(RunId::default()).unwrap();
    let exit = runner::run(
        &mut session,
        &mut strategy,
        Verifier::new(&specification_bundle).unwrap(),
        &mut trace_writer,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(matches!(exit, ExitReason::Reproduced));
    drop(trace_writer);

    let mut reader = open_trace::<ExternalTraceEntry>(&path)
        .unwrap()
        .expect_driver(TraceDriver::External)
        .unwrap();
    let entries: Vec<_> = reader
        .by_ref()
        .map(|state| state.unwrap().metadata)
        .collect();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0].coverage,
        Some(ExternalCoverage {
            edges: vec![12345, 67890],
            blocks: vec![111],
        })
    );
    assert_eq!(
        entries[1].coverage,
        Some(ExternalCoverage {
            edges: vec![12346, 67891],
            blocks: vec![112],
        })
    );
    assert_eq!(
        entries[2].coverage,
        Some(ExternalCoverage {
            edges: vec![12347, 67893],
            blocks: vec![113],
        })
    );
}

#[test]
fn external_driver_exposes_coverage_on_state_and_rejects_malformed() {
    let (valid_driver, _, _specification) =
        driver(&[r#"COVERAGE={"edges":[12345,67890],"blocks":[111,222]}"#]);
    let mut session = valid_driver.new_session(RunId::default()).unwrap();
    let Some(DriverEvent::StateChanged(state)) =
        session.next_event(Duration::from_secs(10))
    else {
        panic!("expected state with coverage");
    };
    assert_eq!(
        state.coverage,
        Some(Coverage {
            edges: vec![12345, 67890],
            blocks: vec![111, 222],
        })
    );
    session.terminate().unwrap();

    let (invalid_driver, _, _specification) = driver(&["COVERAGE=[1,2,3]"]);
    let mut session = invalid_driver.new_session(RunId::default()).unwrap();
    let Some(DriverEvent::Error(error)) =
        session.next_event(Duration::from_secs(10))
    else {
        panic!("malformed coverage accepted");
    };
    assert!(error.to_string().contains("invalid message"), "{error}");
    session.terminate().unwrap();
}
