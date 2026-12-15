use browser_transport::{
    CallsInFlight, Reply, ResponsePayload, Transport, range_in_frame,
    text_frame,
};
use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::{Message as WsMessage, client::IntoClientRequest};

use cdp_protocol::cdp::browser_protocol::target::SessionId;
use crossbeam_channel as mpmc;

use cdp_types::{CallId, CdpJsonEventMessage, Command, MethodCall, MethodId};
use serde::Deserialize;
#[cfg(test)]
use serde_json as json;
use serde_json::value::RawValue;

use anyhow::{Context, anyhow, bail};

use crate::error::Result;
use crate::events::{Events, Subscribers};

#[derive(Debug, Clone)]
pub struct Connection {
    inner: Arc<ConnectionInner>,
    pub events: Events,
}

impl Connection {
    pub fn connect(url: impl IntoClientRequest) -> Result<Self> {
        let (transport, subscribers) =
            Transport::connect(url, handle_message, Subscribers::close)?;
        Ok(Connection {
            inner: Arc::new(ConnectionInner {
                next_id: AtomicUsize::new(0),
                transport,
            }),
            events: Events { subscribers },
        })
    }

    /// Send a command and await its response.
    #[hotpath::measure]
    pub fn send<T: Command>(
        &self,
        cmd: T,
        session_id: Option<&SessionId>,
    ) -> Result<T::Response> {
        self.request(cmd, session_id)?.wait()
    }

    /// Submit a command without waiting for its response.
    ///
    /// The five-second response deadline starts at submission. Submit independent
    /// commands before calling [`PendingResponse::wait`] to overlap their waits.
    /// Submission may block on the bounded worker queue, within that deadline.
    pub fn request<T: Command>(
        &self,
        cmd: T,
        session_id: Option<&SessionId>,
    ) -> Result<PendingResponse<T>> {
        self.inner.request(cmd, session_id)
    }

    /// Post a command without awaiting its response.
    pub fn post<T: Command>(
        &self,
        cmd: T,
        session_id: Option<&SessionId>,
    ) -> Result<()> {
        self.inner.post(cmd, session_id)
    }

    pub fn close(&self) -> Result<()> {
        self.events.close();
        self.inner.transport.close()
    }
}

/// A submitted command's typed response. Waiting consumes the handle.
///
/// Dropping this handle discards the response; it does not cancel the command.
/// Keep the connection alive until the outstanding responses have been collected.
#[derive(Debug)]
#[must_use = "wait for the response, or explicitly drop it to discard the result"]
pub struct PendingResponse<T: Command> {
    call_id: CallId,
    method: MethodId,
    deadline: Instant,
    reply_rx: mpmc::Receiver<Reply>,
    command: PhantomData<T>,
}

impl<T: Command> PendingResponse<T> {
    /// Wait until the original submission deadline, then decode the response.
    /// A response received before the deadline can be collected after it expires.
    #[hotpath::measure]
    pub fn wait(self) -> Result<T::Response> {
        match self.receive(self.deadline)? {
            Some((received_at, result)) if received_at <= self.deadline => {
                self.decode(result)
            }
            _ => bail!("timed out waiting for response for {}", self.method),
        }
    }

    /// The response deadline, set at submission.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Wait until `deadline` for the response, returning `None` if it has not
    /// arrived yet. The handle stays usable, and a received response is always
    /// returned, so polling never loses one.
    #[hotpath::measure]
    pub fn wait_deadline(
        &self,
        deadline: Instant,
    ) -> Result<Option<T::Response>> {
        self.receive(deadline)?
            .map(|(_, result)| self.decode(result))
            .transpose()
    }

    fn receive(&self, deadline: Instant) -> Result<Option<Reply>> {
        match self.reply_rx.recv_deadline(deadline) {
            Ok(reply) => Ok(Some(reply)),
            Err(mpmc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpmc::RecvTimeoutError::Disconnected) => bail!(
                "channel disconnected while waiting for response for {}",
                self.method
            ),
        }
    }

    fn decode(&self, result: Result<ResponsePayload>) -> Result<T::Response> {
        let value = result
            .with_context(|| format!("send failed for {}", self.method))?;
        log::debug!("got response for {} ({})", self.method, self.call_id);
        serde_json::from_str(value.get())
            .with_context(|| format!("decoding response for {}", self.method))
    }
}

#[derive(Debug)]
struct ConnectionInner {
    next_id: AtomicUsize,
    transport: Transport<CallId>,
}

impl ConnectionInner {
    fn next_call_id(&self) -> CallId {
        CallId::new(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    #[hotpath::measure]
    pub(crate) fn post<T: Command>(
        &self,
        cmd: T,
        session_id: Option<&SessionId>,
    ) -> Result<()> {
        let call_id = self.next_call_id();
        log::debug!(
            "posting {} ({}), session={:?}",
            cmd.identifier(),
            call_id,
            session_id
        );

        let call = MethodCall {
            id: call_id,
            method: cmd.identifier(),
            session_id: session_id.map(|id| id.inner().into()),
            params: serde_json::to_value(&cmd)?,
        };

        self.transport.post(call_id, serde_json::to_string(&call)?)
    }

    #[hotpath::measure]
    fn request<T: Command>(
        &self,
        cmd: T,
        session_id: Option<&SessionId>,
    ) -> Result<PendingResponse<T>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let call_id = self.next_call_id();
        let method = cmd.identifier();
        log::debug!(
            "sending {} ({}), session={:?}",
            method,
            call_id,
            session_id
        );
        let call = MethodCall {
            id: call_id,
            method: method.clone(),
            session_id: session_id.map(|id| id.inner().into()),
            params: serde_json::to_value(&cmd)?,
        };
        let reply_rx = self
            .transport
            .request(call_id, serde_json::to_string(&call)?, deadline)
            .with_context(|| format!("send failed for {method}"))?;
        Ok(PendingResponse {
            call_id,
            method,
            deadline,
            reply_rx,
            command: PhantomData,
        })
    }
}

#[hotpath::measure]
fn handle_message(
    msg: WsMessage,
    calls_in_flight: &mut CallsInFlight<CallId>,
    subscribers: &Mutex<Subscribers>,
) -> Result<()> {
    let Some(text) = text_frame(msg)? else {
        return Ok(());
    };
    let text_str = text.as_str();
    // Borrow payloads until routing decides whether a consumer needs them.
    // RawValue validates JSON without allocating a Value tree.
    #[derive(Deserialize)]
    struct Envelope<'a> {
        id: Option<CallId>,
        #[serde(default, borrow)]
        method: Cow<'a, str>,
        #[serde(borrow)]
        result: Option<&'a RawValue>,
        error: Option<cdp_types::Error>,
    }
    let response: Envelope<'_> =
        serde_json::from_str(text_str).map_err(|err| {
            anyhow!("failed to parse ws text frame '{}': {err}", text_str)
        })?;
    if let Some(id) = response.id {
        if let Some(error) = &response.error {
            log::debug!(
                "received command error from websocket: call={}, error={}",
                id,
                error,
            );
        }
        if let Some(reply_tx) = calls_in_flight.remove(&id) {
            // Requests expect a response; posts discard it.
            if let Some(reply_tx) = reply_tx {
                if let Some(err) = response.error {
                    let _ = reply_tx.send((Instant::now(), Err(err.into())));
                } else {
                    let range = response
                        .result
                        .map(|value| range_in_frame(text_str, value));
                    let result = ResponsePayload::new(text, range, "null");
                    let _ = reply_tx.send((Instant::now(), Ok(result)));
                }
            } else if response.error.is_none()
                && log::log_enabled!(log::Level::Debug)
            {
                #[derive(Deserialize)]
                struct PostResult<'a> {
                    #[serde(rename = "exceptionDetails", borrow)]
                    exception_details: Option<&'a RawValue>,
                }
                let exception_details = response.result.and_then(|result| {
                    serde_json::from_str::<PostResult<'_>>(result.get())
                        .ok()
                        .and_then(|result| result.exception_details)
                });
                log::debug!(
                    "received response for post {}: exception_details={:?}",
                    id,
                    exception_details.map(RawValue::get),
                );
            }
        } else {
            bail!(
                "got unexpected response ({}) with no corresponding request in flight",
                id
            );
        }
    } else {
        let method = response.method.as_ref();
        if method.is_empty() {
            bail!("event is missing its method");
        }
        let mut subscribers = subscribers
            .lock()
            .map_err(|_| anyhow!("failed to acquire lock for subscribers"))?;
        if !subscribers.is_interested_in(method) {
            return Ok(());
        }
        let event: CdpJsonEventMessage = serde_json::from_str(text_str)
            .map_err(|err| {
                anyhow!("failed to parse event '{}': {err}", text_str)
            })?;
        if matches!(
            event.method.as_ref(),
            "Debugger.paused" | "Debugger.resumed"
        ) {
            log::debug!(
                "received {} from websocket: session={:?}",
                event.method,
                event.session_id,
            );
        }
        // Observe lifecycle changes before dispatch: the browser state
        // machine may be blocked waiting for an evaluation response.
        if matches!(
            event.method.as_ref(),
            "Page.frameStartedNavigating"
                | "Page.frameRequestedNavigation"
                | "Page.frameStartedLoading"
                | "Page.frameStoppedLoading"
                | "Page.frameNavigated"
                | "Page.navigatedWithinDocument"
                | "Page.frameDetached"
                | "Runtime.executionContextCreated"
                | "Runtime.executionContextDestroyed"
                | "Runtime.executionContextsCleared"
                | "Target.targetCreated"
                | "Target.attachedToTarget"
                | "Target.targetInfoChanged"
                | "Target.targetDestroyed"
                | "Target.detachedFromTarget"
        ) {
            log::debug!(
                "received {} from websocket: session={:?}, params={}",
                event.method,
                event.session_id,
                event.params.get(),
            );
        }
        subscribers.dispatch(method, event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};
    use std::{collections::HashMap, net::TcpStream, thread};
    use tungstenite::{WebSocket, protocol::WebSocketConfig};

    use serde::{Deserialize, Serialize};

    use super::*;
    use cdp_types::{Command, Method, MethodId};

    #[derive(Debug, Serialize)]
    struct TestCommand {
        payload: String,
    }

    impl Method for TestCommand {
        fn identifier(&self) -> MethodId {
            Cow::Borrowed("Test.command")
        }
    }

    impl Command for TestCommand {
        type Response = TestResponse;
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct TestResponse {
        received: bool,
    }

    fn websocket_server(
        pause_before_reading: Duration,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let config = WebSocketConfig::default()
                .max_message_size(None)
                .max_frame_size(None);
            let mut websocket =
                tungstenite::accept_with_config(stream, Some(config)).unwrap();
            thread::sleep(pause_before_reading);

            loop {
                match websocket.read() {
                    Ok(WsMessage::Text(text)) => {
                        let message: json::Value =
                            serde_json::from_str(text.as_str()).unwrap();
                        websocket
                            .send(WsMessage::text(
                                json::json!({
                                    "id": message["id"],
                                    "result": {"received": true},
                                })
                                .to_string(),
                            ))
                            .unwrap();
                    }
                    Ok(WsMessage::Close(_))
                    | Err(tungstenite::Error::ConnectionClosed)
                    | Err(tungstenite::Error::AlreadyClosed) => break,
                    Ok(_) => {}
                    Err(error) => {
                        panic!("test WebSocket server failed: {error}")
                    }
                }
            }
        });
        (format!("ws://{address}"), handle)
    }

    fn scripted_server(
        script: impl FnOnce(&mut WebSocket<TcpStream>) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            script(&mut ws);
            while let Ok(message) = ws.read() {
                if matches!(message, WsMessage::Close(_)) {
                    break;
                }
            }
        });
        (format!("ws://{address}"), server)
    }

    fn read_command(ws: &mut WebSocket<TcpStream>) -> json::Value {
        let message = ws.read().unwrap();
        json::from_str(message.to_text().unwrap()).unwrap()
    }

    fn respond(
        ws: &mut WebSocket<TcpStream>,
        command: &json::Value,
        result: json::Value,
    ) {
        ws.send(WsMessage::text(
            json::json!({"id": command["id"], "result": result}).to_string(),
        ))
        .unwrap();
    }

    fn test_command() -> TestCommand {
        TestCommand {
            payload: "small".into(),
        }
    }

    #[derive(Debug, Serialize)]
    struct NumberCommand {}

    impl Method for NumberCommand {
        fn identifier(&self) -> MethodId {
            Cow::Borrowed("Test.number")
        }
    }

    impl Command for NumberCommand {
        type Response = u64;
    }

    #[test]
    fn response_payload_stays_raw_until_typed_wait() {
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let (tx, rx) = mpmc::bounded(1);
        let id = CallId::new(7);
        let mut calls = HashMap::from([(id, Some(tx))]);
        // This unused number cannot be represented by Value, but typed decoding
        // can skip it. Preserve the original payload through the worker queue.
        let payload = r#"{ "received": true, "unused": 1e999 }"#;
        let text = format!(r#"{{"result":{payload},"id":7}}"#);
        let payload_ptr = text[10..].as_ptr();
        handle_message(WsMessage::text(text), &mut calls, &subscribers)
            .unwrap();
        assert!(calls.is_empty());
        let reply = rx.recv().unwrap();
        assert_eq!(reply.1.as_ref().unwrap().get(), payload);
        assert_eq!(reply.1.as_ref().unwrap().get().as_ptr(), payload_ptr);
        let (tx, rx) = mpmc::bounded(1);
        tx.send(reply).unwrap();
        let pending = PendingResponse::<TestCommand> {
            call_id: id,
            method: Cow::Borrowed("Test.command"),
            deadline: Instant::now() + Duration::from_secs(1),
            reply_rx: rx,
            command: PhantomData,
        };
        assert_eq!(pending.wait().unwrap(), TestResponse { received: true });
    }

    #[test]
    fn polling_keeps_response_received_after_poll_deadline() {
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let (tx, rx) = mpmc::bounded(1);
        let id = CallId::new(7);
        let mut calls = HashMap::from([(id, Some(tx))]);
        let pending = PendingResponse::<TestCommand> {
            call_id: id,
            method: Cow::Borrowed("Test.command"),
            deadline: Instant::now() + Duration::from_secs(1),
            reply_rx: rx,
            command: PhantomData,
        };
        // The reply is stamped after this poll's deadline, but it is
        // received by the poll, so it must be returned rather than dropped.
        let poll_deadline = Instant::now();
        thread::sleep(Duration::from_millis(2));
        handle_message(
            WsMessage::text(r#"{"result":{"received":true},"id":7}"#),
            &mut calls,
            &subscribers,
        )
        .unwrap();
        assert_eq!(
            pending.wait_deadline(poll_deadline).unwrap(),
            Some(TestResponse { received: true })
        );
    }

    #[test]
    fn response_ranges_preserve_unicode_escapes_and_null_defaults() {
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        for (text, expected) in [
            (
                r#"{"sessionId":"ø","id":7,"result":{"data":"é\n\""}}"#,
                r#"{"data":"é\n\""}"#,
            ),
            (r#"{"result":"é","id":7}"#, r#""é""#),
            (r#"{"id":7,"result":null}"#, "null"),
            (r#"{"id":7}"#, "null"),
        ] {
            let (tx, rx) = mpmc::bounded(1);
            let mut calls = HashMap::from([(CallId::new(7), Some(tx))]);
            handle_message(WsMessage::text(text), &mut calls, &subscribers)
                .unwrap();
            let response = rx.recv().unwrap().1.unwrap();
            assert_eq!(response.get(), expected);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(response.get())
                    .unwrap(),
                serde_json::from_str::<serde_json::Value>(expected).unwrap(),
            );
        }
    }

    #[test]
    fn post_response_skips_unused_payload() {
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let mut calls = HashMap::from([(CallId::new(7), None)]);
        handle_message(
            WsMessage::text(r#"{"result":{"unused":1e999},"id":7}"#),
            &mut calls,
            &subscribers,
        )
        .unwrap();
        assert!(calls.is_empty());
        assert!(
            handle_message(
                WsMessage::text(r#"{"result":{},"id":8}"#),
                &mut calls,
                &subscribers,
            )
            .unwrap_err()
            .to_string()
            .contains("no corresponding request")
        );
    }

    #[test]
    fn selected_events_keep_order_session_and_raw_params() {
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let events = Events {
            subscribers: subscribers.clone(),
        };
        let selected = events.methods([
            Cow::Borrowed("Test.first"),
            Cow::Borrowed("Test.second"),
            Cow::Borrowed("Test.first"),
        ]);
        let mut calls = HashMap::new();
        for method in ["Test.first", "Test.ignored", "Test.second"] {
            handle_message(
                WsMessage::text(format!(
                    r#"{{"params":{{"unused":1e999}},"sessionId":"session","method":"{method}"}}"#
                )),
                &mut calls,
                &subscribers,
            ).unwrap();
        }
        assert_eq!(selected.len(), 2);
        for method in ["Test.first", "Test.second"] {
            let event = selected.recv().unwrap();
            assert_eq!(event.method, method);
            assert_eq!(event.session_id.as_deref(), Some("session"));
            assert_eq!(event.params.get(), r#"{"unused":1e999}"#);
        }
        events.close();
        assert!(matches!(
            selected.try_recv(),
            Err(mpmc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn uninterested_events_skip_payload_decoding() {
        let subscribers = Arc::new(Mutex::new(Subscribers::default()));
        let mut calls = HashMap::new();
        // The envelope is valid JSON but has no typed event payload.
        handle_message(
            WsMessage::text(r#"{"method":"Test.ignored"}"#),
            &mut calls,
            &subscribers,
        )
        .unwrap();
        assert!(
            handle_message(
                WsMessage::text(
                    r#"{"method":"Test.ignored","params":invalid}"#
                ),
                &mut calls,
                &subscribers,
            )
            .is_err()
        );
    }

    #[test]
    fn pending_requests_route_out_of_order_heterogeneous_responses() {
        let (url, server) = scripted_server(|ws| {
            // No response is sent until all requests arrive. A serialized
            // implementation cannot make progress through this barrier.
            let first = read_command(ws);
            let second = read_command(ws);
            assert_eq!(first["method"], "Test.command");
            assert_eq!(second["method"], "Test.number");
            assert_eq!(first["sessionId"], "test-session");
            assert_eq!(second["sessionId"], "test-session");
            respond(ws, &second, json::json!(42));
            respond(ws, &first, json::json!({"received": true}));
        });
        let connection = Connection::connect(url).unwrap();
        let session = SessionId::from("test-session".to_owned());
        let first = connection.request(test_command(), Some(&session)).unwrap();
        let second = connection
            .request(NumberCommand {}, Some(&session))
            .unwrap();
        let responses = (first.wait().unwrap(), second.wait().unwrap());
        assert_eq!(responses, (TestResponse { received: true }, 42));
        connection.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn dropped_and_failed_requests_do_not_disrupt_other_responses() {
        let (url, server) =
            scripted_server(|ws| {
                let dropped = read_command(ws);
                let failed = read_command(ws);
                let survivor = read_command(ws);
                respond(ws, &dropped, json::json!({"received": true}));
                ws.send(WsMessage::text(json::json!({
                "id": failed["id"],
                "error": {"code": -32000, "message": "injected failure"},
            }).to_string())).unwrap();
                respond(ws, &survivor, json::json!(42));
                let subsequent = read_command(ws);
                respond(ws, &subsequent, json::json!({"received": true}));
            });
        let connection = Connection::connect(url).unwrap();
        drop(connection.request(test_command(), None).unwrap());
        let failed = connection.request(test_command(), None).unwrap();
        let survivor = connection.request(NumberCommand {}, None).unwrap();
        let error = format!("{:#}", failed.wait().unwrap_err());
        assert!(error.contains("Test.command"));
        assert!(error.contains("injected failure"));
        assert_eq!(survivor.wait().unwrap(), 42);
        assert_eq!(
            connection.send(test_command(), None).unwrap(),
            TestResponse { received: true }
        );
        connection.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn response_deadlines_start_at_submission_not_collection() {
        let (release_tx, release_rx) = mpmc::bounded(1);
        let (url, server) = scripted_server(move |ws| {
            let early = read_command(ws);
            let late = read_command(ws);
            let _unanswered = read_command(ws);
            respond(ws, &early, json::json!({"received": true}));
            let barrier = read_command(ws);
            respond(ws, &barrier, json::json!(1));
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            respond(ws, &late, json::json!({"received": true}));
            let barrier = read_command(ws);
            respond(ws, &barrier, json::json!(2));
        });
        let connection = Connection::connect(url).unwrap();
        let early = connection.request(test_command(), None).unwrap();
        let late = connection.request(test_command(), None).unwrap();
        let unanswered = connection.request(test_command(), None).unwrap();
        // Receiving this response proves the worker delivered the early reply.
        assert_eq!(connection.send(NumberCommand {}, None).unwrap(), 1);
        thread::sleep(Duration::from_millis(5100));
        release_tx.send(()).unwrap();
        // Likewise, ensure the late reply is queued before collecting it.
        assert_eq!(connection.send(NumberCommand {}, None).unwrap(), 2);
        assert_eq!(early.wait().unwrap(), TestResponse { received: true });
        let start = Instant::now();
        assert!(late.wait().unwrap_err().to_string().contains("timed out"));
        assert!(
            unanswered
                .wait()
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait restarted the timeout"
        );
        connection.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn closing_connection_wakes_pending_responses() {
        let (received_tx, received_rx) = mpmc::bounded(1);
        let (url, server) = scripted_server(move |ws| {
            read_command(ws);
            received_tx.send(()).unwrap();
        });
        let connection = Connection::connect(url).unwrap();
        let pending = connection.request(test_command(), None).unwrap();
        received_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        connection.close().unwrap();
        assert!(
            pending
                .wait()
                .unwrap_err()
                .to_string()
                .contains("disconnected")
        );
        server.join().unwrap();
    }

    #[test]
    fn large_write_survives_socket_backpressure() {
        let (url, server) = websocket_server(Duration::from_millis(250));
        let connection = Connection::connect(url).unwrap();

        connection
            .post(
                TestCommand {
                    payload: "x".repeat(16 * 1024 * 1024),
                },
                None,
            )
            .unwrap();
        let response = connection
            .send(
                TestCommand {
                    payload: "small".into(),
                },
                None,
            )
            .unwrap();

        assert_eq!(response, TestResponse { received: true });
        connection.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn worker_panic_wakes_subscribers() {
        let (url, server) = scripted_server(|ws| {
            ws.read().unwrap();
            ws.send(WsMessage::text("{}")).unwrap();
        });
        let (transport, subscribers) = Transport::<CallId>::connect(
            url,
            |_, _, _| panic!("injected worker panic"),
            Subscribers::close,
        )
        .unwrap();
        let events = Events { subscribers };
        let receiver = events.subscribe::<TestEvent>();
        transport.post(CallId::new(0), "{}".into()).unwrap();
        server.join().unwrap();
        assert_eq!(
            receiver.next().unwrap_err().to_string(),
            "websocket worker panicked"
        );
    }

    #[test]
    fn worker_failure_disconnects_event_subscribers_with_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let websocket = tungstenite::accept(stream).unwrap();
            drop(websocket);
        });
        let connection =
            Connection::connect(format!("ws://{address}")).unwrap();
        let subscriber = connection.events.subscribe::<TestEvent>();
        let (result_tx, result_rx) = mpmc::bounded(1);

        thread::spawn(move || {
            result_tx.send(subscriber.next()).unwrap();
        });

        let result = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("subscriber remained blocked after worker failure");
        assert!(result.is_err());
        server.join().unwrap();
    }

    #[derive(Debug, Deserialize)]
    struct TestEvent;

    impl cdp_types::MethodType for TestEvent {
        fn method_id() -> MethodId {
            Cow::Borrowed("Test.event")
        }
    }
}
