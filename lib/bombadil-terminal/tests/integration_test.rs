use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::{Arc, Once};
use std::time::Duration;

use anyhow::Result;
use bombadil::driver::{
    DriverEvent, InterfaceDriver, InterfaceSession, NoopTraceWriter, RunId,
};
use bombadil::model::Picked;
use bombadil::runner::{self, ControlFlow, PropertiesState, RunStrategy};
use bombadil::specification::bundler::bundle;
use bombadil::specification::domain::Snapshot;
use bombadil::specification::verifier::{Specification, Verifier};
use bombadil::tree::Leaves;
use bombadil_schema::terminal::{TerminalCell, TerminalGrid, TerminalSize};
use bombadil_terminal::driver::{TerminalAction, TerminalDriver};
use bombadil_terminal::driver::{TerminalActionTemplate, TerminalSession};
use bombadil_terminal::state::TerminalState;
use rand::rngs::ThreadRng;
use tempfile::NamedTempFile;

const MAX_SCROLLBACK: u16 = 1_000;
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

static INIT: Once = Once::new();

fn setup() {
    INIT.call_once(|| {
        let env = env_logger::Env::default().default_filter_or("debug");
        env_logger::Builder::from_env(env)
            .format_timestamp_millis()
            .is_test(true)
            .try_init()
            .ok();
    });
}

struct TerminalIntegrationTest {
    seed: u64,
    program: String,
    arguments: Vec<String>,
    size: TerminalSize,
    max_scrollback: u16,
    specification_source: String,
}

impl TerminalIntegrationTest {
    fn new(program: &str, args: &[&str]) -> Self {
        Self {
            seed: rand::random(),
            program: program.to_string(),
            arguments: args.iter().map(|arg| arg.to_string()).collect(),
            size: TerminalSize {
                columns: 80,
                rows: 24,
            },
            max_scrollback: MAX_SCROLLBACK,
            specification_source: String::new(),
        }
    }

    fn specification(mut self, source: &str) -> Self {
        self.specification_source = source.to_string();
        self
    }

    /// Runs the specification against the program and asserts zero property
    /// violations.
    fn run(self) {
        setup();
        let TerminalIntegrationTest {
            seed,
            program,
            arguments,
            size,
            max_scrollback,
            specification_source,
        } = self;

        let mut specification_file = NamedTempFile::with_suffix(".ts").unwrap();
        specification_file
            .write_all(specification_source.as_bytes())
            .unwrap();
        let specification = Specification {
            module_specifier: specification_file.path().display().to_string(),
        };

        let (sender, receiver) = mpsc::channel();
        let _ = std::thread::spawn(move || {
            // Keep the spec file alive for the whole run.
            let _specification_file = specification_file;
            let result = (|| -> Result<u64> {
                let specification_bundle: Arc<str> =
                    bundle(".", &specification.module_specifier)?.into();
                let driver = TerminalDriver {
                    specification_bundle: specification_bundle.clone(),
                    program_options:
                        bombadil_terminal::driver::TerminalProgramOptions {
                            size,
                            scrollback_lines_max: max_scrollback,
                            quiescence_timeout: Duration::from_millis(10),
                            program,
                            arguments,
                        },
                };
                let mut strategy = IntegrationTestStrategy {
                    rng: rand::rng(),
                    violations_count: 0,
                };
                let verifier = Verifier::new(&specification_bundle)?;
                let mut session = driver.new_session(RunId::default())?;
                let mut trace_writer = NoopTraceWriter;
                runner::run(
                    &mut session,
                    &mut strategy,
                    verifier,
                    &mut trace_writer,
                    None,
                    None,
                    Arc::new(AtomicBool::new(false)),
                )?;
                Ok(strategy.violations_count)
            })();
            let _ = sender.send(result);
        });

        let violations_count = receiver
            .recv_timeout(TEST_TIMEOUT)
            .unwrap_or_else(|_| {
                panic!("terminal integration test hung past {TEST_TIMEOUT:?}\n\ntry to reproduce with .seed({seed})")
            })
            .expect("terminal runner failed");

        assert_eq!(
            violations_count, 0,
            "expected zero violations, got {violations_count}\n\ntry to reproduce with .seed({seed})",
        );
    }
}

#[test]
fn test_eventually_ready() {
    TerminalIntegrationTest::new("sh", &["-c", "printf 'ready\\n'"])
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

// Exercises the fast `rowText` path.
const screen = extract((state) => {
    const lines = [];
    for (let index = 0; index < state.grid.size.rows; index++) {
        lines.push(state.grid.rowText(index));
    }
    return lines.join("\n");
});

// Exercises the cell-level `row` path so both grid APIs stay covered.
const screenFromCells = extract((state) => {
    const lines = [];
    for (let index = 0; index < state.grid.size.rows; index++) {
        lines.push(state.grid.row(index).map((cell) => cell.contents).join(""));
    }
    return lines.join("\n");
});

export const eventuallyReady = eventually(
    () => screen.current.includes("ready"),
);

export const eventuallyReadyFromCells = eventually(
    () => screenFromCells.current.includes("ready"),
);

export const wait = actions(() => [{ Wait: {} }]);
"#,
        )
        .run();
}

#[test]
fn test_yes() {
    TerminalIntegrationTest::new("yes", &[])
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

const lines = extract((state) => {
    const lines = [];
    for (let index = 0; index < state.grid.size.rows; index++) {
        lines.push(state.grid.rowText(index));
    }
    return lines;
});

export const eventuallyReady = eventually(() => 
    // Last line may be blank.
    lines.current.slice(0, lines.current.length - 1)
        .every(line => line.includes("y")),
);

export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#,
        )
        .run();
}

#[test]
fn test_colored_segments() {
    TerminalIntegrationTest::new(
        "sh",
        // Color-styled strings, each emitted separately with a short pause in
        // between. Each string embeds a non-ASCII grapheme so the test covers
        // multi-byte/multi-codepoint cell handling.
        &[
            "-c",
            "printf '\\033[31mred hot ❤️ chili peppers\\033[0m'; sleep 0.005; \
             printf '\\033[32mgrant 緑 green\\033[0m'; sleep 0.005; \
             printf '\\033[33myellow submarine 👨‍👩‍👧‍👦\\033[0m'; sleep 0.005; \
             printf '\\033[34mkind of blue 😎\\033[0m\\n'",
        ],
    )
    .specification(
        r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

function colorKey(color) {
    if (color === "None") return "None";
    if ("Palette" in color) return "Palette:" + color.Palette;
    return `RGB:${color.RGB.r},${color.RGB.g},${color.RGB.b}`;
}

const segments = extract((state) => {
    const result = [];
    let current = null;
    for (let row = 0; row < state.grid.size.rows; row++) {
        for (const cell of state.grid.row(row)) {
            const key = colorKey(cell.style.foregroundColor);
            if (current !== null && current.key === key) {
                current.text += cell.contents;
            } else {
                current = {
                    key,
                    color: cell.style.foregroundColor,
                    text: cell.contents,
                };
                result.push(current);
            }
        }
    }
    return result
        .filter((segment) => segment.text.trim() !== "")
        .map((segment) => ({ color: segment.color, text: segment.text }));
});

function isPalette(color, index) {
    return (
        typeof color === "object" &&
        "Palette" in color &&
        color.Palette === index
    );
}

export const eventuallyColoredSegments = eventually(() => {
    const found = segments.current;
    return (
        found.length === 4 &&
        found[0].text === "red hot ❤️ chili peppers" &&
        isPalette(found[0].color, 1) &&
        found[1].text === "grant 緑 green" &&
        isPalette(found[1].color, 2) &&
        found[2].text === "yellow submarine 👨‍👩‍👧‍👦" &&
        isPalette(found[2].color, 3) &&
        found[3].text === "kind of blue 😎" &&
        isPalette(found[3].color, 4)
    );
});

export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#,
    )
    .run();
}

#[test]
fn test_cursor_state() {
    TerminalIntegrationTest::new(
        "sh",
        &["-c", "printf 'abc\\033[2;5H\\033[3 q\\033]12;#010203\\007'"],
    )
    .specification(
        r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

const cursor = extract((state) => state.cursor);

function isRGB(color, r, g, b) {
    return (
        typeof color === "object" &&
        "RGB" in color &&
        color.RGB.r === r &&
        color.RGB.g === g &&
        color.RGB.b === b
    );
}

export const eventuallyCursorState = eventually(() => {
    const current = cursor.current;
    return (
        current.position.row === 1 &&
        current.position.column === 4 &&
        current.visible &&
        current.visualStyle === "Underline" &&
        isRGB(current.color, 1, 2, 3)
    );
});

export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#,
    )
    .run();
}

#[test]
fn test_wide_char_wraps_at_right_margin() {
    // Emoji doesn't fit first line as it's wide, so it wraps and ends up on second line.
    TerminalIntegrationTest::new(
        "sh",
        &[
            "-c",
            "i=0; while [ $i -lt 79 ]; do printf x; i=$((i+1)); done; \
             printf '😎\\n'",
        ],
    )
    .specification(
        r#"
import { always, eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

const screen = extract((state) => ({
    row0: state.grid.rowText(0),
    row1: state.grid.rowText(1),
}));

export const wideCharNeverOnFirstRow = always(() => {
    const { row0 } = screen.current;
    return !row0.includes("😎") && row0.length === 80;
});

export const eventuallyWrapped = eventually(() => {
    const { row0, row1 } = screen.current;
    return row0 === "x".repeat(79) + " " && row1.startsWith("😎");
});

export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#,
    )
    .run();
}

/// A state sampled while the program is in the middle of an escape
/// sequence still has a terminal snapshot.
#[test]
fn test_snapshot_mid_escape_sequence() {
    setup();
    let mut specification_file = NamedTempFile::with_suffix(".ts").unwrap();
    specification_file
        .write_all(
            br#"
import { actions } from "@antithesishq/bombadil/terminal";

export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#,
        )
        .unwrap();
    let driver = TerminalDriver {
        specification_bundle: bundle(
            ".",
            &specification_file.path().display().to_string(),
        )
        .unwrap()
        .into(),
        program_options: bombadil_terminal::driver::TerminalProgramOptions {
            // Small, so encoding is cheap.
            size: TerminalSize {
                columns: 10,
                rows: 2,
            },
            scrollback_lines_max: MAX_SCROLLBACK,
            quiescence_timeout: Duration::from_millis(10),
            program: "sh".to_string(),
            arguments: ["-c", "printf 'abc\\033[3'; sleep 10"]
                .map(String::from)
                .to_vec(),
        },
    };
    let mut session = driver.new_session(RunId::default()).unwrap();
    let deadline = std::time::Instant::now() + TEST_TIMEOUT;
    let state = loop {
        assert!(std::time::Instant::now() < deadline, "never saw the output");
        let Some(DriverEvent::StateChanged(state)) =
            session.next_event(Duration::MAX)
        else {
            panic!("expected a state");
        };
        if matches!(
            &state.grid[(0, 2)],
            TerminalCell::Occupied { contents, .. } if contents.to_string() == "c"
        ) {
            break state;
        }
    };
    session.terminate().unwrap();
    assert!(state.terminal_snapshot.is_some());
}

/// Exercise the real PTY and verify that the observed complete frame and
/// its recorded native snapshot agree. Exact chunk and deadline behavior
/// is covered separately with controlled input and a virtual clock.
#[test]
fn test_synchronized_redraws() {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut specification_file = NamedTempFile::with_suffix(".ts").unwrap();
        specification_file.write_all(br#"
import { actions } from "@antithesishq/bombadil/terminal";
export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#).unwrap();
        let driver = TerminalDriver {
            specification_bundle: bundle(
                ".",
                &specification_file.path().display().to_string(),
            )
            .unwrap()
            .into(),
            program_options:
                bombadil_terminal::driver::TerminalProgramOptions {
                    size: TerminalSize {
                        columns: 10,
                        rows: 2,
                    },
                    scrollback_lines_max: MAX_SCROLLBACK,
                    quiescence_timeout: Duration::from_millis(10),
                    program: "sh".to_string(),
                    arguments: vec![
                        "-c".into(),
                        "stty -echo; printf READY; read input; \
                     printf '\\033[H\\033[2J\\033[?2026hPART'; sleep 0.05; \
                     printf '\\rFINAL\\033[?2026l'; read input"
                            .into(),
                    ],
                },
        };
        let mut session = driver.new_session(RunId::default()).unwrap();
        let Some(DriverEvent::StateChanged(initial)) =
            session.next_event(Duration::MAX)
        else {
            panic!("expected initial state");
        };
        session
            .apply(TerminalAction::TypeText { text: "\n".into() }, initial)
            .unwrap();
        let state = loop {
            let Some(DriverEvent::StateChanged(state)) =
                session.next_event(Duration::MAX)
            else {
                panic!("expected terminal state");
            };
            let text: String = (0..state.grid.size.columns)
                .map(|x| match &state.grid[(0, x)] {
                    TerminalCell::Occupied { contents, .. } => {
                        contents.to_string()
                    }
                    _ => " ".to_string(),
                })
                .collect();
            assert!(!text.starts_with("PART"), "captured an unfinished redraw");
            if text.starts_with("FINAL") {
                break state;
            }
        };
        session.terminate().unwrap();
        let snapshot =
            state.terminal_snapshot.as_ref().expect("missing snapshot");
        let lines =
            bombadil_terminal::trace::render_screen(snapshot, None, false)
                .unwrap();
        assert_eq!(lines[0], "FINAL");
        let restored = libghostty_vt::snapshot::Decoder::new_buf(snapshot)
            .unwrap()
            .decode()
            .unwrap();
        assert!(
            !restored
                .mode(libghostty_vt::mode::Mode::SYNC_OUTPUT)
                .unwrap()
        );
        sender.send(()).unwrap();
    });
    receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("synchronized redraw test failed or stalled");
}

/// The state in which the program has exited includes all its output, also
/// output not yet read when the exit is seen (#474). Here the program
/// draws a frame, shows the cursor and exits during the session's startup
/// delay. Collecting the first state stops at the completed frame, so the
/// exit is seen with the cursor still unread.
#[test]
fn test_exit_state_includes_final_output() {
    TerminalIntegrationTest::new(
        "sh",
        &[
            "-c",
            "printf '\\033[?25l\\033[?2026hFRAME\\033[?2026l'; sleep 0.2; \
             printf '\\033[?25h'",
        ],
    )
    .specification(
        r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

const exited = extract((state) => state.exitStatus != null);
const cursorVisible = extract((state) => state.cursor.visible);

export const cursorVisibleAfterExit = always(
    () => !exited.current || cursorVisible.current,
);

export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#,
    )
    .run();
}

/// The scrollback is the most recent `scrollback_lines_max` rows above the
/// active area, also while the viewport is scrolled up.
#[test]
fn test_scrollback() {
    within_timeout(|| {
        let (mut session, _spec) = scrollback_session(
            10,
            3,
            "printf '1\\n2\\n3\\n4\\n5\\n6\\n7\\n8\\n9'; read input",
        );
        let state = state_with_grid(&mut session, &["8", "9"]);
        // Ghostty keeps more history than the limit, rows 1 to 7.
        assert_eq!(lines(&state.scrollback), ["5", "6", "7"]);
        assert_eq!((state.scroll.above, state.scroll.below), (7, 0));

        session.apply(TerminalAction::ScrollUp {}, state).unwrap();
        let state = next_state(&mut session);
        assert_eq!(lines(&state.grid), ["1", "2"]);
        assert_eq!(lines(&state.scrollback), ["5", "6", "7"]);
        assert_eq!((state.scroll.above, state.scroll.below), (0, 7));
        session.terminate().unwrap();
    });
}

/// The deprecated `scrollOffset` is still `scroll.above`.
#[test]
fn test_scroll_offset_deprecated() {
    TerminalIntegrationTest::new("sh", &["-c", "seq 1 50"])
        .specification(
            r#"
import { always, eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/terminal";

const scroll = extract((state) => ({
    offset: state.scrollOffset,
    above: state.scroll.above,
}));

export const offsetIsAbove = always(
    () => scroll.current.offset === scroll.current.above,
);

export const eventuallyScrolled = eventually(() => scroll.current.offset > 0);

export const wait = actions(() => [{ Wait: {} }]);
"#,
        )
        .run();
}

/// Runs `test` on its own thread, failing if it panics or stalls.
fn within_timeout(test: impl FnOnce() + Send + 'static) {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        test();
        sender.send(()).unwrap();
    });
    receiver
        .recv_timeout(TEST_TIMEOUT)
        .expect("test failed or stalled");
}

/// A session running `script` in a terminal two rows high, with a spec that
/// takes no actions. Keep the returned file alive with the session.
fn scrollback_session(
    columns: u16,
    scrollback_lines_max: u16,
    script: &str,
) -> (TerminalSession, NamedTempFile) {
    let mut specification_file = NamedTempFile::with_suffix(".ts").unwrap();
    specification_file.write_all(br#"
import { actions } from "@antithesishq/bombadil/terminal";
export const noop = actions(() => [{ TypeText: { CharSet: [{ Literal: "" }] } }]);
"#).unwrap();
    let driver = TerminalDriver {
        specification_bundle: bundle(
            ".",
            &specification_file.path().display().to_string(),
        )
        .unwrap()
        .into(),
        program_options: bombadil_terminal::driver::TerminalProgramOptions {
            size: TerminalSize { columns, rows: 2 },
            scrollback_lines_max,
            quiescence_timeout: Duration::from_millis(10),
            program: "sh".to_string(),
            arguments: vec!["-c".into(), script.into()],
        },
    };
    let session = driver.new_session(RunId::default()).unwrap();
    (session, specification_file)
}

fn next_state(session: &mut TerminalSession) -> Arc<TerminalState> {
    let Some(DriverEvent::StateChanged(state)) =
        session.next_event(Duration::MAX)
    else {
        panic!("expected terminal state");
    };
    state
}

fn state_with_grid(
    session: &mut TerminalSession,
    grid: &[&str],
) -> Arc<TerminalState> {
    loop {
        let state = next_state(session);
        if lines(&state.grid) == grid {
            return state;
        }
    }
}

fn lines(grid: &TerminalGrid) -> Vec<String> {
    (0..grid.size.rows)
        .map(|y| {
            (0..grid.size.columns)
                .map(|x| match &grid[(y, x)] {
                    TerminalCell::Occupied { contents, .. } => {
                        contents.to_string()
                    }
                    _ => " ".to_string(),
                })
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

struct IntegrationTestStrategy {
    rng: ThreadRng,
    violations_count: u64,
}

impl RunStrategy<TerminalSession> for IntegrationTestStrategy {
    type StopValue = ();

    fn on_new_state(
        &mut self,
        state: &TerminalState,
        _last_action: Option<&TerminalAction>,
        _snapshots: &[Snapshot],
        properties: PropertiesState<'_>,
    ) -> Result<ControlFlow<(), ()>> {
        self.violations_count += properties.violations.len() as u64;
        if properties.all_definite {
            return Ok(ControlFlow::Stop(()));
        }
        if state.exit_status.is_some() {
            return Ok(ControlFlow::Stop(()));
        }
        Ok(ControlFlow::Continue(()))
    }

    fn pick(
        &mut self,
        _state: &TerminalState,
        leaves: &Leaves<'_, TerminalActionTemplate>,
    ) -> Result<ControlFlow<(), Picked<TerminalAction>>> {
        Ok(ControlFlow::Continue(Picked::generate(
            leaves.pick(&mut self.rng)?,
            &mut self.rng,
        )))
    }

    fn deadline(&self) -> Option<bombadil_schema::Time> {
        None
    }

    fn on_time_limit(&mut self) -> Result<()> {
        Ok(())
    }

    fn on_stalled(&mut self) -> Result<()> {
        Ok(())
    }

    fn on_interrupted(&mut self) -> Result<()> {
        Ok(())
    }
}
