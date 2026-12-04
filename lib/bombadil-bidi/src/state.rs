use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use bidi::Connection;
use bidi::protocol::{browsing_context, cdp, script};
use bombadil::driver::RunState;
use bombadil_browser::browser::screenshots::{
    SCREENSHOT_FORMAT, SCREENSHOT_QUALITY,
};
use bombadil_browser::browser::state::{
    ConsoleEntries, ConsoleEntry, Coverage, EdgeBucket, EdgeIndex, Exception,
    NavigationHistory, PendingScreenshot, Resources, Screenshot,
};
use bombadil_browser::instrumentation::js::{
    EDGES_CURRENT, EDGES_PREVIOUS, HITS, HITS_CACHE, NAMESPACE,
};
use bombadil_schema::Time;
use cdp_protocol::cdp::browser_protocol::performance;
use const_format::formatcp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json as json;
use url::Url;

use crate::history::{HistoryModel, PAGE_HISTORY_FUNCTION, PageHistory};

const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const METRICS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct BidiState {
    pub generation: u64,
    pub timestamp: SystemTime,
    pub url: Url,
    pub title: String,
    pub content_type: String,
    pub console_entries: ConsoleEntries,
    pub navigation_history: NavigationHistory,
    pub exceptions: Vec<Exception>,
    pub coverage: Coverage,
    /// None when screenshots are turned off.
    pub screenshot: Option<PendingScreenshot>,
    pub resources: Resources,
    /// The extractors run as part of the capture, as the page keeps running
    /// afterwards.
    pub(crate) snapshots: Result<Vec<PartialSnapshot>, String>,
    /// The document's `performance.timeOrigin` in tenths of a millisecond,
    /// which identifies it. A whole number survives the trip through JSON.
    pub(crate) document: f64,
}

impl RunState for BidiState {
    fn timestamp(&self) -> Time {
        Time::from_system_time(self.timestamp)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PartialSnapshot {
    pub index: usize,
    pub name: Option<String>,
    pub value: json::Value,
}

/// Identifies a document by its `performance.timeOrigin` in tenths of a
/// millisecond, so a whole number survives the trip through JSON.
const DOCUMENT_ID: &str = "Math.round(performance.timeOrigin * 10)";

/// Helpers shared by `CAPTURE_FUNCTION` and `EXTRACT_FUNCTION`.
const PAGE_HELPERS: &str = r#"function extract(state) {
    let snapshots = null;
    let extract_error = null;
    try {
        snapshots = __bombadilRequire("@antithesishq/bombadil")
            .runtime.runExtractors({ ...state, document, window });
    } catch (error) {
        // Only some browsers start the stack with the message.
        const message = String(error);
        const stack = String((error && error.stack) || "");
        extract_error = stack.startsWith(message)
            ? stack
            : message + "\n" + stack;
    }
    return { snapshots, extract_error };
}

function stringify(value) {
    return JSON.stringify(value, (_, value) =>
        typeof value === "bigint" ? value.toString() : value);
}"#;

/// Reads the page's history and load state, and with a serialized
/// `ExtractorState` as `input`, also captures coverage, resources and
/// extractor snapshots. Reading coverage resets it, so nothing is captured
/// from another document than `documentExpected`, when given: its coverage
/// belongs to a state of its own.
const CAPTURE_FUNCTION: &str = formatcp!(
    r#"(input, documentExpected) => {{
    {PAGE_HELPERS}
    {PAGE_HISTORY_FUNCTION}
    const result = {{
        bundle_defined: typeof globalThis.__bombadilRequire === "function",
        loaded: document.readyState === "complete",
        document: {DOCUMENT_ID},
        history: pageHistory(),
        capture: null,
    }};
    const replaced = documentExpected !== ""
        && result.document !== Number(documentExpected);
    if (!input || replaced || !result.loaded || !result.bundle_defined) {{
        return stringify(result);
    }}
    const state = JSON.parse(input);

    let edgesNew = [];
    let branches = [];
    const coverage = window.{NAMESPACE};
    if (coverage) {{
        branches = Array.from(coverage.{HITS});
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

        for (let edge = 0; edge < coverage.{EDGES_CURRENT}.length; edge++) {{
            const current = bucket(coverage.{EDGES_CURRENT}[edge]);
            coverage.{EDGES_CURRENT}[edge] = current;
            if (current !== coverage.{EDGES_PREVIOUS}[edge]) {{
                edgesNew.push([edge, current]);
            }}
        }}

        // Reuse the previous buffer for the next capture.
        const reusable = coverage.{EDGES_PREVIOUS};
        coverage.{EDGES_PREVIOUS} = coverage.{EDGES_CURRENT};
        reusable.fill(0);
        coverage.{EDGES_CURRENT} = reusable;
    }}

    const memory = performance.memory;
    const resources = state.resources ?? {{
        js_heap_used: memory ? memory.usedJSHeapSize : 0,
        js_heap_total: memory ? memory.totalJSHeapSize : 0,
        dom_nodes: document.getElementsByTagName("*").length,
        documents: 1,
        js_event_listeners: 0,
        layout_objects: 0,
        timestamp: performance.now() / 1000,
        thread_time: 0,
        task_duration: 0,
        script_duration: 0,
    }};
    state.resources = resources;

    result.capture = {{
        url: location.href,
        title: document.title,
        content_type: document.contentType,
        edges_new: edgesNew,
        branches,
        resources,
        extraction: extract(state),
    }};
    return stringify(result);
}}"#
);

/// Runs the extractors again, with the history the capture found rather than
/// the one we expected. Only on the captured document, as the state is that
/// document's.
const EXTRACT_FUNCTION: &str = formatcp!(
    r#"(input, documentExpected) => {{
    {PAGE_HELPERS}
    if ({DOCUMENT_ID} !== Number(documentExpected)
        || document.readyState !== "complete") {{
        return "null";
    }}
    return stringify(extract(JSON.parse(input)));
}}"#
);

/// What the extractors get from us, besides the page itself.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtractorState<'a> {
    errors: ExtractorErrors<'a>,
    console: &'a [json::Value],
    navigation_history: &'a NavigationHistory,
    last_action: &'a json::Value,
    resources: Option<&'a Resources>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtractorErrors<'a> {
    uncaught_exceptions: &'a [Exception],
}

#[derive(Deserialize)]
struct PageResponse {
    bundle_defined: bool,
    loaded: bool,
    document: f64,
    history: PageHistory,
    capture: Option<PageCapture>,
}

#[derive(Deserialize)]
struct Extraction {
    snapshots: Option<Vec<PartialSnapshot>>,
    extract_error: Option<String>,
}

impl Extraction {
    fn into_snapshots(self) -> Result<Vec<PartialSnapshot>, String> {
        match (self.snapshots, self.extract_error) {
            (Some(snapshots), _) => Ok(snapshots),
            (None, error) => Err(error.unwrap_or_default()),
        }
    }
}

#[derive(Deserialize)]
struct PageResources {
    js_heap_used: u64,
    js_heap_total: u64,
    dom_nodes: u64,
    timestamp: f64,
}

impl PageResources {
    fn into_resources(self) -> Resources {
        Resources {
            js_heap_used: self.js_heap_used,
            js_heap_total: self.js_heap_total,
            dom_nodes: self.dom_nodes,
            documents: 1,
            js_event_listeners: 0,
            layout_objects: 0,
            timestamp: self.timestamp,
            thread_time: 0.0,
            task_duration: 0.0,
            script_duration: 0.0,
        }
    }
}

#[derive(Deserialize)]
struct PageCapture {
    url: String,
    title: String,
    content_type: String,
    edges_new: Vec<(EdgeIndex, EdgeBucket)>,
    branches: Vec<u32>,
    resources: PageResources,
    extraction: Extraction,
}

/// The calls we make into the page while capturing a state.
struct Page<'a> {
    connection: &'a Connection,
    context: &'a str,
    specification_bundle: &'a str,
}

impl Page<'_> {
    #[hotpath::measure]
    fn read_history(&self) -> Result<(f64, PageHistory)> {
        let response: PageResponse = call_json(
            self.connection,
            self.context,
            CAPTURE_FUNCTION,
            vec![String::new(), String::new()],
            false,
        )
        .context("reading the page's history")?;
        if !response.loaded {
            return Err(NotLoaded.into());
        }
        if !response.bundle_defined {
            self.evaluate_bundle()?;
        }
        Ok((response.document, response.history))
    }

    /// Captures the page's state, with the extractors seeing `state`. Fails
    /// with [`NotLoaded`] while the page loads, or when it shows another
    /// document than `document_expected`.
    #[hotpath::measure]
    fn capture(
        &self,
        state: &ExtractorState<'_>,
        document_expected: Option<f64>,
    ) -> Result<(f64, PageHistory, PageCapture)> {
        let call = || -> Result<PageResponse> {
            call_json(
                self.connection,
                self.context,
                CAPTURE_FUNCTION,
                vec![
                    json::to_string(state)?,
                    document_expected.map_or_else(String::new, |document| {
                        document.to_string()
                    }),
                ],
                false,
            )
            .context("capturing the page's state")
        };
        let mut response = call()?;
        if response.loaded && !response.bundle_defined {
            self.evaluate_bundle()?;
            response = call()?;
            // Otherwise we would wait for this document to load forever.
            if response.loaded && !response.bundle_defined {
                bail!("the specification bundle did not define its modules");
            }
        }
        match response.capture {
            Some(captured) => {
                Ok((response.document, response.history, captured))
            }
            None => Err(NotLoaded.into()),
        }
    }

    #[hotpath::measure]
    fn extract(
        &self,
        state: &ExtractorState<'_>,
        document: f64,
    ) -> Result<Extraction> {
        let extracted: Option<Extraction> = call_json(
            self.connection,
            self.context,
            EXTRACT_FUNCTION,
            vec![json::to_string(state)?, document.to_string()],
            false,
        )
        .context("extracting from the page's state")?;
        extracted.ok_or_else(|| NotLoaded.into())
    }

    fn evaluate_bundle(&self) -> Result<()> {
        log::warn!("specification bundle not defined, evaluating it");
        evaluate_script(
            self.connection,
            self.context,
            self.specification_bundle,
        )
        .context("evaluating the specification bundle")
    }
}

/// The document is still loading: a navigation is under way that we have not
/// been told about yet.
#[derive(Debug)]
pub(crate) struct NotLoaded;

impl std::fmt::Display for NotLoaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the document is still loading")
    }
}

impl std::error::Error for NotLoaded {}

/// What a capture needs from outside the page.
pub(crate) struct CaptureInput<'a> {
    pub generation: u64,
    pub console_entries: ConsoleEntries,
    pub exceptions: Vec<Exception>,
    pub last_action: &'a json::Value,
    pub specification_bundle: &'a str,
    pub cdp_session: Option<&'a str>,
    pub screenshot: bool,
    pub history: &'a mut HistoryModel,
    /// Coverage read from the page by captures that failed afterwards. It is
    /// added to the next state, as the page cannot give it to us again.
    pub coverage_carried: &'a mut Coverage,
}

impl BidiState {
    #[hotpath::measure]
    pub(crate) fn capture(
        connection: &Connection,
        context: &str,
        input: CaptureInput<'_>,
    ) -> Result<Self> {
        // Asked for first, as it takes the longest and the next action has to
        // wait for it.
        let screenshot = input
            .screenshot
            .then(|| {
                connection.request(
                    browsing_context::CaptureScreenshot {
                        context: context.to_string(),
                        origin: browsing_context::ScreenshotOrigin::Viewport,
                        format: browsing_context::ImageFormat {
                            r#type: "image/jpeg",
                            quality: Some(
                                f64::from(SCREENSHOT_QUALITY) / 100.0,
                            ),
                        },
                    },
                    SCREENSHOT_TIMEOUT,
                )
            })
            .transpose()?;
        // Read before the capture adds its own work to them.
        let metrics = input
            .cdp_session
            .map(|session| {
                connection.request(
                    cdp::SendCommand {
                        method: "Performance.getMetrics",
                        params: json::json!({}),
                        session: session.to_string(),
                    },
                    METRICS_TIMEOUT,
                )
            })
            .transpose()?;
        let resources = metrics.and_then(|metrics| {
            metrics
                .wait()
                .and_then(browser_resources)
                .inspect_err(|error| {
                    log::debug!("no performance metrics: {error:#}")
                })
                .ok()
        });
        let page = Page {
            connection,
            context,
            specification_bundle: input.specification_bundle,
        };
        let console: Vec<json::Value> = input
            .console_entries
            .iter()
            .map(ConsoleEntry::to_json)
            .collect();
        // Only kept if the capture succeeds.
        let mut history_model = input.history.clone();
        // Unless a navigation or traversal is under way, the history is most
        // likely what it was at the last capture, and we capture right away.
        // Otherwise we read it first, so that the extractors see the new one.
        let (document_expected, navigation_history) =
            match history_model.expected() {
                Some(expected) => (None, expected),
                None => {
                    let (document, page_history) = page.read_history()?;
                    (Some(document), history_model.update(&page_history))
                }
            };
        let state = ExtractorState {
            errors: ExtractorErrors {
                uncaught_exceptions: &input.exceptions,
            },
            console: &console,
            navigation_history: &navigation_history,
            last_action: input.last_action,
            resources: resources.as_ref(),
        };
        let (document, page_history, captured) =
            page.capture(&state, document_expected)?;

        // The page has handed over its coverage, so a capture failing from
        // here on leaves it for the next state.
        let mut coverage = std::mem::take(input.coverage_carried);
        coverage.edges_new.extend(captured.edges_new);
        coverage.branches.extend(captured.branches);
        let page_resources = captured.resources.into_resources();
        // The history the page actually has, and what the extractors make of
        // it, when it is not the one they were given.
        let finished =
            (|| -> Result<(Url, Option<(NavigationHistory, Extraction)>)> {
                let url = Url::parse(&captured.url)?;
                // We read the history from this very document.
                if document_expected.is_some() {
                    return Ok((url, None));
                }
                let actual = history_model.update(&page_history);
                if actual == navigation_history {
                    return Ok((url, None));
                }
                log::debug!("navigation history changed, extracting again");
                let extraction = page.extract(
                    &ExtractorState {
                        navigation_history: &actual,
                        resources: Some(
                            resources.as_ref().unwrap_or(&page_resources),
                        ),
                        ..state
                    },
                    document,
                )?;
                Ok((url, Some((actual, extraction))))
            })();
        let (url, changed) = match finished {
            Ok(finished) => finished,
            Err(error) => {
                *input.coverage_carried = coverage;
                return Err(error);
            }
        };
        let (navigation_history, extraction) =
            changed.unwrap_or((navigation_history, captured.extraction));
        *input.history = history_model;

        let screenshot = screenshot.map(|screenshot| {
            PendingScreenshot::capturing(move || {
                let data = base64::prelude::BASE64_STANDARD
                    .decode(
                        hotpath::measure_block!(
                            "bombadil_bidi::state::screenshot_wait",
                            screenshot.wait()
                        )?
                        .data,
                    )
                    .map_err(|error| {
                        anyhow!("base64 decode failed: {error}")
                    })?;
                Ok(Screenshot {
                    format: SCREENSHOT_FORMAT,
                    data: Arc::new(data),
                })
            })
        });

        coverage.branches.sort_unstable();
        coverage.branches.dedup();
        Ok(BidiState {
            generation: input.generation,
            timestamp: SystemTime::now(),
            url,
            title: captured.title,
            content_type: captured.content_type,
            console_entries: input.console_entries,
            navigation_history,
            exceptions: input.exceptions,
            coverage,
            screenshot,
            resources: resources.unwrap_or(page_resources),
            document,
            snapshots: extraction.into_snapshots(),
        })
    }
}

#[hotpath::measure]
fn browser_resources(metrics: cdp::SendCommandResult) -> Result<Resources> {
    #[derive(Deserialize)]
    struct Metrics {
        metrics: Vec<performance::Metric>,
    }
    let Metrics { metrics } = json::from_value(metrics.result)?;
    Ok(Resources::from_metrics(&metrics))
}

/// Call a function that returns a JSON string, with strings as arguments.
#[hotpath::measure]
fn call_json<Output: DeserializeOwned>(
    connection: &Connection,
    context: &str,
    function_declaration: &str,
    arguments: Vec<String>,
    await_promise: bool,
) -> Result<Output> {
    let result = connection.send(script::CallFunction {
        function_declaration: function_declaration.to_string(),
        target: script::Target {
            context: context.to_string(),
        },
        arguments: arguments
            .into_iter()
            .map(script::LocalValue::String)
            .collect(),
        await_promise,
        serialization_options: None,
        user_activation: false,
    })?;
    let value = success(result)?;
    let text = value["value"]
        .as_str()
        .ok_or_else(|| anyhow!("expected a string, got {value}"))?;
    Ok(json::from_str(text)?)
}

#[hotpath::measure]
fn evaluate_script(
    connection: &Connection,
    context: &str,
    script: &str,
) -> Result<()> {
    let result = connection.send(script::Evaluate {
        expression: format!("(() => {{ {script} }})()"),
        target: script::Target {
            context: context.to_string(),
        },
        await_promise: false,
        serialization_options: None,
        user_activation: false,
    })?;
    success(result).map(|_| ())
}

/// The remote value of a successful evaluation.
pub(crate) fn success(result: script::EvaluateResult) -> Result<json::Value> {
    match result {
        script::EvaluateResult::Success { result } => Ok(result),
        script::EvaluateResult::Exception { exception_details } => {
            let mut message = exception_details.text;
            for frame in &exception_details.stack_trace.call_frames {
                message.push_str(&format!(
                    "\n    at {} ({}:{}:{})",
                    frame.function_name,
                    frame.url,
                    frame.line_number,
                    frame.column_number
                ));
            }
            bail!("{message}")
        }
    }
}
