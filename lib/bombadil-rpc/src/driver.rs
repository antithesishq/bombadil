use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use boa_engine::{Context as JsContext, JsValue};
use bombadil::driver::{
    DriverEvent, InterfaceDriver, InterfaceSession, RunId, RunState,
    SessionDeadline,
};
use bombadil::specification::domain::Snapshot;
use bombadil::specification::extract::SnapshotExtractor;
use bombadil_schema::Time;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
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
    pub interrupted: Arc<AtomicBool>,
    /// A test or campaign limit can expire before the driver initializes.
    pub deadline: Option<Instant>,
    pub specification_bundle: Arc<str>,
    pub program: String,
    pub arguments: Vec<String>,
}

impl InterfaceDriver for ExternalDriver {
    type Session = ExternalSession;

    fn new_session(&self, run_id: RunId) -> Result<ExternalSession> {
        self.start(run_id, self.deadline)
    }

    fn new_session_until(
        &self,
        run_id: RunId,
        deadline: Instant,
    ) -> Result<ExternalSession> {
        if self.deadline.is_some_and(|end| end <= deadline) {
            return self.new_session(run_id);
        }
        match self.start(run_id, Some(deadline)) {
            // Only campaign expiry is a normal end to fuzzing.
            Err(e) if e.is::<SessionDeadline>() => bail!("run {run_id}: {e}"),
            result => result,
        }
    }
}

impl ExternalDriver {
    fn start(
        &self,
        run_id: RunId,
        deadline: Option<Instant>,
    ) -> Result<ExternalSession> {
        if self.interrupted.load(Ordering::SeqCst) {
            bail!("driver initialization interrupted");
        }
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
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut session = ExternalSession {
            child,
            interrupted: self.interrupted.clone(),
            stopped: false,
            stdout: BufReader::with_capacity(64 * 1024, stdout),
            frame: Frame::default(),
            request: None,
            expecting_state: true,
            extractor,
            stall_timeout: Duration::from_millis(STALL_TIMEOUT_DEFAULT_MS),
            last_timestamp: None,
            coverage: None,
        };
        let stdin = session.child.stdin.as_ref().expect("stdin is piped");
        fcntl_setfl(stdin, fcntl_getfl(stdin)? | OFlags::NONBLOCK)?;
        let stdout = session.stdout.get_ref();
        fcntl_setfl(stdout, fcntl_getfl(stdout)? | OFlags::NONBLOCK)?;
        let timeout = deadline.map_or(HANDSHAKE_TIMEOUT, |end| {
            end.saturating_duration_since(Instant::now())
                .min(HANDSHAKE_TIMEOUT)
        });
        session.handshake(timeout)?;
        Ok(session)
    }
}

struct ExternalSessionCoverage {
    // Heap-allocated so the 64 KiB edge map stays off the stack.
    edges: Vec<u8>,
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
    interrupted: Arc<AtomicBool>,
    stopped: bool,
    stdout: BufReader<ChildStdout>,
    frame: Frame,
    request: Option<io::Cursor<Vec<u8>>>,
    expecting_state: bool,
    extractor: SnapshotExtractor,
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

const MAX_LINE: usize = 16 * 1024 * 1024;

/// At most one frame is in progress. A runner poll can end in the middle
/// of a UTF-8 code point or anywhere in the binary payload.
#[derive(Default)]
struct Frame {
    line: Vec<u8>,
    blob: Option<(DriverMessage, usize, Vec<u8>)>,
}

impl Frame {
    fn read(&mut self, stdout: &mut impl BufRead) -> Result<Option<Received>> {
        let bytes = stdout.fill_buf()?;
        if bytes.is_empty() {
            bail!("driver closed its stdout within a frame");
        }
        if let Some((_, length, data)) = &mut self.blob {
            let n = bytes.len().min(*length - data.len());
            data.extend_from_slice(&bytes[..n]);
            stdout.consume(n);
            if data.len() < *length {
                return Ok(None);
            }
            let (message, _, data) = self.blob.take().unwrap();
            if let DriverMessage::State { blobs, .. } = &message {
                check_signature(&blobs[0], &data)?;
            }
            return Ok(Some(Received {
                message,
                screenshot_png: Some(Arc::new(data)),
            }));
        }
        let end = bytes.iter().position(|&b| b == b'\n');
        let n = end.unwrap_or(bytes.len());
        if self.line.len() + n > MAX_LINE {
            bail!("driver JSON exceeds 16 MiB");
        }
        self.line.extend_from_slice(&bytes[..n]);
        stdout.consume(n + usize::from(end.is_some()));
        if end.is_none() {
            return Ok(None);
        }
        let line = std::str::from_utf8(&self.line)?;
        let normalized = stdx::json::replace_lone_surrogates(line);
        let message: DriverMessage =
            json::from_str(normalized.as_deref().unwrap_or(line))
                .map_err(|e| anyhow!("invalid message from driver: {e}"))?;
        self.line.clear();
        if self.line.capacity() > 1024 * 1024 {
            self.line.shrink_to(64 * 1024);
        }
        if let DriverMessage::State { blobs, .. } = &message {
            if blobs.len() > BLOBS_MAX {
                bail!(
                    "driver sent {} blobs with a state, but protocol version {PROTOCOL_VERSION} allows at most {BLOBS_MAX}",
                    blobs.len()
                );
            }
            if let Some(blob) = blobs.first() {
                let length = screenshot_length(blob)?;
                if length == 0 {
                    check_signature(blob, &[])?;
                }
                self.blob = Some((message, length, Vec::with_capacity(length)));
                return Ok(None);
            }
        }
        Ok(Some(Received {
            message,
            screenshot_png: None,
        }))
    }
}

fn screenshot_length(blob: &Blob) -> Result<usize> {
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
    Ok(length)
}

fn check_signature(blob: &Blob, bytes: &[u8]) -> Result<()> {
    let name = &blob.name;
    match blob.media_type.as_str() {
        "image/png" if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") => {
            bail!("blob `{name}` is not a PNG image");
        }
        "image/jpeg" if !bytes.starts_with(&[0xFF, 0xD8, 0xFF]) => {
            bail!("blob `{name}` is not a JPEG image");
        }
        _ => {}
    }
    Ok(())
}

impl RunState for ExternalState {
    fn timestamp(&self) -> Time {
        Time::from_system_time(self.timestamp)
    }
}

impl ExternalSession {
    fn handshake(&mut self, timeout: Duration) -> Result<()> {
        let Some(received) = self.receive(timeout)? else {
            if self.interrupted.load(Ordering::SeqCst) {
                bail!("driver initialization interrupted");
            }
            if timeout < HANDSHAKE_TIMEOUT {
                return Err(SessionDeadline.into());
            }
            bail!("driver sent no `initialized` within {timeout:?}");
        };
        match received.message {
            DriverMessage::Initialized {
                protocol,
                name,
                stall_timeout_ms,
            } => {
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
            DriverMessage::Error { message } => {
                bail!("driver error: {message}")
            }
            DriverMessage::State { .. } => {
                bail!("expected `initialized` from driver, got state")
            }
        }
    }

    // Never queue states. Finish each request under the same polling budget
    // as its response, checking for unsolicited output before each write.
    fn receive(&mut self, timeout: Duration) -> Result<Option<Received>> {
        let start = Instant::now();
        while !self.interrupted.load(Ordering::SeqCst) {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            let stdin =
                self.child.stdin.as_mut().context("session is terminated")?;
            if self.stdout.buffer().is_empty() {
                let mut fds = [
                    PollFd::new(self.stdout.get_ref(), PollFlags::IN),
                    PollFd::new(stdin, PollFlags::OUT),
                ];
                let count = if self.request.is_some() { 2 } else { 1 };
                let wait =
                    remaining.min(Duration::from_millis(50)).try_into()?;
                match poll(&mut fds[..count], Some(&wait)) {
                    Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => return Err(e.into()),
                    Ok(_) => {}
                }
                if start.elapsed() >= timeout {
                    break;
                }
                if fds[0].revents().is_empty()
                    && let Some(request) = &mut self.request
                {
                    match stdin.write(request.fill_buf()?) {
                        Ok(0) => bail!("driver stopped reading"),
                        Ok(n) => request.consume(n),
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => {
                            return Err(e).context("failed to write to driver");
                        }
                    }
                    if request.fill_buf()?.is_empty() {
                        self.request = None;
                    }
                    continue;
                }
            }
            let received = self.frame.read(&mut self.stdout)?;
            // Reject even a prefix: otherwise a split duplicate could finish
            // after the write and get attributed to the new action.
            if self.request.is_some() || !self.expecting_state {
                if let Some(Received {
                    message: DriverMessage::Error { message },
                    ..
                }) = received
                {
                    bail!("driver error: {message}");
                }
                bail!("unsolicited driver message before apply_action");
            }
            if let Some(received) = received {
                return Ok(Some(received));
            }
        }
        Ok(None)
    }

    fn shutdown(&mut self) -> Result<()> {
        // A partially written line cannot be followed by a terminate message.
        if self.request.is_some() || self.interrupted.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut stdin =
            self.child.stdin.take().context("session is terminated")?;
        let mut line = json::to_vec(&BombadilMessage::Terminate)?;
        line.push(b'\n');
        if !self.expecting_state
            && let Some(status) = self.child.try_wait()?
        {
            bail!("driver exited before terminate with {status}");
        }
        let sent = stdin.write_all(&line);
        drop(stdin);
        // A stalled or interrupted run must not wait for another response.
        if self.expecting_state {
            return Ok(());
        }
        let deadline = Instant::now() + TERMINATE_TIMEOUT;
        loop {
            let status = self.child.try_wait()?;
            match self.stdout.fill_buf() {
                Ok([]) => {}
                Ok(_) => {
                    if let Some(received) = self.frame.read(&mut self.stdout)? {
                        match received.message {
                            DriverMessage::Error { message } => {
                                bail!("driver error: {message}")
                            }
                            _ => bail!(
                                "unsolicited message during driver shutdown"
                            ),
                        }
                    }
                    if Instant::now() >= deadline {
                        bail!("driver shutdown timed out");
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
            if let Some(status) = status {
                if !status.success() {
                    bail!("driver exited with {status}");
                }
                if !self.frame.line.is_empty() || self.frame.blob.is_some() {
                    bail!("incomplete driver message during shutdown");
                }
                return sent.context("failed to send terminate");
            }
            if self.interrupted.load(Ordering::SeqCst) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("driver shutdown timed out");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops what is left of the driver's process group: SIGTERM first,
    /// then SIGKILL after `TERMINATE_TIMEOUT`. Returns once the group is
    /// gone, so that what its processes held (devices, locks, ports) is
    /// free for the next session.
    fn stop_process_group(&mut self) -> Result<()> {
        if std::mem::replace(&mut self.stopped, true) {
            return Ok(());
        }
        let group = -(self.child.id() as libc::pid_t);
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            // SAFETY: `kill` has no memory safety requirements.
            unsafe { libc::kill(group, signal) };
            let deadline = Instant::now() + TERMINATE_TIMEOUT;
            loop {
                // Reap the driver itself; as a zombie it still counts as a
                // member of the group.
                let reaped = self.child.try_wait()?.is_some();
                // SAFETY: as above; signal 0 only checks for existence.
                if reaped
                    && unsafe { libc::kill(group, 0) } != 0
                    && io::Error::last_os_error().raw_os_error()
                        == Some(libc::ESRCH)
                {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        bail!("driver process group {} did not exit", -group);
    }
}

impl Drop for ExternalSession {
    fn drop(&mut self) {
        if let Err(e) = self.stop_process_group() {
            log::warn!("{e}");
        }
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
        if self.stopped {
            return Ok(());
        }
        let result = self.shutdown();
        result.and(self.stop_process_group())
    }

    fn next_event(
        &mut self,
        timeout: Duration,
    ) -> Option<DriverEvent<ExternalState>> {
        let error = |error: anyhow::Error| DriverEvent::Error(Arc::new(error));
        let Received {
            message,
            screenshot_png,
        } = match self.receive(timeout) {
            Ok(Some(received)) => received,
            Ok(None) => return Some(DriverEvent::Timeout),
            Err(e) => return Some(error(e)),
        };
        self.expecting_state = false;
        Some(match message {
            DriverMessage::State {
                state,
                blobs: _,
                settled,
                not_applied,
                timestamp_us,
                coverage,
            } => {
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
                        "external coverage: +{newly_hit} new edges ({} reported), {} blocks",
                        coverage.edges.len(),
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
            DriverMessage::Error { message } => error(anyhow!(message)),
            message => {
                error(anyhow!("unexpected message from driver: {message:?}"))
            }
        })
    }

    fn apply(
        &mut self,
        action: ExternalAction,
        _state: Arc<ExternalState>,
    ) -> Result<()> {
        if self.expecting_state || self.stopped {
            bail!("driver not ready for an action");
        }
        let mut line =
            json::to_vec(&BombadilMessage::ApplyAction { action: action.0 })?;
        if line.len() > MAX_LINE {
            bail!("action JSON exceeds 16 MiB");
        }
        line.push(b'\n');
        self.request = Some(io::Cursor::new(line));
        self.expecting_state = true;
        Ok(())
    }

    fn extract_snapshots(
        &mut self,
        state: Arc<ExternalState>,
        _last_action: Option<&ExternalAction>,
    ) -> Result<Vec<Snapshot>> {
        self.extractor.run(state.timestamp(), |context| {
            state_to_js(state.value.get(), context)
        })
    }

    fn state_timestamp(state: &ExternalState) -> SystemTime {
        state.timestamp
    }
}

/// Builds the state in the extractor's JS context. Frames replaced lone
/// surrogates already, so every state serde reads is valid JS.
fn state_to_js(raw: &str, context: &mut JsContext) -> Result<JsValue> {
    let value: json::Value = json::from_str(raw)
        .map_err(|error| anyhow!("state is not valid JS: {error}"))?;
    JsValue::from_json(&value, context)
        .map_err(|error| anyhow!("state is not valid JS: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        TestCase,
        generators::{integers, vecs},
    };

    #[test]
    fn clean_exit_before_terminate_is_an_error() {
        let spec = tempfile::NamedTempFile::with_suffix(".ts").unwrap();
        std::fs::write(
            spec.path(),
            "import '@antithesishq/bombadil/external';",
        )
        .unwrap();
        let bundle = bombadil::specification::bundler::bundle(
            ".",
            spec.path().to_str().unwrap(),
        )
        .unwrap();
        let driver = ExternalDriver {
            interrupted: Arc::new(AtomicBool::new(false)),
            deadline: None,
            specification_bundle: bundle.into(),
            program: "sh".into(),
            arguments: vec![
                "-c".into(),
                r#"
                echo '{"type":"initialized","protocol":0,"name":"quit"}'
                echo '{"type":"state","state":true}'
                exit 0
            "#
                .into(),
            ],
        };
        let mut session = driver.new_session(RunId::default()).unwrap();
        assert!(matches!(
            session.next_event(Duration::from_secs(1)),
            Some(DriverEvent::StateChanged(_))
        ));
        // Child::wait closes stdin unless we retain the pipe ourselves.
        let stdin = session.child.stdin.take();
        assert!(session.child.wait().unwrap().success());
        session.child.stdin = stdin;
        let error = session.terminate().unwrap_err();
        assert!(
            error.to_string().contains("exited before terminate"),
            "{error:#}"
        );
    }

    #[hegel::test]
    fn fragmented_frames_preserve_payload_and_next_message(tc: TestCase) {
        let mut blob = b"\x89PNG\r\n\x1a\n".to_vec();
        blob.extend(tc.draw(vecs(integers::<u8>())));
        let mut stream = format!("{{\"type\":\"state\",\"state\":\"🎲\",\"blobs\":[{{\"name\":\"screen\",\"media_type\":\"image/png\",\"bytes\":{}}}]}}\n", blob.len()).into_bytes();
        stream.extend(&blob);
        let cut = tc
            .draw(integers::<usize>().min_value(1).max_value(stream.len() - 1));
        let mut truncated = &stream[..cut];
        let mut frame = Frame::default();
        while !truncated.is_empty() {
            assert!(frame.read(&mut truncated).unwrap().is_none());
        }
        assert!(frame.read(&mut truncated).is_err());

        stream.extend(b"{\"type\":\"error\",\"message\":\"end\"}\n");
        let capacity =
            tc.draw(integers::<usize>().min_value(1).max_value(stream.len()));
        let mut reader = BufReader::with_capacity(capacity, stream.as_slice());
        let mut frame = Frame::default();
        let mut next = || loop {
            if let Some(value) = frame.read(&mut reader).unwrap() {
                break value;
            }
        };
        let first = next();
        assert!(
            matches!(first.message, DriverMessage::State {state, ..} if state.get() == r#""🎲""#)
        );
        assert_eq!(first.screenshot_png.as_deref(), Some(&blob));
        assert!(
            matches!(next().message, DriverMessage::Error { message } if message == "end")
        );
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
        assert_eq!(notified, vec![1_000 + 99, 1_000 + (EDGE_MAP_SIZE - 1)]);
    }
}
