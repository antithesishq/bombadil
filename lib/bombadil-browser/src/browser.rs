use anyhow::{Context, ensure};
use anyhow::{Result, anyhow, bail};
use base64::Engine;
use bombadil_schema::Time;
use cdp::MethodType;
use cdp::types::try_match;
use cdp_protocol::cdp::browser_protocol::emulation;
use cdp_protocol::cdp::browser_protocol::network::{self};
use cdp_protocol::cdp::browser_protocol::page::{
    self, FrameId, NavigationType,
};
use cdp_protocol::cdp::browser_protocol::target::{self, SessionId, TargetId};
use cdp_protocol::cdp::browser_protocol::{browser, dom};
use cdp_protocol::cdp::browser_protocol::{css, performance};
use cdp_protocol::cdp::js_protocol::debugger::{self, CallFrameId};
use cdp_protocol::cdp::js_protocol::runtime::{self};
use crossbeam_channel as mpmc;
use log;
use serde::Deserialize;
use serde_json as json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use url::Url;

use crate::browser::actions::{ActionOptions, BrowserAction};
use crate::browser::inbox::{InboxReceiver, InboxSender, inbox};
use crate::browser::screenshots::{FrameControl, ScreencastFrame};
use crate::browser::state::Generation;
use crate::browser::state::{
    BrowserState, ConsoleEntries, ConsoleEntry, Exception, Screenshot,
};
use crate::browser_options::BrowserOptions;
use crate::chromium::Chromium;
use crate::cookie::build_cookie_param;
use crate::instrumentation::{BlockRegistry, InstrumentationConfig};

pub mod actions;
pub mod evaluation;
mod inbox;
pub mod instrumentation;
pub mod quiescence;
pub mod screenshots;
pub mod state;

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BrowserEvent {
    StateChanged(BrowserState),
    Error(Arc<anyhow::Error>),
}

#[derive(Debug, Default)]
struct InnerStateShared {
    generation: Generation,
    console_entries: ConsoleEntries,
    exceptions: Vec<Exception>,
    screenshot: Option<Screenshot>,
    execution_context_id: Option<String>,
    // Consecutive failed captures, reset on success.
    capture_failures: u32,
}

#[derive(Debug)]
struct InnerState {
    kind: InnerStateKind,
    shared: InnerStateShared,
}

enum InnerStateKind {
    Pausing,
    Paused,
    Resuming(Box<BrowserAction>),
    Navigating {
        url: String,
        navigation_type: Option<page::FrameStartedNavigatingNavigationType>,
    },
    Loading,
    Running,
    Acting,
}

impl std::fmt::Debug for InnerStateKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pausing => write!(f, "Pausing"),
            Self::Paused => write!(f, "Paused"),
            Self::Resuming(action) => {
                f.debug_tuple("Resuming").field(action).finish()
            }
            Self::Navigating {
                url,
                navigation_type,
            } => f
                .debug_struct("Navigating")
                .field("url", url)
                .field("navigation_type", navigation_type)
                .finish(),
            Self::Loading => write!(f, "Loading"),
            Self::Running => write!(f, "Running"),
            Self::Acting => write!(f, "Acting"),
        }
    }
}

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
enum InnerEvent {
    StateRequested(StateRequestReason, Generation),
    Loaded,
    Paused {
        reason: debugger::PausedReason,
        exception: Option<json::Value>,
        call_frame_id: Option<CallFrameId>,
    },
    Resumed,
    FrameNavigating {
        frame_id: FrameId,
        // Only available after EventFrameRequestedNavigation.
        reason: Option<page::ClientNavigationReason>,
        // Only available after EventFrameStartedNavigating.
        navigation_type: Option<page::FrameStartedNavigatingNavigationType>,
        url: String,
    },
    FrameNavigated(FrameId, NavigationType),
    DownloadWillBegin {
        frame_id: FrameId,
        url: String,
    },
    ExecutionContextCreated(String, FrameId),
    ExecutionContextDestroyed(String),
    TargetDestroyed(TargetId),
    PageOpened {
        target_id: TargetId,
        opener_id: TargetId,
    },
    ConsoleEntry(ConsoleEntry),
    ActionAccepted(BrowserAction, Generation),
    ActionApplied(Generation),
    ExceptionThrown(Exception),
    Quiesced(Generation),
    NavigationTimedOut(Generation),
    Fatal(String),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum StateRequestReason {
    Start,
    Quiesced,
}

pub(crate) const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(30);

const CAPTURE_FAILURES_MAX: u32 = 5;

struct BrowserContext {
    sender: mpmc::Sender<BrowserEvent>,
    events_tx: InboxSender<InnerEvent>,
    connection: cdp::Connection,
    target_id: TargetId,
    frame_id: FrameId,
    session_id: SessionId,
    latest_frame: Arc<Mutex<Option<Arc<ScreencastFrame>>>>,
    frame_control: Option<FrameControl>,
    #[allow(unused, reason = "this is going into the scripts soon")]
    origin: Url,
    browser_options: BrowserOptions,
}

pub struct Browser {
    browser_events_rx: mpmc::Receiver<BrowserEvent>,
    events_tx: InboxSender<InnerEvent>,
    connection: cdp::Connection,
    target_id: TargetId,
    session_id: SessionId,
    frame_id: FrameId,
    origin: Url,
    create_target: bool,
    terminated: Arc<AtomicBool>,
    crashed: Arc<OnceLock<String>>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

impl Browser {
    pub fn new(
        origin: &Url,
        browser_options: &BrowserOptions,
        chromium: &Chromium,
        blocks: &BlockRegistry,
    ) -> Result<Self> {
        let connection = cdp::Connection::connect(
            chromium.web_socket_remote_debugger.to_string(),
        )?;

        let (events_tx, events_rx) = inbox(32);
        let (browser_events_tx, browser_events_rx) =
            mpmc::bounded::<BrowserEvent>(1);

        let (target_id, session_id, frame_control) = if browser_options
            .create_target
        {
            let with_frame_control = if chromium.begin_frame_control {
                create_target_with_frame_control(&connection)?
            } else {
                None
            };
            match with_frame_control {
                Some((target_id, session_id, frame_control)) => {
                    (target_id, session_id, Some(frame_control))
                }
                None => {
                    let (target_id, session_id) = create_target(&connection)?;
                    (target_id, session_id, None)
                }
            }
        } else {
            let (target_id, session_id) = find_page(&connection)?;
            (target_id, session_id, None)
        };
        log::info!("frame control: {}", frame_control.is_some());

        let terminated = Arc::new(AtomicBool::new(false));
        if let Some(frame_control) = &frame_control {
            frame_control.start_background_loop(terminated.clone());
        }

        let frame_id = connection
            .send(page::GetFrameTreeParams::default(), Some(&session_id))?
            .frame_tree
            .frame
            .id;

        let latest_frame = Arc::new(Mutex::new(None));

        if frame_control.is_none() {
            screenshots::screencast_start(
                &connection,
                &session_id,
                browser_options.emulation.width,
                browser_options.emulation.height,
                latest_frame.clone(),
            )?;
        }

        let crashed = Arc::new(OnceLock::new());
        forward_inner_events(
            &connection,
            frame_id.clone(),
            target_id.clone(),
            crashed.clone(),
            events_tx.clone(),
        )?;
        // Observe new tabs and their opener IDs without attaching to them.
        connection.send(target::SetDiscoverTargetsParams::new(true), None)?;
        log::debug!(
            "browser debugger session={:?}, target={:?}, frame={:?}",
            session_id,
            target_id,
            frame_id,
        );

        connection.send(runtime::EnableParams::default(), Some(&session_id))?;
        connection.send(dom::EnableParams::default(), Some(&session_id))?;
        connection.send(css::EnableParams::default(), Some(&session_id))?;
        connection.send(page::EnableParams::default(), Some(&session_id))?;
        connection
            .send(debugger::EnableParams::default(), Some(&session_id))?;
        connection.send(network::EnableParams::default(), Some(&session_id))?;
        connection
            .send(performance::EnableParams::default(), Some(&session_id))?;

        if let Some(policy) = &browser_options.virtual_time_policy {
            connection.send(
                emulation::SetVirtualTimePolicyParams {
                    policy: policy.into(),
                    budget: None,
                    max_virtual_time_task_starvation_count: None,
                    initial_virtual_time: Some(network::TimeSinceEpoch::new(0)),
                },
                Some(&session_id),
            )?;
        }

        if !browser_options.extra_headers.is_empty() {
            let headers = browser_options
                .extra_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.expose().into()))
                .collect::<json::Map<_, _>>();
            connection.send(
                network::SetExtraHttpHeadersParams::new(network::Headers::new(
                    json::Value::Object(headers),
                )),
                Some(&session_id),
            )?;
        }

        if !browser_options.cookies.is_empty() {
            // Unlike a static Cookie request header, these become real browser
            // cookies and are sent on every navigation, which is what client-side
            // auth flows (e.g. MSAL) rely on. Plain NAME=VALUE scopes to the
            // origin URL; Set-Cookie attributes (Domain, Path, etc.) override that.
            let cookies = browser_options
                .cookies
                .iter()
                .map(|cookie| build_cookie_param(cookie, origin))
                .collect::<Result<Vec<_>>>()?;
            connection.send(
                network::SetCookiesParams::new(cookies),
                Some(&session_id),
            )?;
        }

        // Prevent file downloads to avoid getting stuck
        connection.send(
            browser::SetDownloadBehaviorParams::builder()
                .behavior(browser::SetDownloadBehaviorBehavior::AllowAndName)
                .events_enabled(true)
                .download_path(
                    browser_options.downloads_directory.to_string_lossy(),
                )
                .build()
                .map_err(|s| {
                    anyhow!(s).context("build SetDownloadBehaviorParams failed")
                })?,
            Some(&session_id),
        )?;

        for permission in &browser_options.grant_permissions {
            connection.send(
                browser::SetPermissionParams::builder()
                    .permission(browser::PermissionDescriptor::new(permission))
                    .setting(browser::PermissionSetting::Granted)
                    .build()
                    .map_err(|s| {
                        anyhow!(s).context("build SetPermissionParams failed")
                    })?,
                Some(&session_id),
            )?;
        }

        connection.send(
            emulation::SetDeviceMetricsOverrideParams::builder()
                .width(browser_options.emulation.width)
                .height(browser_options.emulation.height)
                .device_scale_factor(
                    browser_options.emulation.device_scale_factor,
                )
                .mobile(false)
                .scale(1)
                .build()
                .map_err(|err| {
                    anyhow!(err)
                        .context("build SetDeviceMetricsOverrideParams failed")
                })?,
            Some(&session_id),
        )?;

        auto_accept_dialogs(
            connection.clone(),
            &session_id,
            events_tx.clone(),
        )?;

        let context = BrowserContext {
            sender: browser_events_tx,
            events_tx: events_tx.clone(),
            connection: connection.clone(),
            target_id: target_id.clone(),
            frame_id: frame_id.clone(),
            session_id: session_id.clone(),
            latest_frame,
            frame_control,
            origin: origin.clone(),
            browser_options: browser_options.clone(),
        };

        // Just enabling interception makes some Chromium versions fail
        // preflighted cross-origin requests.
        if browser_options.instrumentation != InstrumentationConfig::none() {
            let instrumentation_errors =
                instrumentation::instrument_js_coverage(
                    connection.clone(),
                    &session_id,
                    browser_options.instrumentation.clone(),
                    blocks.clone(),
                    origin.clone(),
                )?;
            let events_tx = events_tx.clone();
            thread::spawn(move || {
                if let Ok(error) = instrumentation_errors.recv() {
                    let _ =
                        events_tx.send(InnerEvent::Fatal(format!("{error:#}")));
                }
            });
        }

        let state_shared = InnerStateShared::default();
        let state_initial = InnerState {
            kind: if browser_options.create_target {
                InnerStateKind::Navigating {
                    url: context.origin.clone().into(),
                    navigation_type: None,
                }
            } else {
                start_quiescence_timer(
                    state_shared.generation,
                    &context,
                    "initial state",
                )?;
                InnerStateKind::Running
            },
            shared: state_shared,
        };
        run_state_machine(
            context,
            events_rx,
            state_initial,
            terminated.clone(),
        );

        Ok(Browser {
            browser_events_rx,
            events_tx,
            connection,
            target_id,
            session_id,
            frame_id,
            origin: origin.clone(),
            create_target: browser_options.create_target,
            terminated,
            crashed,
        })
    }

    pub fn initiate(&mut self) -> Result<()> {
        if self.create_target {
            let connection = self.connection.clone();
            let session_id = self.session_id.clone();
            let frame_id = self.frame_id.clone();
            let origin = self.origin.to_string();

            log::info!("going to origin");
            connection.post(
                page::NavigateParams {
                    url: origin,
                    referrer: None,
                    transition_type: None,
                    frame_id: Some(frame_id),
                    referrer_policy: None,
                },
                Some(&session_id),
            )?;
        } else {
            let _ = self.events_tx.send(InnerEvent::StateRequested(
                StateRequestReason::Start,
                Generation::default(),
            ));
            log::debug!(
                "using externally managed debugger, not doing anything on init"
            )
        }
        Ok(())
    }

    pub fn terminate(&mut self) -> Result<()> {
        if self.terminated.swap(true, Ordering::SeqCst) {
            // Already terminated.
            return Ok(());
        }
        log::info!("terminating browser");
        if self.create_target
            && let Err(error) = self.connection.post(
                target::CloseTargetParams::new(self.target_id.clone()),
                Some(&self.session_id),
            )
        {
            log::error!("failed to close created target: {:#}", error);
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
        state: Arc<BrowserState>,
    ) -> Result<()> {
        self.events_tx
            .send(InnerEvent::ActionAccepted(action, state.generation))?;
        Ok(())
    }

    /// Says how the page under test crashed, once it has.
    pub fn crashed(&self) -> Option<&str> {
        self.crashed.get().map(String::as_str)
    }

    pub fn origin(&self) -> &Url {
        &self.origin
    }

    pub fn ensure_script_evaluated(&self, script: &str) -> Result<()> {
        self.connection.send(
            page::AddScriptToEvaluateOnNewDocumentParams {
                source: script.into(),
                world_name: None,
                include_command_line_api: Some(false),
                run_immediately: Some(true),
            },
            Some(&self.session_id),
        )?;
        Ok(())
    }
}

/// Auto-accept JavaScript dialogs (alert, confirm, prompt, beforeunload)
/// so they never block the test run.
fn auto_accept_dialogs(
    connection: cdp::Connection,
    session_id: &SessionId,
    events_tx: InboxSender<InnerEvent>,
) -> Result<()> {
    let events = connection
        .events
        .subscribe::<page::EventJavascriptDialogOpening>();
    let session_id = session_id.clone();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<()> {
                while let Some(event) = events.next()? {
                    log::debug!(
                        "auto-accepting JavaScript dialog: \
                     type={:?} message={:?}",
                        event.r#type,
                        event.message
                    );
                    connection.post(
                        page::HandleJavaScriptDialogParams::builder()
                            .accept(true)
                            .build()
                            .expect("build HandleJavaScriptDialogParams"),
                        Some(&session_id),
                    )?;
                }
                Ok(())
            },
        ));
        let error = match result {
            Ok(Ok(())) => return,
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => "worker panicked".to_string(),
        };
        log::error!("JavaScript dialog worker failed: {error}");
        let _ = events_tx.send(InnerEvent::Fatal(format!(
            "JavaScript dialog worker failed: {error}"
        )));
    });
    Ok(())
}

fn forward_inner_events(
    connection: &cdp::Connection,
    frame_id: FrameId,
    target_id: TargetId,
    crashed: Arc<OnceLock<String>>,
    events_tx: InboxSender<InnerEvent>,
) -> Result<()> {
    let event_source = connection.events.clone();
    let events = connection.events.methods([
        runtime::EventExecutionContextCreated::method_id(),
        runtime::EventExecutionContextDestroyed::method_id(),
        page::EventLoadEventFired::method_id(),
        debugger::EventPaused::method_id(),
        debugger::EventResumed::method_id(),
        runtime::EventExceptionThrown::method_id(),
        page::EventFrameRequestedNavigation::method_id(),
        page::EventFrameStartedNavigating::method_id(),
        page::EventFrameNavigated::method_id(),
        page::EventFrameStoppedLoading::method_id(),
        browser::EventDownloadWillBegin::method_id(),
        target::EventTargetDestroyed::method_id(),
        target::EventTargetCreated::method_id(),
        target::EventTargetCrashed::method_id(),
        runtime::EventConsoleApiCalled::method_id(),
    ]);

    let _ = thread::spawn(move || {
        let error_tx = events_tx.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<()> {
                for event in events {
                    let event_session_id = &event.session_id;
                    let inner_event = try_match!(event, {
                    runtime::EventExecutionContextCreated: event => {
                        #[derive(Deserialize)]
                        struct AuxData {
                            #[serde(rename = "frameId")]
                            frame_id: Option<FrameId>,
                            #[serde(rename = "isDefault")]
                            is_default: bool,
                        }
                        if let Some(aux) = event.context.aux_data {
                            let aux = json::from_value::<AuxData>(aux)?;
                            if aux.is_default {
                                aux.frame_id.map(|frame_id| {
                                    InnerEvent::ExecutionContextCreated(
                                        event.context.unique_id.clone(),
                                        frame_id,
                                    )
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    },
                    runtime::EventExecutionContextDestroyed: event => {
                        Some(InnerEvent::ExecutionContextDestroyed(event.execution_context_unique_id.clone()))
                    },
                    page::EventLoadEventFired => {
                        Some(InnerEvent::Loaded)
                    },
                    debugger::EventPaused: event => {
                        log::debug!(
                            "forwarding Debugger.paused: session={:?}, reason={:?}, call_frame={:?}, location={:?}",
                            event_session_id,
                            event.reason,
                            event.call_frames.first().map(|frame| &frame.call_frame_id),
                            event.call_frames.first().map(|frame| &frame.location),
                        );
                        Some(InnerEvent::Paused {
                            reason: event.reason.clone(),
                            exception: event.data.clone(),
                            call_frame_id: event
                                .call_frames
                                .first()
                                .map(|f| f.call_frame_id.clone()),
                        })
                    },
                    debugger::EventResumed => {
                        log::debug!("forwarding Debugger.resumed: session={:?}", event_session_id);
                        Some(InnerEvent::Resumed)
                    },
                    runtime::EventExceptionThrown: event => {
                        Some(InnerEvent::ExceptionThrown(Exception::from_exception_details(event.exception_details, Some(Time::from_micros(
                            (*event.timestamp.inner() * 1000.0) as u64,
                        )))))
                    },
                    page::EventFrameRequestedNavigation: nav => {
                        if nav.frame_id == frame_id {
                            Some(InnerEvent::FrameNavigating {
                                frame_id: nav.frame_id.clone(),
                                reason: Some(nav.reason.clone()),
                                navigation_type: None,
                                url: nav.url.clone(),
                            })
                        } else { None }
                    },
                    page::EventFrameStartedNavigating: nav => {
                        if nav.frame_id == frame_id {
                            Some (InnerEvent::FrameNavigating{
                                frame_id:nav.frame_id.clone(), 
                                reason: None, 
                                navigation_type: Some(nav.navigation_type.clone()),
                                url: nav.url.clone(),
                            })
                        } else { None }
                    },
                    page::EventFrameNavigated: nav => {
                        if nav.frame.id == frame_id {
                            Some (InnerEvent::FrameNavigated(
                                    nav.frame.id.clone(),
                                    nav.r#type.clone(),
                            ))
                        } else { None }
                    },
                    page::EventFrameStoppedLoading: event => {
                        if event.frame_id == frame_id {
                            Some(InnerEvent::Loaded)
                        } else { None }
                    },
                    browser::EventDownloadWillBegin: event => {
                        if event.frame_id == frame_id {
                            Some(InnerEvent::DownloadWillBegin {
                                frame_id: event.frame_id.clone(),
                                url: event.url.clone(),
                            })
                        } else { None }
                    },
                    target::EventTargetDestroyed: event => {
                        Some(InnerEvent::TargetDestroyed(event.target_id.clone()))
                    },
                    target::EventTargetCreated: event => {
                        let target = &event.target_info;
                        match &target.opener_id {
                            Some(opener_id) if target.r#type == "page" => {
                                Some(InnerEvent::PageOpened {
                                    target_id: target.target_id.clone(),
                                    opener_id: opener_id.clone(),
                                })
                            }
                            _ => None,
                        }
                    },
                    target::EventTargetCrashed: event => {
                        if event.target_id == target_id {
                            let crash = format!(
                                "the page under test crashed (status {}, error code {})",
                                event.status, event.error_code,
                            );
                            let _ = crashed.set(crash.clone());
                            Some(InnerEvent::Fatal(crash))
                        } else {
                            log::warn!(
                                "target {:?} crashed, which isn't the page under test: status {}, error code {}",
                                event.target_id,
                                event.status,
                                event.error_code,
                            );
                            None
                        }
                    },
                    runtime::EventConsoleApiCalled: call => {
                        let level = match call.r#type {
                            runtime::ConsoleApiCalledType::Error => {
                                state::ConsoleEntryLevel::Error
                            }
                            runtime::ConsoleApiCalledType::Warning => {
                                state::ConsoleEntryLevel::Warning
                            }
                            _ => continue,
                        };

                        Some(InnerEvent::ConsoleEntry(ConsoleEntry {
                            timestamp: Time::from_micros(
                                (*call.timestamp.inner() * 1000.0) as u64,
                            ),
                            level,
                            args: call.args.iter().map(remote_object_to_json).collect(),
                            stack_trace: call.stack_trace.map(state::console_stack_trace),
                        }))
                    },
                    }, _ => None);

                    if let Some(inner_event) = inner_event
                        && events_tx.send(inner_event).is_err()
                    {
                        return Ok(());
                    }
                }

                if let Some(error) = event_source.close_error() {
                    bail!("CDP connection closed: {error}");
                }
                Ok(())
            },
        ));
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("{error:#}")),
            Err(_) => Some("worker panicked".to_string()),
        };
        if let Some(error) = error {
            log::error!("failed forwarding CDP events: {error}");
            let _ = error_tx.send(InnerEvent::Fatal(format!(
                "failed forwarding CDP events: {error}"
            )));
        }
        log::debug!("forward_inner_events terminated");
    });
    Ok(())
}

fn run_state_machine(
    context: BrowserContext,
    mut events_rx: InboxReceiver<InnerEvent>,
    mut state_current: InnerState,
    terminated: Arc<AtomicBool>,
) {
    let error_tx = context.sender.clone();
    let _ = thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<()> {
                log::info!("processing events");
                while let Some(event) = events_rx.next()
                    && !terminated.load(Ordering::SeqCst)
                {
                    state_current = if log::log_enabled!(log::Level::Debug) {
                        let before = format!(
                            "{:?} ({})",
                            state_current.kind, state_current.shared.generation
                        );
                        let event_formatted = format!("{:?}", event);
                        if matches!(
                            event,
                            InnerEvent::Paused { .. } | InnerEvent::Resumed
                        ) {
                            log::debug!(
                                "processing {} + {}",
                                before,
                                event_formatted
                            );
                        }
                        let state_new = process_event(
                            &context,
                            &mut events_rx,
                            state_current,
                            event,
                        )?;
                        log::debug!(
                            "{} + {} -> {:?} ({})",
                            before,
                            event_formatted,
                            state_new.kind,
                            state_new.shared.generation
                        );
                        state_new
                    } else {
                        process_event(
                            &context,
                            &mut events_rx,
                            state_current,
                            event,
                        )?
                    }
                }
                log::debug!("shutting down browser state machine");
                Ok(())
            },
        ));
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("{error:#}")),
            Err(payload) => {
                Some(match stdx::panic::message(payload.as_ref()) {
                    Some(message) => {
                        format!("state machine panicked: {message}")
                    }
                    None => "state machine panicked".to_string(),
                })
            }
        };
        if terminated.load(Ordering::SeqCst) {
            // In case the browser was actively terminated, we ignore potential errors.
            log::debug!("terminated with error: {:?}", error);
            return;
        }
        let Some(error) = error else {
            return;
        };
        log::error!("state machine error: {error}");
        if let Err(error) = error_tx.send(BrowserEvent::Error(Arc::new(
            anyhow!("error when processing event: {error}"),
        ))) {
            log::error!("failed to send browser event: {error:#}");
        }
    });
}

fn apply_action(
    browser_action: BrowserAction,
    connection: cdp::Connection,
    session_id: SessionId,
    execution_context_id: Option<String>,
    action_options: ActionOptions,
    events_tx: InboxSender<InnerEvent>,
    generation: Generation,
) {
    thread::spawn(move || {
        log::debug!("applying: {:?}", browser_action);
        let begin_frame_control = action_options.frame_control.clone();
        let apply = || {
            browser_action.apply(
                &connection,
                &session_id,
                execution_context_id,
                action_options,
            )
        };
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Pump frames overlapping discrete input events can get
                // stuck, so built-in input pauses the pump and drives its own
                // frames where needed. Custom JS may await
                // requestAnimationFrame, so it keeps the pump running.
                let pause_pump =
                    !matches!(browser_action, BrowserAction::Custom { .. });
                match &begin_frame_control {
                    Some(begin_frame_control) if pause_pump => {
                        begin_frame_control.paused(apply)
                    }
                    _ => apply(),
                }
            }));
        match result {
            Ok(Ok(_)) => {
                log::debug!("applied: {:?}", browser_action);
            }
            Ok(Err(error)) => {
                log::info!(
                    "failed to apply action {:?}: {:?}",
                    browser_action,
                    error
                );
            }
            Err(_) => {
                log::error!(
                    "worker panicked while applying action {browser_action:?}"
                );
                let _ = events_tx.send(InnerEvent::Fatal(format!(
                    "worker panicked while applying action {browser_action:?}"
                )));
                return;
            }
        }
        if let Err(error) =
            events_tx.send(InnerEvent::ActionApplied(generation))
        {
            log::debug!("failed to send ActionApplied: {error}");
        }
    });
}

fn process_event(
    context: &BrowserContext,
    events_rx: &mut InboxReceiver<InnerEvent>,
    state_current: InnerState,
    event: InnerEvent,
) -> Result<InnerState> {
    use InnerStateKind::*;
    Ok(match (state_current, event) {
        (_, InnerEvent::Fatal(error)) => bail!("{error}"),
        (mut state, InnerEvent::ExecutionContextCreated(id, frame_id)) => {
            if context.frame_id == frame_id {
                log::debug!(
                    "execution context id created for main frame: {id}"
                );
                state.shared.execution_context_id = Some(id);
            } else {
                log::debug!("ignoring execution context id: {id}");
            }
            state
        }
        (mut state, InnerEvent::ExecutionContextDestroyed(id)) => {
            log::debug!("execution context id destroyed: {id}");
            if state.shared.execution_context_id == Some(id) {
                state.shared.execution_context_id = None;
            }
            state
        }
        (state, InnerEvent::StateRequested(reason, generation)) => {
            if state.shared.generation != generation {
                log::debug!("ignoring stale state request");
                state
            } else if matches!(
                state.kind,
                Navigating { .. } | Loading | Paused | Pausing
            ) {
                log::debug!(
                    "skipping state capture during {:?} (reason: {:?})",
                    state.kind,
                    reason
                );
                state
            } else {
                log::debug!(
                    "forcing pause from {:?} because of {:?}",
                    state,
                    reason
                );
                capture_browser_state(state, context)?
            }
        }
        // Only our own capture pause is expected. Other pauses are immediately resumed.
        (state, InnerEvent::Paused { .. })
            if !matches!(state.kind, Pausing) =>
        {
            log::debug!("resuming unexpected pause during {:?}", state.kind);
            resume_ignoring_errors(context);
            state
        }
        (
            state,
            InnerEvent::Paused {
                call_frame_id: None,
                ..
            },
        ) => {
            log::debug!(
                "paused without call frame, resuming and retrying capture"
            );
            context.connection.send(
                debugger::ResumeParams::builder().build(),
                Some(&context.session_id),
            )?;
            start_quiescence_timer(
                state.shared.generation,
                context,
                "paused without call frame retry",
            )?;
            capture_browser_state(
                InnerState {
                    kind: InnerStateKind::Running,
                    shared: state.shared,
                },
                context,
            )?
        }
        (
            state,
            InnerEvent::Paused {
                reason,
                exception,
                call_frame_id: Some(call_frame_id),
            },
        ) => {
            log::debug!("got paused event: {:?}, {:?}", reason, exception);

            if reason != debugger::PausedReason::Other {
                bail!(
                    "unexpected pause reason {:?} when in state: {:?}",
                    reason,
                    state
                );
            }

            let InnerStateShared {
                console_entries,
                exceptions,
                generation,
                screenshot,
                execution_context_id,
                capture_failures,
            } = state.shared;
            let generation = generation.next();

            let screenshot = screenshot
                .ok_or(anyhow!("no screenshot available for state capture"))?;

            let result = BrowserState::current(
                &context.connection,
                &context.session_id,
                &call_frame_id,
                console_entries.clone(),
                exceptions.clone(),
                screenshot,
                generation,
            )
            .with_context(|| {
                format!(
                    "state capture failed: generation={}, session={:?}, call_frame={:?}",
                    generation, context.session_id, call_frame_id,
                )
            });

            match result {
                Ok(browser_state) => {
                    context
                        .sender
                        .send(BrowserEvent::StateChanged(browser_state))?;

                    InnerState {
                        kind: Paused,
                        shared: InnerStateShared {
                            generation,
                            console_entries: ConsoleEntries::default(),
                            exceptions: vec![],
                            screenshot: None,
                            execution_context_id,
                            capture_failures: 0,
                        },
                    }
                }
                // The page can navigate away mid-capture, e.g. after a
                // reload, destroying the paused call frame.
                Err(error) if capture_failures < CAPTURE_FAILURES_MAX => {
                    log::warn!("{error:#}, retrying");
                    resume_ignoring_errors(context);
                    start_quiescence_timer(
                        generation,
                        context,
                        "capture failed",
                    )?;
                    InnerState {
                        kind: Running,
                        shared: InnerStateShared {
                            generation,
                            console_entries,
                            exceptions,
                            screenshot: None,
                            execution_context_id,
                            capture_failures: capture_failures + 1,
                        },
                    }
                }
                Err(error) => return Err(error),
            }
        }
        (
            InnerState {
                kind: Paused,
                shared,
            },
            InnerEvent::ActionAccepted(browser_action, generation),
        ) => {
            ensure!(
                shared.generation == generation,
                "cannot accept action from stale generation {generation}"
            );
            context.connection.send(
                debugger::ResumeParams::builder().build(),
                Some(&context.session_id),
            )?;
            InnerState {
                kind: Resuming(Box::new(browser_action)),
                shared,
            }
        }
        (
            InnerState { kind, shared },
            InnerEvent::ActionAccepted(action, generation),
        ) if shared.generation >= generation => {
            log::warn!(
                "ignoring stale action {:?}({}) received during {:?}({})",
                action,
                generation,
                kind,
                shared.generation
            );
            InnerState { kind, shared }
        }
        (
            InnerState {
                kind: Pausing,
                shared,
            },
            InnerEvent::Resumed,
        ) => {
            log::debug!("resumed while pausing, ignoring");
            InnerState {
                kind: Pausing,
                shared,
            }
        }
        (
            InnerState {
                kind: Running,
                mut shared,
            },
            InnerEvent::Resumed,
        ) => {
            log::warn!("running + resumed");
            shared.console_entries.clear();
            InnerState {
                kind: Running,
                shared,
            }
        }
        (
            InnerState {
                kind: Resuming(browser_action),
                mut shared,
            },
            InnerEvent::Resumed,
        ) => {
            let connection = context.connection.clone();
            let session_id = context.session_id.clone();
            let execution_context_id = shared.execution_context_id.clone();
            let events_tx = context.events_tx.clone();
            let action_options = ActionOptions {
                device_scale_factor: context
                    .browser_options
                    .emulation
                    .device_scale_factor,
                frame_control: context.frame_control.clone(),
            };
            // We can't block on running the action, in case it
            // synchronously throws an uncaught exception blocking the
            // evaluation indefinitely. This gives us a chance to
            // receive the "Debugger.paused" event and resume
            // (extracting the uncaught exception information).
            apply_action(
                *browser_action,
                connection,
                session_id,
                execution_context_id,
                action_options,
                events_tx,
                shared.generation,
            );

            shared.console_entries.clear();
            InnerState {
                kind: Acting,
                shared,
            }
        }
        // Follows our resume of an unexpected pause or failed capture.
        (state, InnerEvent::Resumed) => {
            log::debug!("ignoring Resumed during {:?}", state.kind);
            state
        }
        (
            InnerState {
                kind: Acting,
                shared,
            },
            InnerEvent::ActionApplied(generation),
        ) if shared.generation == generation => {
            start_quiescence_timer(
                shared.generation,
                context,
                "action applied",
            )?;
            InnerState {
                kind: Running,
                shared,
            }
        }
        (state, InnerEvent::ActionApplied(_)) => {
            log::debug!("ignoring stale ActionApplied");
            state
        }
        // A back/forward cache restore signals `Loaded` before
        // `FrameNavigated`, while the previous document is still current.
        (
            InnerState {
                kind:
                    kind @ Navigating {
                        navigation_type:
                            Some(
                                page::FrameStartedNavigatingNavigationType::HistoryDifferentDocument,
                            ),
                        ..
                    },
                shared,
            },
            InnerEvent::Loaded,
        ) => {
            log::debug!("ignoring Loaded during {:?}", kind);
            InnerState { kind, shared }
        }
        // Navigations that don't commit (i.e. don't replace the
        // frame with a new document) only signal `Loaded`. This
        // includes same-document history navigations and 204
        // responses.
        (
            InnerState {
                kind: Navigating { .. } | Loading,
                shared,
            },
            InnerEvent::Loaded,
        ) => {
            start_quiescence_timer(shared.generation, context, "loaded")?;
            InnerState {
                kind: Running,
                shared,
            }
        }
        // Full loads signal `Loaded` twice. Also note that a cross-site
        // iframe can delay the main frame's load events until we've paused.
        (state, InnerEvent::Loaded) => {
            log::debug!("ignoring Loaded during {:?}", state.kind);
            state
        }
        (
            InnerState { shared, kind },
            InnerEvent::FrameNavigating {
                frame_id,
                reason,
                navigation_type,
                url,
            },
        ) => {
            if frame_id == context.frame_id {
                log::debug!(
                    "navigating to {} due to {:?} ({:?}, current state is {:?}, {})",
                    url,
                    reason,
                    navigation_type,
                    kind,
                    shared.generation,
                );
                let generation = shared.generation;
                let sender = context.events_tx.clone();
                thread::spawn(move || {
                    thread::sleep(NAVIGATION_TIMEOUT);
                    if let Err(err) =
                        sender.send(InnerEvent::NavigationTimedOut(generation))
                    {
                        log::debug!("failed to send NavigationTimedOut: {err}");
                    }
                });
                InnerState {
                    kind: Navigating {
                        url,
                        navigation_type,
                    },
                    shared,
                }
            } else {
                InnerState { shared, kind }
            }
        }
        (
            InnerState {
                kind: Navigating { .. },
                shared,
            },
            InnerEvent::DownloadWillBegin { frame_id, url },
        ) if frame_id == context.frame_id => {
            log::debug!("download started: {}", url);
            start_quiescence_timer(
                shared.generation,
                context,
                "download started",
            )?;
            InnerState {
                kind: Running,
                shared,
            }
        }
        (state, InnerEvent::DownloadWillBegin { .. }) => state,
        (
            InnerState {
                kind: kind @ Navigating { .. },
                mut shared,
            },
            InnerEvent::ConsoleEntry(_),
        ) => {
            // NOTE: clearing between page navigations, but we could retain logs
            shared.console_entries.clear();
            InnerState { kind, shared }
        }
        (mut state, InnerEvent::ConsoleEntry(entry)) => {
            state.shared.console_entries.push(entry);
            state
        }
        (mut state, InnerEvent::ExceptionThrown(exception)) => {
            state.shared.exceptions.push(exception);
            if matches!(state.kind, Running) {
                capture_browser_state(state, context)?
            } else {
                state
            }
        }
        (state, InnerEvent::FrameNavigated(frame_id, navigation_type)) => {
            if frame_id == context.frame_id {
                let shared = InnerStateShared {
                    generation: state.shared.generation.next(),
                    ..state.shared
                };
                let kind = match navigation_type {
                    NavigationType::Navigation => Loading,
                    NavigationType::BackForwardCacheRestore => {
                        start_quiescence_timer(
                            shared.generation,
                            context,
                            "bfcache restore",
                        )?;
                        Running
                    }
                };
                InnerState { kind, shared }
            } else {
                state
            }
        }
        (state, InnerEvent::TargetDestroyed(target_id)) => {
            if target_id == context.target_id {
                bail!("page target {:?} was destroyed", target_id);
            } else {
                state
            }
        }
        (
            state,
            InnerEvent::PageOpened {
                target_id,
                opener_id,
            },
        ) => {
            // Immediately close any new targets  opened by the page, and keep
            // driving the existing target.
            if opener_id == context.target_id {
                log::warn!(
                    "closing page target {target_id:?} opened by the page and \
                     bringing the driven page back to front"
                );
                context
                    .connection
                    .post(target::CloseTargetParams::new(target_id), None)?;
                context.connection.post(
                    page::BringToFrontParams::default(),
                    Some(&context.session_id),
                )?;
            }
            state
        }
        (state, InnerEvent::Quiesced(generation)) => {
            if state.shared.generation != generation {
                log::debug!(
                    "ignoring stale Quiesced event from generation {generation}"
                );
                state
            } else if matches!(state.kind, Running) {
                log::debug!("quiesced, requesting new state capture");
                events_rx.send_to_self(InnerEvent::StateRequested(
                    StateRequestReason::Quiesced,
                    state.shared.generation,
                ));
                state
            } else {
                log::debug!("ignoring Quiesced during {:?}", state.kind,);
                state
            }
        }
        (state, InnerEvent::NavigationTimedOut(generation)) => {
            if state.shared.generation != generation {
                log::debug!("ignoring stale NavigationTimedOut");
                state
            } else if matches!(state.kind, Navigating { .. } | Loading) {
                bail!(
                    "navigation timed out after {:?} during {:?}",
                    NAVIGATION_TIMEOUT,
                    state.kind,
                );
            } else {
                state
            }
        }
        (state, event) => {
            bail!("unhandled transition: {:?} + {:?}", state, event);
        }
    })
}

fn start_quiescence_timer(
    generation: Generation,
    context: &BrowserContext,
    reason: &'static str,
) -> Result<()> {
    let events_tx = context.events_tx.clone();
    let latest_frame = context.latest_frame.clone();
    let frame_control = context.frame_control.is_some();
    quiescence::next_state(
        context.connection.clone(),
        context.session_id.clone(),
        context.frame_control.clone(),
        move |result| {
            match result {
                Ok(quiescence::QuiescedState { elapsed, frame }) => {
                    if frame.is_none() {
                        log::debug!(
                            "failed to select new frame for '{reason}' and generation {generation}"
                        );
                    }
                    // With frame control, the quiesced state's capture is the
                    // only source of frames. Replace the frame even when the
                    // capture failed, so that a frame from an earlier state
                    // isn't reused. The screencast listener keeps the frame
                    // current otherwise.
                    if frame_control {
                        *latest_frame.lock().expect(
                            "failed to acquire lock from latest_frame",
                        ) = frame;
                    }
                    log::debug!(
                        "quiescence timer ({reason}) fired for generation {generation} after {elapsed:?}"
                    );
                }
                Err(error) => {
                    log::warn!(
                        "quiescence timer ({reason}) failed for generation {generation}, sending Quiesced anyway to avoid stall: {error:#}"
                    );
                }
            }
            if let Err(error) = events_tx.send(InnerEvent::Quiesced(generation))
            {
                log::error!(
                    "failed sending Quiesced message for generation {generation}: {error:#}"
                );
            }
        },
    )
}

// The pause stackframe might be gone, like on a navigation.
fn resume_ignoring_errors(context: &BrowserContext) {
    if let Err(error) = context.connection.post(
        debugger::ResumeParams::builder().build(),
        Some(&context.session_id),
    ) {
        log::debug!("failed to resume: {error:#}");
    }
}

fn capture_browser_state(
    mut state: InnerState,
    context: &BrowserContext,
) -> Result<InnerState> {
    fn retry_with_timer(
        shared: InnerStateShared,
        context: &BrowserContext,
    ) -> Result<InnerState> {
        start_quiescence_timer(shared.generation, context, "retry with timer")?;
        Ok(InnerState {
            kind: InnerStateKind::Running,
            shared,
        })
    }
    log::debug!("pausing, going into next generation...");

    let execution_context_id = match state.shared.execution_context_id {
        Some(ref id) => id.clone(),
        None => {
            log::debug!(
                "no execution context id available, skipping state capture"
            );
            return retry_with_timer(state.shared, context);
        }
    };

    let frame = context
        .latest_frame
        .lock()
        .expect("failed getting latest frame from mutex")
        .clone();
    match frame {
        Some(frame) => {
            let data = base64::prelude::BASE64_STANDARD
                .decode(&frame.data)
                .map_err(|e| anyhow!("screencast base64 decode failed: {e}"))?;
            state.shared.screenshot = Some(Screenshot {
                format: screenshots::SCREENSHOT_FORMAT,
                data: data.into(),
            });
        }
        None if let Some(frame_control) = &context.frame_control => {
            log::info!("no frame available, forcing begin frame capture");
            // A frame can fail while the page is busy, so retry a few times
            // rather than ending the test.
            let capture = match frame_control.paused(|| frame_control.capture())
            {
                Ok(Some(data)) => Ok(data),
                Ok(None) => Err(anyhow!("begin frame produced no screenshot")),
                Err(error) => Err(error),
            };
            let data = match capture {
                Ok(data) => data,
                Err(error)
                    if state.shared.capture_failures < CAPTURE_FAILURES_MAX =>
                {
                    log::warn!("begin frame capture failed: {error:#}");
                    state.shared.capture_failures += 1;
                    return retry_with_timer(state.shared, context);
                }
                Err(error) => {
                    return Err(error.context(format!(
                        "begin frame capture failed {} times in a row",
                        state.shared.capture_failures + 1
                    )));
                }
            };
            let data = base64::prelude::BASE64_STANDARD.decode(&data).map_err(
                |e| anyhow!("begin frame base64 decode failed: {e}"),
            )?;
            state.shared.screenshot = Some(Screenshot {
                format: screenshots::SCREENSHOT_FORMAT,
                data: data.into(),
            });
        }
        None => {
            log::info!("no screencast frame available, forcing screen capture");
            state.shared.screenshot = Some(screenshots::screenshot_capture(
                &context.connection,
                &context.session_id,
                context.browser_options.emulation.width,
                context.browser_options.emulation.height,
            )?)
        }
    }

    log::debug!(
        "requesting capture pause: generation={}, session={:?}, frame={:?}, execution_context={}",
        state.shared.generation.next(),
        context.session_id,
        context.frame_id,
        execution_context_id,
    );
    context.connection.post(
        runtime::EvaluateParams::builder()
            .expression("debugger;0")
            .unique_context_id(execution_context_id)
            .await_promise(false)
            .build()
            .expect("failed to build EvaluateParams"),
        Some(&context.session_id),
    )?;

    state.shared.generation = state.shared.generation.next();
    Ok(InnerState {
        kind: InnerStateKind::Pausing,
        shared: state.shared,
    })
}

fn remote_object_to_json(object: &runtime::RemoteObject) -> json::Value {
    match (&object.r#type, &object.value, &object.description) {
        (_, Some(value), _) => value.clone(),
        (_, None, Some(description)) => {
            json::Value::String(description.clone())
        }
        (r#type, _, _) => {
            json::Value::String(format!("<object of type {:?}>", r#type))
        }
    }
}

fn create_target(
    connection: &cdp::Connection,
) -> Result<(TargetId, SessionId)> {
    let target_id = connection
        .send(target::CreateTargetParams::default(), None)?
        .target_id;
    attach_to_target(connection, target_id)
}

fn attach_to_target(
    connection: &cdp::Connection,
    target_id: TargetId,
) -> Result<(TargetId, SessionId)> {
    let session_id = connection
        .send(
            target::AttachToTargetParams {
                target_id: target_id.clone(),
                flatten: Some(true),
            },
            None,
        )?
        .session_id;
    Ok((target_id, session_id))
}

/// Create a target with begin frame control, or return `None` if the browser
/// doesn't support it (e.g. chrome-headless-shell on macOS).
///
/// Some browsers accept the flag but then never produce frames, so a single
/// frame is probed. A target that fails the probe is closed: it would
/// otherwise only render when frames are requested, which nothing does once
/// we fall back to screencast.
fn create_target_with_frame_control(
    connection: &cdp::Connection,
) -> Result<Option<(TargetId, SessionId, FrameControl)>> {
    let target_id = match connection.send(
        target::CreateTargetParams {
            enable_begin_frame_control: Some(true),
            ..Default::default()
        },
        None,
    ) {
        Ok(result) => result.target_id,
        Err(error) => {
            log::debug!(
                "creating target with begin frame control failed: {error:#}"
            );
            return Ok(None);
        }
    };
    let (target_id, session_id) = attach_to_target(connection, target_id)?;
    let frame_control =
        FrameControl::new(connection.clone(), session_id.clone());
    match frame_control.frame() {
        Ok(_) => Ok(Some((target_id, session_id, frame_control))),
        Err(error) => {
            log::warn!(
                "begin frame control unavailable, falling back to screencast: {error:#}"
            );
            if let Err(error) =
                connection.send(target::CloseTargetParams::new(target_id), None)
            {
                log::warn!(
                    "failed to close target without frame control: {error:#}"
                );
            }
            Ok(None)
        }
    }
}

fn find_page(connection: &cdp::Connection) -> Result<(TargetId, SessionId)> {
    let page_targets = connection
        .send(
            target::GetTargetsParams {
                filter: Some(target::TargetFilter::new(vec![
                    target::FilterEntry {
                        r#type: Some("page".into()),
                        ..Default::default()
                    },
                ])),
            },
            None,
        )?
        .target_infos;

    log::debug!("targets: {:?}", page_targets);

    let target = page_targets
        .first()
        .ok_or(anyhow!("no page target available"))?;

    if page_targets.len() >= 2 {
        log::warn!(
            "there are multiple open page targets, picking the first one: {}",
            target.url
        )
    }
    for attempt in 1..=5 {
        log::debug!("attempt {attempt} at finding existing page");
        thread::sleep(Duration::from_millis(100 * attempt));
        if let Ok(attachment) = connection.send(
            target::AttachToTargetParams {
                target_id: target.target_id.clone(),
                flatten: Some(true),
            },
            None,
        ) {
            return Ok((target.target_id.clone(), attachment.session_id));
        }
    }
    bail!("coulnd't find an existing page to use");
}
