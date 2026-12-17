use std::collections::HashMap;
use std::hash::Hash;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::ops::Range;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel as mpmc;
use mio::unix::SourceFd;
use mio::{Events as MioEvents, Interest, Poll, Token, Waker};
use serde_json::value::RawValue;
use tungstenite::client::{IntoClientRequest, client_with_config};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message as WsMessage, Utf8Bytes, WebSocket};

mod events;
pub use events::Subscribers;

const WEBSOCKET: Token = Token(0);
const COMMANDS: Token = Token(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: u8 = 3;
const READ_BATCH_MAX: usize = 64;

type MessageHandler<Id, S> =
    fn(WsMessage, &mut CallsInFlight<Id>, &Mutex<S>) -> Result<()>;

#[derive(Debug)]
pub struct Transport<Id> {
    worker_tx: mpmc::Sender<WorkerRequest<Id>>,
    commands_waker: Arc<Waker>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    expect_close: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
}

fn connect_tcp(uri: &tungstenite::http::Uri) -> Result<TcpStream> {
    let scheme = uri.scheme_str().unwrap_or("ws");
    if scheme != "ws" {
        bail!("unsupported WebSocket scheme: {scheme}");
    }
    let host = uri
        .host()
        .ok_or_else(|| anyhow!("WebSocket URL has no host: {uri}"))?;
    let host = host
        .strip_prefix('[')
        .and_then(|ip| ip.strip_suffix(']'))
        .unwrap_or(host);
    let port = uri.port_u16().unwrap_or(80);
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("failed to resolve {host}:{port}"))?
        .collect();
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow!("no addresses resolved for {host}:{port}")))
}

impl<Id> Transport<Id> {
    pub fn connect<S: Send + Default + 'static>(
        url: impl IntoClientRequest,
        handle: MessageHandler<Id, S>,
        close: fn(&mut S, Option<String>),
    ) -> Result<(Self, Arc<Mutex<S>>)>
    where
        Id: Eq + Hash + Send + 'static,
    {
        let mut request = url.into_client_request()?;
        let mut redirects = 0;
        let config = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let ws = loop {
            let uri = request.uri().clone();
            let stream = connect_tcp(&uri)?;
            stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
            stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
            stream.set_nodelay(true)?;
            match client_with_config(request, stream, Some(config)) {
                Ok((socket, _)) => break socket,
                Err(tungstenite::HandshakeError::Failure(
                    tungstenite::Error::Http(response),
                )) if matches!(
                    response.status().as_u16(),
                    301 | 302 | 303 | 307 | 308
                ) =>
                {
                    if redirects == MAX_REDIRECTS {
                        bail!(
                            "WebSocket handshake exceeded {MAX_REDIRECTS} redirects"
                        );
                    }
                    redirects += 1;
                    let location = response
                        .headers()
                        .get("location")
                        .context("WebSocket redirect has no Location header")?
                        .to_str()?;
                    let target =
                        url::Url::parse(&uri.to_string())?.join(location)?;
                    request = target.as_str().into_client_request()?;
                }
                Err(error) => bail!("WebSocket handshake failed: {error}"),
            }
        };

        let stream = ws.get_ref();
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
        stream.set_nonblocking(true)?;
        let fd_raw = stream.as_raw_fd();

        let poll = Poll::new()?;
        poll.registry().register(
            &mut SourceFd(&fd_raw),
            WEBSOCKET,
            Interest::READABLE,
        )?;
        let commands_waker = Arc::new(Waker::new(poll.registry(), COMMANDS)?);

        let (worker_tx, worker_rx) = mpmc::bounded(16);
        let subscribers = Arc::new(Mutex::new(S::default()));

        let expect_close = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = {
            let subscribers = subscribers.clone();
            let expect_close = expect_close.clone();
            let shutdown = shutdown.clone();
            thread::spawn(move || {
                supervise_worker(&subscribers, close, &expect_close, || {
                    websocket_worker(
                        ws,
                        poll,
                        worker_rx,
                        |message, calls| handle(message, calls, &subscribers),
                        shutdown,
                    )
                });
            })
        };

        Ok((
            Self {
                worker_tx,
                commands_waker,
                worker: Mutex::new(Some(handle)),
                expect_close,
                shutdown,
            },
            subscribers,
        ))
    }

    pub fn post(&self, id: Id, payload: String) -> Result<()> {
        self.worker_tx
            .send(WorkerRequest {
                id,
                payload,
                reply_tx: None,
            })
            .map_err(|_| anyhow!("connection closed"))?;
        self.commands_waker.wake()?;
        Ok(())
    }

    pub fn request(
        &self,
        id: Id,
        payload: String,
        deadline: Instant,
    ) -> Result<mpmc::Receiver<Reply>> {
        let (reply_tx, reply_rx) = mpmc::bounded(1);
        self.worker_tx
            .send_deadline(
                WorkerRequest {
                    id,
                    payload,
                    reply_tx: Some(reply_tx),
                },
                deadline,
            )
            .map_err(|error| anyhow!("{error}"))?;
        self.commands_waker.wake()?;
        Ok(reply_rx)
    }

    pub fn expect_close(&self) {
        self.expect_close.store(true, Ordering::SeqCst);
    }

    pub fn close(&self) -> Result<()> {
        let mut worker = self
            .worker
            .lock()
            .expect("couldn't acquire lock for close state");
        let Some(handle) = worker.take() else {
            return Ok(());
        };
        self.expect_close();
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.commands_waker.wake();
        handle.join().expect("websocket worker panicked");
        Ok(())
    }
}

impl<Id> Drop for Transport<Id> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn supervise_worker<S>(
    subscribers: &Mutex<S>,
    close: fn(&mut S, Option<String>),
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
    close(
        &mut subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        error.clone(),
    );
    subscribers.clear_poison();
    if let Some(error) = error {
        log::error!("websocket worker died: {error}");
    }
}

struct WorkerRequest<Id> {
    id: Id,
    payload: String,
    reply_tx: Option<mpmc::Sender<Reply>>,
}

pub type CallsInFlight<Id> = HashMap<Id, Option<mpmc::Sender<Reply>>>;

fn calls_drain<Id: Eq + Hash>(
    ws: &mut WebSocket<TcpStream>,
    requests_rx: &mpmc::Receiver<WorkerRequest<Id>>,
    calls_in_flight: &mut CallsInFlight<Id>,
) -> Result<()> {
    for WorkerRequest {
        id,
        payload,
        reply_tx,
    } in requests_rx.try_iter().take(READ_BATCH_MAX)
    {
        calls_in_flight.insert(id, reply_tx);
        write_nonblocking(ws, WsMessage::text(payload))
            .context("failed writing call")?;
    }
    Ok(())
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
    ws: &mut WebSocket<TcpStream>,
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
fn flush_nonblocking(ws: &mut WebSocket<TcpStream>) -> Result<bool> {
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

pub fn text_frame(message: WsMessage) -> Result<Option<Utf8Bytes>> {
    match message {
        WsMessage::Text(text) => Ok(Some(
            stdx::json::replace_lone_surrogates(text.as_str())
                .map(Utf8Bytes::from)
                .unwrap_or(text),
        )),
        // Tungstenite queues Pong replies automatically while reading.
        WsMessage::Ping(_) | WsMessage::Pong(_) => Ok(None),
        WsMessage::Close(_) => {
            bail!("the websocket connection was closed by the peer")
        }
        other => bail!("received unexpected ws message: {other:?}"),
    }
}

fn websocket_worker<Id: Eq + Hash>(
    ws: WebSocket<TcpStream>,
    poll: Poll,
    requests_rx: mpmc::Receiver<WorkerRequest<Id>>,
    handle: impl Fn(WsMessage, &mut CallsInFlight<Id>) -> Result<()>,
    closing: Arc<AtomicBool>,
) -> Result<()> {
    let mut calls_in_flight = HashMap::new();
    let result = worker_loop(
        ws,
        poll,
        requests_rx,
        handle,
        &closing,
        &mut calls_in_flight,
    );
    // Tell the waiting callers why they get no response.
    if let Err(error) = &result {
        for reply_tx in calls_in_flight.into_values().flatten() {
            let _ = reply_tx.send((Instant::now(), Err(anyhow!("{error:#}"))));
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

/// Read up to `READ_BATCH_MAX` frames, returning whether more frames may remain
/// ready in the socket/buffer.
fn read_batch<Id>(
    ws: &mut WebSocket<TcpStream>,
    calls_in_flight: &mut CallsInFlight<Id>,
    handle: &impl Fn(WsMessage, &mut CallsInFlight<Id>) -> Result<()>,
    closing: &AtomicBool,
) -> Result<bool> {
    for _ in 0..READ_BATCH_MAX {
        if closing.load(Ordering::Acquire) {
            return Ok(false);
        }
        match ws.read() {
            Ok(message) => {
                handle(message, calls_in_flight)?;
            }
            Err(error) if is_retryable(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

fn worker_loop<Id: Eq + Hash>(
    mut ws: WebSocket<TcpStream>,
    mut poll: Poll,
    requests_rx: mpmc::Receiver<WorkerRequest<Id>>,
    handle: impl Fn(WsMessage, &mut CallsInFlight<Id>) -> Result<()>,
    closing: &AtomicBool,
    calls_in_flight: &mut CallsInFlight<Id>,
) -> Result<()> {
    let mut mio_events = MioEvents::with_capacity(16);
    let fd_raw = ws.get_ref().as_raw_fd();
    let mut write_interest_registered = false;
    // Drain any frames coalesced with the HTTP 101 handshake before blocking.
    let mut read_pending = true;

    while !closing.load(Ordering::Acquire) {
        calls_drain(&mut ws, &requests_rx, calls_in_flight)?;
        if read_pending {
            read_pending =
                read_batch(&mut ws, calls_in_flight, &handle, closing)?;
            acknowledge_now(fd_raw);
        }
        let write_pending = flush_nonblocking(&mut ws)?;
        set_write_interest(
            &poll,
            fd_raw,
            &mut write_interest_registered,
            write_pending,
        )?;

        let timeout =
            (read_pending || !requests_rx.is_empty()).then_some(Duration::ZERO);
        match poll.poll(&mut mio_events, timeout) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }

        read_pending |= mio_events
            .iter()
            .any(|event| event.token() == WEBSOCKET && event.is_readable());
    }
    match ws.close(None) {
        Ok(()) => Ok(()),
        Err(error) if is_retryable(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub type Reply = (Instant, Result<ResponsePayload>);

/// Keeps the received frame alive until the caller decodes its result.
#[derive(Debug)]
pub struct ResponsePayload {
    text: Utf8Bytes,
    range: Range<usize>,
}

impl ResponsePayload {
    pub fn new(
        text: Utf8Bytes,
        result: Option<Range<usize>>,
        default: &'static str,
    ) -> Self {
        match result {
            Some(range) => Self { text, range },
            None => Self {
                text: Utf8Bytes::from_static(default),
                range: 0..default.len(),
            },
        }
    }

    pub fn get(&self) -> &str {
        &self.text.as_str()[self.range.clone()]
    }
}

// A borrowed RawValue is a subslice of the frame it was parsed from.
pub fn range_in_frame(text: &str, value: &RawValue) -> Range<usize> {
    let start = value.get().as_ptr() as usize - text.as_ptr() as usize;
    start..start + value.get().len()
}
