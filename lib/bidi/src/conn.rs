// The WebSocket worker is adapted from `lib/cdp`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::marker::PhantomData;
use std::net::TcpStream;
use std::ops::Range;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel as mpmc;
use mio::unix::SourceFd;
use mio::{Events as MioEvents, Interest, Poll, Token, Waker};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tungstenite::client::{IntoClientRequest, connect_with_config};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message as WsMessage, Utf8Bytes, WebSocket};

use crate::events::{EventMessage, Events, Subscribers};

const WEBSOCKET: Token = Token(0);
const COMMANDS: Token = Token(1);

/// How long a command's response may take unless the caller says otherwise.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A command with the type of its result.
pub trait Command: Serialize {
    const METHOD: &'static str;
    type Response: DeserializeOwned + fmt::Debug;
}

/// The result of commands that return nothing.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Empty {}

/// An error response from the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandError {
    /// The error code, e.g. `no such frame`.
    pub error: String,
    pub message: String,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error, self.message)
    }
}

impl std::error::Error for CommandError {}

#[derive(Debug, Clone)]
pub struct Connection {
    inner: Arc<ConnectionInner>,
    pub events: Events,
}

impl Connection {
    #[hotpath::measure]
    pub fn connect(url: impl IntoClientRequest) -> Result<Self> {
        let (inner, events) = ConnectionInner::connect(url)?;
        Ok(Connection {
            inner: Arc::new(inner),
            events,
        })
    }

    /// Send a command and await its response.
    #[hotpath::measure]
    pub fn send<C: Command>(&self, command: C) -> Result<C::Response> {
        self.request(command, RESPONSE_TIMEOUT)?.wait()
    }

    /// Like `send`, for commands that can take long, like a navigation that
    /// waits for the page to load.
    #[hotpath::measure]
    pub fn send_timeout<C: Command>(
        &self,
        command: C,
        timeout: Duration,
    ) -> Result<C::Response> {
        self.request(command, timeout)?.wait()
    }

    /// Submit a command without waiting for its response. The response
    /// deadline starts at submission.
    #[hotpath::measure]
    pub fn request<C: Command>(
        &self,
        command: C,
        timeout: Duration,
    ) -> Result<PendingResponse<C>> {
        self.inner.request(command, timeout)
    }

    /// Post a command and discard its response.
    #[hotpath::measure]
    pub fn post<C: Command>(&self, command: C) -> Result<()> {
        self.inner.post(command)
    }

    /// The browser is about to close the connection, e.g. as the session
    /// ends, so that is not an error.
    pub fn expect_close(&self) {
        self.inner.closing.store(true, Ordering::SeqCst);
    }

    #[hotpath::measure]
    pub fn close(&self) -> Result<()> {
        self.events.close();
        self.inner.close()
    }
}

/// A submitted command's typed response. Dropping it discards the response
/// but does not cancel the command.
#[derive(Debug)]
#[must_use = "wait for the response, or explicitly drop it to discard the result"]
pub struct PendingResponse<C: Command> {
    deadline: Instant,
    reply_rx: mpmc::Receiver<Reply>,
    command: PhantomData<C>,
}

impl<C: Command> PendingResponse<C> {
    #[hotpath::measure]
    pub fn wait(self) -> Result<C::Response> {
        let payload = match self.reply_rx.recv_deadline(self.deadline) {
            Ok(reply) => {
                reply.with_context(|| format!("{} failed", C::METHOD))?
            }
            Err(mpmc::RecvTimeoutError::Timeout) => {
                bail!("timed out waiting for response for {}", C::METHOD)
            }
            Err(mpmc::RecvTimeoutError::Disconnected) => bail!(
                "connection closed while waiting for response for {}",
                C::METHOD
            ),
        };
        serde_json::from_str(payload.get())
            .with_context(|| format!("decoding response for {}", C::METHOD))
    }
}

type Reply = Result<ResponsePayload>;

/// Keeps the received frame alive until the caller decodes its result.
#[derive(Debug)]
struct ResponsePayload {
    text: Utf8Bytes,
    range: Range<usize>,
}

impl ResponsePayload {
    fn new(text: Utf8Bytes, result: Option<Range<usize>>) -> Self {
        match result {
            Some(range) => Self { text, range },
            None => Self {
                text: Utf8Bytes::from_static("{}"),
                range: 0..2,
            },
        }
    }

    fn get(&self) -> &str {
        &self.text.as_str()[self.range.clone()]
    }
}

// A borrowed RawValue is a subslice of the frame it was parsed from.
fn range_in_frame(text: &str, value: &RawValue) -> Range<usize> {
    let start = value.get().as_ptr() as usize - text.as_ptr() as usize;
    start..start + value.get().len()
}

#[derive(Serialize)]
struct Call {
    id: u64,
    method: &'static str,
    params: serde_json::Value,
}

#[derive(Debug)]
struct ConnectionInner {
    id_next: AtomicU64,
    worker_tx: mpmc::Sender<WorkerRequest>,
    commands_waker: Arc<Waker>,
    close_state: Mutex<CloseState>,
    closing: Arc<AtomicBool>,
}

#[derive(Debug)]
struct CloseState {
    handle: Option<thread::JoinHandle<()>>,
    closed: bool,
}

impl ConnectionInner {
    fn connect(url: impl IntoClientRequest) -> Result<(Self, Events)> {
        let config = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let (mut ws, _response) = connect_with_config(url, Some(config), 3)?;
        let fd_raw = match ws.get_mut() {
            MaybeTlsStream::Plain(stream) => {
                stream.set_nodelay(true)?;
                stream.set_nonblocking(true)?;
                stream.as_raw_fd()
            }
            _ => bail!("unsupported stream type"),
        };

        let poll = Poll::new()?;
        poll.registry().register(
            &mut SourceFd(&fd_raw),
            WEBSOCKET,
            Interest::READABLE,
        )?;
        let commands_waker = Arc::new(Waker::new(poll.registry(), COMMANDS)?);

        let (worker_tx, worker_rx) = mpmc::bounded(16);
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));

        let closing = Arc::new(AtomicBool::new(false));
        let handle = {
            let subscribers = subscribers.clone();
            let closing = closing.clone();
            thread::spawn(move || {
                supervise_worker(&subscribers, &closing, || {
                    websocket_worker(ws, poll, worker_rx, subscribers.clone())
                });
            })
        };

        Ok((
            Self {
                id_next: AtomicU64::new(0),
                worker_tx,
                commands_waker,
                close_state: Mutex::new(CloseState {
                    handle: Some(handle),
                    closed: false,
                }),
                closing,
            },
            Events { subscribers },
        ))
    }

    fn call<C: Command>(&self, command: &C) -> Result<Call> {
        Ok(Call {
            id: self.id_next.fetch_add(1, Ordering::Relaxed),
            method: C::METHOD,
            params: serde_json::to_value(command)?,
        })
    }

    fn post<C: Command>(&self, command: C) -> Result<()> {
        let call = self.call(&command)?;
        log::debug!("posting {} ({})", C::METHOD, call.id);
        self.worker_tx.send(WorkerRequest::Send {
            call,
            reply_tx: None,
        })?;
        self.commands_waker.wake()?;
        Ok(())
    }

    fn request<C: Command>(
        &self,
        command: C,
        timeout: Duration,
    ) -> Result<PendingResponse<C>> {
        let now = Instant::now();
        let deadline = now
            .checked_add(timeout)
            .unwrap_or(now + Duration::from_secs(60 * 60 * 24));
        let call = self.call(&command)?;
        log::debug!("sending {} ({})", C::METHOD, call.id);
        let (reply_tx, reply_rx) = mpmc::bounded(1);
        self.worker_tx
            .send_deadline(
                WorkerRequest::Send {
                    call,
                    reply_tx: Some(reply_tx),
                },
                deadline,
            )
            .with_context(|| format!("send failed for {}", C::METHOD))?;
        self.commands_waker.wake()?;
        Ok(PendingResponse {
            deadline,
            reply_rx,
            command: PhantomData,
        })
    }

    fn close(&self) -> Result<()> {
        let mut state = self
            .close_state
            .lock()
            .expect("couldn't acquire lock for close state");
        if state.closed {
            return Ok(());
        }
        log::debug!("closing BiDi websocket");
        self.closing.store(true, Ordering::SeqCst);
        let _ = self.worker_tx.send(WorkerRequest::Close);
        let _ = self.commands_waker.wake();
        if let Some(handle) = state.handle.take() {
            handle.join().expect("websocket worker panicked");
        }
        state.closed = true;
        Ok(())
    }
}

impl Drop for ConnectionInner {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn supervise_worker(
    subscribers: &Arc<Mutex<Subscribers>>,
    closing: &AtomicBool,
    worker: impl FnOnce() -> Result<()>,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(worker));
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) if closing.load(Ordering::SeqCst) => {
            log::debug!("websocket closed: {error:#}");
            None
        }
        Ok(Err(error)) => Some(format!("{error:#}")),
        Err(_) => Some("websocket worker panicked".to_string()),
    };
    subscribers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .close(error.clone());
    subscribers.clear_poison();
    if let Some(error) = error {
        log::error!("websocket worker died: {error}");
    }
}

enum WorkerRequest {
    Send {
        call: Call,
        reply_tx: Option<mpmc::Sender<Reply>>,
    },
    Close,
}

type CallsInFlight = HashMap<u64, Option<mpmc::Sender<Reply>>>;

enum DrainResult {
    Continue,
    Shutdown,
}

fn calls_drain(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    requests_rx: &mpmc::Receiver<WorkerRequest>,
    calls_in_flight: &mut CallsInFlight,
) -> Result<DrainResult> {
    loop {
        match requests_rx.try_recv() {
            Ok(WorkerRequest::Send { call, reply_tx }) => {
                let reply_error = |reply_tx: &Option<mpmc::Sender<Reply>>,
                                   error| {
                    if let Some(tx) = reply_tx {
                        let _ = tx.send(Err(error));
                    } else {
                        log::error!("posted command failed: {error:#}");
                    }
                };
                let payload = match serde_json::to_string(&call) {
                    Ok(payload) => payload,
                    Err(error) => {
                        reply_error(&reply_tx, error.into());
                        continue;
                    }
                };
                if let Err(error) =
                    write_nonblocking(ws, WsMessage::text(payload))
                {
                    let message = format!("{error:#}");
                    reply_error(&reply_tx, anyhow!(message.clone()));
                    bail!("failed writing call {}: {message}", call.id);
                }
                calls_in_flight.insert(call.id, reply_tx);
            }
            Ok(WorkerRequest::Close) => {
                match ws.close(None) {
                    Ok(()) => {}
                    Err(error) if is_retryable(&error) => {}
                    Err(error) => return Err(error.into()),
                }
                return Ok(DrainResult::Shutdown);
            }
            Err(mpmc::TryRecvError::Empty) => {
                return Ok(DrainResult::Continue);
            }
            Err(mpmc::TryRecvError::Disconnected) => {
                bail!("command channel closed unexpectedly");
            }
        }
    }
}

fn is_retryable(error: &tungstenite::Error) -> bool {
    matches!(
        error,
        tungstenite::Error::Io(error)
            if error.kind() == ErrorKind::WouldBlock
                || error.kind() == ErrorKind::TimedOut
    )
}

#[hotpath::measure]
fn write_nonblocking(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    message: WsMessage,
) -> Result<()> {
    match ws.write(message) {
        Ok(()) => Ok(()),
        // Tungstenite retains the frame after an I/O failure. Writable
        // readiness will drive `flush` again.
        Err(error) if is_retryable(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Returns whether a write is still pending.
#[hotpath::measure]
fn flush_nonblocking(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
) -> Result<bool> {
    match ws.flush() {
        Ok(()) => Ok(false),
        Err(error) if is_retryable(&error) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn set_write_interest(
    poll: &Poll,
    fd_raw: RawFd,
    registered: &mut bool,
    write_pending: bool,
) -> Result<()> {
    if *registered == write_pending {
        return Ok(());
    }
    let interest = if write_pending {
        Interest::READABLE.add(Interest::WRITABLE)
    } else {
        Interest::READABLE
    };
    poll.registry()
        .reregister(&mut SourceFd(&fd_raw), WEBSOCKET, interest)?;
    *registered = write_pending;
    Ok(())
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    r#type: Cow<'a, str>,
    id: Option<u64>,
    #[serde(default, borrow)]
    method: Cow<'a, str>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
    #[serde(default, borrow)]
    error: Cow<'a, str>,
    #[serde(default, borrow)]
    message: Cow<'a, str>,
}

#[hotpath::measure]
fn handle_message(
    message: WsMessage,
    calls_in_flight: &mut CallsInFlight,
    subscribers: &Arc<Mutex<Subscribers>>,
) -> Result<()> {
    let text = match message {
        WsMessage::Text(text) => text,
        // Tungstenite queues Pong replies automatically while reading.
        WsMessage::Ping(_) | WsMessage::Pong(_) => return Ok(()),
        WsMessage::Close(_) => {
            bail!("the websocket connection was closed by the peer")
        }
        other @ (WsMessage::Binary(_) | WsMessage::Frame(_)) => {
            bail!("received unexpected ws message: {other:?}")
        }
    };
    let text_str = text.as_str();
    let envelope: Envelope<'_> = serde_json::from_str(text_str)
        .map_err(|error| anyhow!("failed to parse '{text_str}': {error}"))?;

    match envelope.r#type.as_ref() {
        "event" => {
            let mut subscribers = subscribers
                .lock()
                .map_err(|_| anyhow!("failed to acquire subscribers lock"))?;
            if !subscribers.is_interested_in(&envelope.method) {
                return Ok(());
            }
            let Some(params) = envelope.params else {
                log::warn!("ignoring event without params: {text_str}");
                return Ok(());
            };
            subscribers.dispatch(EventMessage {
                method: envelope.method.as_ref().into(),
                params: params.to_owned(),
            });
        }
        kind @ ("success" | "error") => {
            let reply = if kind == "success" {
                let range = envelope
                    .result
                    .map(|result| range_in_frame(text_str, result));
                Ok(range)
            } else {
                Err(CommandError {
                    error: envelope.error.into_owned(),
                    message: envelope.message.into_owned(),
                })
            };
            // An error without an id means the browser could not parse what
            // we sent.
            let Some(id) = envelope.id else {
                bail!("protocol error: {text_str}");
            };
            let Some(reply_tx) = calls_in_flight.remove(&id) else {
                log::warn!("ignoring response {id} with no request in flight");
                return Ok(());
            };
            match (reply_tx, reply) {
                (Some(reply_tx), Ok(range)) => {
                    let _ =
                        reply_tx.send(Ok(ResponsePayload::new(text, range)));
                }
                (Some(reply_tx), Err(error)) => {
                    let _ = reply_tx.send(Err(error.into()));
                }
                (None, Ok(_)) => {}
                (None, Err(error)) => {
                    log::debug!("posted command {id} failed: {error}");
                }
            }
        }
        other => bail!("unknown message type {other:?}: {text_str}"),
    }
    Ok(())
}

fn websocket_worker(
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    poll: Poll,
    requests_rx: mpmc::Receiver<WorkerRequest>,
    subscribers: Arc<Mutex<Subscribers>>,
) -> Result<()> {
    let mut calls_in_flight: CallsInFlight = HashMap::new();
    let result =
        worker_loop(ws, poll, requests_rx, subscribers, &mut calls_in_flight);
    // Tell the waiting callers why they get no response.
    if let Err(error) = &result {
        for reply_tx in calls_in_flight.into_values().flatten() {
            let _ = reply_tx.send(Err(anyhow!("{error:#}")));
        }
    }
    result
}

/// Acknowledges what was received without the kernel's usual delay. Firefox
/// leaves Nagle's algorithm on, so a response sent right after an event
/// would otherwise wait some 40 milliseconds for the event's acknowledgement.
#[cfg(target_os = "linux")]
fn acknowledge_now(fd: RawFd) {
    let enabled: libc::c_int = 1;
    // SAFETY: the option value is a c_int that outlives the call.
    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            (&raw const enabled).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result != 0 {
        log::debug!(
            "could not set TCP_QUICKACK: {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn acknowledge_now(_fd: RawFd) {}

fn worker_loop(
    mut ws: WebSocket<MaybeTlsStream<TcpStream>>,
    mut poll: Poll,
    requests_rx: mpmc::Receiver<WorkerRequest>,
    subscribers: Arc<Mutex<Subscribers>>,
    calls_in_flight: &mut CallsInFlight,
) -> Result<()> {
    let mut mio_events = MioEvents::with_capacity(16);
    let fd_raw = match ws.get_ref() {
        MaybeTlsStream::Plain(stream) => stream.as_raw_fd(),
        _ => bail!("unsupported stream type"),
    };
    let mut write_interest_registered = false;

    loop {
        if matches!(
            calls_drain(&mut ws, &requests_rx, calls_in_flight)?,
            DrainResult::Shutdown
        ) {
            return Ok(());
        }
        let mut write_pending = flush_nonblocking(&mut ws)?;
        set_write_interest(
            &poll,
            fd_raw,
            &mut write_interest_registered,
            write_pending,
        )?;

        match poll.poll(&mut mio_events, None) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }

        for event in mio_events.iter() {
            match event.token() {
                COMMANDS => {
                    if matches!(
                        calls_drain(&mut ws, &requests_rx, calls_in_flight,)?,
                        DrainResult::Shutdown
                    ) {
                        return Ok(());
                    }
                    write_pending = flush_nonblocking(&mut ws)?;
                }
                WEBSOCKET => {
                    if event.is_writable() {
                        write_pending = flush_nonblocking(&mut ws)?;
                    }
                    if event.is_readable() {
                        loop {
                            match ws.read() {
                                Ok(message) => handle_message(
                                    message,
                                    calls_in_flight,
                                    &subscribers,
                                )?,
                                Err(error) if is_retryable(&error) => break,
                                Err(error) => return Err(error.into()),
                            }
                        }
                        acknowledge_now(fd_raw);
                        write_pending = flush_nonblocking(&mut ws)?;
                    }
                }
                _ => {}
            }

            set_write_interest(
                &poll,
                fd_raw,
                &mut write_interest_registered,
                write_pending,
            )?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use hegel::TestCase;
    use hegel::generators::{booleans, integers, text};
    use serde_json as json;

    use super::*;
    use crate::Event;

    #[derive(Debug, Serialize)]
    struct Echo {
        payload: String,
    }

    impl Command for Echo {
        const METHOD: &'static str = "test.echo";
        type Response = EchoResult;
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct EchoResult {
        payload: String,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Ticked {
        count: u32,
    }

    impl Event for Ticked {
        const METHOD: &'static str = "test.ticked";
    }

    enum ServerStep {
        /// Read one frame and report it.
        Read,
        Write(String),
    }

    struct Server {
        steps_tx: mpmc::Sender<ServerStep>,
        frames_rx: mpmc::Receiver<json::Value>,
    }

    impl Server {
        fn read(&self) -> json::Value {
            self.steps_tx.send(ServerStep::Read).unwrap();
            self.frames_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("server received no frame")
        }

        fn write(&self, message: json::Value) {
            self.steps_tx
                .send(ServerStep::Write(message.to_string()))
                .unwrap();
        }
    }

    fn server() -> (String, Server) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (steps_tx, steps_rx) = mpmc::unbounded();
        let (frames_tx, frames_rx) = mpmc::unbounded();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            for step in steps_rx {
                match step {
                    ServerStep::Read => {
                        let Ok(message) = ws.read() else { return };
                        let frame =
                            json::from_str(message.to_text().unwrap()).unwrap();
                        frames_tx.send(frame).unwrap();
                    }
                    ServerStep::Write(text) => {
                        ws.send(WsMessage::text(text)).unwrap();
                    }
                }
            }
        });
        (
            format!("ws://{address}"),
            Server {
                steps_tx,
                frames_rx,
            },
        )
    }

    #[hegel::test]
    fn routes_responses_and_events(tc: TestCase) {
        let (url, server) = server();
        let connection = Connection::connect(url).unwrap();
        let ticks = connection.events.methods([Ticked::METHOD]);

        let mut pending: Vec<(json::Value, PendingResponse<Echo>)> = Vec::new();
        let mut ticks_sent = 0;
        let mut ticks_received = 0;

        for _ in 0..tc.draw(integers::<usize>().max_value(24)) {
            match tc.draw(integers::<u8>().max_value(6)) {
                0 => {
                    let payload = tc.draw(text());
                    let response = connection
                        .request(Echo { payload }, Duration::from_secs(5))
                        .unwrap();
                    let frame = server.read();
                    assert_eq!(frame["method"], Echo::METHOD);
                    pending.push((frame, response));
                }
                // Responses can arrive in any order.
                1 if !pending.is_empty() => {
                    let index = tc
                        .draw(integers::<usize>().max_value(pending.len() - 1));
                    let (frame, response) = pending.swap_remove(index);
                    if tc.draw(booleans()) {
                        server.write(json::json!({
                            "type": "success",
                            "id": frame["id"],
                            "result": frame["params"],
                        }));
                        assert_eq!(
                            json::to_value(response.wait().unwrap().payload)
                                .unwrap(),
                            frame["params"]["payload"]
                        );
                    } else {
                        let message = tc.draw(text());
                        server.write(json::json!({
                            "type": "error",
                            "id": frame["id"],
                            "error": "unknown error",
                            "message": message,
                        }));
                        let error = response.wait().unwrap_err();
                        assert_eq!(
                            error.downcast_ref::<CommandError>(),
                            Some(&CommandError {
                                error: "unknown error".into(),
                                message,
                            })
                        );
                    }
                }
                2 => {
                    server.write(json::json!({
                        "type": "event",
                        "method": Ticked::METHOD,
                        "params": {"count": ticks_sent},
                    }));
                    ticks_sent += 1;
                }
                3 => {
                    server.write(json::json!({
                        "type": "event",
                        "method": "test.ignored",
                        "params": {},
                    }));
                }
                // Malformed frames from the browser are ignored.
                4 => {
                    server.write(json::json!({
                        "type": "success",
                        "id": u32::MAX,
                        "result": {},
                    }));
                }
                5 => {
                    server.write(json::json!({
                        "type": "event",
                        "method": Ticked::METHOD,
                    }));
                }
                _ if ticks_received < ticks_sent => {
                    let event = ticks
                        .recv_timeout(Duration::from_secs(5))
                        .expect("no event");
                    assert_eq!(
                        event.parse::<Ticked>().unwrap(),
                        Some(Ticked {
                            count: ticks_received
                        })
                    );
                    ticks_received += 1;
                }
                _ => {}
            }
        }
        assert_eq!(connection.events.close_error(), None);
        connection.close().unwrap();
    }

    #[test]
    fn peer_closing_fails_pending_requests() {
        let (url, server) = server();
        let connection = Connection::connect(url).unwrap();
        let events = connection.events.methods([Ticked::METHOD]);
        let response = connection
            .request(
                Echo {
                    payload: "x".into(),
                },
                Duration::from_secs(5),
            )
            .unwrap();
        server.read();
        drop(server);

        let error = format!("{:#}", response.wait().unwrap_err());
        assert!(error.contains("test.echo failed"), "{error}");
        assert!(events.recv_timeout(Duration::from_secs(5)).is_err());
        assert!(connection.events.close_error().is_some());
    }
}
