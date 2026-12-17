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
    CapturedState, ConsoleEntries, Coverage, Exception, NavigationHistory,
    PendingScreenshot, Resources, Screenshot,
};
use bombadil_browser::driver::{
    ExtractorErrors, ExtractorState, PartialSnapshot,
};
use bombadil_browser::js_action::JsAction;
use bombadil_schema::Time;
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
    pub captured: CapturedState,
}

impl RunState for BidiState {
    fn timestamp(&self) -> Time {
        Time::from_system_time(self.captured.timestamp)
    }
}

impl AsRef<CapturedState> for BidiState {
    fn as_ref(&self) -> &CapturedState {
        &self.captured
    }
}

#[derive(Debug)]
pub(crate) struct Capture {
    pub document: u64,
    pub state: BidiState,
    pub snapshots: Result<Vec<PartialSnapshot>, String>,
}

#[derive(Deserialize)]
struct PageResponse {
    loaded: bool,
    document: u64,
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
struct PageCapture {
    content_type: String,
    branches: Vec<u32>,
    resources: Option<Resources>,
    extraction: Extraction,
}

/// The calls we make into the page while capturing a state.
struct Page<'a> {
    connection: &'a Connection,
    context: &'a str,
    specification_bundle: &'a str,
    capture_function: &'a str,
    generation: u64,
}

impl Page<'_> {
    #[hotpath::measure]
    fn read(
        &self,
        input: Option<&ExtractorState<'_>>,
        expected: Option<u64>,
    ) -> Result<PageResponse> {
        let call = || -> Result<Option<PageResponse>> {
            call_json(
                self.connection,
                self.context,
                self.capture_function,
                vec![
                    input.map(json::to_string).transpose()?.unwrap_or_default(),
                    expected.map_or_else(String::new, |id| id.to_string()),
                    self.generation.to_string(),
                ],
            )
        };
        if let Some(response) = call()? {
            return Ok(response);
        }
        if expected.is_some() {
            return Err(NotLoaded.into());
        }
        evaluate_script(
            self.connection,
            self.context,
            self.specification_bundle,
        )?;
        call()?.ok_or_else(|| anyhow!("the page runtime was not installed"))
    }
}

/// chromedriver loses track of a page's frames when the page is restored from
/// the back/forward cache, and screenshots of it then fail for good.
fn stale_frames_hint(error: anyhow::Error, chromium: bool) -> anyhow::Error {
    let stale = chromium
        && error
            .downcast_ref::<bidi::CommandError>()
            .is_some_and(|error| error.error == "no such frame");
    if stale {
        error.context(
            "chromedriver cannot take screenshots after a page with frames \
             is restored from the back/forward cache; pass \
             --browser-option=\"--disable-features=BackForwardCache\" or \
             --no-screenshots",
        )
    } else {
        error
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
    pub last_action: Option<&'a JsAction<String>>,
    pub specification_bundle: &'a str,
    pub capture_function: &'a str,
    pub cdp_session: Option<&'a str>,
    pub screenshot: bool,
    pub history: &'a mut HistoryModel,
    /// Coverage read from the page by captures that failed afterwards. It is
    /// added to the next state, as the page cannot give it to us again.
    pub coverage_carried: &'a mut Coverage,
}

impl BidiState {
    #[hotpath::measure(impl_type = "BidiState")]
    pub(crate) fn capture(
        connection: &Connection,
        context: &str,
        input: CaptureInput<'_>,
    ) -> Result<Capture> {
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
                            quality: f64::from(SCREENSHOT_QUALITY) / 100.0,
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
        let media_queries = if let Some(session) = input.cdp_session {
            let response = connection.send(cdp::SendCommand {
                method: "CSS.getMediaQueries",
                params: json::json!({}),
                session: session.to_string(),
            })?;
            Some(bombadil_browser::browser::state::MediaQuery::from_medias(
                Vec::deserialize(&response.result["medias"])?,
            ))
        } else {
            None
        };
        let resources = metrics
            .map(|metrics| browser_resources(metrics.wait()?))
            .transpose()
            .context("reading capture performance metrics")?;
        let page = Page {
            connection,
            context,
            specification_bundle: input.specification_bundle,
            capture_function: input.capture_function,
            generation: input.generation,
        };
        let read = |history: Option<&NavigationHistory>, document| {
            let state = history.map(|navigation_history| ExtractorState {
                errors: ExtractorErrors {
                    uncaught_exceptions: &input.exceptions,
                },
                console: &input.console_entries,
                navigation_history,
                last_action: input.last_action,
                resources: resources.as_ref(),
                media_queries: media_queries.as_deref(),
            });
            page.read(state.as_ref(), document)
        };
        let mut response = read(input.history.expected().as_ref(), None)?;
        if !response.loaded {
            return Err(NotLoaded.into());
        }
        if response.capture.is_none() {
            let document = response.document;
            let history = input.history.clone().update(&response.history);
            response = read(Some(&history), Some(document))?;
            if !response.loaded || response.document != document {
                return Err(NotLoaded.into());
            }
        }
        let document = response.document;
        let captured =
            response.capture.context("history changed during capture")?;

        // The page has handed over its coverage, so a capture failing from
        // here on leaves it for the next state.
        input.coverage_carried.branches.extend(captured.branches);
        let url = Url::parse(&response.history.url)?;
        let resources = resources
            .or(captured.resources)
            .context("missing page resources")?;
        let navigation_history = input.history.update(&response.history);
        let mut coverage = std::mem::take(input.coverage_carried);

        let chromium = input.cdp_session.is_some();
        let screenshot = screenshot.map(|screenshot| {
            PendingScreenshot::capturing(move || {
                let data = base64::prelude::BASE64_STANDARD
                    .decode(
                        hotpath::measure_block!(
                            "bombadil_bidi::state::screenshot_wait",
                            screenshot.wait()
                        )
                        .map_err(|error| stale_frames_hint(error, chromium))?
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
        Ok(Capture {
            document,
            state: BidiState {
                generation: input.generation,
                captured: CapturedState {
                    timestamp: SystemTime::now(),
                    url,
                    title: response.history.title,
                    content_type: captured.content_type,
                    console_entries: input.console_entries,
                    navigation_history,
                    exceptions: input.exceptions,
                    coverage,
                    screenshot: screenshot.map(Arc::new),
                    resources,
                },
            },
            snapshots: captured.extraction.into_snapshots(),
        })
    }
}

#[hotpath::measure]
fn browser_resources(response: cdp::SendCommandResult) -> Result<Resources> {
    let metrics = Vec::deserialize(&response.result["metrics"])?;
    Ok(Resources::from_metrics(&metrics))
}

/// Call a function that returns a JSON string, with strings as arguments.
#[hotpath::measure]
fn call_json<Output: DeserializeOwned>(
    connection: &Connection,
    context: &str,
    function_declaration: &str,
    arguments: Vec<String>,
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
        await_promise: false,
        user_activation: false,
    })?;
    let value = success(result)?;
    let text = value["value"]
        .as_str()
        .ok_or_else(|| anyhow!("expected a string, got {value}"))?;
    let sanitized = stdx::json::replace_lone_surrogates(text);
    Ok(json::from_str(sanitized.as_deref().unwrap_or(text))?)
}

#[hotpath::measure]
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
