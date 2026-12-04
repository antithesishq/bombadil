use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bidi::protocol::{
    browser, browsing_context, cdp, log as bidi_log, network, permissions,
    script, session, storage,
};
use bidi::{CommandError, Connection, Event, EventMessage, remote_value};
use bombadil_browser::browser::actions::BrowserAction;
use bombadil_browser::browser::state::{
    CONSOLE_STACK_FRAMES_MAX, CallFrame, ConsoleEntries, ConsoleEntry,
    ConsoleEntryLevel, Coverage, Exception, ExceptionRemoteObject,
};
use bombadil_browser::instrumentation::{BlockRegistry, InstrumentationConfig};
use bombadil_schema::Time;
use crossbeam_channel as mpmc;
use serde_json as json;
use url::Url;

use crate::actions;
use crate::history::HistoryModel;
use crate::instrumentation::instrument_js_coverage;
use crate::options::BidiOptions;
use crate::state::{BidiState, CaptureInput, NotLoaded};

pub const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long we wait for the page to render a frame before capturing anyway.
const FRAME_TIMEOUT: Duration = Duration::from_millis(50);

const CAPTURE_FAILURES_MAX: u32 = 5;

/// BiDi screenshots are in device pixels, and there is no way to ask for
/// another scale. Traces need them in CSS pixels, which is what the positions
/// of actions are in, so the two are made the same.
pub const DEVICE_PIXEL_RATIO: f64 = 1.0;

/// What our preload script logs when a promise rejection goes unhandled.
/// BiDi reports those like any other uncaught error.
const REJECTION_MARKER: &str = "__bombadil_unhandled_rejection__";
const QUIESCENCE_MARKER: &str = "__bombadil_quiesced__";
/// How long the quiescence marker may take to come back as a log entry.
const QUIESCENCE_MARKER_TIMEOUT: Duration = Duration::from_millis(500);

/// How far apart a rejection's marker and its log entry can be.
const REJECTION_WINDOW_MICROS: u64 = 100_000;

const UNCAUGHT: &str = "Uncaught";
const UNCAUGHT_IN_PROMISE: &str = "Uncaught (in promise)";

/// How often we look for a document that was shown without loading.
const DOCUMENT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub enum BrowserEvent {
    StateChanged(Box<BidiState>),
    Error(Arc<anyhow::Error>),
}

#[derive(Debug)]
enum InnerEvent {
    /// Capture the page as it is, without navigating first.
    StateRequested,
    NavigationStarted {
        url: String,
        id: Option<String>,
    },
    /// An event of the navigation with this ID.
    OfNavigation(Option<String>, Box<InnerEvent>),
    NavigationCommitted,
    /// The URL changed without a new document.
    NavigatedWithinDocument {
        url: String,
    },
    NavigationEnded,
    Loaded,
    /// Another document than the one last captured is shown and complete.
    DocumentShown(u64),
    DownloadWillBegin,
    ContextDestroyed,
    PageOpened {
        context: String,
    },
    ConsoleEntry(ConsoleEntry),
    ExceptionThrown(Box<Exception>),
    /// A promise rejection went unhandled at this time.
    RejectionUnhandled(Time),
    ActionAccepted(Box<BrowserAction>, u64),
    ActionApplied {
        generation: u64,
        succeeded: bool,
    },
    /// Carry the epoch they were started in.
    Quiesced(u64),
    NavigationTimedOut(u64),
    Terminated,
    Fatal(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Navigating,
    Loading,
    Idle,
}

/// Who acts next. The page is not paused while we wait for an action, so it
/// can navigate in any of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// We owe the runner a state, once the page is idle.
    Capturing,
    /// A state was sent, and we wait for its action.
    Awaiting,
    Acting,
}

struct InnerState {
    page: Page,
    turn: Turn,
    /// Identifies the last state sent, which the next action must be for.
    generation: u64,
    /// Advances with every document and state, so that timers started before
    /// can be told apart.
    epoch: u64,
    console_entries: ConsoleEntries,
    exceptions: Vec<Exception>,
    /// A rejection whose log entry has not arrived yet.
    rejection_pending: Option<Time>,
    last_action: json::Value,
    history: HistoryModel,
    /// Coverage that failed captures read, for the next state.
    coverage_carried: Coverage,
    // Consecutive failed captures, reset on success.
    capture_failures: u32,
    /// Identifies the document that was last captured.
    document: Option<f64>,
    /// Counts navigations, to tell their watchers apart.
    navigation: u64,
    /// The browser's ID of the navigation last started.
    navigation_id: Option<String>,
}

impl std::fmt::Debug for InnerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?}/{:?} ({}, {})",
            self.turn, self.page, self.generation, self.epoch
        )
    }
}

struct BrowserContext {
    sender: mpmc::Sender<BrowserEvent>,
    events_tx: mpmc::Sender<InnerEvent>,
    connection: Connection,
    context: String,
    specification_bundle: Arc<str>,
    /// Chromium's DevTools session for the page, which has metrics that no
    /// page can read about itself.
    cdp_session: Option<String>,
    screenshots: bool,
    /// The navigation whose document is being watched for, or zero.
    navigation_watched: Arc<AtomicU64>,
    terminated: Arc<AtomicBool>,
}

pub struct Browser {
    browser_events_rx: mpmc::Receiver<BrowserEvent>,
    events_tx: mpmc::Sender<InnerEvent>,
    connection: Connection,
    context: String,
    origin: Url,
    create_target: bool,
    terminated: Arc<AtomicBool>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

/// The events the state machine is driven by. Browsers differ in which they
/// know, so each is subscribed to on its own.
const EVENTS: &[(&str, bool)] = &[
    (bidi_log::EntryAdded::METHOD, true),
    (browsing_context::NavigationStarted::METHOD, true),
    (browsing_context::NavigationCommitted::METHOD, true),
    (browsing_context::NavigationFailed::METHOD, true),
    (browsing_context::NavigationAborted::METHOD, false),
    (browsing_context::FragmentNavigated::METHOD, true),
    (browsing_context::HistoryUpdated::METHOD, true),
    (browsing_context::Load::METHOD, true),
    (browsing_context::DomContentLoaded::METHOD, true),
    (browsing_context::DownloadWillBegin::METHOD, true),
    (browsing_context::ContextCreated::METHOD, true),
    (browsing_context::ContextDestroyed::METHOD, true),
];

impl Browser {
    #[hotpath::measure]
    pub fn new(
        origin: &Url,
        options: &BidiOptions,
        connection: Connection,
        specification_bundle: Arc<str>,
        blocks: &BlockRegistry,
    ) -> Result<Self> {
        let events = connection
            .events
            .methods(EVENTS.iter().map(|(method, _)| *method));
        for (method, required) in EVENTS {
            let subscribed = connection.send(session::Subscribe {
                events: vec![method],
            });
            match subscribed {
                Ok(_) => {}
                Err(error) if !required => {
                    log::debug!("not subscribed to {method}: {error:#}")
                }
                Err(error) => {
                    return Err(error.context(format!(
                        "the browser does not support {method}"
                    )));
                }
            }
        }

        let context = if options.create_target {
            connection
                .send(browsing_context::Create {
                    r#type: browsing_context::CreateType::Tab,
                })?
                .context
        } else {
            let tree = connection.send(browsing_context::GetTree {
                max_depth: Some(0),
                root: None,
            })?;
            if tree.contexts.len() >= 2 {
                log::warn!(
                    "there are multiple open pages, picking the first one: {}",
                    tree.contexts[0].url
                );
            }
            tree.contexts
                .into_iter()
                .next()
                .ok_or(anyhow!("no page available"))?
                .context
        };
        log::debug!("driving browsing context {context}");

        connection.send(browsing_context::SetViewport {
            context: context.clone(),
            viewport: Some(browsing_context::Viewport {
                width: u32::from(options.width),
                height: u32::from(options.height),
            }),
            device_pixel_ratio: Some(DEVICE_PIXEL_RATIO),
        })?;

        if !options.extra_headers.is_empty() {
            connection
                .send(network::SetExtraHeaders {
                    headers: options
                        .extra_headers
                        .iter()
                        .map(|(name, value)| network::Header {
                            name: name.clone(),
                            value: network::BytesValue::String(
                                value.expose().to_string(),
                            ),
                        })
                        .collect(),
                    contexts: Some(vec![context.clone()]),
                })
                .context("failed to set extra headers")?;
        }

        for cookie in &options.cookies {
            let domain =
                cookie.domain.as_deref().or(origin.host_str()).ok_or_else(
                    || anyhow!("cookie {} needs a domain", cookie.name),
                )?;
            connection
                .send(storage::SetCookie {
                    cookie: storage::PartialCookie {
                        name: cookie.name.expose().to_string(),
                        value: network::BytesValue::String(
                            cookie.value.expose().to_string(),
                        ),
                        domain: domain.trim_start_matches('.').to_string(),
                        path: cookie.path.clone(),
                        http_only: Some(cookie.http_only),
                        secure: Some(cookie.secure),
                        same_site: None,
                        expiry: None,
                    },
                })
                .with_context(|| {
                    format!("failed to set cookie {}", cookie.name)
                })?;
        }

        // Downloads go to a directory of ours, so that they don't prompt.
        let downloads = connection.send(browser::SetDownloadBehavior {
            download_behavior: Some(browser::DownloadBehavior::Allowed {
                destination_folder: options
                    .downloads_directory
                    .to_string_lossy()
                    .into_owned(),
            }),
        });
        match downloads {
            Ok(_) => {}
            Err(error) if is_unsupported(&error) => {
                log::warn!("the browser cannot redirect downloads: {error:#}");
            }
            Err(error) => {
                return Err(
                    error.context("failed to set the download directory")
                );
            }
        }

        for permission in &options.grant_permissions {
            connection
                .send(permissions::SetPermission {
                    descriptor: permissions::PermissionDescriptor {
                        name: permission.clone(),
                    },
                    state: permissions::PermissionState::Granted,
                    origin: origin.origin().ascii_serialization(),
                })
                .with_context(|| {
                    format!("failed to grant permission {permission:?}")
                })?;
        }

        connection.send(script::AddPreloadScript {
            function_declaration: format!(
                "() => {{
                    const debug = console.debug.bind(console);
                    window.addEventListener('unhandledrejection', () => {{
                        debug('{REJECTION_MARKER}');
                    }});
                    {specification_bundle}
                }}"
            ),
            contexts: Some(vec![context.clone()]),
        })?;

        if options.instrumentation != InstrumentationConfig::none() {
            instrument_js_coverage(
                &connection,
                &context,
                options.instrumentation.clone(),
                blocks.clone(),
                origin.clone(),
            )?;
        }

        let (events_tx, events_rx) = mpmc::unbounded();
        let (browser_events_tx, browser_events_rx) = mpmc::bounded(1);
        let terminated = Arc::new(AtomicBool::new(false));

        forward_events(
            connection.clone(),
            events,
            context.clone(),
            events_tx.clone(),
        );

        let cdp_session = match performance_metrics(&connection, &context) {
            Ok(session) => session,
            Err(error) => {
                log::debug!("no performance metrics: {error:#}");
                None
            }
        };

        let browser_context = BrowserContext {
            sender: browser_events_tx,
            events_tx: events_tx.clone(),
            connection: connection.clone(),
            context: context.clone(),
            specification_bundle,
            cdp_session,
            screenshots: options.screenshots,
            navigation_watched: Arc::new(AtomicU64::new(0)),
            terminated: terminated.clone(),
        };
        let state_initial = InnerState {
            page: if options.create_target {
                Page::Navigating
            } else {
                Page::Idle
            },
            turn: Turn::Capturing,
            generation: 0,
            epoch: 0,
            console_entries: ConsoleEntries::default(),
            exceptions: vec![],
            rejection_pending: None,
            last_action: json::Value::Null,
            history: HistoryModel::default(),
            coverage_carried: Coverage::default(),
            capture_failures: 0,
            document: None,
            navigation: 0,
            navigation_id: None,
        };
        run_state_machine(
            browser_context,
            events_rx,
            state_initial,
            terminated.clone(),
        );

        Ok(Browser {
            browser_events_rx,
            events_tx,
            connection,
            context,
            origin: origin.clone(),
            create_target: options.create_target,
            terminated,
        })
    }

    #[hotpath::measure]
    pub fn initiate(&mut self) -> Result<()> {
        if self.create_target {
            log::info!("going to origin");
            self.connection.post(browsing_context::Navigate {
                context: self.context.clone(),
                url: self.origin.to_string(),
                wait: browsing_context::ReadinessState::None,
            })?;
        } else {
            self.events_tx.send(InnerEvent::StateRequested)?;
        }
        Ok(())
    }

    #[hotpath::measure]
    pub fn terminate(&mut self) -> Result<()> {
        if self.terminated.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        log::info!("terminating browser");
        let _ = self.events_tx.send(InnerEvent::Terminated);
        if self.create_target
            && let Err(error) = self.connection.send(browsing_context::Close {
                context: self.context.clone(),
            })
        {
            log::debug!("failed to close the page: {error:#}");
        }
        self.connection.expect_close();
        if let Err(error) = self.connection.send(session::End::default()) {
            log::debug!("failed to end the session: {error:#}");
        }
        let _ = self.connection.close();
        Ok(())
    }

    #[hotpath::measure]
    pub fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Result<BrowserEvent, mpmc::RecvTimeoutError> {
        self.browser_events_rx.recv_timeout(timeout)
    }

    pub fn apply(
        &mut self,
        action: BrowserAction,
        generation: u64,
    ) -> Result<()> {
        self.events_tx
            .send(InnerEvent::ActionAccepted(Box::new(action), generation))?;
        Ok(())
    }
}

fn call_frames(stack_trace: script::StackTrace) -> Vec<CallFrame> {
    stack_trace
        .call_frames
        .into_iter()
        .map(|frame| CallFrame {
            name: frame.function_name,
            line: frame.line_number,
            column: frame.column_number,
            url: frame.url,
        })
        .collect()
}

/// A console argument the way the browser driver reports it: primitives as
/// they are, anything else as a short description, so that a specification
/// sees the same entry with either driver.
fn console_argument(
    remote: &json::Value,
    arguments: usize,
    text: &Option<String>,
) -> json::Value {
    let length = || remote["value"].as_array().map_or(0, Vec::len);
    let description = match remote["type"].as_str().unwrap_or_default() {
        "array" => format!("Array({})", length()),
        "map" => format!("Map({})", length()),
        "set" => format!("Set({})", length()),
        "object" => "Object".to_string(),
        // An error is serialized without its message, which the entry's
        // text has when the error is all there is.
        "error" => match text {
            Some(text) if arguments == 1 => text.clone(),
            _ => "Error".to_string(),
        },
        _ => return remote_value::to_json(remote),
    };
    json::Value::String(description)
}

/// Turn on the browser's performance metrics, when it is a Chromium, and
/// return the DevTools session to read them from.
fn performance_metrics(
    connection: &Connection,
    context: &str,
) -> Result<Option<String>> {
    let Some(session) = connection
        .send(cdp::GetSession {
            context: context.to_string(),
        })?
        .session
    else {
        return Ok(None);
    };
    connection.send(cdp::SendCommand {
        method: "Performance.enable",
        params: json::json!({}),
        session: session.clone(),
    })?;
    Ok(Some(session))
}

/// Whether a command failed because the browser does not implement it.
fn is_unsupported(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CommandError>().is_some_and(|error| {
        matches!(
            error.error.as_str(),
            "unknown command" | "unsupported operation"
        )
    })
}

#[hotpath::measure]
fn log_entry(
    entry: bidi_log::Entry,
    exceptions: &mut u32,
) -> Option<InnerEvent> {
    let timestamp = Time::from_micros(entry.timestamp.saturating_mul(1000));
    if entry.r#type == "javascript" {
        if entry.level != bidi_log::Level::Error {
            return None;
        }
        let frames = entry.stack_trace.map(call_frames);
        let first = frames.as_ref().and_then(|frames| frames.first());
        let text = entry.text.unwrap_or_default();
        let (thrown, description) =
            match text.strip_prefix("uncaught exception: ") {
                Some(description) => (true, description),
                None => (false, text.as_str()),
            };
        // Firefox reports other failures here too, like a font that did not
        // download. Those come without a stack and don't name an error type.
        let names_error = description
            .split_once(':')
            .is_some_and(|(name, _)| name.ends_with("Error"));
        if first.is_none() && !thrown && !names_error {
            log::debug!("not an uncaught exception: {text}");
            return None;
        }
        *exceptions += 1;
        // The shape the browser driver gives exceptions, which the default
        // properties rely on.
        return Some(InnerEvent::ExceptionThrown(Box::new(Exception {
            exception_id: *exceptions,
            timestamp: Some(timestamp),
            text: UNCAUGHT.to_string(),
            line: first.map_or(0, |frame| frame.line),
            column: first.map_or(0, |frame| frame.column),
            url: first.map(|frame| frame.url.clone()),
            remote_object: Some(ExceptionRemoteObject {
                type_name: "Object".to_string(),
                subtype: None,
                class_name: None,
                description: Some(description.to_string()),
                value: None,
            }),
            stacktrace: frames,
        })));
    }
    if entry
        .args
        .first()
        .is_some_and(|argument| argument["value"] == REJECTION_MARKER)
    {
        return Some(InnerEvent::RejectionUnhandled(timestamp));
    }
    if let [marker, epoch] = entry.args.as_slice()
        && marker["value"] == QUIESCENCE_MARKER
    {
        return epoch["value"]
            .as_str()
            .and_then(|epoch| epoch.parse().ok())
            .map(InnerEvent::Quiesced);
    }
    let level = match entry.level {
        bidi_log::Level::Error => ConsoleEntryLevel::Error,
        bidi_log::Level::Warn => ConsoleEntryLevel::Warning,
        bidi_log::Level::Debug | bidi_log::Level::Info => return None,
    };
    Some(InnerEvent::ConsoleEntry(ConsoleEntry {
        timestamp,
        level,
        args: entry
            .args
            .iter()
            .map(|argument| {
                console_argument(argument, entry.args.len(), &entry.text)
            })
            .collect(),
        stack_trace: entry.stack_trace.map(|stack_trace| {
            let mut frames = call_frames(stack_trace);
            frames.truncate(CONSOLE_STACK_FRAMES_MAX);
            frames.into()
        }),
    }))
}

#[hotpath::measure]
fn inner_event(
    event: &EventMessage,
    context: &str,
    exceptions: &mut u32,
) -> Result<Option<InnerEvent>> {
    use browsing_context::*;
    let ours = |info: &NavigationInfo| info.context == context;
    let of = |info: NavigationInfo, event| {
        InnerEvent::OfNavigation(info.navigation, Box::new(event))
    };

    Ok(if let Some(bidi_log::EntryAdded(entry)) = event.parse()? {
        log_entry(entry, exceptions)
    } else if let Some(NavigationStarted(info)) = event.parse()? {
        ours(&info).then_some(InnerEvent::NavigationStarted {
            url: info.url,
            id: info.navigation,
        })
    } else if let Some(NavigationCommitted(info)) = event.parse()? {
        ours(&info).then(|| of(info, InnerEvent::NavigationCommitted))
    } else if let Some(NavigationFailed(info)) = event.parse()? {
        ours(&info).then(|| of(info, InnerEvent::NavigationEnded))
    } else if let Some(NavigationAborted(info)) = event.parse()? {
        ours(&info).then(|| of(info, InnerEvent::NavigationEnded))
    } else if let Some(FragmentNavigated(info)) = event.parse()? {
        ours(&info)
            .then_some(InnerEvent::NavigatedWithinDocument { url: info.url })
    } else if let Some(HistoryUpdated(updated)) = event.parse()? {
        (updated.context == context)
            .then_some(InnerEvent::NavigatedWithinDocument { url: updated.url })
    } else if let Some(Load(info)) = event.parse()? {
        ours(&info).then(|| of(info, InnerEvent::Loaded))
    } else if let Some(DomContentLoaded(info)) = event.parse()? {
        // Firefox's error pages for failed navigations never finish loading.
        (ours(&info) && info.url.starts_with("about:"))
            .then(|| of(info, InnerEvent::Loaded))
    } else if let Some(DownloadWillBegin(info)) = event.parse()? {
        ours(&info).then(|| of(info, InnerEvent::DownloadWillBegin))
    } else if let Some(ContextDestroyed(info)) = event.parse()? {
        (info.context == context).then_some(InnerEvent::ContextDestroyed)
    } else if let Some(ContextCreated(info)) = event.parse()? {
        (info.parent.is_none()
            && info.original_opener.as_deref() == Some(context))
        .then_some(InnerEvent::PageOpened {
            context: info.context,
        })
    } else {
        None
    })
}

fn forward_events(
    connection: Connection,
    events: mpmc::Receiver<Arc<EventMessage>>,
    context: String,
    events_tx: mpmc::Sender<InnerEvent>,
) {
    thread::spawn(move || {
        let mut exceptions = 0;
        for event in events {
            let forwarded = match inner_event(&event, &context, &mut exceptions)
            {
                Ok(Some(inner)) => events_tx.send(inner),
                Ok(None) => continue,
                Err(error) => events_tx.send(InnerEvent::Fatal(format!(
                    "failed to decode event: {error:#}"
                ))),
            };
            if forwarded.is_err() {
                return;
            }
        }
        if let Some(error) = connection.events.close_error() {
            let _ = events_tx.send(InnerEvent::Fatal(format!(
                "BiDi connection closed: {error}"
            )));
        }
    });
}

fn run_state_machine(
    context: BrowserContext,
    events_rx: mpmc::Receiver<InnerEvent>,
    mut state: InnerState,
    terminated: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<()> {
                for event in &events_rx {
                    if terminated.load(Ordering::SeqCst) {
                        break;
                    }
                    let before = format!("{state:?}");
                    let event_formatted = format!("{event:?}");
                    process_event(&context, &mut state, event)?;
                    if state.page == Page::Idle {
                        context.navigation_watched.store(0, Ordering::SeqCst);
                    }
                    log::debug!("{before} + {event_formatted} -> {state:?}");
                }
                Ok(())
            },
        ));
        let error = match result {
            Ok(Ok(())) => return,
            Ok(Err(error)) => format!("{error:#}"),
            Err(payload) => match stdx::panic::message(payload.as_ref()) {
                Some(message) => format!("state machine panicked: {message}"),
                None => "state machine panicked".to_string(),
            },
        };
        if terminated.load(Ordering::SeqCst) {
            log::debug!("terminated with error: {error}");
            return;
        }
        log::error!("state machine error: {error}");
        let _ = context
            .sender
            .send(BrowserEvent::Error(Arc::new(anyhow!("{error}"))));
    });
}

/// A navigation is under way: give it a deadline, and watch for its document.
/// Before the first capture there is no document to tell the new one from,
/// and the blank page a tab starts with is complete, so `document_unknown`
/// says whether the current document is already the one we wait for.
#[hotpath::measure]
fn navigating(
    context: &BrowserContext,
    state: &mut InnerState,
    document_unknown: Option<f64>,
) {
    let epoch = state.epoch;
    let events_tx = context.events_tx.clone();
    thread::spawn(move || {
        thread::sleep(NAVIGATION_TIMEOUT);
        let _ = events_tx.send(InnerEvent::NavigationTimedOut(epoch));
    });
    state.navigation += 1;
    if let Some(document) = state.document.or(document_unknown) {
        watch_document(context, state.navigation, document);
    }
}

/// The page became idle, so a state we owe can be captured once it has
/// rendered.
#[hotpath::measure]
fn idle(context: &BrowserContext, state: &mut InnerState) {
    state.page = Page::Idle;
    if state.turn == Turn::Capturing {
        start_quiescence_timer(state.epoch, context);
    }
}

#[hotpath::measure]
fn process_event(
    context: &BrowserContext,
    state: &mut InnerState,
    event: InnerEvent,
) -> Result<()> {
    use Page::*;
    match (state.page, event) {
        (_, InnerEvent::Fatal(error)) => bail!("{error}"),
        (_, InnerEvent::Terminated) => {}
        (Idle, InnerEvent::StateRequested) => idle(context, state),
        (_, InnerEvent::StateRequested) => {}
        (_, InnerEvent::ActionAccepted(action, generation))
            if state.turn == Turn::Awaiting
                && state.generation == generation =>
        {
            match *action {
                BrowserAction::Back => state.history.traversing(-1),
                BrowserAction::Forward => state.history.traversing(1),
                _ => {}
            }
            state.last_action = json::to_value(&*action)?;
            apply_action(*action, context, generation);
            state.turn = Turn::Acting;
        }
        (_, InnerEvent::ActionAccepted(action, generation)) => {
            bail!(
                "action {action:?} for generation {generation} during \
                 {state:?}"
            );
        }
        (
            page,
            InnerEvent::ActionApplied {
                generation,
                succeeded,
            },
        ) => {
            if !succeeded {
                state.history.traversal_failed();
            }
            if state.turn == Turn::Acting && state.generation == generation {
                state.turn = Turn::Capturing;
                // Otherwise the end of the navigation starts the timer.
                if page == Idle {
                    start_quiescence_timer(state.epoch, context);
                }
            }
        }
        // With reloads in quick succession, the events of an earlier
        // navigation can arrive after a later one has started.
        (_, InnerEvent::OfNavigation(id, event)) => {
            if id.is_none()
                || state.navigation_id.is_none()
                || id == state.navigation_id
            {
                return process_event(context, state, *event);
            }
            log::debug!("ignoring {event:?} of an earlier navigation");
        }
        (_, InnerEvent::NavigationStarted { url, id }) => {
            log::debug!("navigating to {url}");
            state.navigation_id = id;
            state.history.navigated(url);
            navigating(context, state, None);
            state.page = Navigating;
        }
        (page, InnerEvent::NavigationCommitted) => {
            state.epoch += 1;
            // The document can be seen before its commit is reported, which
            // stops the watcher.
            if page == Idle
                && let Some(document) = state.document
            {
                watch_document(context, state.navigation, document);
            }
            state.page = Loading;
        }
        (page, InnerEvent::NavigatedWithinDocument { url }) => {
            state.history.navigated(url);
            if page == Navigating {
                idle(context, state);
            }
        }
        // A navigation can end without a new document, e.g. with a download
        // or a response without content.
        (
            Navigating | Loading,
            InnerEvent::Loaded
            | InnerEvent::NavigationEnded
            | InnerEvent::DownloadWillBegin,
        ) => idle(context, state),
        (
            Idle,
            InnerEvent::Loaded
            | InnerEvent::NavigationEnded
            | InnerEvent::DownloadWillBegin,
        ) => {}
        (Navigating | Loading, InnerEvent::DocumentShown(navigation))
            if state.navigation == navigation =>
        {
            idle(context, state)
        }
        (_, InnerEvent::DocumentShown(_)) => {}
        (Navigating, InnerEvent::ConsoleEntry(_)) => {
            state.console_entries.clear();
        }
        (_, InnerEvent::ConsoleEntry(entry)) => {
            state.console_entries.push(entry);
        }
        (_, InnerEvent::RejectionUnhandled(time)) => {
            let unmarked =
                state.exceptions.iter_mut().rev().find(|exception| {
                    exception.text == UNCAUGHT
                        && near(exception.timestamp, time)
                });
            match unmarked {
                Some(exception) => {
                    exception.text = UNCAUGHT_IN_PROMISE.to_string()
                }
                None => state.rejection_pending = Some(time),
            }
        }
        (page, InnerEvent::ExceptionThrown(mut exception)) => {
            if let Some(time) = state.rejection_pending
                && near(exception.timestamp, time)
            {
                exception.text = UNCAUGHT_IN_PROMISE.to_string();
                state.rejection_pending = None;
            }
            state.exceptions.push(*exception);
            if page == Idle && state.turn == Turn::Capturing {
                capture(context, state)?;
            }
        }
        (Idle, InnerEvent::Quiesced(epoch))
            if state.turn == Turn::Capturing && state.epoch == epoch =>
        {
            capture(context, state)?;
        }
        (_, InnerEvent::Quiesced(_)) => {}
        (Navigating | Loading, InnerEvent::NavigationTimedOut(epoch))
            if state.epoch == epoch =>
        {
            bail!(
                "navigation timed out after {NAVIGATION_TIMEOUT:?} during \
                 {state:?}"
            );
        }
        (_, InnerEvent::NavigationTimedOut(_)) => {}
        (_, InnerEvent::ContextDestroyed) => {
            bail!("the page was closed");
        }
        // Close pages opened by the page, and keep driving ours.
        (_, InnerEvent::PageOpened { context: opened }) => {
            log::warn!("closing page {opened} opened by the page");
            context
                .connection
                .post(browsing_context::Close { context: opened })?;
            context.connection.post(browsing_context::Activate {
                context: context.context.clone(),
            })?;
        }
    }
    Ok(())
}

#[hotpath::measure]
fn apply_action(
    action: BrowserAction,
    context: &BrowserContext,
    generation: u64,
) {
    let connection = context.connection.clone();
    let browsing_context = context.context.clone();
    let events_tx = context.events_tx.clone();
    // Not on the state machine's thread, which must keep processing events
    // while the action runs.
    thread::spawn(move || {
        log::debug!("applying: {action:?}");
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                actions::apply(&action, &connection, &browsing_context)
            }));
        let event = match result {
            Ok(Ok(())) => InnerEvent::ActionApplied {
                generation,
                succeeded: true,
            },
            Ok(Err(error)) => {
                log::info!("failed to apply action {action:?}: {error:#}");
                InnerEvent::ActionApplied {
                    generation,
                    succeeded: false,
                }
            }
            Err(_) => InnerEvent::Fatal(format!(
                "worker panicked while applying action {action:?}"
            )),
        };
        let _ = events_tx.send(event);
    });
}

fn near(exception: Option<Time>, rejection: Time) -> bool {
    exception.is_some_and(|exception| {
        exception.as_micros().abs_diff(rejection.as_micros())
            <= REJECTION_WINDOW_MICROS
    })
}

/// A document restored from the back/forward cache does not load again, and
/// BiDi has no event for it being shown. So during a navigation we also look
/// for a complete document other than the one we came from.
fn watch_document(context: &BrowserContext, navigation: u64, document: f64) {
    let connection = context.connection.clone();
    let browsing_context = context.context.clone();
    let events_tx = context.events_tx.clone();
    let watched = context.navigation_watched.clone();
    watched.store(navigation, Ordering::SeqCst);
    thread::spawn(move || {
        while watched.load(Ordering::SeqCst) == navigation {
            thread::sleep(DOCUMENT_POLL_INTERVAL);
            let shown = hotpath::measure_block!(
                "bombadil_bidi::browser::document_poll",
                connection
                    .send(script::Evaluate {
                        expression: "document.readyState === 'complete' \
                                 ? Math.round(performance.timeOrigin * 10) : 0"
                            .to_string(),
                        target: script::Target {
                            context: browsing_context.clone(),
                        },
                        await_promise: false,
                        serialization_options: None,
                        user_activation: false,
                    })
                    .and_then(crate::state::success)
            );
            // Evaluation fails while documents are being swapped.
            let Ok(shown) = shown else { continue };
            let shown = shown["value"].as_f64().unwrap_or(0.0);
            if shown != 0.0 && shown != document {
                let _ = events_tx.send(InnerEvent::DocumentShown(navigation));
                return;
            }
        }
    });
}

/// Report quiescence once the page has rendered a frame, or failed to in time.
///
/// The page reports it through the console, so that every entry logged before
/// the frame is handled before the capture.
fn start_quiescence_timer(epoch: u64, context: &BrowserContext) {
    let connection = context.connection.clone();
    let browsing_context = context.context.clone();
    let events_tx = context.events_tx.clone();
    thread::spawn(move || {
        let frame = hotpath::measure_block!(
            "bombadil_bidi::browser::frame_wait",
            connection
                .request(
                    script::Evaluate {
                        expression: format!(
                            "new Promise((resolve) => \
                         requestAnimationFrame(() => resolve(0)))\
                         .then(() => console.debug('{QUIESCENCE_MARKER}', \
                         '{epoch}'))"
                        ),
                        target: script::Target {
                            context: browsing_context,
                        },
                        await_promise: true,
                        serialization_options: None,
                        user_activation: false,
                    },
                    FRAME_TIMEOUT,
                )
                .and_then(|pending| pending.wait())
        );
        match frame {
            Ok(_) => thread::sleep(QUIESCENCE_MARKER_TIMEOUT),
            Err(error) => log::debug!("no frame before capture: {error:#}"),
        }
        let _ = events_tx.send(InnerEvent::Quiesced(epoch));
    });
}

#[hotpath::measure]
fn capture(context: &BrowserContext, state: &mut InnerState) -> Result<()> {
    state.epoch += 1;
    let captured = BidiState::capture(
        &context.connection,
        &context.context,
        CaptureInput {
            generation: state.generation + 1,
            console_entries: state.console_entries.clone(),
            exceptions: state.exceptions.clone(),
            last_action: &state.last_action,
            specification_bundle: &context.specification_bundle,
            cdp_session: context.cdp_session.as_deref(),
            screenshot: context.screenshots,
            history: &mut state.history,
            coverage_carried: &mut state.coverage_carried,
        },
    );
    match captured {
        Ok(captured) => {
            state.generation = captured.generation;
            state.console_entries.clear();
            state.exceptions.clear();
            state.capture_failures = 0;
            state.document = Some(captured.document);
            state.turn = Turn::Awaiting;
            context
                .sender
                .send(BrowserEvent::StateChanged(Box::new(captured)))?;
        }
        Err(error) if context.terminated.load(Ordering::SeqCst) => {
            log::debug!("state capture failed while terminating: {error:#}");
        }
        // Wait for the document like for any navigation.
        Err(error) if error.is::<NotLoaded>() => {
            log::debug!("not capturing: {error}");
            navigating(context, state, Some(0.0));
            state.page = Page::Loading;
        }
        // The page can navigate away mid-capture.
        Err(error) if state.capture_failures < CAPTURE_FAILURES_MAX => {
            log::warn!("state capture failed, retrying: {error:#}");
            state.capture_failures += 1;
            if state.page == Page::Idle {
                start_quiescence_timer(state.epoch, context);
            }
        }
        Err(error) => {
            return Err(error.context(format!(
                "state capture failed {} times in a row",
                state.capture_failures + 1
            )));
        }
    }
    Ok(())
}
