use std::cell::{Cell, RefCell};
use std::hash::Hash;
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow};
use bombadil::driver::{
    ActionTemplate, DriverEvent, InterfaceDriver, InterfaceSession, RunId,
};
use bombadil::render::{Format, Formatted};
use bombadil::specification::bundler::bundle;
use bombadil::specification::convert::{ToInternal, ToSchema};
use bombadil::specification::domain::Snapshot;
use bombadil::specification::generators::{StringGenerator, range_contains};
use bombadil::specification::verifier::{Specification, Verifier};
use bombadil::styled;
use bombadil_schema::terminal::{
    self, ProcessExitStatus, TerminalAttributes, TerminalCell, TerminalColor,
    TerminalCursor, TerminalCursorPosition, TerminalCursorVisualStyle,
    TerminalGrid, TerminalSize, TerminalStyle, TerminalUnderline,
};
use libghostty_vt::style as ghostty_style;
use libghostty_vt::{
    RenderState, Terminal,
    color::{PaletteIndex, Rgb},
    render::{
        CellIterator, Overscan, RowIterator, Snapshot as GhosttyRenderSnapshot,
    },
    screen::{CellContentTag, CellWide, cell},
    terminal::{
        CursorStyle as GhosttyCursorVisualStyle, ScrollViewport, Scrollbar,
    },
};
use serde::{Deserialize, Serialize};
use small_string::SmallString;

use crate::extractors::Extractors;
use crate::pty::{PtyOutput, PtyProcess, ReadResult};
use crate::state::{TerminalScroll, TerminalState};

const INITIATE_STARTUP_DELAY: Duration = Duration::from_millis(1000);

/// Limit on how long `drain_output` collects output for a state. This
/// guards against programs that continously render within the quiescence
/// time.
const DRAIN_DURATION_MAX: Duration = Duration::from_secs(1);

/// If no output has arrived from the child for this long AND input bytes
/// have been dropped since the last output, treat the child as hung and
/// surface it as a driver error (which ends the current run).
const HANG_QUIET_THRESHOLD: Duration = Duration::from_secs(5);

/// How many bytes of an unfinished escape sequence ghostty retains so that
/// a terminal snapshot taken mid-sequence can still be encoded. States
/// sampled inside a longer sequence get no snapshot.
const SNAPSHOT_CONTINUATION_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(stdx_derive::VariantCount))]
pub enum TerminalAction<U16 = u16, Text = String> {
    TypeText { text: Text },
    Resize { size: TerminalSize<U16> },
    Click { row: U16, column: U16 },
    ScrollUp {},
    ScrollDown {},
    Wait {},
}

pub type TerminalActionTemplate =
    TerminalAction<RangeInclusive<u16>, StringGenerator>;

impl ActionTemplate<TerminalAction> for TerminalActionTemplate {
    fn generate<Rng: rand::TryRng + rand::RngExt>(
        &self,
        rng: &mut Rng,
    ) -> TerminalAction {
        match self {
            TerminalAction::TypeText { text } => TerminalAction::TypeText {
                text: text.generate(rng),
            },
            TerminalAction::Resize { size } => TerminalAction::Resize {
                size: TerminalSize {
                    rows: rng.random_range(size.rows.clone()),
                    columns: rng.random_range(size.columns.clone()),
                },
            },
            TerminalAction::ScrollUp {} => TerminalAction::ScrollUp {},
            TerminalAction::ScrollDown {} => TerminalAction::ScrollDown {},
            TerminalAction::Wait {} => TerminalAction::Wait {},
            TerminalAction::Click { row, column } => TerminalAction::Click {
                row: rng.random_range(row.clone()),
                column: rng.random_range(column.clone()),
            },
        }
    }

    fn accepts(&self, original: &TerminalAction) -> bool {
        match (self, original) {
            (
                TerminalAction::TypeText {
                    text: text_template,
                },
                TerminalAction::TypeText {
                    text: text_original,
                },
            ) => text_template.accepts(text_original),
            (
                TerminalAction::Resize {
                    size: size_template,
                },
                TerminalAction::Resize {
                    size: size_original,
                },
            ) => {
                size_template.rows.contains(&size_original.rows)
                    && size_template.columns.contains(&size_original.columns)
            }
            (
                TerminalAction::Click {
                    row: row_template,
                    column: column_template,
                },
                TerminalAction::Click {
                    row: row_original,
                    column: column_original,
                },
            ) => {
                row_template.contains(row_original)
                    && column_template.contains(column_original)
            }
            (TerminalAction::ScrollUp {}, TerminalAction::ScrollUp {}) => true,
            (TerminalAction::ScrollDown {}, TerminalAction::ScrollDown {}) => {
                true
            }
            (TerminalAction::Wait {}, TerminalAction::Wait {}) => true,
            _ => false,
        }
    }

    fn category_hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
        match self {
            TerminalAction::TypeText { text } => {
                ("TypeText", text).hash(hasher)
            }
            TerminalAction::Resize { size } => ("Resize", size).hash(hasher),
            TerminalAction::Click { row, column } => {
                ("Click", row, column).hash(hasher)
            }
            TerminalAction::ScrollUp {} => "ScrollUp".hash(hasher),
            TerminalAction::ScrollDown {} => "ScrollDown".hash(hasher),
            TerminalAction::Wait {} => "Wait".hash(hasher),
        }
    }

    fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (
                TerminalAction::TypeText { text: a },
                TerminalAction::TypeText { text: b },
            ) => a.contains(b),
            (
                TerminalAction::Resize { size: a },
                TerminalAction::Resize { size: b },
            ) => {
                range_contains(&a.columns, &b.columns)
                    && range_contains(&a.rows, &b.rows)
            }
            (
                TerminalAction::Click {
                    row: ar,
                    column: ac,
                },
                TerminalAction::Click {
                    row: br,
                    column: bc,
                },
            ) => range_contains(ar, br) && range_contains(ac, bc),
            (TerminalAction::ScrollUp {}, TerminalAction::ScrollUp {}) => true,
            (TerminalAction::ScrollDown {}, TerminalAction::ScrollDown {}) => {
                true
            }
            (TerminalAction::Wait {}, TerminalAction::Wait {}) => true,
            _ => false,
        }
    }
}

impl<U16: Format, String: Format> Format for TerminalAction<U16, String> {
    fn format(
        &self,
        f: &mut std::fmt::Formatter,
    ) -> std::prelude::v1::Result<(), std::fmt::Error> {
        match self {
            TerminalAction::TypeText { text } => {
                write!(
                    f,
                    "{} {}",
                    styled::bold("Typing"),
                    styled::blue(Formatted(text)),
                )
            }
            TerminalAction::Resize { size } => {
                write!(
                    f,
                    "{} (columns: {}, rows: {})",
                    styled::bold("Resizing"),
                    styled::blue(Formatted(&size.columns)),
                    styled::blue(Formatted(&size.rows)),
                )
            }
            TerminalAction::ScrollUp {} => {
                write!(f, "{}", styled::bold("Scrolling up"))
            }
            TerminalAction::ScrollDown {} => {
                write!(f, "{}", styled::bold("Scrolling down"))
            }
            TerminalAction::Wait {} => {
                write!(f, "{}", styled::bold("Waiting"))
            }
            TerminalAction::Click { row, column } => {
                write!(
                    f,
                    "{} at row {}, column {}",
                    styled::bold("Clicking"),
                    styled::blue(Formatted(row)),
                    styled::blue(Formatted(column)),
                )
            }
        }
    }
}

impl ToSchema<terminal::TerminalAction> for TerminalAction {
    fn to_schema(&self) -> terminal::TerminalAction {
        match self {
            TerminalAction::TypeText { text } => {
                terminal::TerminalAction::TypeText { text: text.clone() }
            }
            TerminalAction::Resize { size } => {
                terminal::TerminalAction::Resize { size: *size }
            }
            TerminalAction::ScrollUp {} => {
                terminal::TerminalAction::ScrollUp {}
            }
            TerminalAction::ScrollDown {} => {
                terminal::TerminalAction::ScrollDown {}
            }
            TerminalAction::Wait {} => terminal::TerminalAction::Wait {},
            TerminalAction::Click { row, column } => {
                terminal::TerminalAction::Click {
                    row: *row,
                    column: *column,
                }
            }
        }
    }
}

impl ToInternal<TerminalAction> for terminal::TerminalAction {
    fn to_internal(&self) -> TerminalAction {
        match self {
            terminal::TerminalAction::TypeText { text } => {
                TerminalAction::TypeText { text: text.clone() }
            }
            terminal::TerminalAction::Resize { size } => {
                TerminalAction::Resize { size: *size }
            }
            terminal::TerminalAction::ScrollUp {} => {
                TerminalAction::ScrollUp {}
            }
            terminal::TerminalAction::ScrollDown {} => {
                TerminalAction::ScrollDown {}
            }
            terminal::TerminalAction::Wait {} => TerminalAction::Wait {},
            terminal::TerminalAction::Click { row, column } => {
                TerminalAction::Click {
                    row: *row,
                    column: *column,
                }
            }
        }
    }
}

pub struct TerminalProgramOptions {
    pub size: TerminalSize,
    pub scrollback_lines_max: u16,
    pub quiescence_timeout: Duration,
    pub program: String,
    pub arguments: Vec<String>,
}

pub struct TerminalDriver {
    specification_bundle: Arc<str>,
    program_options: TerminalProgramOptions,
}

impl TerminalDriver {
    pub fn new(
        specification: Specification,
        program_options: TerminalProgramOptions,
    ) -> Result<Self> {
        let specification_bundle: Arc<str> =
            bundle(".", &specification.module_specifier)
                .map_err(|e| anyhow!("bundle failed: {e}"))?
                .into();

        Ok(TerminalDriver {
            specification_bundle,
            program_options,
        })
    }
}

impl InterfaceDriver for TerminalDriver {
    type Session = TerminalSession;

    #[hotpath::measure]
    fn new_session(
        &self,
        _run_id: RunId,
    ) -> std::result::Result<(Self::Session, Verifier), anyhow::Error> {
        let verifier = Verifier::new(&self.specification_bundle)?;
        let extractor = Extractors::initialize(&self.specification_bundle)?;

        let mut terminal = Terminal::new(
            self.program_options.size.columns,
            self.program_options.size.rows,
        )?;
        terminal.set_continuation_max_bytes(SNAPSHOT_CONTINUATION_MAX_BYTES)?;
        let mut render_state = RenderState::new()?;
        keep_scrollback(
            &mut terminal,
            &mut render_state,
            self.program_options.scrollback_lines_max,
        )?;

        let (process, output) = PtyProcess::spawn(
            self.program_options.size,
            &self.program_options.program,
            &self.program_options.arguments,
        )?;
        let process = Rc::new(RefCell::new(process));

        let callback_process = process.clone();
        terminal.on_pty_write(move |_, data| {
            let mut process = callback_process.borrow_mut();
            process.write(data);
        })?;

        let render_progress = RenderProgress::track(&mut terminal)?;

        sleep(INITIATE_STARTUP_DELAY);

        Ok((
            TerminalSession {
                extractor,
                terminal,
                process,
                output,
                render_progress,
                size: self.program_options.size,
                scrollback_lines_max: self.program_options.scrollback_lines_max,
                quiescence_timeout: self.program_options.quiescence_timeout,
                last_action: None,
                last_output_at: Instant::now(),
                render_state,
                row_iterator: RowIterator::new()?,
                cell_iterator: CellIterator::new()?,
                snapshot_capacity: 0,
                snapshot_failed: false,
            },
            verifier,
        ))
    }
}

#[derive(Clone, Copy, Default)]
struct RenderProgress {
    held: bool,
    completed: u64,
}

impl RenderProgress {
    fn track(terminal: &mut Terminal<'_, '_>) -> Result<Rc<Cell<Self>>> {
        let progress = Rc::new(Cell::new(Self::default()));
        let callback_progress = progress.clone();
        terminal.on_render_hold(move |_, held| {
            let mut progress = callback_progress.get();
            if !held {
                progress.completed += 1;
            }
            progress.held = held;
            callback_progress.set(progress);
        })?;
        Ok(progress)
    }
}

/// Collect output until a completed redraw, a quiet gap, EOF, or the
/// collection deadline. The reader and monotonic clock are supplied by
/// the caller so the sampling policy is independent of PTY transport.
fn collect_output(
    terminal: &mut Terminal<'_, '_>,
    render_progress: &Cell<RenderProgress>,
    quiescence_timeout: Duration,
    mut read: impl FnMut(Duration) -> ReadResult,
    now: impl Fn() -> Instant,
) -> bool {
    let deadline = now() + DRAIN_DURATION_MAX;
    let completed = render_progress.get().completed;
    let mut received_any = false;
    loop {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            break;
        }
        // A synchronized redraw can span several PTY chunks, with
        // pauses longer than the ordinary quiet gap. Wait for its end,
        // bounded by the same deadline used for continuous output.
        let timeout = if render_progress.get().held {
            remaining
        } else {
            quiescence_timeout.min(remaining)
        };
        match read(timeout) {
            ReadResult::Chunk(data) => {
                received_any = true;
                terminal.vt_write(&data);
                let progress = render_progress.get();
                if progress.completed != completed && !progress.held {
                    // Parse the whole chunk before encoding a snapshot.
                    // If another hold began in this chunk, wait for it
                    // rather than publishing its half-drawn screen.
                    break;
                }
            }
            ReadResult::Empty | ReadResult::Ended => break,
        }
    }
    received_any
}

/// Collect the rest of the output of a program that has exited, until EOF
/// or the collection deadline, and return whether EOF came. EOF comes after
/// the last byte written to the terminal, even if the exit was observed
/// before those bytes were readable. The deadline bounds the wait when a
/// process the program left running keeps the terminal open.
fn collect_remaining_output(
    terminal: &mut Terminal<'_, '_>,
    mut read: impl FnMut(Duration) -> ReadResult,
    now: impl Fn() -> Instant,
) -> bool {
    let deadline = now() + DRAIN_DURATION_MAX;
    loop {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return false;
        }
        match read(remaining) {
            ReadResult::Chunk(data) => terminal.vt_write(&data),
            ReadResult::Empty => {}
            ReadResult::Ended => return true,
        }
    }
}

pub struct TerminalSession {
    extractor: Extractors,
    terminal: Terminal<'static, 'static>,
    process: Rc<RefCell<PtyProcess>>,
    output: PtyOutput,
    render_progress: Rc<Cell<RenderProgress>>,
    size: TerminalSize,
    scrollback_lines_max: u16,
    quiescence_timeout: Duration,
    last_action: Option<TerminalAction>,
    last_output_at: Instant,
    // Reused across frames: the ghostty render API is stateful and
    // optimized for repeated updates (dirty-region tracking), so these
    // are created once instead of per extracted state.
    render_state: RenderState<'static>,
    row_iterator: RowIterator<'static>,
    cell_iterator: CellIterator<'static>,
    // Size of the last terminal snapshot, used to allocate the next one
    // up front so encoding writes straight into its final buffer.
    snapshot_capacity: usize,
    // Whether encoding a snapshot has failed yet, to warn only once.
    snapshot_failed: bool,
}

impl TerminalSession {
    #[hotpath::measure]
    fn drain_output(&mut self, quiescence_timeout: Duration) -> bool {
        collect_output(
            &mut self.terminal,
            &self.render_progress,
            quiescence_timeout,
            |timeout| self.output.read_until(timeout),
            Instant::now,
        )
    }

    #[hotpath::measure]
    fn drain_remaining_output(&mut self) {
        let ended = collect_remaining_output(
            &mut self.terminal,
            |timeout| self.output.read_until(timeout),
            Instant::now,
        );
        if !ended {
            log::warn!(
                "the program exited but its terminal was still open after \
                 {DRAIN_DURATION_MAX:?}, so the final state may lack output \
                 from processes it left running"
            );
        }
    }

    #[hotpath::measure]
    fn extract_state(
        &mut self,
        exit_status: Option<ProcessExitStatus>,
    ) -> Result<TerminalState> {
        // Encoded before the render snapshot below borrows the terminal.
        let terminal_snapshot = self.encode_terminal_snapshot();
        let snapshot = self.render_state.update(&self.terminal)?;
        let cursor = cursor_from_libghostty(&self.terminal, &snapshot)?;
        let grid = viewport_grid(
            &snapshot,
            &mut self.row_iterator,
            &mut self.cell_iterator,
            self.size,
        )?;

        let scrollbar = self.terminal.scrollbar()?;
        let scrollback = scrollback_grid(
            &snapshot,
            &mut self.row_iterator,
            &mut self.cell_iterator,
            self.size.columns,
            &scrollbar,
            self.scrollback_lines_max,
        )?;

        Ok(TerminalState {
            timestamp: SystemTime::now(),
            grid,
            scrollback,
            scroll: TerminalScroll {
                above: scrollbar.offset as u32,
                below: (scrollbar.total - scrollbar.offset - scrollbar.len)
                    as u32,
            },
            cursor,
            exit_status,
            last_action: self.last_action.clone(),
            terminal_snapshot,
        })
    }

    #[hotpath::measure]
    fn encode_terminal_snapshot(&mut self) -> Option<Arc<Vec<u8>>> {
        // Encoded into a buffer presized from the previous snapshot, then
        // shared with the trace writer without a further copy.
        let mut buffer = Vec::with_capacity(
            self.snapshot_capacity + self.snapshot_capacity / 8,
        );
        match self.terminal.encode_snapshot(&mut buffer) {
            Ok(()) => {
                self.snapshot_capacity = buffer.len();
                Some(Arc::new(buffer))
            }
            Err(error) if !self.snapshot_failed => {
                self.snapshot_failed = true;
                log::warn!(
                    "failed to encode terminal snapshot: {error} (e.g. an \
                     escape sequence longer than \
                     {SNAPSHOT_CONTINUATION_MAX_BYTES} bytes was unfinished); \
                     the trace has no screen for such states"
                );
                None
            }
            Err(error) => {
                log::debug!("failed to encode terminal snapshot: {error}");
                None
            }
        }
    }
}

impl InterfaceSession for TerminalSession {
    type Action = TerminalAction;
    type ActionTemplate = TerminalActionTemplate;
    type State = TerminalState;

    // Output collection is bounded by DRAIN_DURATION_MAX, including a
    // synchronized redraw whose application never releases its hold.
    const STALL_TIMEOUT: Duration = Duration::MAX;

    fn terminate(&mut self) -> Result<()> {
        self.process.borrow_mut().kill();
        Ok(())
    }

    #[hotpath::measure]
    fn next_event(
        &mut self,
        _timeout: Duration,
    ) -> Option<DriverEvent<TerminalState>> {
        let received = self.drain_output(self.quiescence_timeout);
        // Checked once, after the drain above: the program may have
        // written and exited since its quiet gap. If it has exited, the
        // state includes all it wrote, so read the rest of its output
        // before building the state with this same status.
        let exit_status = match self.process.borrow_mut().exit_status() {
            Ok(status) => status.map(|status| ProcessExitStatus {
                signal: status.signal().map(ToString::to_string),
                code: status.exit_code(),
            }),
            Err(error) => return Some(DriverEvent::Error(Arc::new(error))),
        };
        if exit_status.is_some() {
            self.drain_remaining_output();
        }
        if received {
            self.last_output_at = Instant::now();
        }
        let quiet_duration =
            Instant::now().saturating_duration_since(self.last_output_at);
        if quiet_duration > HANG_QUIET_THRESHOLD {
            let dropped_since_last_output = self
                .process
                .borrow()
                .last_input_dropped()
                .map(|t| t > self.last_output_at)
                .unwrap_or(false);
            if dropped_since_last_output {
                return Some(DriverEvent::Error(Arc::new(anyhow!(
                    "SUT appears hung: no output for {:.1}s and input has been dropped since",
                    quiet_duration.as_secs_f64()
                ))));
            }
        }
        match self.extract_state(exit_status) {
            Ok(state) => Some(DriverEvent::StateChanged(Arc::new(state))),
            Err(error) => Some(DriverEvent::Error(Arc::new(error))),
        }
    }

    #[hotpath::measure]
    fn apply(
        &mut self,
        action: TerminalAction,
        _: Arc<TerminalState>,
    ) -> Result<()> {
        match &action {
            TerminalAction::TypeText { text } => {
                self.process.borrow_mut().write(text.as_bytes());
            }
            TerminalAction::Resize { size } => {
                self.size = *size;
                self.terminal.resize(size.columns, size.rows, 0, 0)?;
                self.process.borrow_mut().resize(*size)?;
            }
            TerminalAction::ScrollUp {} => {
                self.terminal.scroll_viewport(ScrollViewport::Top)?;
            }
            TerminalAction::ScrollDown {} => {
                self.terminal.scroll_viewport(ScrollViewport::Bottom)?;
            }
            TerminalAction::Wait {} => {}
            TerminalAction::Click { row, column } => {
                self.process.borrow_mut().write(
                    &format!(
                        "\x1b[<0;{};{}M\x1b[<0;{};{}m",
                        column + 1,
                        row + 1,
                        column + 1,
                        row + 1,
                    )
                    .into_bytes(),
                );
            }
        }
        self.last_action = Some(action);
        Ok(())
    }

    fn extract_snapshots(
        &mut self,
        state: Arc<TerminalState>,
        _last_action: Option<&TerminalAction>,
    ) -> Result<Vec<Snapshot>> {
        self.extractor.run_extractors(state)
    }

    fn state_timestamp(state: &TerminalState) -> SystemTime {
        state.timestamp
    }
}

/// The cells of the viewport in a render `snapshot` of a terminal of
/// `size`, as the properties see them.
pub(crate) fn viewport_grid<'alloc>(
    snapshot: &GhosttyRenderSnapshot<'alloc, '_>,
    row_iterator: &mut RowIterator<'alloc>,
    cell_iterator: &mut CellIterator<'alloc>,
    size: TerminalSize,
) -> Result<TerminalGrid> {
    snapshot_grid(
        snapshot,
        row_iterator,
        cell_iterator,
        size.columns,
        0..i64::from(size.rows),
    )
}

/// Keeps up to `lines_max` lines of scrollback in `terminal`, which
/// `render_state` captures along with the viewport.
fn keep_scrollback(
    terminal: &mut Terminal<'_, '_>,
    render_state: &mut RenderState<'_>,
    lines_max: u16,
) -> Result<()> {
    // Limit scrollback by lines only: ghostty also has a byte limit, which
    // would otherwise cap it regardless of the line count. `None` would
    // restore ghostty's default byte limit, not lift it.
    terminal
        .set_scrollback_max_bytes(Some(usize::MAX))?
        .set_scrollback_max_lines(Some(usize::from(lines_max)))?;
    // Rows above the viewport, and those below it when it is scrolled up.
    render_state.set_overscan(Overscan {
        above: lines_max,
        below: u16::MAX,
    })?;
    Ok(())
}

/// The most recent `lines_max` rows above the active area in a render
/// `snapshot`, wherever the viewport is, with `scrollbar` taken at the same
/// time. Ghostty prunes whole pages, so it may hold fewer.
fn scrollback_grid<'alloc>(
    snapshot: &GhosttyRenderSnapshot<'alloc, '_>,
    row_iterator: &mut RowIterator<'alloc>,
    cell_iterator: &mut CellIterator<'alloc>,
    columns: u16,
    scrollbar: &Scrollbar,
    lines_max: u16,
) -> Result<TerminalGrid> {
    let history_end = (scrollbar.total - scrollbar.len) as i64;
    let history_start = history_end.saturating_sub(i64::from(lines_max));
    let offset = scrollbar.offset as i64;
    snapshot_grid(
        snapshot,
        row_iterator,
        cell_iterator,
        columns,
        history_start - offset..history_end - offset,
    )
}

/// The rows of a render `snapshot` at positions `keep` relative to the
/// viewport top, as a grid `columns` wide.
fn snapshot_grid<'alloc>(
    snapshot: &GhosttyRenderSnapshot<'alloc, '_>,
    row_iterator: &mut RowIterator<'alloc>,
    cell_iterator: &mut CellIterator<'alloc>,
    columns: u16,
    keep: Range<i64>,
) -> Result<TerminalGrid> {
    // Size for the kept rows that were captured.
    let overscan = snapshot.overscan()?;
    let captured = -i64::from(overscan.above)
        ..i64::from(snapshot.rows()?) + i64::from(overscan.below);
    let kept = keep.start.max(captured.start)..keep.end.min(captured.end);
    let mut cells = Vec::with_capacity(
        usize::from(columns)
            * usize::try_from(kept.end - kept.start).unwrap_or(0),
    );
    let mut row_iter = row_iterator.update(snapshot)?;
    let mut rows = 0;
    while let Some(row) = row_iter.next() {
        // Rows come top to bottom.
        let y = i64::from(row.viewport_y()?);
        if y >= keep.end {
            break;
        }
        if y < keep.start {
            continue;
        }
        rows += 1;
        let mut cell_iter = cell_iterator.update(row)?;
        for (column, raw) in row.cells_raw()?.enumerate() {
            let (wide, tag, codepoint, styled) = raw.get_multi((
                cell::Wide,
                cell::ContentTag,
                cell::Codepoint,
                cell::HasStyling,
            ))?;
            let cluster = tag == CellContentTag::CodepointGrapheme;
            if styled || cluster {
                cell_iter.select(column as u16)?;
            }
            let style = if styled {
                style_from_ghostty(&cell_iter.style()?)
            } else {
                TerminalStyle::default()
            };
            cells.push(match wide {
                // Trailing column of a wide character.
                CellWide::SpacerTail => TerminalCell::Continuation { style },
                // Right-margin placeholder left behind when a wide
                // character does not fit and soft-wraps to the next line;
                // nothing renders here.
                CellWide::SpacerHead => TerminalCell::Empty { style },
                kind => {
                    if codepoint == '\0' {
                        TerminalCell::Empty { style }
                    } else {
                        let contents = if cluster {
                            let length = cell_iter.graphemes_len()? as usize;
                            let mut contents =
                                SmallString::null_with_size(length);
                            cell_iter.graphemes_buf(&mut contents[..])?;
                            contents
                        } else {
                            SmallString::from(&[codepoint][..])
                        };
                        TerminalCell::Occupied {
                            contents,
                            wide: kind == CellWide::Wide,
                            style,
                        }
                    }
                }
            });
        }
    }
    Ok(TerminalGrid::from_cells(
        TerminalSize { columns, rows },
        cells,
    ))
}

fn cursor_from_libghostty(
    terminal: &Terminal<'_, '_>,
    snapshot: &GhosttyRenderSnapshot<'_, '_>,
) -> Result<TerminalCursor> {
    let cursor = snapshot.cursor()?;
    Ok(TerminalCursor {
        position: TerminalCursorPosition {
            column: terminal.cursor_x()?,
            row: terminal.cursor_y()?,
        },
        visible: cursor.visible,
        blinking: cursor.blinking,
        visual_style: terminal_cursor_visual_style_from_libghostty(
            cursor.visual_style,
        ),
        color: snapshot
            .cursor_color()?
            .map_or(TerminalColor::None, |Rgb { r, g, b }| {
                TerminalColor::RGB { r, g, b }
            }),
    })
}

#[hotpath::measure]
fn style_from_ghostty(value: &ghostty_style::Style) -> TerminalStyle {
    let mut result = TerminalStyle {
        foreground_color: color_from_ghostty(&value.fg_color),
        background_color: color_from_ghostty(&value.bg_color),
        underline_color: color_from_ghostty(&value.underline_color),
        underline: match value.underline {
            ghostty_style::Underline::None => TerminalUnderline::None,
            ghostty_style::Underline::Single => TerminalUnderline::Single,
            ghostty_style::Underline::Double => TerminalUnderline::Double,
            ghostty_style::Underline::Curly => TerminalUnderline::Curly,
            ghostty_style::Underline::Dotted => TerminalUnderline::Dotted,
            ghostty_style::Underline::Dashed => TerminalUnderline::Dashed,
            _ => {
                log::warn!("got unknown underline type from ghostty");
                TerminalUnderline::None
            }
        },
        ..TerminalStyle::default()
    };

    result.attributes.set(TerminalAttributes::BOLD, value.bold);
    result
        .attributes
        .set(TerminalAttributes::ITALIC, value.italic);
    result
        .attributes
        .set(TerminalAttributes::BLINK, value.blink);
    result
        .attributes
        .set(TerminalAttributes::INVERSE, value.inverse);
    result
        .attributes
        .set(TerminalAttributes::STRIKETHROUGH, value.strikethrough);
    result.attributes.set(TerminalAttributes::DIM, value.faint);
    result
        .attributes
        .set(TerminalAttributes::INVISIBLE, value.invisible);
    result
        .attributes
        .set(TerminalAttributes::OVERLINE, value.overline);

    result
}

fn color_from_ghostty(value: &ghostty_style::StyleColor) -> TerminalColor {
    match value {
        ghostty_style::StyleColor::None => TerminalColor::None,
        ghostty_style::StyleColor::Palette(PaletteIndex(index)) => {
            TerminalColor::Palette(*index)
        }
        ghostty_style::StyleColor::Rgb(Rgb { r, g, b }) => TerminalColor::RGB {
            r: *r,
            g: *g,
            b: *b,
        },
    }
}

fn terminal_cursor_visual_style_from_libghostty(
    value: GhosttyCursorVisualStyle,
) -> TerminalCursorVisualStyle {
    match value {
        GhosttyCursorVisualStyle::Bar => TerminalCursorVisualStyle::Bar,
        GhosttyCursorVisualStyle::Block => TerminalCursorVisualStyle::Block,
        GhosttyCursorVisualStyle::Underline => {
            TerminalCursorVisualStyle::Underline
        }
        GhosttyCursorVisualStyle::BlockHollow => {
            TerminalCursorVisualStyle::BlockHollow
        }
        _ => TerminalCursorVisualStyle::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use bombadil::model::{Picked, action_key};
    use bombadil::replay::{Recorded, accepting_key};
    use bombadil::specification::generators::CharSetEntry;
    use bombadil::tree::Tree;
    use bytes::Bytes;
    use hegel::TestCase;
    use hegel::generators::{integers, optional, vecs};
    use hegel::tuples;
    use rand::{RngExt, SeedableRng, rngs::StdRng};

    const VARIANT_COUNT: usize = TerminalActionTemplate::VARIANT_COUNT;

    fn range(tc: &TestCase) -> RangeInclusive<u16> {
        let start = tc.draw(integers::<u16>());
        let end = tc.draw(integers().min_value(start));
        start..=end
    }

    fn template(tc: &TestCase, variant: usize) -> TerminalActionTemplate {
        match variant {
            0 => TerminalAction::TypeText {
                text: StringGenerator::Text { length: range(tc) },
            },
            1 => TerminalAction::Resize {
                size: TerminalSize {
                    columns: range(tc),
                    rows: range(tc),
                },
            },
            2 => TerminalAction::Click {
                row: range(tc),
                column: range(tc),
            },
            3 => TerminalAction::ScrollUp {},
            4 => TerminalAction::ScrollDown {},
            _ => TerminalAction::Wait {},
        }
    }

    #[hegel::test]
    fn templates_of_different_variants_have_different_keys(tc: TestCase) {
        let first = tc.draw(integers().max_value(VARIANT_COUNT - 1));
        let offset =
            tc.draw(integers().min_value(1).max_value(VARIANT_COUNT - 1));
        let second = (first + offset) % VARIANT_COUNT;
        let first = template(&tc, first);
        let second = template(&tc, second);
        assert_ne!(
            action_key(&first),
            action_key(&second),
            "{first:?} and {second:?}"
        );
    }

    /// One template per variant plus templates that overlap them,
    /// shuffled: wider ranges, and char sets and texts that accept each
    /// other's output.
    fn templates_with_overlaps(tc: &TestCase) -> Vec<TerminalActionTemplate> {
        let widened = |range: &RangeInclusive<u16>| {
            range.start().saturating_sub(1)..=range.end().saturating_add(1)
        };
        let letters = |last: char| {
            CharSetEntry::Range(
                (u32::from('a')..=u32::from(last)).try_into().unwrap(),
            )
        };
        let mut templates: Vec<TerminalActionTemplate> = (0..VARIANT_COUNT)
            .map(|variant| template(tc, variant))
            .collect();
        let overlapping: Vec<TerminalActionTemplate> = templates
            .iter()
            .flat_map(|template| match template {
                TerminalAction::TypeText { .. } => [
                    // Accepts everything the others generate.
                    StringGenerator::Text {
                        length: 0..=u16::MAX,
                    },
                    StringGenerator::CharSet {
                        entries: vec![letters('c')],
                    },
                    StringGenerator::CharSet {
                        entries: vec![
                            letters('z'),
                            CharSetEntry::Literal("ab".into()),
                        ],
                    },
                ]
                .into_iter()
                .map(|text| TerminalAction::TypeText { text })
                .collect(),
                TerminalAction::Resize { size } => {
                    vec![TerminalAction::Resize {
                        size: TerminalSize {
                            columns: widened(&size.columns),
                            rows: widened(&size.rows),
                        },
                    }]
                }
                TerminalAction::Click { row, column } => {
                    vec![TerminalAction::Click {
                        row: widened(row),
                        column: widened(column),
                    }]
                }
                TerminalAction::ScrollUp {}
                | TerminalAction::ScrollDown {}
                | TerminalAction::Wait {} => {
                    vec![]
                }
            })
            .collect();
        templates.extend(overlapping);
        for last in (1..templates.len()).rev() {
            let other = tc.draw_silent(integers::<usize>().max_value(last));
            templates.swap(last, other);
        }
        tc.note(&format!("templates: {templates:?}"));
        templates
    }

    #[hegel::test]
    fn replayed_action_is_credited_to_the_template_that_generated_it(
        tc: TestCase,
    ) {
        let seed = tc.draw(integers());
        let templates = templates_with_overlaps(&tc);
        let tree = Tree::Branch {
            branches: templates
                .iter()
                .map(|template| {
                    (
                        1,
                        Tree::Leaf {
                            value: template.clone(),
                        },
                    )
                })
                .collect(),
        };
        let leaves = tree.leaves();
        for template in &templates {
            let picked =
                Picked::generate(template, &mut StdRng::seed_from_u64(seed));
            // What a trace would hold for this step.
            let recorded = Recorded {
                action: picked.action,
                template: Some(picked.template),
                waited: None,
            };
            assert_eq!(
                accepting_key(&leaves, &recorded),
                Some(action_key(template)),
                "{recorded:?} generated by {template:?}"
            );
        }
    }

    fn range_within(
        tc: &TestCase,
        outer: &RangeInclusive<u16>,
    ) -> RangeInclusive<u16> {
        let bounds =
            || integers().min_value(*outer.start()).max_value(*outer.end());
        let start = tc.draw(bounds());
        let end = tc.draw(bounds().min_value(start));
        start..=end
    }

    fn narrowed(
        tc: &TestCase,
        template: &TerminalActionTemplate,
    ) -> TerminalActionTemplate {
        match template {
            TerminalAction::TypeText {
                text: StringGenerator::Text { length },
            } => TerminalAction::TypeText {
                text: StringGenerator::Text {
                    length: range_within(tc, length),
                },
            },
            TerminalAction::Resize { size } => TerminalAction::Resize {
                size: TerminalSize {
                    columns: range_within(tc, &size.columns),
                    rows: range_within(tc, &size.rows),
                },
            },
            TerminalAction::Click { row, column } => TerminalAction::Click {
                row: range_within(tc, row),
                column: range_within(tc, column),
            },
            other => other.clone(),
        }
    }

    #[hegel::test]
    fn templates_contain_their_narrowings(tc: TestCase) {
        let variant = tc.draw(integers().max_value(VARIANT_COUNT - 1));
        let template = template(&tc, variant);
        let narrowed = narrowed(&tc, &template);
        assert!(
            template.contains(&narrowed),
            "{template:?} does not contain {narrowed:?}"
        );
    }

    #[hegel::test]
    fn templates_accept_the_actions_of_the_templates_they_contain(
        tc: TestCase,
    ) {
        let first = tc.draw(integers().max_value(VARIANT_COUNT - 1));
        let containing = template(&tc, first);
        let contained = if tc.draw(hegel::generators::booleans()) {
            narrowed(&tc, &containing)
        } else {
            let second = tc.draw(integers().max_value(VARIANT_COUNT - 1));
            template(&tc, second)
        };
        let seed = tc.draw(integers::<u64>());
        if containing.contains(&contained) {
            let mut rng =
                <rand::rngs::StdRng as rand::SeedableRng>::seed_from_u64(seed);
            let action = contained.generate(&mut rng);
            assert!(
                containing.accepts(&action),
                "{containing:?} contains {contained:?}, action {action:?}"
            );
        }
    }

    /// Keys are recorded in traces, so a change here invalidates them.
    #[test]
    fn action_keys_are_pinned() {
        let templates: [TerminalActionTemplate; VARIANT_COUNT] = [
            TerminalAction::TypeText {
                text: StringGenerator::Text { length: 1..=8 },
            },
            TerminalAction::Resize {
                size: TerminalSize {
                    columns: 40..=120,
                    rows: 10..=50,
                },
            },
            TerminalAction::Click {
                row: 0..=23,
                column: 0..=79,
            },
            TerminalAction::ScrollUp {},
            TerminalAction::ScrollDown {},
            TerminalAction::Wait {},
        ];
        assert_eq!(
            templates.map(|template| action_key(&template).to_string()),
            [
                "9432d62189972886",
                "92827768b588b6a2",
                "d660c22cb5624b1e",
                "85945a0874e9846a",
                "e809786b3eb1b325",
                "7a8f94b3770568cd",
            ]
        );
    }

    /// A line of letters and wide characters at most `columns` wide.
    fn line(rng: &mut StdRng, columns: u16) -> String {
        let mut width = rng.random_range(0..=columns);
        let mut line = String::new();
        while width > 0 {
            if width >= 2 && rng.random_bool(0.2) {
                line.push('界');
                width -= 2;
            } else {
                line.push(rng.random_range('a'..='z'));
                width -= 1;
            }
        }
        line
    }

    /// The scrollback is the most recent lines that scrolled off the
    /// screen, in order, wherever the viewport is: as many of those ghostty
    /// keeps as the limit allows.
    #[hegel::test(test_cases = 50)]
    fn scrollback_is_the_most_recent_history_up_to_the_limit(tc: TestCase) {
        let columns = tc.draw(integers::<u16>().min_value(2).max_value(40));
        let rows = tc.draw(integers::<u16>().min_value(1).max_value(10));
        let lines_max = tc.draw(integers::<u16>().max_value(1000));
        let count = tc.draw(integers::<usize>().max_value(3000));
        let scroll = tc.draw(optional(integers::<usize>().max_value(count)));
        let mut rng = StdRng::seed_from_u64(tc.draw(integers()));
        let lines: Vec<String> =
            (0..count).map(|_| line(&mut rng, columns)).collect();

        let mut terminal = Terminal::new(columns, rows).unwrap();
        let mut render_state = RenderState::new().unwrap();
        keep_scrollback(&mut terminal, &mut render_state, lines_max).unwrap();
        for line in &lines {
            terminal.vt_write(line.as_bytes());
            terminal.vt_write(b"\r\n");
        }
        terminal
            .scroll_viewport(match scroll {
                Some(row) => ScrollViewport::Row(row),
                None => ScrollViewport::Bottom,
            })
            .unwrap();
        let snapshot = render_state.update(&terminal).unwrap();
        let scrollbar = terminal.scrollbar().unwrap();
        let scrollback = scrollback_grid(
            &snapshot,
            &mut RowIterator::new().unwrap(),
            &mut CellIterator::new().unwrap(),
            columns,
            &scrollbar,
            lines_max,
        )
        .unwrap();
        let scrollback: Vec<String> = (0..scrollback.size.rows)
            .map(|row| {
                crate::js::row_text(&scrollback, row).trim_end().to_string()
            })
            .collect();

        // The lines above the screen, whose last row is the empty one the
        // cursor ended on.
        let history = (count + 1).saturating_sub(usize::from(rows));
        let kept = (scrollbar.total - scrollbar.len) as usize;
        // Ghostty only prunes history beyond the limit.
        if history <= usize::from(lines_max) {
            assert_eq!(kept, history);
        }
        assert_eq!(scrollback.len(), kept.min(usize::from(lines_max)));
        assert_eq!(scrollback, lines[history - scrollback.len()..history]);
    }

    /// Scrollback is not also capped by ghostty's default byte limit, which
    /// keeps under a thousand rows of 100 columns.
    #[test]
    fn scrollback_is_not_capped_by_bytes() {
        let mut terminal = Terminal::new(100, 2).unwrap();
        let mut render_state = RenderState::new().unwrap();
        keep_scrollback(&mut terminal, &mut render_state, 1500).unwrap();
        for line in 1..=1200 {
            terminal.vt_write(format!("{line}\r\n").as_bytes());
        }
        let scrollbar = terminal.scrollbar().unwrap();
        assert_eq!(scrollbar.total - scrollbar.len, 1199);
    }

    /// A stream with scheduled chunks and a monotonic virtual clock.
    /// A read delivers the next due chunk or advances to its timeout.
    struct TimedOutput {
        now: Rc<Cell<Instant>>,
        chunks: VecDeque<(Instant, ReadResult)>,
    }

    impl TimedOutput {
        fn new(chunks: &[(u64, &'static [u8])]) -> Self {
            let start = Instant::now();
            Self {
                now: Rc::new(Cell::new(start)),
                chunks: chunks
                    .iter()
                    .map(|(millis, bytes)| {
                        (
                            start + Duration::from_millis(*millis),
                            ReadResult::Chunk(Bytes::from_static(bytes)),
                        )
                    })
                    .collect(),
            }
        }

        fn read(&mut self, timeout: Duration) -> ReadResult {
            let until = self.now.get() + timeout;
            if self.chunks.front().is_some_and(|(at, _)| *at <= until) {
                let (at, result) = self.chunks.pop_front().unwrap();
                self.now.set(at);
                result
            } else {
                self.now.set(until);
                ReadResult::Empty
            }
        }
    }

    fn screen(terminal: &Terminal<'_, '_>) -> String {
        let mut render = RenderState::new().unwrap();
        let snapshot = render.update(terminal).unwrap();
        let grid = viewport_grid(
            &snapshot,
            &mut RowIterator::new().unwrap(),
            &mut CellIterator::new().unwrap(),
            TerminalSize {
                columns: 10,
                rows: 2,
            },
        )
        .unwrap();
        crate::js::row_text(&grid, 0).trim_end().to_string()
    }

    #[test]
    fn redraw_sampling() {
        for (chunks, expected, elapsed) in [
            // Ordinary output still waits for the quiet gap.
            (&[(0, b"PLAIN".as_slice()), (20, b"LATE")][..], "PLAIN", 5),
            // A completed redraw is sampled before later output, without
            // paying the quiet gap.
            (
                &[
                    (0, b"\x1b[?2026hFRAME\x1b[?2026l".as_slice()),
                    (1, b"\rLATER"),
                ][..],
                "FRAME",
                0,
            ),
            // The opening and closing sequences span chunks; the pause
            // inside the hold is longer than the five-millisecond gap.
            (
                &[
                    (0, b"\x1b[?20".as_slice()),
                    (1, b"26hPART"),
                    (20, b"\rFINAL\x1b[?202"),
                    (30, b"6l"),
                ][..],
                "FINAL",
                30,
            ),
            // One exact chunk ends a frame and opens the next redraw.
            (
                &[
                    (
                        0,
                        b"\x1b[?2026hFIRST\x1b[?2026l\x1b[?2026h\rPART"
                            .as_slice(),
                    ),
                    (20, b"\rFINAL\x1b[?2026l"),
                ][..],
                "FINAL",
                20,
            ),
            // A hold that is never released expires at the collection
            // deadline, not at the quiet gap or an unbounded wait.
            (&[(0, b"\x1b[?2026hSTUCK".as_slice())][..], "STUCK", 1000),
        ] {
            let mut terminal = Terminal::new(10, 2).unwrap();
            let progress = RenderProgress::track(&mut terminal).unwrap();
            let mut output = TimedOutput::new(chunks);
            let now = output.now.clone();
            let start = now.get();
            assert!(collect_output(
                &mut terminal,
                &progress,
                Duration::from_millis(5),
                |timeout| output.read(timeout),
                || now.get(),
            ));
            assert_eq!(screen(&terminal), expected);
            assert_eq!(now.get() - start, Duration::from_millis(elapsed));
        }
    }

    /// After exit, all output up to EOF is read, whatever the gaps between
    /// chunks, unless EOF comes after the deadline: then exactly the
    /// output up to the deadline is read.
    #[hegel::test]
    fn remaining_output_is_read_to_eof_or_deadline(tc: TestCase) {
        let deadline = DRAIN_DURATION_MAX.as_millis() as u64;
        let chunks: Vec<(u64, Vec<u8>)> = tc.draw(vecs(tuples!(
            integers::<u64>().max_value(400),
            vecs(integers::<u8>()).min_size(1).max_size(16),
        )));
        let end_gap = tc.draw(optional(integers::<u64>().max_value(400)));

        // Chunks arrive at the cumulative sums of their gaps, then EOF.
        let start = Instant::now();
        let mut at = 0;
        let mut schedule = VecDeque::new();
        for (gap, bytes) in &chunks {
            at += gap;
            schedule.push_back((
                start + Duration::from_millis(at),
                ReadResult::Chunk(Bytes::from(bytes.clone())),
            ));
        }
        let end = end_gap.map(|gap| at + gap);
        if let Some(end) = end {
            schedule.push_back((
                start + Duration::from_millis(end),
                ReadResult::Ended,
            ));
        }
        let mut output = TimedOutput {
            now: Rc::new(Cell::new(start)),
            chunks: schedule,
        };
        let now = output.now.clone();

        let mut terminal = Terminal::new(10, 2).unwrap();
        let ended = collect_remaining_output(
            &mut terminal,
            |timeout| output.read(timeout),
            || now.get(),
        );

        let ended_in_time = end.is_some_and(|end| end <= deadline);
        assert_eq!(ended, ended_in_time);
        let stop = if ended_in_time {
            end.unwrap()
        } else {
            deadline
        };
        assert_eq!(now.get() - start, Duration::from_millis(stop));

        // The chunks that came in time, written straight to a terminal.
        let mut expected = Terminal::new(10, 2).unwrap();
        let mut at = 0;
        for (gap, bytes) in &chunks {
            at += gap;
            if at <= stop {
                expected.vt_write(bytes);
            }
        }
        assert_eq!(full_screen(&terminal), full_screen(&expected));
    }

    fn full_screen(terminal: &Terminal<'_, '_>) -> TerminalGrid {
        let mut render = RenderState::new().unwrap();
        let snapshot = render.update(terminal).unwrap();
        viewport_grid(
            &snapshot,
            &mut RowIterator::new().unwrap(),
            &mut CellIterator::new().unwrap(),
            TerminalSize {
                columns: 10,
                rows: 2,
            },
        )
        .unwrap()
    }

    #[test]
    fn redraw_completion_does_not_leak_into_next_state() {
        let mut terminal = Terminal::new(10, 2).unwrap();
        let progress = RenderProgress::track(&mut terminal).unwrap();
        let mut output = TimedOutput::new(&[
            (0, b"\x1b[?2026hFIRST\x1b[?2026l"),
            (1, b"\rSECOND"),
            (3, b"!"),
        ]);
        let now = output.now.clone();
        for expected in ["FIRST", "SECOND!"] {
            collect_output(
                &mut terminal,
                &progress,
                Duration::from_millis(5),
                |timeout| output.read(timeout),
                || now.get(),
            );
            assert_eq!(screen(&terminal), expected);
        }
    }

    #[test]
    fn continuous_output_does_not_extend_deadline() {
        let mut terminal = Terminal::new(10, 2).unwrap();
        let progress = RenderProgress::track(&mut terminal).unwrap();
        let chunks: Vec<_> =
            (0..300).map(|i| (i * 4, b"x".as_slice())).collect();
        let mut output = TimedOutput::new(&chunks);
        let now = output.now.clone();
        let start = now.get();
        collect_output(
            &mut terminal,
            &progress,
            Duration::from_millis(5),
            |timeout| output.read(timeout),
            || now.get(),
        );
        assert_eq!(now.get() - start, Duration::from_secs(1));
        assert!(!output.chunks.is_empty());
    }
}
