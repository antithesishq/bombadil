use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bombadil::driver::{DriverEvent, InterfaceDriver, InterfaceSession, RunId};
use bombadil::model::TemplateRegistry;
use bombadil::replay::{Recorded, Replay};
use bombadil::runner;
use bombadil::specification::bundler::bundle;
use bombadil::specification::verifier::Verifier;
use bombadil_rpc::action::ExternalAction;
use bombadil_rpc::driver::ExternalDriver;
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
        interrupted: Arc::new(AtomicBool::new(false)),
        deadline: None,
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
fn handshake_rejects_other_protocols_and_driver_errors() {
    for (env, expected) in [
        ("PROTOCOL=7", "protocol version 7"),
        ("INIT_ERROR=emulator not found", "emulator not found"),
    ] {
        let (driver, _, _specification) = driver(&[env]);
        let Err(error) = driver.new_session(RunId::default()) else {
            panic!("session started with {env}");
        };
        assert!(error.to_string().contains(expected), "{error}");
    }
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
                waited: None,
            });
        }
        if count > 3 {
            break;
        }
    }
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(0),
        mode: ExternalTestMode::Reproduce(Replay::new(actions.clone())),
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
        None,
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
fn screenshots_must_match_their_declaration() {
    let png = b"\x89PNG\r\n\x1a\nexternal screenshot fixture";
    let jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\xff\xd9";
    let too_large = format!("SCREENSHOT_BYTES={}", u64::MAX);
    for (content, declared, expected) in [
        (jpeg.as_slice(), "SCREENSHOT_TYPE=image/jpeg", None),
        (b"not png".as_slice(), "X=", Some("not a PNG")),
        (
            png.as_slice(),
            too_large.as_str(),
            Some("exceeds the trace payload limit"),
        ),
        (
            png.as_slice(),
            "SCREENSHOT_BYTES=-1",
            Some("invalid message"),
        ),
        (
            png.as_slice(),
            "SCREENSHOT_TYPE=image/webp",
            Some("only allows image/png or image/jpeg"),
        ),
        (
            png.as_slice(),
            "SCREENSHOT_TYPE=image/jpeg",
            Some("not a JPEG"),
        ),
        (
            png.as_slice(),
            "SCREENSHOT_TWICE=1",
            Some("allows at most 1"),
        ),
    ] {
        let screenshot_file = screenshot_file(content);
        let file =
            format!("SCREENSHOT_FILE={}", screenshot_file.path().display());
        let (driver, _, _specification) = driver(&[&file, declared]);
        let mut session = driver.new_session(RunId::default()).unwrap();
        match (session.next_event(Duration::from_secs(10)), expected) {
            (Some(DriverEvent::StateChanged(state)), None) => assert_eq!(
                state.screenshot_png.as_deref().map(Vec::as_slice),
                Some(content)
            ),
            (Some(DriverEvent::Error(error)), Some(expected)) => {
                assert!(error.to_string().contains(expected), "{error}")
            }
            _ => panic!("{declared}: expected {expected:?}"),
        }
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

#[test]
fn fuzz_and_shrink_do_not_draw_from_the_inner_strategy() {
    use bombadil::{fuzzer, shrink};
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountDraws(Arc<AtomicUsize>);
    impl rand::TryRng for CountDraws {
        type Error = Infallible;
        fn try_next_u64(&mut self) -> Result<u64, Infallible> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(0)
        }
        fn try_next_u32(&mut self) -> Result<u32, Infallible> {
            Ok(self.try_next_u64()? as u32)
        }
        fn try_fill_bytes(
            &mut self,
            bytes: &mut [u8],
        ) -> Result<(), Infallible> {
            self.0.fetch_add(1, Ordering::Relaxed);
            bytes.fill(0);
            Ok(())
        }
    }
    let draws = Arc::new(AtomicUsize::new(0));
    let counter = draws.clone();
    let strategy = move || ExternalStrategy {
        rng: CountDraws(counter.clone()),
        mode: ExternalTestMode::RandomWalk,
        test_start: None,
        violations_count: 0,
        exit_on_violation: false,
        deadline: None,
        quiet: true,
    };
    let (driver, specification_bundle, _spec) =
        driver_with_spec(&SPECIFICATION.replace("  \"Reset\",", ""), &[]);
    let driver = Arc::new(driver);
    let output = tempfile::tempdir().unwrap();
    let root_path = output.path().join("run");
    let result = fuzzer::fuzz(fuzzer::FuzzOptions {
        rng: StdRng::seed_from_u64(7),
        driver: driver.clone(),
        specification_bundle: specification_bundle.clone(),
        strategy: strategy.clone(),
        output_writer: ExternalOutputWriter {
            root_path,
            overwrite: false,
            protected: Vec::new(),
        },
        templates: None,
        weights: None,
        interrupted: Arc::default(),
        time_limit_fuzz: Duration::from_secs(5),
        time_limit_run: Duration::from_secs(3),
        swarm: false,
        parallelism: 1.try_into().unwrap(),
        exit_on_violation: true,
    })
    .unwrap();
    assert!(result.violation_run_ids().contains(&RunId(0)));
    let fuzz_draws = draws.swap(0, Ordering::Relaxed);
    let trace = load_trace_actions(&output.path().join("run-0")).unwrap();
    let result = shrink::shrink(shrink::ShrinkOptions {
        driver,
        specification_bundle,
        strategy,
        trace,
        trace_writer: |path| ExternalTraceWriter::initialize(path, false),
        property_name: None,
        output_path: output.path().join("shrunk"),
        output_path_overwrite: false,
        parallelism: 1.try_into().unwrap(),
        interrupted: Arc::default(),
        time_limit: None,
        settings: Default::default(),
    })
    .unwrap();
    assert!(result.calibration.hit_count > 0);
    assert_eq!((fuzz_draws, draws.load(Ordering::Relaxed)), (0, 0));
}

#[test]
fn external_driver_surfaces_and_records_coverage() {
    let (driver, specification_bundle, _specification) =
        driver(&["COVERAGE=1"]);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("trace.bin");
    let mut trace_writer =
        ExternalTraceWriter::initialize(path.clone(), false).unwrap();
    let actions = vec![
        Recorded {
            action: ExternalAction(json!({"Increment": {"by": 1}})),
            template: None,
            waited: None,
        },
        Recorded {
            action: ExternalAction(json!({"Increment": {"by": 2}})),
            template: None,
            waited: None,
        },
    ];
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(0),
        mode: ExternalTestMode::Reproduce(Replay::new(actions)),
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
fn a_state_waiting_at_the_deadline_is_still_checked() {
    // A slow startup can use up the time limit before the first state.
    let (driver, specification_bundle, _specification) = driver(&[]);
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("trace.bin");
    let mut trace_writer =
        ExternalTraceWriter::initialize(path.clone(), false).unwrap();
    let mut strategy = ExternalStrategy {
        rng: StdRng::seed_from_u64(0),
        mode: ExternalTestMode::RandomWalk,
        test_start: None,
        violations_count: 0,
        exit_on_violation: false,
        deadline: Some(std::time::SystemTime::now()),
        quiet: true,
    };
    let mut session = driver.new_session(RunId::default()).unwrap();
    let exit = runner::run(
        &mut session,
        &mut strategy,
        Verifier::new(&specification_bundle).unwrap(),
        &mut trace_writer,
        None,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(matches!(exit, ExitReason::TimeLimit));
    drop(trace_writer);
    let states = open_trace::<ExternalTraceEntry>(&path).unwrap().count();
    assert_eq!(states, 1);
}
