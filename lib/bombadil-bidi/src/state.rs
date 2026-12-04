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
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json as json;
use url::Url;

use crate::history::{HistoryModel, PageHistory};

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

const HISTORY_FUNCTION: &str = r#"() => {
    const navigation = globalThis.navigation;
    const current = navigation && navigation.currentEntry;
    const entries = current ? navigation.entries() : [];
    const loaded = performance.getEntriesByType("navigation")[0];
    return JSON.stringify({
        bundle_defined: typeof globalThis.__bombadilRequire === "function",
        loaded: document.readyState === "complete",
        document: Math.round(performance.timeOrigin * 10),
        history: {
            length: history.length,
            entries: entries.map((entry) => ({
                key: entry.key,
                url: entry.url ?? "",
            })),
            index: current && current.index >= 0 ? current.index : null,
            url: location.href,
            title: document.title,
            navigation_type: loaded ? loaded.type : "navigate",
        },
    });
}"#;

const CAPTURE_FUNCTION: &str = formatcp!(
    r#"(input, documentExpected) => {{
    // The document can have been replaced since we read its history.
    if (Math.round(performance.timeOrigin * 10) !== Number(documentExpected)
        || document.readyState !== "complete") {{
        return "null";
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

    let snapshots = null;
    let extract_error = null;
    try {{
        snapshots = __bombadilRequire("@antithesishq/bombadil")
            .runtime.runExtractors({{ ...state, resources, document, window }});
    }} catch (error) {{
        // Only some browsers start the stack with the message.
        const message = String(error);
        const stack = String((error && error.stack) || "");
        extract_error = stack.startsWith(message)
            ? stack
            : message + "\n" + stack;
    }}

    return JSON.stringify(
        {{
            url: location.href,
            title: document.title,
            content_type: document.contentType,
            document: Math.round(performance.timeOrigin * 10),
            edges_new: edgesNew,
            branches,
            resources,
            snapshots,
            extract_error,
        }},
        (_, value) => (typeof value === "bigint" ? value.toString() : value),
    );
}}"#
);

#[derive(Deserialize)]
struct HistoryResult {
    bundle_defined: bool,
    loaded: bool,
    document: f64,
    history: PageHistory,
}

#[derive(Deserialize)]
struct PageResources {
    js_heap_used: u64,
    js_heap_total: u64,
    dom_nodes: u64,
    timestamp: f64,
}

#[derive(Deserialize)]
struct CaptureResult {
    url: String,
    title: String,
    content_type: String,
    document: f64,
    edges_new: Vec<(EdgeIndex, EdgeBucket)>,
    branches: Vec<u32>,
    resources: PageResources,
    snapshots: Option<Vec<PartialSnapshot>>,
    extract_error: Option<String>,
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
}

impl BidiState {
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
        let HistoryResult {
            bundle_defined,
            loaded,
            document,
            history,
        } = call_json(connection, context, HISTORY_FUNCTION, vec![], false)
            .context("reading the page's history")?;
        if !loaded {
            return Err(NotLoaded.into());
        }
        if !bundle_defined {
            log::warn!("specification bundle not defined, evaluating it");
            evaluate_script(connection, context, input.specification_bundle)
                .context("evaluating the specification bundle")?;
        }
        let resources = metrics.and_then(|metrics| {
            metrics
                .wait()
                .and_then(browser_resources)
                .inspect_err(|error| {
                    log::debug!("no performance metrics: {error:#}")
                })
                .ok()
        });
        // Only kept if the capture succeeds.
        let mut history_model = input.history.clone();
        let navigation_history = history_model.update(&history);

        let console: Vec<json::Value> = input
            .console_entries
            .iter()
            .map(ConsoleEntry::to_json)
            .collect();
        let state_partial = json::json!({
            "errors": {"uncaughtExceptions": &input.exceptions},
            "console": console,
            "navigationHistory": &navigation_history,
            "lastAction": input.last_action,
            "resources": &resources,
        });
        let captured: Option<CaptureResult> = call_json(
            connection,
            context,
            CAPTURE_FUNCTION,
            vec![state_partial.to_string(), document.to_string()],
            false,
        )
        .context("capturing the page's state")?;
        let Some(captured) = captured else {
            return Err(NotLoaded.into());
        };
        *input.history = history_model;

        let screenshot = screenshot.map(|screenshot| {
            PendingScreenshot::capturing(move || {
                let data = base64::prelude::BASE64_STANDARD
                    .decode(screenshot.wait()?.data)
                    .map_err(|error| {
                        anyhow!("base64 decode failed: {error}")
                    })?;
                Ok(Screenshot {
                    format: SCREENSHOT_FORMAT,
                    data: Arc::new(data),
                })
            })
        });

        let mut branches = captured.branches;
        branches.sort_unstable();
        Ok(BidiState {
            generation: input.generation,
            timestamp: SystemTime::now(),
            url: Url::parse(&captured.url)?,
            title: captured.title,
            content_type: captured.content_type,
            console_entries: input.console_entries,
            navigation_history,
            exceptions: input.exceptions,
            coverage: Coverage {
                edges_new: captured.edges_new,
                branches,
            },
            screenshot,
            resources: resources.unwrap_or(Resources {
                js_heap_used: captured.resources.js_heap_used,
                js_heap_total: captured.resources.js_heap_total,
                dom_nodes: captured.resources.dom_nodes,
                documents: 1,
                js_event_listeners: 0,
                layout_objects: 0,
                timestamp: captured.resources.timestamp,
                thread_time: 0.0,
                task_duration: 0.0,
                script_duration: 0.0,
            }),
            document: captured.document,
            snapshots: match (captured.snapshots, captured.extract_error) {
                (Some(snapshots), _) => Ok(snapshots),
                (None, error) => Err(error.unwrap_or_default()),
            },
        })
    }
}

/// Call a function that returns a JSON string, with strings as arguments.
fn browser_resources(metrics: cdp::SendCommandResult) -> Result<Resources> {
    #[derive(Deserialize)]
    struct Metrics {
        metrics: Vec<performance::Metric>,
    }
    let Metrics { metrics } = json::from_value(metrics.result)?;
    Ok(Resources::from_metrics(&metrics))
}

pub(crate) fn call_json<Output: DeserializeOwned>(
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

pub(crate) fn evaluate_script(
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
