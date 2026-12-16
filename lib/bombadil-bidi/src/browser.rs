use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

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
use bombadil_browser::js_action::JsAction;
use bombadil_schema::Time;
use crossbeam_channel as mpmc;
use serde_json as json;
use url::Url;

use crate::actions;
use crate::history::HistoryModel;
use crate::instrumentation::instrument_js_coverage;
use crate::state::{BidiState, CaptureInput, NotLoaded};
use bombadil_browser::browser_options::BrowserOptions;
use bombadil_browser::driver::PartialSnapshot;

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

static RUNTIME: LazyLock<String> = LazyLock::new(|| {
    use oxc::{
        allocator::Allocator,
        codegen::Codegen,
        parser::Parser,
        semantic::SemanticBuilder,
        span::SourceType,
        transformer::{TransformOptions, Transformer},
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(
        &allocator,
        include_str!("runtime.ts"),
        SourceType::ts().with_script(true),
    )
    .parse();
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let mut program = parsed.program;
    let scopes = SemanticBuilder::new()
        .build(&program)
        .semantic
        .into_scoping();
    let result = Transformer::new(
        &allocator,
        std::path::Path::new("runtime.ts"),
        &TransformOptions::default(),
    )
    .build_with_scoping(scopes, &mut program);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    Codegen::new().build(&program).code
});

/// How far apart a rejection's marker and its log entry can be.
const REJECTION_WINDOW_MICROS: u64 = 100_000;

const UNCAUGHT: &str = "Uncaught";
const UNCAUGHT_IN_PROMISE: &str = "Uncaught (in promise)";

/// How often we look for a document that was shown without loading.
const DOCUMENT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub enum BrowserEvent {
    StateChanged(Arc<BidiState>, Result<Vec<PartialSnapshot>, String>),
    Error(Arc<anyhow::Error>),
}

#[derive(Debug)]
pub(crate) enum InnerEvent {
    /// Capture the page as it is, without navigating first.
    StateRequested,
    NavigationStarted {
        url: String,
        id: Option<String>,
    },
    NavigationCommitted(Option<String>),
    NavigationEnded(Option<String>),
    /// The URL changed without a new document.
    NavigatedWithinDocument {
        url: String,
        id: Option<String>,
    },
    /// Another document than the one last captured is shown and complete.
    DocumentShown(u64),
    HistoryTraversed,
    ContextDestroyed,
    PageOpened {
        context: String,
    },
    ConsoleEntry(ConsoleEntry),
    ExceptionThrown {
        context: String,
        exception: Box<Exception>,
    },
    RejectionUnhandled(Rejection),
    ActionAccepted(Box<BrowserAction>, u64),
    ActionApplied {
        generation: u64,
        succeeded: bool,
    },
    /// Carry the epoch they were started in.
    Quiesced(u64),
    Terminated,
    Fatal(String),
}

#[derive(Debug, Default)]
enum Page {
    Navigating {
        id: Option<String>,
        committed: bool,
        deadline: Instant,
    },
    WaitingForFrame(Instant),
    #[default]
    Idle,
}

impl Page {
    fn before_commit(&self) -> bool {
        matches!(
            self,
            Self::Navigating {
                committed: false,
                ..
            }
        )
    }
}

#[derive(Debug)]
enum Effect {
    None,
    WatchDocument(u64),
    WaitForFrame,
    Capture,
    Apply(Box<BrowserAction>),
    ClosePage(String),
}

/// Who acts next. The page is not paused while we wait for an action, so it
/// can navigate in any of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Turn {
    /// We owe the runner a state, once the page is idle.
    #[default]
    Capturing,
    /// A state was sent, and we wait for its action.
    Awaiting,
    Acting,
}

#[derive(Debug)]
pub(crate) struct Rejection {
    context: String,
    timestamp: Time,
}

#[derive(Default)]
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
    rejections: Vec<Rejection>,
    last_action: Option<JsAction<String>>,
    history: HistoryModel,
    /// Coverage that failed captures read, for the next state.
    coverage_carried: Coverage,
    // Consecutive failed captures, reset on success.
    capture_failures: u32,
    /// Identifies the document that was last captured.
    document: Option<u64>,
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
    capture_function: String,
    /// Chromium's DevTools session for the page, which has metrics that no
    /// page can read about itself.
    cdp_session: Option<String>,
    screenshots: bool,
    /// The epoch of the active document watcher, or zero.
    navigation_watched: Arc<AtomicU64>,
    terminated: Arc<AtomicBool>,
}

pub struct Browser {
    intercept: String,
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
        options: &BrowserOptions,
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
            viewport: browsing_context::Viewport {
                width: options.emulation.width,
                height: options.emulation.height,
            },
            device_pixel_ratio: DEVICE_PIXEL_RATIO,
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
                    contexts: vec![context.clone()],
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
                        http_only: cookie.http_only,
                        secure: cookie.secure,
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

        let nonce = rand::random::<u128>();
        let rejection = format!("{REJECTION_MARKER}{nonce}");
        let quiescence = format!("{QUIESCENCE_MARKER}{nonce}");
        let specification_bundle: Arc<str> = format!(
            "const quiescenceMarker = '{quiescence}';\n\
             const session = startSession('{rejection}');\nif (!session || window !== top) return;\n\
             {}\n{{ {specification_bundle}\n }}",
            *RUNTIME
        ).into();
        connection.send(script::AddPreloadScript {
            function_declaration: format!("() => {{ {specification_bundle} }}"),
            contexts: vec![context.clone()],
        })?;
        let mut contexts = HashSet::from([context.clone()]);
        if !options.create_target {
            let mut tree = connection
                .send(browsing_context::GetTree {
                    root: Some(context.clone()),
                    max_depth: None,
                })?
                .contexts;
            while let Some(info) = tree.pop() {
                tree.extend(info.children.into_iter().flatten());
                crate::state::evaluate_script(
                    &connection,
                    &info.context,
                    &specification_bundle,
                )?;
                contexts.insert(info.context);
            }
        }

        let (events_tx, events_rx) = mpmc::unbounded();
        let (browser_events_tx, browser_events_rx) = mpmc::bounded(1);
        let terminated = Arc::new(AtomicBool::new(false));
        let intercept = instrument_js_coverage(
            &connection,
            &context,
            options,
            blocks.clone(),
            origin.clone(),
            events_tx.clone(),
            terminated.clone(),
        )?;

        let capture_function = format!(
            "(...args) => globalThis.__bombadilSession?.matches('{rejection}') \
             ? globalThis.__bombadilBidi.capture(...args) : 'null'"
        );
        forward_events(
            connection.clone(),
            events,
            context.clone(),
            contexts,
            rejection,
            quiescence,
            events_tx.clone(),
        );

        let cdp_session = match enable_cdp(&connection, &context) {
            Ok(session) => session,
            Err(error) => {
                log::debug!("no CDP session: {error:#}");
                None
            }
        };
        if let Some(session) = &cdp_session
            && options.instrumentation != InstrumentationConfig::none()
        {
            connection.send(cdp::SendCommand {
                method: "Network.setBypassServiceWorker",
                params: json::json!({"bypass": true}),
                session: session.clone(),
            })?;
        }

        let browser_context = BrowserContext {
            sender: browser_events_tx,
            events_tx: events_tx.clone(),
            connection: connection.clone(),
            context: context.clone(),
            specification_bundle,
            capture_function,
            cdp_session,
            screenshots: options.screenshots,
            navigation_watched: Arc::new(AtomicU64::new(0)),
            terminated: terminated.clone(),
        };
        let mut state = InnerState::default();
        if options.create_target {
            state.navigate(None, false, Instant::now());
        }
        run_state_machine(browser_context, events_rx, state);

        Ok(Browser {
            intercept,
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
        let _ = self.connection.send(network::RemoveIntercept {
            intercept: std::mem::take(&mut self.intercept),
        });
        if self.create_target
            && let Err(error) = self.connection.send(browsing_context::Close {
                context: self.context.clone(),
            })
        {
            log::debug!("failed to close the page: {error:#}");
        }
        let _ = self.connection.send(browser::SetDownloadBehavior {
            download_behavior: None,
        });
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
fn enable_cdp(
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
    for method in ["Performance.enable", "DOM.enable", "CSS.enable"] {
        connection.send(cdp::SendCommand {
            method,
            params: json::json!({}),
            session: session.clone(),
        })?;
    }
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
    rejection: &str,
    quiescence: &str,
) -> Option<InnerEvent> {
    let timestamp = Time::from_micros(entry.timestamp.saturating_mul(1000));
    if entry.r#type == "console" && entry.level == bidi_log::Level::Debug {
        return match entry.args.as_slice() {
            [marker] if marker["value"] == rejection => {
                Some(InnerEvent::RejectionUnhandled(Rejection {
                    context: entry.source.context?,
                    timestamp,
                }))
            }
            [marker, reason] if marker["value"] == rejection => {
                Some(exception_event(
                    entry.source.context?,
                    exceptions,
                    timestamp,
                    UNCAUGHT_IN_PROMISE,
                    reason["value"].as_str()?,
                    None,
                ))
            }
            [marker] if marker["value"] == quiescence => {
                Some(InnerEvent::HistoryTraversed)
            }
            [marker, epoch] if marker["value"] == quiescence => epoch["value"]
                .as_str()?
                .parse()
                .ok()
                .map(InnerEvent::Quiesced),
            _ => None,
        };
    }
    if entry.r#type == "javascript" && entry.level == bidi_log::Level::Error {
        let frames = entry.stack_trace.map(call_frames);
        let first = frames.as_ref().and_then(|frames| frames.first());
        let text = entry.text.unwrap_or_default();
        let (thrown, description) = match text
            .strip_prefix("uncaught exception: ")
            .or_else(|| text.strip_prefix("Uncaught "))
        {
            Some(description) => (true, description),
            None => (false, text.as_str()),
        };
        // Firefox reports other failures here too, like a font that did not
        // download. Those come without a stack and don't name an error type.
        let names_error = description
            .split(':')
            .next()
            .is_some_and(|name| name.ends_with("Error"));
        if first.is_none() && !thrown && !names_error {
            log::debug!("not an uncaught exception: {text}");
            return None;
        }
        return Some(exception_event(
            entry.source.context?,
            exceptions,
            timestamp,
            UNCAUGHT,
            description,
            frames,
        ));
    }
    if entry.r#type != "console" {
        return None;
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
            if frames.first().is_some_and(|frame| {
                frame.name == "bombadilConsole" && frame.url.is_empty()
            }) {
                frames.remove(0);
            }
            frames.truncate(CONSOLE_STACK_FRAMES_MAX);
            frames.into()
        }),
    }))
}

fn exception_event(
    context: String,
    exceptions: &mut u32,
    timestamp: Time,
    text: &str,
    description: &str,
    frames: Option<Vec<CallFrame>>,
) -> InnerEvent {
    *exceptions += 1;
    let first = frames.as_ref().and_then(|frames| frames.first());
    InnerEvent::ExceptionThrown {
        context,
        exception: Box::new(Exception {
            exception_id: *exceptions,
            timestamp: Some(timestamp),
            text: text.to_owned(),
            line: first.map_or(0, |frame| frame.line),
            column: first.map_or(0, |frame| frame.column),
            url: first.map(|frame| frame.url.clone()),
            remote_object: Some(ExceptionRemoteObject {
                type_name: "Object".to_string(),
                subtype: None,
                class_name: None,
                description: Some(description.to_owned()),
                value: None,
            }),
            stacktrace: frames,
        }),
    }
}

#[hotpath::measure]
fn inner_event(
    event: &EventMessage,
    context: &str,
    contexts: &mut HashSet<String>,
    rejection: &str,
    quiescence: &str,
    exceptions: &mut u32,
) -> Result<Option<InnerEvent>> {
    use browsing_context::*;
    let ours = |info: &NavigationInfo| info.context == context;
    let ended = |info: NavigationInfo| {
        ours(&info).then_some(InnerEvent::NavigationEnded(info.navigation))
    };

    Ok(if let Some(bidi_log::EntryAdded(entry)) = event.parse()? {
        if !entry
            .source
            .context
            .as_ref()
            .is_some_and(|id| contexts.contains(id))
        {
            return Ok(None);
        }
        log_entry(entry, exceptions, rejection, quiescence)
    } else if let Some(NavigationStarted(info)) = event.parse()? {
        ours(&info).then_some(InnerEvent::NavigationStarted {
            url: info.url,
            id: info.navigation,
        })
    } else if let Some(NavigationCommitted(info)) = event.parse()? {
        ours(&info).then_some(InnerEvent::NavigationCommitted(info.navigation))
    } else if let Some(NavigationFailed(info)) = event.parse()? {
        ended(info)
    } else if let Some(NavigationAborted(info)) = event.parse()? {
        ended(info)
    } else if let Some(FragmentNavigated(info)) = event.parse()? {
        ours(&info).then_some(InnerEvent::NavigatedWithinDocument {
            url: info.url,
            id: info.navigation,
        })
    } else if let Some(HistoryUpdated(updated)) = event.parse()? {
        (updated.context == context).then_some(
            InnerEvent::NavigatedWithinDocument {
                url: updated.url,
                id: None,
            },
        )
    } else if let Some(Load(info)) = event.parse()? {
        ended(info)
    } else if let Some(DomContentLoaded(info)) = event.parse()? {
        // Firefox's error pages for failed navigations never finish loading.
        info.url
            .starts_with("about:")
            .then(|| ended(info))
            .flatten()
    } else if let Some(DownloadWillBegin(info)) = event.parse()? {
        ended(info)
    } else if let Some(ContextDestroyed(info)) = event.parse()? {
        contexts.remove(&info.context);
        (info.context == context).then_some(InnerEvent::ContextDestroyed)
    } else if let Some(ContextCreated(info)) = event.parse()? {
        if info.parent.as_ref().is_some_and(|id| contexts.contains(id)) {
            contexts.insert(info.context.clone());
        }
        (info.parent.is_none()
            && info
                .original_opener
                .as_ref()
                .is_some_and(|id| contexts.contains(id)))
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
    mut contexts: HashSet<String>,
    rejection: String,
    quiescence: String,
    events_tx: mpmc::Sender<InnerEvent>,
) {
    thread::spawn(move || {
        let mut exceptions = 0;
        for event in events {
            let forwarded = match inner_event(
                &event,
                &context,
                &mut contexts,
                &rejection,
                &quiescence,
                &mut exceptions,
            ) {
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
) {
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<()> {
                while !context.terminated.load(Ordering::SeqCst) {
                    let Some(event) = state.receive(&events_rx)? else {
                        break;
                    };
                    log::debug!("{state:?} + {event:?}");
                    match state.transition(event, Instant::now())? {
                        Effect::None => {}
                        Effect::WatchDocument(document) => {
                            watch_document(&context, state.epoch, document)
                        }
                        Effect::WaitForFrame => {
                            request_frame(&context, state.epoch)
                        }
                        Effect::Capture => capture(&context, &mut state)?,
                        Effect::Apply(action) => {
                            apply_action(*action, &context, state.generation)
                        }
                        Effect::ClosePage(opened) => {
                            log::warn!(
                                "closing page {opened} opened by the page"
                            );
                            context.connection.post(
                                browsing_context::Close { context: opened },
                            )?;
                            context.connection.post(
                                browsing_context::Activate {
                                    context: context.context.clone(),
                                },
                            )?;
                        }
                    }
                    if !matches!(state.page, Page::Navigating { .. }) {
                        context.navigation_watched.store(0, Ordering::SeqCst);
                    }
                }
                Ok(())
            },
        ));
        context.navigation_watched.store(0, Ordering::SeqCst);
        let error = match result {
            Ok(Ok(())) => return,
            Ok(Err(error)) => format!("{error:#}"),
            Err(payload) => match stdx::panic::message(payload.as_ref()) {
                Some(message) => format!("state machine panicked: {message}"),
                None => "state machine panicked".to_string(),
            },
        };
        if context.terminated.load(Ordering::SeqCst) {
            log::debug!("terminated with error: {error}");
            return;
        }
        log::error!("state machine error: {error}");
        let _ = context
            .sender
            .send(BrowserEvent::Error(Arc::new(anyhow!("{error}"))));
    });
}

impl InnerState {
    fn receive(
        &self,
        events: &mpmc::Receiver<InnerEvent>,
    ) -> Result<Option<InnerEvent>> {
        let deadline = match self.page {
            Page::Idle => return Ok(events.recv().ok()),
            Page::WaitingForFrame(deadline)
            | Page::Navigating { deadline, .. } => deadline,
        };
        // A busy event queue must not starve a deadline.
        if Instant::now() < deadline {
            match events.recv_deadline(deadline) {
                Ok(event) => return Ok(Some(event)),
                Err(mpmc::RecvTimeoutError::Disconnected) => return Ok(None),
                Err(mpmc::RecvTimeoutError::Timeout) => {}
            }
        }
        if matches!(self.page, Page::Navigating { .. }) {
            bail!("navigation timed out after {NAVIGATION_TIMEOUT:?}");
        }
        Ok(Some(InnerEvent::Quiesced(self.epoch)))
    }

    fn navigate(&mut self, id: Option<String>, committed: bool, now: Instant) {
        self.epoch += 1;
        self.page = Page::Navigating {
            id,
            committed,
            deadline: now + NAVIGATION_TIMEOUT,
        };
    }

    fn idle(&mut self, now: Instant) -> Effect {
        if self.turn == Turn::Capturing {
            self.wait_for_frame(now);
            Effect::WaitForFrame
        } else {
            self.page = Page::Idle;
            Effect::None
        }
    }

    fn wait_for_frame(&mut self, now: Instant) {
        self.page = Page::WaitingForFrame(now + FRAME_TIMEOUT);
    }

    fn awaiting_traversal(&self) -> bool {
        matches!(self.last_action, Some(JsAction::Back | JsAction::Forward))
            && matches!(
                self.page,
                Page::Navigating {
                    id: None,
                    committed: false,
                    ..
                }
            )
    }

    #[hotpath::measure]
    fn transition(
        &mut self,
        event: InnerEvent,
        now: Instant,
    ) -> Result<Effect> {
        use InnerEvent::*;
        match event {
            Fatal(error) => bail!("{error}"),
            ContextDestroyed => bail!("the page was closed"),
            Terminated => {}
            PageOpened { context } => return Ok(Effect::ClosePage(context)),
            StateRequested => {
                if matches!(self.page, Page::Idle) {
                    return Ok(self.idle(now));
                }
            }
            ActionAccepted(action, generation) => {
                if self.turn != Turn::Awaiting || self.generation != generation
                {
                    bail!(
                        "action {action:?} for generation {generation} during {self:?}"
                    );
                }
                let delta = match *action {
                    BrowserAction::Back => -1,
                    BrowserAction::Forward => 1,
                    _ => 0,
                };
                if delta != 0 {
                    self.history.traversing(delta);
                    // A traversal can commit without a navigationStarted event.
                    if matches!(self.page, Page::Idle) {
                        self.navigate(None, false, now);
                    }
                }
                self.last_action = Some(JsAction::from(&*action));
                self.turn = Turn::Acting;
                return Ok(Effect::Apply(action));
            }
            ActionApplied {
                generation,
                succeeded,
            } => {
                if self.turn == Turn::Acting && self.generation == generation {
                    if !succeeded {
                        self.history.traversal_failed();
                    }
                    self.turn = Turn::Capturing;
                    if self.awaiting_traversal() {
                        if !succeeded {
                            return Ok(self.idle(now));
                        }
                        if let Some(document) = self.document {
                            return Ok(Effect::WatchDocument(document));
                        }
                    }
                    if matches!(self.page, Page::Idle) {
                        return Ok(self.idle(now));
                    }
                }
            }
            NavigationStarted { url, id } => {
                self.history.navigated(url);
                self.navigate(id, false, now);
                if let Some(document) = self.document {
                    return Ok(Effect::WatchDocument(document));
                }
            }
            NavigationCommitted(Some(id))
            | NavigationEnded(Some(id))
            | NavigatedWithinDocument { id: Some(id), .. }
                if matches!(&self.page, Page::Navigating { id: Some(current), .. } if current != &id) =>
            {
                log::debug!("ignoring event for earlier navigation {id}");
            }
            NavigationCommitted(_) => {
                if let Page::Navigating { committed, .. } = &mut self.page {
                    *committed = true;
                }
            }
            NavigationEnded(_) => {
                if matches!(self.page, Page::Navigating { .. }) {
                    return Ok(self.idle(now));
                }
            }
            NavigatedWithinDocument { url, .. } => {
                self.history.navigated(url);
                if self.page.before_commit() {
                    return Ok(self.idle(now));
                }
            }
            HistoryTraversed => {
                if self.awaiting_traversal() {
                    return Ok(self.idle(now));
                }
            }
            DocumentShown(epoch) => {
                if self.epoch == epoch
                    && matches!(self.page, Page::Navigating { .. })
                {
                    return Ok(self.idle(now));
                }
            }
            ConsoleEntry(entry) => self.console_entries.push(entry),
            RejectionUnhandled(rejection) => self.rejections.push(rejection),
            ExceptionThrown {
                context,
                mut exception,
            } => {
                if let Some(timestamp) = exception.timestamp
                    && let Some(index) =
                        self.rejections.iter().position(|rejection| {
                            rejection.context == context
                                && timestamp
                                    .as_micros()
                                    .abs_diff(rejection.timestamp.as_micros())
                                    <= REJECTION_WINDOW_MICROS
                        })
                {
                    self.rejections.remove(index);
                    exception.text = UNCAUGHT_IN_PROMISE.to_owned();
                }
                self.exceptions.push(*exception);
            }
            Quiesced(epoch) => {
                if self.epoch == epoch
                    && matches!(self.page, Page::WaitingForFrame(_))
                {
                    self.epoch += 1;
                    self.page = Page::Idle;
                    return Ok(Effect::Capture);
                }
            }
        }
        Ok(Effect::None)
    }
}

#[hotpath::measure]
fn apply_action(
    action: BrowserAction,
    context: &BrowserContext,
    generation: u64,
) {
    let connection = context.connection.clone();
    let browsing_context = context.context.clone();
    let cdp_session = context.cdp_session.clone();
    let events_tx = context.events_tx.clone();
    // Not on the state machine's thread, which must keep processing events
    // while the action runs.
    thread::spawn(move || {
        log::debug!("applying: {action:?}");
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                actions::apply(
                    &action,
                    &connection,
                    &browsing_context,
                    cdp_session.as_deref(),
                )
            }));
        let event = match result {
            Ok(Ok(())) => InnerEvent::ActionApplied {
                generation,
                succeeded: true,
            },
            Ok(Err(error)) if error.is::<actions::UnsupportedAction>() => {
                InnerEvent::Fatal(error.to_string())
            }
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

/// A document restored from the back/forward cache does not load again, and
/// BiDi has no event for it being shown. So during a navigation we also look
/// for a complete document other than the one we came from.
fn watch_document(context: &BrowserContext, epoch: u64, document: u64) {
    let connection = context.connection.clone();
    let browsing_context = context.context.clone();
    let events_tx = context.events_tx.clone();
    let watched = context.navigation_watched.clone();
    let terminated = context.terminated.clone();
    watched.store(epoch, Ordering::SeqCst);
    thread::spawn(move || {
        loop {
            thread::sleep(DOCUMENT_POLL_INTERVAL);
            if watched.load(Ordering::SeqCst) != epoch
                || terminated.load(Ordering::SeqCst)
                || connection.events.close_error().is_some()
            {
                return;
            }
            let shown = hotpath::measure_block!(
                "bombadil_bidi::browser::document_poll",
                connection
                    .send(script::Evaluate {
                        expression: "document.readyState === 'complete' \
                                 ? (globalThis.__bombadilBidi?.identity ?? 1) : 0"
                            .to_string(),
                        target: script::Target {
                            context: browsing_context.clone(),
                        },
                        await_promise: false,
                        user_activation: false,
                    })
                    .and_then(crate::state::success)
            );
            // Evaluation fails while documents are being swapped.
            let Ok(shown) = shown else { continue };
            let shown = shown["value"].as_u64().unwrap_or(0);
            if shown != 0 && shown != document {
                let _ = events_tx.send(InnerEvent::DocumentShown(epoch));
                return;
            }
        }
    });
}

/// Report quiescence once the page has rendered a frame, or failed to in time.
///
/// The page reports it through the console, so that every entry logged before
/// the frame is handled before the capture.
fn request_frame(context: &BrowserContext, epoch: u64) {
    if let Err(error) = context.connection.post(script::Evaluate {
        expression: format!("globalThis.__bombadilBidi?.quiesce('{epoch}')"),
        target: script::Target {
            context: context.context.clone(),
        },
        await_promise: false,
        user_activation: false,
    }) {
        log::debug!("no frame before capture: {error:#}");
    }
}

#[hotpath::measure]
fn capture(context: &BrowserContext, state: &mut InnerState) -> Result<()> {
    let captured = BidiState::capture(
        &context.connection,
        &context.context,
        CaptureInput {
            generation: state.generation + 1,
            console_entries: state.console_entries.clone(),
            exceptions: state.exceptions.clone(),
            last_action: state.last_action.as_ref(),
            specification_bundle: &context.specification_bundle,
            capture_function: &context.capture_function,
            cdp_session: context.cdp_session.as_deref(),
            screenshot: context.screenshots,
            history: &mut state.history,
            coverage_carried: &mut state.coverage_carried,
        },
    );
    match captured {
        Ok(captured) => {
            state.generation = captured.state.generation;
            state.console_entries.clear();
            state.exceptions.clear();
            state.rejections.clear();
            state.capture_failures = 0;
            state.document = Some(captured.document);
            state.turn = Turn::Awaiting;
            context.sender.send(BrowserEvent::StateChanged(
                Arc::new(captured.state),
                captured.snapshots,
            ))?;
        }
        Err(error) if context.terminated.load(Ordering::SeqCst) => {
            log::debug!("state capture failed while terminating: {error:#}");
        }
        // Wait for the document like for any navigation.
        Err(error) if error.is::<NotLoaded>() => {
            log::debug!("not capturing: {error}");
            state.navigate(None, true, Instant::now());
            watch_document(context, state.epoch, 0);
        }
        // The page can navigate away mid-capture.
        Err(error) if state.capture_failures < CAPTURE_FAILURES_MAX => {
            log::warn!("state capture failed, retrying: {error:#}");
            state.capture_failures += 1;
            state.wait_for_frame(Instant::now());
            request_frame(context, state.epoch);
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

#[cfg(test)]
mod tests {
    use super::{InnerEvent::*, *};
    use hegel::{
        TestCase,
        generators::{booleans, integers},
    };

    #[hegel::test]
    fn only_the_latest_navigation_can_trigger_capture(tc: TestCase) {
        let now = Instant::now();
        let mut state = InnerState {
            document: Some(7),
            ..Default::default()
        };
        let start = |id: u8| NavigationStarted {
            id: Some(id.to_string()),
            url: "https://example.com/".into(),
        };
        let count = tc.draw(integers::<u8>().min_value(2).max_value(16));
        let stale = tc.draw(integers::<u8>().max_value(count - 2));
        let mut old_epoch = 0;
        for id in 0..count {
            assert!(matches!(
                state.transition(start(id), now).unwrap(),
                Effect::WatchDocument(7)
            ));
            if id == stale {
                old_epoch = state.epoch;
            }
        }
        for event in [
            NavigationCommitted(Some(stale.to_string())),
            NavigationEnded(Some(stale.to_string())),
            NavigatedWithinDocument {
                url: "https://example.com/#old".into(),
                id: Some(stale.to_string()),
            },
            DocumentShown(old_epoch),
        ] {
            assert!(matches!(
                state.transition(event, now).unwrap(),
                Effect::None
            ));
            assert!(state.page.before_commit());
        }
        let id = Some((count - 1).to_string());
        let end = match tc.draw(integers::<u8>().max_value(2)) {
            0 => DocumentShown(state.epoch),
            1 => NavigationEnded(id),
            _ => NavigatedWithinDocument {
                url: "https://example.com/#new".into(),
                id,
            },
        };
        assert!(matches!(
            state.transition(end, now).unwrap(),
            Effect::WaitForFrame
        ));
        assert!(matches!(
            state.transition(Quiesced(old_epoch), now).unwrap(),
            Effect::None
        ));
        let epoch = state.epoch;
        assert!(matches!(
            state.transition(Quiesced(epoch), now).unwrap(),
            Effect::Capture
        ));
        assert!(matches!(
            state.transition(Quiesced(epoch), now).unwrap(),
            Effect::None
        ));
    }

    #[hegel::test]
    fn capture_waits_for_both_action_and_navigation(tc: TestCase) {
        let now = Instant::now();
        let generation = tc.draw(integers::<u64>().min_value(1));
        let mut state = InnerState {
            generation,
            turn: Turn::Awaiting,
            ..Default::default()
        };
        let action = |id| ActionAccepted(Box::new(BrowserAction::Reload), id);
        assert!(state.transition(action(generation - 1), now).is_err());
        assert!(matches!(
            state.transition(action(generation), now).unwrap(),
            Effect::Apply(_)
        ));
        state.navigate(Some("reload".into()), false, now);
        state.transition(NavigationCommitted(None), now).unwrap();
        let fragment = NavigatedWithinDocument {
            url: "https://example.com/#top".into(),
            id: None,
        };
        assert!(matches!(
            state.transition(fragment, now).unwrap(),
            Effect::None
        ));
        let applied = |generation| ActionApplied {
            generation,
            succeeded: true,
        };
        state.transition(applied(generation - 1), now).unwrap();
        assert_eq!(state.turn, Turn::Acting);
        let mut events = [applied(generation), NavigationEnded(None)];
        if tc.draw(booleans()) {
            events.reverse();
        }
        let [first, second] = events;
        assert!(matches!(
            state.transition(first, now).unwrap(),
            Effect::None
        ));
        assert!(matches!(
            state.transition(second, now).unwrap(),
            Effect::WaitForFrame
        ));
    }

    #[test]
    fn expired_deadlines_take_priority_over_queued_events() {
        let (tx, rx) = mpmc::unbounded();
        tx.send(StateRequested).unwrap();
        let now = Instant::now();
        let mut state = InnerState::default();
        state.navigate(None, false, now - NAVIGATION_TIMEOUT);
        assert!(
            state
                .receive(&rx)
                .unwrap_err()
                .to_string()
                .contains("navigation timed out")
        );
        state
            .transition(NavigationEnded(None), now - FRAME_TIMEOUT)
            .unwrap();
        let event = state.receive(&rx).unwrap().unwrap();
        assert!(matches!(
            state.transition(event, now).unwrap(),
            Effect::Capture
        ));
        assert!(matches!(rx.try_recv(), Ok(StateRequested)));
    }
}
