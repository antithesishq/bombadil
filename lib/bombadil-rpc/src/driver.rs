use std::borrow::Cow;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use boa_engine::object::builtins::JsArray;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{
    Context as JsContext, JsObject, JsString, JsValue, js_string,
};
use bombadil::driver::{
    DriverEvent, InterfaceDriver, InterfaceSession, RunId, RunState,
};
use bombadil::specification::domain::Snapshot;
use bombadil::specification::extract::SnapshotExtractor;
use bombadil::specification::js::JsStringCache;
use bombadil_schema::Time;
use serde::de::{
    self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::{self as json, value::RawValue};

use crate::action::{ExternalAction, ExternalActionTemplate};
use crate::protocol::{
    BLOB_MEDIA_TYPES, BLOBS_MAX, Blob, BombadilMessage, Coverage,
    DriverMessage, PROTOCOL_VERSION, STALL_TIMEOUT_DEFAULT_MS,
};

/// Size of the coverage edge map registered with Antithesis for external
/// drivers (matching `bombadil-browser`'s 64 KiB edge map).
pub const EDGE_MAP_SIZE: usize = 64 * 1024;
const _: () = assert!(EDGE_MAP_SIZE.is_power_of_two());

/// Shared offset returned by `antithesis_fuzzer::init_coverage_module` so
/// multiple sessions in one process reuse a single registered module.
static EXTERNAL_COVERAGE_OFFSET: OnceLock<usize> = OnceLock::new();

/// How long a driver may take to start and send `initialized`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a driver may take to exit after `terminate` before it's killed.
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs an external driver program, one process per session.
pub struct ExternalDriver {
    pub specification_bundle: Arc<str>,
    pub program: String,
    pub arguments: Vec<String>,
}

impl InterfaceDriver for ExternalDriver {
    type Session = ExternalSession;

    fn new_session(&self, run_id: RunId) -> Result<ExternalSession> {
        let extractor =
            SnapshotExtractor::initialize(&self.specification_bundle)?;
        let mut child = Command::new(&self.program)
            .args(&self.arguments)
            .env("BOMBADIL_RUN_ID", run_id.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            // Its own process group, so that stopping the session also stops
            // whatever the driver started.
            .process_group(0)
            .spawn()
            .with_context(|| format!("failed to start `{}`", self.program))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout is piped");

        let (sender, messages) = mpsc::channel();
        thread::Builder::new()
            .name("bombadil-rpc-reader".to_string())
            .spawn(move || {
                let mut stdout = BufReader::with_capacity(64 * 1024, stdout);
                let mut line = String::new();
                loop {
                    let received = match receive(&mut stdout, &mut line) {
                        Ok(Some(received)) => Ok(received),
                        Ok(None) => break,
                        Err(error) => Err(error),
                    };
                    let failed = received.is_err();
                    if sender.send(received).is_err() || failed {
                        break;
                    }
                }
            })?;

        let mut session = ExternalSession {
            child,
            stdin,
            messages,
            extractor,
            js_cache: JsStringCache::default(),
            stall_timeout: Duration::from_millis(STALL_TIMEOUT_DEFAULT_MS),
            last_timestamp: None,
            coverage: None,
        };
        session.handshake()?;
        Ok(session)
    }
}

struct ExternalSessionCoverage {
    // Heap-allocated so the 64 KiB edge map stays off the stack.
    edges: Vec<u8>,
    total_edges_hit: usize,
    coverage_map_offset: usize,
}

impl ExternalSessionCoverage {
    fn initialize() -> Self {
        let coverage_map_offset = if bombadil::antithesis::is_in_guest() {
            *EXTERNAL_COVERAGE_OFFSET.get_or_init(|| {
                antithesis_fuzzer::init_coverage_module(
                    EDGE_MAP_SIZE,
                    "bombadil-external.tsv",
                )
            })
        } else {
            0
        };
        Self::with_offset(coverage_map_offset)
    }

    fn with_offset(coverage_map_offset: usize) -> Self {
        Self {
            edges: vec![0u8; EDGE_MAP_SIZE],
            total_edges_hit: 0,
            coverage_map_offset,
        }
    }

    /// Records `edges`, forwarding newly hit edge slots to Antithesis.
    /// Returns how many previously unseen edge slots were hit.
    fn record(&mut self, edges: &[u32]) -> usize {
        self.record_with(edges, antithesis_fuzzer::notify_coverage)
    }

    fn record_with(
        &mut self,
        edges: &[u32],
        mut notify: impl FnMut(usize),
    ) -> usize {
        let mut newly_hit = 0;
        for &edge in edges {
            let slot = (edge as usize) & (EDGE_MAP_SIZE - 1);
            if self.edges[slot] == 0 {
                self.edges[slot] = 1;
                self.total_edges_hit += 1;
                newly_hit += 1;
                if let Some(index) = self.coverage_map_offset.checked_add(slot)
                {
                    notify(index);
                } else {
                    log::warn!(
                        "external coverage offset {} + slot {} overflows usize",
                        self.coverage_map_offset,
                        slot
                    );
                }
            }
        }
        newly_hit
    }
}

pub struct ExternalSession {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: mpsc::Receiver<Result<Received>>,
    extractor: SnapshotExtractor,
    js_cache: JsStringCache,
    stall_timeout: Duration,
    last_timestamp: Option<SystemTime>,
    coverage: Option<ExternalSessionCoverage>,
}

#[derive(Debug)]
pub struct ExternalState {
    pub timestamp: SystemTime,
    pub value: Arc<Box<RawValue>>,
    pub screenshot_png: Option<Arc<Vec<u8>>>,
    /// `false` if the driver reported the state before the app settled.
    pub settled: bool,
    /// Why the driver didn't perform the action before this state.
    pub not_applied: Option<String>,
    /// Optional gray-box code coverage reported by the driver for this state.
    pub coverage: Option<Coverage>,
}

/// A message from the driver, with the screenshot that followed it.
struct Received {
    message: DriverMessage,
    screenshot_png: Option<Arc<Vec<u8>>>,
}

/// Maximum capacity retained by `receive`'s reused line buffer between calls.
const RECEIVE_LINE_CAPACITY_MAX: usize = 1024 * 1024;

/// Reads the driver's next message: one line of JSON and, after a `state`
/// with a blob, that blob's bytes. Returns `None` once the driver has
/// closed its stdout.
#[hotpath::measure]
fn receive(
    stdout: &mut impl BufRead,
    line: &mut String,
) -> Result<Option<Received>> {
    line.clear();
    let bytes_read = hotpath::measure_block!("rpc::receive::read_line", {
        stdout.read_line(line)?
    });
    if bytes_read == 0 {
        return Ok(None);
    }
    let message = {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        hotpath::measure_block!("rpc::receive::parse_driver_message", {
            json::from_str::<DriverMessage>(trimmed).with_context(|| {
                format!("invalid message from driver: {trimmed}")
            })?
        })
    };
    if line.capacity() > RECEIVE_LINE_CAPACITY_MAX {
        line.clear();
        line.shrink_to(64 * 1024);
    }
    let screenshot_png = match &message {
        DriverMessage::State { blobs, .. } => {
            if blobs.len() > BLOBS_MAX {
                bail!(
                    "driver sent {} blobs with a state, but protocol \
                     version {PROTOCOL_VERSION} allows at most {BLOBS_MAX}",
                    blobs.len()
                );
            }
            blobs
                .first()
                .map(|blob| read_screenshot(stdout, blob).map(Arc::new))
                .transpose()?
        }
        _ => None,
    };
    Ok(Some(Received {
        message,
        screenshot_png,
    }))
}

#[hotpath::measure]
fn read_screenshot(stdout: &mut impl BufRead, blob: &Blob) -> Result<Vec<u8>> {
    let name = &blob.name;
    let media_type = blob.media_type.as_str();
    if !BLOB_MEDIA_TYPES.contains(&media_type) {
        bail!(
            "blob `{name}` is {media_type}, but protocol version \
             {PROTOCOL_VERSION} only allows {}",
            BLOB_MEDIA_TYPES.join(" or ")
        );
    }
    // Checked before allocating, since the length is the driver's claim.
    let length = usize::try_from(blob.bytes)
        .ok()
        .filter(|length| *length <= bombadil_trace::RECORD_PAYLOAD_BYTES_MAX)
        .ok_or_else(|| {
            anyhow!("blob `{name}` exceeds the trace payload limit")
        })?;
    let mut bytes = vec![0; length];
    stdout.read_exact(&mut bytes).with_context(|| {
        format!("driver closed its stdout within the {length} bytes of blob `{name}`")
    })?;
    match media_type {
        "image/png" if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") => {
            bail!("blob `{name}` is not a PNG image");
        }
        "image/jpeg" if !bytes.starts_with(&[0xFF, 0xD8, 0xFF]) => {
            bail!("blob `{name}` is not a JPEG image");
        }
        _ => {}
    }
    Ok(bytes)
}

impl RunState for ExternalState {
    fn timestamp(&self) -> Time {
        Time::from_system_time(self.timestamp)
    }
}

impl ExternalSession {
    fn handshake(&mut self) -> Result<()> {
        let received = self
            .messages
            .recv_timeout(HANDSHAKE_TIMEOUT)
            .map(|received| received.map(|received| received.message));
        match received {
            Ok(Ok(DriverMessage::Initialized {
                protocol,
                name,
                stall_timeout_ms,
            })) => {
                if protocol != PROTOCOL_VERSION {
                    bail!(
                        "driver `{name}` speaks protocol version {protocol}, \
                         but Bombadil speaks version {PROTOCOL_VERSION}"
                    );
                }
                if let Some(millis) = stall_timeout_ms {
                    self.stall_timeout = Duration::from_millis(millis);
                }
                log::info!("connected to external driver `{name}`");
                Ok(())
            }
            Ok(Ok(DriverMessage::Error { message })) => {
                bail!("driver error: {message}")
            }
            Ok(Ok(message)) => {
                bail!("expected `initialized` from driver, got {message:?}")
            }
            Ok(Err(error)) => Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                bail!(
                    "driver sent no `initialized` within {HANDSHAKE_TIMEOUT:?}"
                )
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!(
                    "driver exited before `initialized` ({})",
                    self.exit_status()
                )
            }
        }
    }

    #[hotpath::measure]
    fn send(&mut self, message: &BombadilMessage) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("driver session is terminated"))?;
        let line = hotpath::measure_block!("rpc::send::json_to_vec", {
            let mut v = json::to_vec(message)?;
            v.push(b'\n');
            v
        });
        hotpath::measure_block!("rpc::send::write_and_flush", {
            stdin
                .write_all(&line)
                .and_then(|()| stdin.flush())
                .with_context(|| {
                    format!(
                        "failed to write to driver ({})",
                        self.exit_status()
                    )
                })
        })
    }

    fn exit_status(&mut self) -> String {
        match self.child.try_wait() {
            Ok(Some(status)) => status.to_string(),
            Ok(None) => "still running".to_string(),
            Err(error) => error.to_string(),
        }
    }

    /// Stops what is left of the driver's process group: SIGTERM first,
    /// then SIGKILL after `TERMINATE_TIMEOUT`. Returns once the group is
    /// gone, so that what its processes held (devices, locks, ports) is
    /// free for the next session.
    fn stop_process_group(&mut self) {
        let group = -(self.child.id() as libc::pid_t);
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            // SAFETY: `kill` has no memory safety requirements.
            unsafe { libc::kill(group, signal) };
            let deadline = Instant::now() + TERMINATE_TIMEOUT;
            loop {
                // Reap the driver itself; as a zombie it still counts as a
                // member of the group.
                let _ = self.child.try_wait();
                // SAFETY: as above; signal 0 only checks for existence.
                if unsafe { libc::kill(group, 0) } != 0 {
                    return;
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        log::warn!("driver process group {} did not exit", -group);
    }
}

impl Drop for ExternalSession {
    fn drop(&mut self) {
        self.stop_process_group();
    }
}

impl InterfaceSession for ExternalSession {
    type Action = ExternalAction;
    type ActionTemplate = ExternalActionTemplate;
    type State = ExternalState;

    fn stall_timeout(&self) -> Duration {
        self.stall_timeout
    }

    fn terminate(&mut self) -> Result<()> {
        if self.stdin.is_some() {
            // The driver may already have exited, in which case there is
            // no one left to tell.
            let _ = self.send(&BombadilMessage::Terminate);
            self.stdin = None;
        }
        let deadline = Instant::now() + TERMINATE_TIMEOUT;
        while self.child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                log::warn!(
                    "driver did not exit within {TERMINATE_TIMEOUT:?}, stopping it"
                );
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        // Children the driver left behind would otherwise outlive Bombadil.
        self.stop_process_group();
        Ok(())
    }

    #[hotpath::measure]
    fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Option<DriverEvent<ExternalState>> {
        let error = |error: anyhow::Error| DriverEvent::Error(Arc::new(error));
        let (message, screenshot_png) =
            match self.messages.recv_timeout(timeout) {
                Ok(Ok(received)) => {
                    (Ok(Ok(received.message)), received.screenshot_png)
                }
                Ok(Err(cause)) => (Ok(Err(cause)), None),
                Err(cause) => (Err(cause), None),
            };
        Some(match message {
            Ok(Ok(DriverMessage::State {
                state,
                blobs: _,
                settled,
                not_applied,
                timestamp_us,
                coverage,
            })) => {
                let timestamp =
                    timestamp_us.map_or_else(SystemTime::now, |micros| {
                        SystemTime::UNIX_EPOCH + Duration::from_micros(micros)
                    });
                if let Some(last) = self.last_timestamp
                    && timestamp < last
                {
                    return Some(error(anyhow!(
                        "driver sent a state timestamped before the previous one"
                    )));
                }
                if not_applied.is_some() && self.last_timestamp.is_none() {
                    return Some(error(anyhow!(
                        "driver sent `not_applied` with its first state"
                    )));
                }
                self.last_timestamp = Some(timestamp);
                if !settled {
                    log::info!(
                        "driver reported a state before the app settled"
                    );
                }
                if let Some(reason) = &not_applied {
                    log::info!("driver did not apply the action: {reason}");
                }
                if let Some(coverage) = &coverage {
                    let tracker = self.coverage.get_or_insert_with(
                        ExternalSessionCoverage::initialize,
                    );
                    let newly_hit = tracker.record(&coverage.edges);
                    log::debug!(
                        "external coverage: +{newly_hit} new edges ({} reported, {} total), {} blocks",
                        coverage.edges.len(),
                        tracker.total_edges_hit,
                        coverage.blocks.len(),
                    );
                }
                DriverEvent::StateChanged(Arc::new(ExternalState {
                    timestamp,
                    value: Arc::new(state),
                    screenshot_png,
                    settled,
                    not_applied,
                    coverage,
                }))
            }
            Ok(Ok(DriverMessage::Error { message })) => error(anyhow!(message)),
            Ok(Ok(message)) => {
                error(anyhow!("unexpected message from driver: {message:?}"))
            }
            Ok(Err(cause)) => error(cause),
            Err(mpsc::RecvTimeoutError::Timeout) => DriverEvent::Timeout,
            Err(mpsc::RecvTimeoutError::Disconnected) => error(anyhow!(
                "driver closed its stdout ({})",
                self.exit_status()
            )),
        })
    }

    #[hotpath::measure]
    fn apply(
        &mut self,
        action: ExternalAction,
        _state: Arc<ExternalState>,
    ) -> Result<()> {
        self.send(&BombadilMessage::ApplyAction { action: action.0 })
    }

    #[hotpath::measure]
    fn extract_snapshots(
        &mut self,
        state: Arc<ExternalState>,
        _last_action: Option<&ExternalAction>,
    ) -> Result<Vec<Snapshot>> {
        let cache = &mut self.js_cache;
        self.extractor.run(state.timestamp(), |context| {
            deserialize_json_to_js(state.value.get(), context, cache)
        })
    }

    fn state_timestamp(state: &ExternalState) -> SystemTime {
        state.timestamp
    }
}

/// Streams a raw JSON string directly into Boa `JsValue`s via `serde_json`'s
/// lexer without building an intermediate `serde_json::Value` tree. Falls back
/// to Boa's patched `JSON.parse` only if `serde_json` rejects a lone surrogate.
#[hotpath::measure]
fn deserialize_json_to_js(
    raw: &str,
    context: &mut JsContext,
    cache: &mut JsStringCache,
) -> Result<JsValue> {
    let mut deserializer = json::Deserializer::from_str(raw);
    match (JsValueSeed { context, cache }).deserialize(&mut deserializer) {
        Ok(value) => {
            deserializer
                .end()
                .map_err(|error| anyhow!("state is not valid JS: {error}"))?;
            Ok(value)
        }
        Err(_) => parse_json_in_boa(raw, context),
    }
}

struct StrCow<'de>(Cow<'de, str>);

impl<'de> de::Deserialize<'de> for StrCow<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrVisitor;

        impl<'de> Visitor<'de> for StrVisitor {
            type Value = StrCow<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON string")
            }

            fn visit_borrowed_str<E>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(StrCow(Cow::Borrowed(v)))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrCow(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrCow(Cow::Owned(v)))
            }
        }

        deserializer.deserialize_str(StrVisitor)
    }
}

struct JsValueSeed<'a> {
    context: &'a mut JsContext,
    cache: &'a mut JsStringCache,
}

impl<'de> DeserializeSeed<'de> for JsValueSeed<'_> {
    type Value = JsValue;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsValueSeed<'_> {
    type Value = JsValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(JsValue::null())
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(JsValue::from(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(i32::try_from(v)
            .map_or_else(|_| JsValue::from(v as f64), JsValue::from))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(i32::try_from(v)
            .map_or_else(|_| JsValue::from(v as f64), JsValue::from))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok(JsValue::from(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(JsValue::from(self.cache.string(v)))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(value) = seq.next_element_seed(JsValueSeed {
            context: self.context,
            cache: self.cache,
        })? {
            values.push(value);
        }
        Ok(JsArray::from_iter(values, self.context).into())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let object = JsObject::with_object_proto(self.context.intrinsics());
        while let Some(StrCow(key)) = map.next_key::<StrCow<'de>>()? {
            let value = map.next_value_seed(JsValueSeed {
                context: self.context,
                cache: self.cache,
            })?;
            let key = self.cache.key(key.as_ref());
            let descriptor = PropertyDescriptor::builder()
                .value(value)
                .writable(true)
                .enumerable(true)
                .configurable(true)
                .build();
            object.insert_property(key, descriptor);
        }
        Ok(object.into())
    }
}

#[hotpath::measure]
fn parse_json_in_boa(raw: &str, context: &mut JsContext) -> Result<JsValue> {
    let json = context
        .global_object()
        .get(js_string!("JSON"), context)
        .map_err(|error| anyhow!("state is not valid JS: {error}"))?;
    let parse = json
        .as_object()
        .ok_or_else(|| anyhow!("JSON global is not an object"))?
        .get(js_string!("parse"), context)
        .map_err(|error| anyhow!("state is not valid JS: {error}"))?;
    let parse_fn = parse
        .as_callable()
        .ok_or_else(|| anyhow!("JSON.parse is not callable"))?;
    parse_fn
        .call(&json, &[JsString::from(raw).into()], context)
        .map_err(|error| anyhow!("state is not valid JS: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bombadil::specification::js::{
        json_parse_accept_lone_surrogates, to_json_lossy,
    };

    #[test]
    fn deserialize_json_to_js_matches_from_json_and_handles_edge_cases() {
        let mut context = JsContext::default();
        let mut cache = JsStringCache::default();
        json_parse_accept_lone_surrogates(&mut context).unwrap();

        let cases = [
            "null",
            "true",
            "false",
            "0",
            "-42",
            "9007199254740991",
            "-9007199254740991",
            "3.125",
            r#""hello\nworld\"escaped""#,
            r#"[1, "two", null, true, {"nested": [false, 4.5]}]"#,
            r#"{"0": "zero", "1": "one", "a": 1, "a": 2}"#,
        ];

        // Run twice to exercise both cache misses and cache hits.
        for _ in 0..2 {
            for raw in cases {
                let direct =
                    deserialize_json_to_js(raw, &mut context, &mut cache)
                        .unwrap();
                let direct_json = to_json_lossy(&direct, &mut context).unwrap();

                let parsed: json::Value = json::from_str(raw).unwrap();
                let via_value =
                    JsValue::from_json(&parsed, &mut context).unwrap();
                let via_value_json =
                    to_json_lossy(&via_value, &mut context).unwrap();

                assert_eq!(direct_json, via_value_json, "mismatch for {raw}");
            }
        }

        // Lone surrogate fallback via Boa's patched JSON.parse.
        let lone = deserialize_json_to_js(
            r#"{"bad": "\uD800"}"#,
            &mut context,
            &mut cache,
        )
        .unwrap();
        let lone_json = to_json_lossy(&lone, &mut context).unwrap().unwrap();
        assert_eq!(lone_json, json::json!({"bad": "\u{FFFD}"}));
    }

    #[test]
    fn session_coverage_deduplicates_and_folds_edge_ids() {
        let mut tracker = ExternalSessionCoverage::with_offset(1_000);
        let mut notified = Vec::new();

        // First state: two distinct edges, one above EDGE_MAP_SIZE, plus a dup.
        let added = tracker.record_with(&[12345, 67890, 12345], |idx| {
            notified.push(idx);
        });
        assert_eq!(added, 2);
        assert_eq!(tracker.total_edges_hit, 2);
        assert_eq!(
            notified,
            vec![1_000 + 12345, 1_000 + (67890 & (EDGE_MAP_SIZE - 1))]
        );

        // Second state: repeats an existing edge and adds a new one + u32::MAX.
        notified.clear();
        let added = tracker.record_with(&[12345, 99, u32::MAX], |idx| {
            notified.push(idx);
        });
        assert_eq!(added, 2);
        assert_eq!(tracker.total_edges_hit, 4);
        assert_eq!(notified, vec![1_000 + 99, 1_000 + (EDGE_MAP_SIZE - 1)]);
    }
}
