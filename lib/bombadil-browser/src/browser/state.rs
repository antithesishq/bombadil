use crate::instrumentation::js::{
    EDGES_CURRENT, EDGES_PREVIOUS, HITS, HITS_CACHE, NAMESPACE,
};
use anyhow::{Context, Result, anyhow};
use bombadil::driver::RunState;
use bombadil_schema::Time;
use cdp_protocol::cdp::browser_protocol::target::SessionId;
use cdp_protocol::cdp::js_protocol::runtime;
use cdp_protocol::cdp::{
    browser_protocol::{
        css, headless_experimental,
        page::{self, CaptureScreenshotFormat},
        performance,
    },
    js_protocol::debugger::CallFrameId,
};
use const_format::formatcp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json as json;
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;
use url::Url;

use crate::browser::evaluation::{
    evaluate_function_call_in_debugger, evaluate_script_in_debugger,
    parse_expression_response, request_expression_in_debugger,
};

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Generation(u64);

impl Generation {
    pub fn next(self) -> Self {
        Generation(self.0 + 1)
    }
}

impl std::fmt::Display for Generation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug)]
pub struct BrowserState {
    connection: cdp::Connection,
    session_id: SessionId,
    call_frame_id: CallFrameId,

    pub generation: Generation,
    pub timestamp: SystemTime,
    pub url: Url,
    pub title: String,
    pub content_type: String,
    pub console_entries: ConsoleEntries,
    pub navigation_history: NavigationHistory,
    pub exceptions: Vec<Exception>,
    pub coverage: Coverage,
    pub screenshot: Arc<PendingScreenshot>,
    pub resources: Resources,
    pub media_queries: Vec<MediaQuery>,
    pub hashes: BTreeMap<String, u64>,
}

impl RunState for BrowserState {
    fn timestamp(&self) -> bombadil_schema::Time {
        Time::from_system_time(self.timestamp)
    }

    fn hashes(&self) -> &BTreeMap<String, u64> {
        &self.hashes
    }
}

pub type EdgeIndex = u32;
pub type EdgeBucket = u8;

#[derive(Clone, Debug)]
pub struct Coverage {
    pub edges_new: Vec<(EdgeIndex, EdgeBucket)>,
    /// IDs of the blocks run since the previous capture (sorted).
    pub branches: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NavigationHistory {
    pub back: Vec<NavigationEntry>,
    pub current: NavigationEntry,
    pub forward: Vec<NavigationEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NavigationEntry {
    pub id: u32,
    pub title: String,
    pub url: Url,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Exception {
    pub exception_id: u32,
    pub timestamp: Option<Time>,
    pub text: String,
    pub line: u32,
    pub column: u32,
    pub url: Option<String>,
    pub remote_object: Option<ExceptionRemoteObject>,
    pub stacktrace: Option<Vec<CallFrame>>,
}

impl Exception {
    pub fn from_exception_details(
        exception_details: runtime::ExceptionDetails,
        timestamp: Option<Time>,
    ) -> Self {
        Exception {
            exception_id: exception_details.exception_id as u32,
            timestamp,
            text: exception_details.text.clone(),
            line: exception_details.line_number as u32,
            column: exception_details.column_number as u32,
            url: exception_details.url.clone(),
            remote_object: exception_details.exception.as_ref().map(|obj| {
                ExceptionRemoteObject {
                    type_name: format!("{:?}", obj.r#type),
                    subtype: obj.subtype.as_ref().map(|st| format!("{:?}", st)),
                    class_name: obj.class_name.clone(),
                    description: obj.description.clone(),
                    value: obj.value.clone(),
                }
            }),
            stacktrace: exception_details.stack_trace.as_ref().map(
                |stack_trace| {
                    stack_trace
                        .call_frames
                        .iter()
                        .map(|frame| CallFrame {
                            name: frame.function_name.clone(),
                            line: frame.line_number as u32,
                            column: frame.column_number as u32,
                            url: frame.url.clone(),
                        })
                        .collect()
                },
            ),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExceptionRemoteObject {
    pub type_name: String,
    pub subtype: Option<String>,
    pub class_name: Option<String>,
    pub description: Option<String>,
    pub value: Option<json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallFrame {
    pub name: String,
    pub line: u32,
    pub column: u32,
    pub url: String,
}

/// How many frames we keep of one entry's stack.
pub const CONSOLE_STACK_FRAMES_MAX: usize = 32;
/// How many frames we keep in one state for each level. Entries logged after
/// that are kept without their stack. Otherwise a page that logs errors in a
/// loop would make every state huge.
pub const CONSOLE_STACK_FRAMES_STATE_MAX: usize = 256;

#[derive(Clone, Debug)]
pub struct ConsoleEntry {
    pub timestamp: Time,
    pub level: ConsoleEntryLevel,
    pub args: Vec<json::Value>,
    pub stack_trace: Option<Arc<[CallFrame]>>,
}

impl ConsoleEntry {
    pub fn to_json(&self) -> json::Value {
        json::json!({
            "timestamp": self.timestamp,
            "level": self.level.as_str(),
            "args": self.args,
            "stackTrace": self.stack_trace.as_deref(),
        })
    }
}

pub fn console_stack_trace(
    stack_trace: runtime::StackTrace,
) -> Arc<[CallFrame]> {
    stack_trace
        .call_frames
        .into_iter()
        .take(CONSOLE_STACK_FRAMES_MAX)
        .map(|frame| CallFrame {
            name: frame.function_name,
            line: frame.line_number as u32,
            column: frame.column_number as u32,
            url: frame.url,
        })
        .collect()
}

#[derive(Clone, Debug, Default)]
pub struct ConsoleEntries {
    entries: Vec<ConsoleEntry>,
    // Frames kept so far, one count per level.
    stack_frames: [usize; 2],
}

impl ConsoleEntries {
    pub fn push(&mut self, mut entry: ConsoleEntry) {
        if let Some(stack_trace) = &entry.stack_trace {
            let stack_frames = &mut self.stack_frames[entry.level as usize];
            let total = *stack_frames + stack_trace.len();
            if total > CONSOLE_STACK_FRAMES_STATE_MAX {
                entry.stack_trace = None;
            } else {
                *stack_frames = total;
            }
        }
        self.entries.push(entry);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.stack_frames = [0; 2];
    }
}

impl std::ops::Deref for ConsoleEntries {
    type Target = [ConsoleEntry];
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConsoleEntryLevel {
    Warning,
    Error,
}

impl ConsoleEntryLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            ConsoleEntryLevel::Warning => "warning",
            ConsoleEntryLevel::Error => "error",
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub enum ScreenshotFormat {
    Png,
    Jpeg,
}

impl ScreenshotFormat {
    pub fn extension(&self) -> &str {
        match self {
            ScreenshotFormat::Png => "png",
            ScreenshotFormat::Jpeg => "jpeg",
        }
    }
}

impl From<ScreenshotFormat> for CaptureScreenshotFormat {
    fn from(val: ScreenshotFormat) -> Self {
        match val {
            ScreenshotFormat::Png => CaptureScreenshotFormat::Png,
            ScreenshotFormat::Jpeg => CaptureScreenshotFormat::Jpeg,
        }
    }
}

impl From<ScreenshotFormat> for headless_experimental::ScreenshotParamsFormat {
    fn from(val: ScreenshotFormat) -> Self {
        match val {
            ScreenshotFormat::Jpeg => Self::Jpeg,
            ScreenshotFormat::Png => Self::Png,
        }
    }
}

impl From<ScreenshotFormat> for page::StartScreencastFormat {
    fn from(val: ScreenshotFormat) -> page::StartScreencastFormat {
        match val {
            ScreenshotFormat::Jpeg => page::StartScreencastFormat::Jpeg,
            ScreenshotFormat::Png => page::StartScreencastFormat::Png,
        }
    }
}

#[derive(Clone)]
pub struct Screenshot {
    pub format: ScreenshotFormat,
    /// Shared rather than copied when handed to the trace writer.
    pub data: std::sync::Arc<Vec<u8>>,
}

impl std::fmt::Debug for Screenshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screenshot")
            .field("format", &self.format)
            .field("data", &format_args!("[{} bytes]", self.data.len()))
            .finish()
    }
}

type ScreenshotCapture = Box<dyn FnOnce() -> Result<Screenshot> + Send>;

#[derive(Debug)]
pub enum PendingScreenshot {
    Ready(Screenshot),
    Capturing(LazyLock<Result<Screenshot>, ScreenshotCapture>),
}

impl PendingScreenshot {
    pub fn capturing(
        capture: impl FnOnce() -> Result<Screenshot> + Send + 'static,
    ) -> Self {
        PendingScreenshot::Capturing(LazyLock::new(Box::new(capture)))
    }

    pub fn get(&self) -> Result<&Screenshot> {
        match self {
            PendingScreenshot::Ready(screenshot) => Ok(screenshot),
            PendingScreenshot::Capturing(capture) => LazyLock::force(capture)
                .as_ref()
                .map_err(|error| anyhow!("capturing screenshot: {error:#}")),
        }
    }

    pub fn wait(&self) -> Result<()> {
        self.get().map(|_| ())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Resources {
    pub js_heap_used: u64,
    pub js_heap_total: u64,
    pub dom_nodes: u64,
    pub documents: u64,
    pub js_event_listeners: u64,
    pub layout_objects: u64,
    pub timestamp: f64,
    pub thread_time: f64,
    pub task_duration: f64,
    pub script_duration: f64,
}

impl Resources {
    pub fn from_metrics(metrics: &[performance::Metric]) -> Self {
        let get = |name: &str| -> f64 {
            metrics
                .iter()
                .rev()
                .find(|m| m.name == name)
                .map_or(0.0, |m| m.value)
        };
        Self {
            js_heap_used: get("JSHeapUsedSize") as u64,
            js_heap_total: get("JSHeapTotalSize") as u64,
            dom_nodes: get("Nodes") as u64,
            documents: get("Documents") as u64,
            js_event_listeners: get("JSEventListeners") as u64,
            layout_objects: get("LayoutObjects") as u64,
            timestamp: get("Timestamp"),
            thread_time: get("ThreadTime"),
            task_duration: get("TaskDuration"),
            script_duration: get("ScriptDuration"),
        }
    }

    /// Main-thread CPU utilization between two snapshots, as 0.0–1.0.
    pub fn cpu_utilization(&self, previous: &Resources) -> f64 {
        let wall = self.timestamp - previous.timestamp;
        if wall <= 0.0 {
            return 0.0;
        }
        let cpu = self.thread_time - previous.thread_time;
        (cpu / wall).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaQuery {
    pub text: String,
    pub active: bool,
    pub expressions: Vec<MediaExpression>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaExpression {
    pub feature: String,
    pub value: f64,
    pub unit: String,
    pub pixels: Option<f64>,
}

impl MediaQuery {
    /// One entry per distinct query text, sorted by text.
    pub fn from_medias(medias: Vec<css::CssMedia>) -> Vec<Self> {
        let mut queries: Vec<Self> = medias
            .into_iter()
            .filter(|media| !media.text.is_empty())
            .map(|media| {
                let mut active = false;
                let mut expressions = Vec::new();
                for query in media.media_list.into_iter().flatten() {
                    active |= query.active;
                    expressions.extend(query.expressions.into_iter().map(
                        |expression| MediaExpression {
                            feature: expression.feature,
                            value: expression.value,
                            unit: expression.unit,
                            pixels: expression.computed_length,
                        },
                    ));
                }
                MediaQuery {
                    text: media.text,
                    active,
                    expressions,
                }
            })
            .collect();
        queries.sort_unstable_by(|a, b| a.text.cmp(&b.text));
        queries.dedup_by(|duplicate, kept| {
            let same = duplicate.text == kept.text;
            kept.active |= same && duplicate.active;
            same
        });
        queries
    }
}

#[derive(Deserialize)]
struct RuntimeStateSnapshot {
    url: String,
    title: String,
    content_type: String,
    edges_new: Vec<(EdgeIndex, EdgeBucket)>,
    branches: Vec<u32>,
}

impl BrowserState {
    #[hotpath::measure]
    pub(crate) fn current(
        connection: &cdp::Connection,
        session_id: &SessionId,
        call_frame_id: &CallFrameId,
        console_entries: ConsoleEntries,
        exceptions: Vec<Exception>,
        screenshot: Arc<PendingScreenshot>,
        generation: Generation,
    ) -> Result<Self> {
        log::trace!("BrowserState::current: requesting CDP state");
        let runtime_state = request_expression_in_debugger(
            connection,
            session_id,
            call_frame_id,
            formatcp!(
                "
                (() => {{
                    const snapshot = (edgesNew, branches) => ({{
                        url: window.location.href,
                        title: document.title,
                        content_type: document.contentType,
                        edges_new: edgesNew,
                        branches,
                    }});
                    const coverage = window.{NAMESPACE};
                    if (!coverage) return snapshot([], []);

                    const branches = Array.from(coverage.{HITS});
                    coverage.{HITS}.clear();
                    coverage.{HITS_CACHE}.fill(-1);

                    // Bucket current hits into [1,8], similar to AFL.
                    function bucket(hits) {{
                        if (hits <= 3) return hits;
                        let msb = 0;
                        let n = hits;
                        while (n > 0) {{
                            n = n >> 1;
                            msb++;
                        }}
                        return Math.min(msb + 1, 8);
                    }}

                    const differences = [];
                    for (let edge = 0; edge < coverage.{EDGES_CURRENT}.length; edge++) {{
                        const current = bucket(coverage.{EDGES_CURRENT}[edge]);
                        coverage.{EDGES_CURRENT}[edge] = current;

                        if (current !== coverage.{EDGES_PREVIOUS}[edge]) {{
                            differences.push([edge, current]);
                        }}
                    }}

                    // Reuse the previous buffer for the next capture.
                    const reusable = coverage.{EDGES_PREVIOUS};
                    coverage.{EDGES_PREVIOUS} = coverage.{EDGES_CURRENT};
                    reusable.fill(0);
                    coverage.{EDGES_CURRENT} = reusable;

                    return snapshot(differences, branches);
                }})()
                "
            ),
        ).context("requesting capture runtime state")?;
        let navigation_history = connection
            .request(page::GetNavigationHistoryParams {}, Some(session_id))
            .context("requesting capture navigation history")?;
        let media_queries = connection
            .request(css::GetMediaQueriesParams {}, Some(session_id))
            .context("requesting capture media queries")?;

        // Navigation history is independent of runtime evaluation. Metrics must
        // follow the coverage and transition-hash work in the runtime snapshot.
        let runtime_state: RuntimeStateSnapshot = parse_expression_response(
            runtime_state
                .wait()
                .context("evaluating capture runtime state")?,
        )
        .context("parsing capture runtime state")?;
        let navigation_history_result = navigation_history
            .wait()
            .context("reading capture navigation history")?;
        let media_queries_result = media_queries
            .wait()
            .context("reading capture media queries")?;
        let performance_metrics_result = connection
            .send(performance::GetMetricsParams {}, Some(session_id))
            .context("reading capture performance metrics")?;

        let url = Url::parse(&runtime_state.url)?;

        let index = navigation_history_result.current_index as usize;
        let mut navigation_entries = navigation_history_result
            .entries
            .into_iter()
            .map(|entry| NavigationEntry {
                id: entry.id as u32,
                title: entry.title,
                url: Url::parse(&entry.url)
                    .expect("url from getNavigationHistory doesn't parse"),
            });
        let is_real_entry =
            |entry: &NavigationEntry| entry.url.as_str() != "about:blank";
        let back = navigation_entries
            .by_ref()
            .take(index)
            .filter(is_real_entry)
            .collect();
        let current = navigation_entries
            .next()
            .expect("current navigation entry missing from history");
        let forward = navigation_entries.filter(is_real_entry).collect();
        let navigation_history = NavigationHistory {
            back,
            current,
            forward,
        };

        let resources =
            Resources::from_metrics(&performance_metrics_result.metrics);

        log::trace!("BrowserState::current: done");
        Ok(BrowserState {
            generation,
            timestamp: SystemTime::now(),
            connection: connection.clone(),
            session_id: session_id.clone(),
            call_frame_id: call_frame_id.clone(),
            url,
            title: runtime_state.title,
            content_type: runtime_state.content_type,
            console_entries,
            navigation_history,
            exceptions,
            coverage: Coverage {
                edges_new: runtime_state.edges_new,
                branches: {
                    let mut branches = runtime_state.branches;
                    branches.sort_unstable();
                    branches
                },
            },
            screenshot,
            resources,
            media_queries: MediaQuery::from_medias(media_queries_result.medias),
            hashes: BTreeMap::new(),
        })
    }

    pub fn evaluate_script(&self, script: impl Into<String>) -> Result<()> {
        evaluate_script_in_debugger(
            &self.connection,
            &self.session_id,
            &self.call_frame_id,
            script,
        )
    }

    pub fn evaluate_function_call<Output: DeserializeOwned>(
        &self,
        function_expression: impl Into<String>,
        arguments: Vec<json::Value>,
    ) -> Result<Output> {
        evaluate_function_call_in_debugger(
            &self.connection,
            &self.session_id,
            &self.call_frame_id,
            function_expression,
            arguments,
        )
    }
}

#[cfg(test)]
mod tests {
    use hegel::TestCase;
    use hegel::generators::{Generator, booleans, integers, text, vecs};

    use super::*;

    #[hegel::composite]
    fn levels(tc: &TestCase) -> ConsoleEntryLevel {
        if tc.draw(booleans()) {
            ConsoleEntryLevel::Error
        } else {
            ConsoleEntryLevel::Warning
        }
    }

    #[hegel::composite]
    fn cdp_call_frames(tc: &TestCase) -> runtime::CallFrame {
        runtime::CallFrame {
            function_name: tc.draw(text().max_size(8)),
            script_id: runtime::ScriptId::from("1".to_string()),
            url: tc.draw(text().max_size(8)),
            line_number: tc.draw(integers::<u32>()) as i64,
            column_number: tc.draw(integers::<u32>()) as i64,
        }
    }

    fn frames_json(frames: &[runtime::CallFrame]) -> json::Value {
        frames
            .iter()
            .map(|frame| {
                json::json!({
                    "name": frame.function_name,
                    "line": frame.line_number,
                    "column": frame.column_number,
                    "url": frame.url,
                })
            })
            .collect()
    }

    fn entry(
        level: ConsoleEntryLevel,
        frames_count: Option<usize>,
    ) -> ConsoleEntry {
        ConsoleEntry {
            timestamp: Time::from_micros(0),
            level,
            args: vec![],
            stack_trace: frames_count.map(|count| {
                (0..count)
                    .map(|line| CallFrame {
                        name: String::new(),
                        line: line as u32,
                        column: 0,
                        url: String::new(),
                    })
                    .collect()
            }),
        }
    }

    #[hegel::test]
    fn console_stack_trace_is_the_innermost_frames(tc: TestCase) {
        let frames = tc.draw(
            vecs(cdp_call_frames())
                .max_size(CONSOLE_STACK_FRAMES_MAX + 8)
                .print_as_debug(),
        );
        let kept =
            console_stack_trace(runtime::StackTrace::new(frames.clone()));

        let kept_count = frames.len().min(CONSOLE_STACK_FRAMES_MAX);
        assert_eq!(
            json::to_value(&*kept).unwrap(),
            frames_json(&frames[..kept_count])
        );
    }

    #[hegel::test]
    fn exception_json_has_the_timestamp_in_microseconds(tc: TestCase) {
        let micros = tc.draw(integers::<u64>().max_value(1 << 53));
        let timestamp = tc.draw(booleans()).then_some(micros);
        let exception = Exception {
            exception_id: 0,
            timestamp: timestamp.map(Time::from_micros),
            text: tc.draw(text()),
            line: 0,
            column: 0,
            url: None,
            remote_object: None,
            stacktrace: None,
        };
        let json = json::to_value(&exception).unwrap();
        assert_eq!(json["timestamp"], json::json!(timestamp));
    }

    #[hegel::test]
    fn console_entry_json_is_the_specification_shape(tc: TestCase) {
        let micros = tc.draw(integers::<u64>().max_value(1 << 53));
        let level = tc.draw(levels().print_as_debug());
        let args: Vec<json::Value> = tc
            .draw(vecs(text()).max_size(3))
            .into_iter()
            .map(json::Value::String)
            .collect();
        let frames = if tc.draw(booleans()) {
            Some(tc.draw(vecs(cdp_call_frames()).max_size(3).print_as_debug()))
        } else {
            None
        };
        let entry = ConsoleEntry {
            timestamp: Time::from_micros(micros),
            level,
            args: args.clone(),
            stack_trace: frames.clone().map(|frames| {
                console_stack_trace(runtime::StackTrace::new(frames))
            }),
        };

        assert_eq!(
            entry.to_json(),
            json::json!({
                "timestamp": micros,
                "level": level.as_str(),
                "args": args,
                "stackTrace": frames.as_deref().map(frames_json),
            })
        );
    }

    #[hegel::test]
    fn console_entries_keep_few_stack_frames(tc: TestCase) {
        let mut entries = ConsoleEntries::default();
        let pushes = tc.draw(integers::<usize>().max_value(64));
        for _ in 0..pushes {
            let level = tc.draw(levels().print_as_debug());
            let frames_count = tc
                .draw(integers::<usize>().max_value(CONSOLE_STACK_FRAMES_MAX));
            entries.push(entry(level, Some(frames_count)));
        }

        assert_eq!(entries.len(), pushes);
        for level in [ConsoleEntryLevel::Error, ConsoleEntryLevel::Warning] {
            let frames: usize = entries
                .iter()
                .filter(|entry| entry.level == level)
                .filter_map(|entry| entry.stack_trace.as_ref())
                .map(|stack_trace| stack_trace.len())
                .sum();
            assert!(frames <= CONSOLE_STACK_FRAMES_STATE_MAX);
        }
    }
}
