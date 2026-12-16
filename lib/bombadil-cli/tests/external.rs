#![cfg(all(feature = "external", unix))]

use std::process::{Command, Output};
use std::time::{Duration, Instant};

use bombadil_rpc::trace::{ExternalTraceEntry, load_trace_actions};
use tempfile::TempDir;

const SPEC: &str = r#"
import { eventually } from '@antithesishq/bombadil';
import { extract, actions } from '@antithesishq/bombadil/external';
const state = extract((s: {done: boolean, big: boolean}) => s);
export const finished = eventually(() => state.current.done);
export const step = actions(() => [state.current.big ? 'X'.repeat(1048576) : null]);
"#;

const DRIVER: &str = r#"
case "$1" in
  broken) exit 4 ;;
  slow) [ "$BOMBADIL_RUN_ID" = 0 ] || exec sleep 5 ;;
  frozen) stall=5000 ;;
esac
echo '{"type":"initialized","name":"test","protocol":0,"stall_timeout_ms":'"${stall:-100}"'}'
first='{"type":"state","state":{"done":false,"extra":"\ud800"}}'
last='{"type":"state","state":{"done":true}}'
[ "$1" != refused ] || last='{"type":"state","state":{"done":true},"not_applied":"refused"}'
case "$1" in
  blocked) echo '{"type":"state","state":{"big":true,"done":false}}'; exec sleep 5 ;;
  duplicate) printf '%s\n%s\n' "$first" "$last" ;;
  prefix) printf '%s\n{' "$first" ;;
  frozen)
    for i in $(seq 1 80); do
      echo '{"type":"state","timestamp_us":123456789,"state":{"done":false}}'
      read -r line || exit 3
      [ "$line" != '{"type":"terminate"}' ] || exit 0
      sleep 0.03
    done
    exit 8 ;;
  *) printf '%s\n' "$first" ;;
esac
read -r line || exit 3
[ "$line" = '{"type":"apply_action","action":null}' ] || exit 4
case "$1" in
  late) sleep 0.17 ;;
  duplicate) echo '{"type":"error","message":"invalid action"}'; exit 7 ;;
esac
echo "$last"
read -r line || exit 5
[ "$line" = '{"type":"terminate"}' ] || exit 6
case "$1" in
  fail) echo '{"type":"error","message":"shutdown failed"}'; exit 7 ;;
  nonzero) exit 9 ;;
esac
"#;

fn run(dir: &TempDir, mode: &str, args: &[&str]) -> Output {
    invoke(dir, mode, args, SPEC, DRIVER)
}

fn invoke(
    dir: &TempDir,
    mode: &str,
    args: &[&str],
    spec: &str,
    driver: &str,
) -> Output {
    std::fs::write(dir.path().join("spec.ts"), spec).unwrap();
    Command::new(env!("CARGO_BIN_EXE_bombadil"))
        .current_dir(dir.path())
        .arg("external")
        .args(args)
        .args([
            "--specification",
            "spec.ts",
            "--output-path",
            mode,
            "--",
            "sh",
            "-c",
            driver,
            "driver",
            mode,
        ])
        .output()
        .unwrap()
}

#[test]
fn outputs_cannot_overwrite_inputs() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert!(run(&dir, "trace", &["test"]).status.success());
    std::os::unix::fs::symlink("trace", root.join("trace-sym")).unwrap();
    std::fs::hard_link(root.join("trace"), root.join("trace-hard")).unwrap();
    std::fs::write(root.join("spec.ts"), format!("import './mid.ts';\n{SPEC}"))
        .unwrap();
    std::fs::write(root.join("mid.ts"), "import './dep.ts';").unwrap();
    std::fs::write(root.join("dep.ts"), "export const x = 1;").unwrap();
    std::fs::write(root.join("driver"), format!("#!/bin/sh\n{DRIVER}"))
        .unwrap();
    std::fs::set_permissions(
        root.join("driver"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    for (program, input) in [
        (&["./driver"][..], "trace"),
        (&["./driver"], "trace-sym"),
        (&["./driver"], "trace-hard"),
        (&["./driver"], "spec.ts"),
        (&["./driver"], "dep.ts"),
        (&["./driver"], "driver"),
        (&["driver"], "driver"),
        (&["sh", "driver"], "driver"),
    ] {
        let original = std::fs::read(root.join(input)).unwrap();
        for flag in ["--action-templates", "--output-path"] {
            let result = Command::new(env!("CARGO_BIN_EXE_bombadil"))
                .current_dir(root)
                .env("PATH", ".:/bin:/usr/bin")
                .args(["external", "test", "--specification", "spec.ts"])
                .args(["--reproduce", "trace", "--output-path-overwrite"])
                .args([flag, input, "--"])
                .args(program)
                .output()
                .unwrap();
            assert_eq!(std::fs::read(root.join(input)).unwrap(), original);
            assert_eq!(result.status.code(), Some(1), "{result:?}");
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("must differ"),
                "{input} via {flag}: {result:?}"
            );
        }
    }
}

const NUM_DRIVER: &str = r#"
echo '{"type":"initialized","protocol":0,"name":"num"}'
echo '{"type":"state","state":false}'
read -r a
echo '{"type":"state","state":true}'
read -r a
"#;

#[test]
fn decimals_survive_states_replay_and_weights() {
    for n in ["0.5", "0.009900990099009901"] {
        let header = "import {always, eventually} from '@antithesishq/bombadil'; import {actions, extract} from '@antithesishq/bombadil/external'; const v = extract(s => s);";
        let spec = format!(
            "{header} export const p = always(() => v.current === {n}).within(1, 'milliseconds'); export const a = actions(() => [null]);"
        );
        let driver = NUM_DRIVER
            .replace(
                "\"state\":false",
                &format!("\"timestamp_us\":0,\"state\":{n}"),
            )
            .replace(
                "\"state\":true",
                &format!("\"timestamp_us\":5000,\"state\":{n}"),
            );
        let equal = invoke(
            &tempfile::tempdir().unwrap(),
            "out",
            &["test", "--exit-on-violation"],
            &spec,
            &driver,
        );
        assert!(equal.status.success(), "{n}: {equal:?}");

        let dir = tempfile::tempdir().unwrap();
        let spec = format!(
            "{header} export const p = eventually(() => v.current); export const a = actions(() => [{n}]);"
        );
        let first = invoke(
            &dir,
            "first",
            &["test", "--action-templates", "rows"],
            &spec,
            NUM_DRIVER,
        );
        assert!(first.status.success(), "{n}: {first:?}");
        let again = invoke(
            &dir,
            "again",
            &["test", "--reproduce", "first"],
            &spec,
            NUM_DRIVER,
        );
        assert!(again.status.success(), "{n}: {again:?}");
        let row: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("rows")).unwrap(),
        )
        .unwrap();
        let path = dir.path().join("weights");
        std::fs::write(&path, format!(r#"{{"format":5,"key":{{"components":["place"]}},"states":{{}},"templates":{{{}:{{"Literal":{n}}}}}}}"#, row["key"])).unwrap();
        bombadil::model::Weights::<bombadil_rpc::action::ExternalActionTemplate>::load(&path).unwrap();
    }
}

#[test]
fn no_observations_cannot_pass() {
    let mut codes = Vec::new();
    for args in [
        ["test", "--time-limit", "1s"],
        ["fuzz", "--time-limit-fuzz", "1s"],
    ] {
        let output = invoke(
            &tempfile::tempdir().unwrap(),
            "empty",
            &args,
            SPEC,
            r#"echo '{"type":"initialized","protocol":0,"name":"t"}'; exec sleep 4"#,
        );
        codes.push(output.status.code());
    }
    assert_eq!(codes, [Some(1), Some(1)]);
}

#[test]
fn null_action_and_surrogate_state_survive_reproduction() {
    let dir = tempfile::tempdir().unwrap();
    let first = run(&dir, "first", &["test"]);
    assert!(first.status.success(), "{first:?}");
    let replay = run(&dir, "again", &["test", "--reproduce", "first"]);
    assert!(replay.status.success(), "{replay:?}");
    let path = dir.path().join("again");
    let actions = load_trace_actions(&path).unwrap().actions;
    assert_eq!(actions.len(), 1);
    assert!(actions[0].action.0.is_null());
    let trace = Command::new(env!("CARGO_BIN_EXE_bombadil"))
        .arg("trace")
        .arg(&path)
        .output()
        .unwrap();
    assert!(trace.status.success());
    let text = String::from_utf8(trace.stdout).unwrap();
    assert_eq!(text.matches("(initial state)").count(), 1);
    assert!(
        text.lines()
            .any(|line| line.starts_with("#1 ") && line.ends_with("  null")),
        "{text}"
    );
    let mut states =
        bombadil_trace::open_trace::<ExternalTraceEntry>(&path).unwrap();
    let initial = states.next().unwrap().unwrap().metadata;
    assert_eq!(initial.entry.state["extra"], "�");
    assert_eq!(
        states.next().unwrap().unwrap().metadata.entry.state["done"],
        true
    );
}

#[test]
fn unsolicited_states_and_shutdown_failures_fail_the_run() {
    for (mode, reason) in [
        ("duplicate", "unsolicited"),
        ("prefix", "unsolicited"),
        ("fail", "shutdown failed"),
        ("nonzero", "exit status: 9"),
    ] {
        let output = run(&tempfile::tempdir().unwrap(), mode, &["test"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(reason), "{output:?}");
        assert!(
            stderr.contains(&format!("Trace written to: {mode}")),
            "{output:?}"
        );
    }
}

#[test]
fn actions_not_applied_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&dir, "refused", &["test"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("did not apply 1 of the actions"),
        "{output:?}"
    );
}

#[test]
fn stall_deadline_includes_writes_and_preserves_pending_actions() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["late", "blocked"] {
        let start = Instant::now();
        let output = run(&dir, mode, &["test"]);
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("driver stalled")
        );
        let actions =
            load_trace_actions(&dir.path().join(mode)).unwrap().actions;
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].action.0.is_null(), mode == "late");
    }
}

#[test]
fn frozen_driver_clock_does_not_extend_the_test() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&dir, "frozen", &["test", "--time-limit", "1s"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("time limit hit"));
    let actions = load_trace_actions(&dir.path().join("frozen")).unwrap();
    assert!(!actions.actions.is_empty());
}

#[test]
fn interrupt_during_partial_handshake_stops_the_driver_group() {
    for signal in ["-INT", "-TERM"] {
        check_interrupt(signal);
    }
}

fn check_interrupt(signal: &str) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("spec.ts"), SPEC).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_bombadil"))
        .current_dir(dir.path())
        .args([
            "external", "test", "--specification", "spec.ts", "--output-path", "out",
            "--", "sh", "-c",
            "sleep 10 & printf '{'; echo $$ $! >pids.tmp; mv pids.tmp pids; wait",
        ])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !dir.path().join("pids").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        Command::new("kill")
            .arg(signal)
            .arg(child.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("initialization interrupted")
    );
    for pid in std::fs::read_to_string(dir.path().join("pids"))
        .unwrap()
        .split_whitespace()
    {
        assert!(
            !Command::new("kill")
                .args(["-0", pid])
                .output()
                .unwrap()
                .status
                .success(),
            "pid {pid} survived {signal}"
        );
    }
}

#[test]
fn fuzz_runs_are_accounted_for() {
    let silent_after_first = format!(
        r#"if [ "$BOMBADIL_RUN_ID" != 0 ]; then
    echo '{{"type":"initialized","protocol":0,"name":"silent","stall_timeout_ms":5000}}'
    exec sleep 5
fi
{DRIVER}"#
    );
    let slow_first_state = r#"echo '{"type":"initialized","protocol":0,"name":"t","stall_timeout_ms":5000}'
sleep 0.3
echo '{"type":"state","state":{"done":false}}'
read -r line
[ "$line" != '{"type":"terminate"}' ] || exit 0
echo '{"type":"state","state":{"done":true}}'
read -r line"#;
    // (mode, driver, run limit, campaign limit, exit code, report excerpt)
    for (mode, driver, run, fuzz, code, excerpt) in [
        // Each run must evaluate a state.
        (
            "mixed",
            silent_after_first.as_str(),
            "1s",
            "2s",
            1,
            "before evaluating any state",
        ),
        // A run's limit includes the handshake.
        (
            "delayed",
            &format!("sleep 2\n{DRIVER}"),
            "1s",
            "3s",
            1,
            "during session initialization",
        ),
        // The campaign ending before a run's first state is not its failure,
        ("cut", slow_first_state, "2s", "1s", 0, "no violations"),
        // nor during a later handshake,
        ("slow", DRIVER, "10s", "1s", 0, "in 1 run!"),
        // but a driver that fails to start is.
        (
            "broken",
            DRIVER,
            "10s",
            "1s",
            1,
            "Session initialization failed",
        ),
        ("late", DRIVER, "10s", "1s", 1, "driver stalled"),
    ] {
        let args = [
            "fuzz",
            "--parallelism",
            "1",
            "--time-limit-run",
            run,
            "--time-limit-fuzz",
            fuzz,
        ];
        let result =
            invoke(&tempfile::tempdir().unwrap(), mode, &args, SPEC, driver);
        let report = String::from_utf8_lossy(&result.stdout);
        assert_eq!(result.status.code(), Some(code), "{mode}: {result:?}");
        assert!(report.contains(excerpt), "{mode}: {report}");
        assert_eq!(
            report.contains("bombadil trace"),
            mode == "mixed" || mode == "late",
            "{mode}: {report}"
        );
    }
}
