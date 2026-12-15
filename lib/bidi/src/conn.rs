use browser_transport::{
    CallsInFlight, Reply, ResponsePayload, Transport, range_in_frame,
    text_frame,
};
use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::{Message as WsMessage, client::IntoClientRequest};

use crate::events::{EventMessage, Events, Subscribers};
use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel as mpmc;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// How long a command's response may take unless the caller says otherwise.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A command with the type of its result.
pub trait Command: Serialize {
    const METHOD: &'static str;
    type Response: DeserializeOwned + fmt::Debug;
}

/// The result of commands that return nothing.
#[derive(Debug, Deserialize)]
pub struct Empty {}

/// An error response from the browser.
#[derive(Debug, PartialEq)]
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
        let (transport, subscribers) =
            Transport::connect(url, handle_message, Subscribers::close)?;
        Ok(Connection {
            inner: Arc::new(ConnectionInner {
                id_next: AtomicU64::new(0),
                transport,
            }),
            events: Events { subscribers },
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
        self.inner.transport.expect_close();
    }

    #[hotpath::measure]
    pub fn close(&self) -> Result<()> {
        self.events.close();
        self.inner.transport.close()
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
            Ok((_, reply)) => {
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

#[derive(Serialize)]
struct Call<'a, C: Serialize> {
    id: u64,
    method: &'static str,
    params: &'a C,
}

#[derive(Debug)]
struct ConnectionInner {
    id_next: AtomicU64,
    transport: Transport<u64>,
}

impl ConnectionInner {
    fn encode_call<C: Command>(&self, command: &C) -> Result<(u64, String)> {
        let id = self.id_next.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::to_string(&Call {
            id,
            method: C::METHOD,
            params: command,
        })?;
        Ok((id, payload))
    }

    fn post<C: Command>(&self, command: C) -> Result<()> {
        let (id, payload) = self.encode_call(&command)?;
        log::debug!("posting {} ({id})", C::METHOD);
        self.transport.post(id, payload)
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
        let (id, payload) = self.encode_call(&command)?;
        log::debug!("sending {} ({id})", C::METHOD);
        let reply_rx = self
            .transport
            .request(id, payload, deadline)
            .with_context(|| format!("send failed for {}", C::METHOD))?;
        Ok(PendingResponse {
            deadline,
            reply_rx,
            command: PhantomData,
        })
    }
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
    calls_in_flight: &mut CallsInFlight<u64>,
    subscribers: &Mutex<Subscribers>,
) -> Result<()> {
    let Some(text) = text_frame(message)? else {
        return Ok(());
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
            let params_range = range_in_frame(text_str, params);
            let method = envelope.method.as_ref().into();
            subscribers.dispatch(
                &envelope.method,
                EventMessage::new(method, text.clone(), params_range),
            );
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
                    let _ = reply_tx.send((
                        Instant::now(),
                        Ok(ResponsePayload::new(text, range, "{}")),
                    ));
                }
                (Some(reply_tx), Err(error)) => {
                    let _ = reply_tx.send((Instant::now(), Err(error.into())));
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

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread;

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

    #[test]
    fn connects_to_ipv6_literal() {
        let (url, server) = server("[::1]:0");
        let connection = Connection::connect(format!("{url}/session")).unwrap();
        connection
            .post(Echo {
                payload: "ipv6".into(),
            })
            .unwrap();
        assert_eq!(server.read()["params"]["payload"], "ipv6");
    }

    #[test]
    fn follows_websocket_redirects() {
        use std::io::{BufRead, BufReader, Write};

        let (url, server) = server("127.0.0.1:0");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let start = format!("ws://{}/start", listener.local_addr().unwrap());
        let redirect = thread::spawn(move || {
            for location in ["/next".to_owned(), format!("{url}/session")] {
                let (mut stream, _) = listener.accept().unwrap();
                for line in BufReader::new(&stream).lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").unwrap();
            }
        });
        let connection = Connection::connect(start).unwrap();
        redirect.join().unwrap();
        connection
            .post(Echo {
                payload: "redirected".into(),
            })
            .unwrap();
        assert_eq!(server.read()["params"]["payload"], "redirected");
    }

    fn server(bind: &str) -> (String, Server) {
        let listener = TcpListener::bind(bind).unwrap();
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
        let (url, server) = server("127.0.0.1:0");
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
        let (url, server) = server("127.0.0.1:0");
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

    #[test]
    fn lone_surrogates_in_frames_are_replaced() {
        let mut in_flight = CallsInFlight::default();
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let events = Events {
            subscribers: Arc::clone(&subscribers),
        }
        .methods(["log.entryAdded"]);

        let lone_error = r#"{"type":"error","id":0,"error":"javascript error","message":"\ud83d"}"#;
        handle_message(
            WsMessage::text(lone_error),
            &mut in_flight,
            &subscribers,
        )
        .unwrap();

        let lone_event = r#"{"type":"event","method":"log.entryAdded","params":{"type":"console","level":"error","source":{},"text":"\ud83d","timestamp":1,"args":[{"type":"string","value":"\ud83d"}]}}"#;
        handle_message(
            WsMessage::text(lone_event),
            &mut in_flight,
            &subscribers,
        )
        .unwrap();
        let msg = events.recv_timeout(Duration::from_secs(1)).unwrap();
        let crate::protocol::log::EntryAdded(entry) = msg
            .parse::<crate::protocol::log::EntryAdded>()
            .unwrap()
            .unwrap();
        assert_eq!(entry.text.as_deref(), Some("\u{fffd}"));
    }

    #[test]
    fn close_completes_under_continuous_event_flood() {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            while !stop_srv.load(Ordering::Relaxed) {
                if ws
                    .send(WsMessage::text(
                        r#"{"type":"event","method":"test.flood","params":{}}"#,
                    ))
                    .is_err()
                {
                    break;
                }
            }
        });
        let conn = Connection::connect(url).unwrap();
        thread::sleep(Duration::from_millis(20));
        let (done_tx, done_rx) = mpmc::bounded(1);
        let closer = thread::spawn(move || {
            let _ = done_tx.send(conn.close());
        });
        let closed = done_rx.recv_timeout(Duration::from_secs(2));
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = closer.join();
        closed
            .expect("Connection::close() hung under event flood")
            .unwrap();
    }
}
