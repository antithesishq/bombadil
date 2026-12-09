use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use boa_engine::JsValue;
use bombadil::driver::{
    DriverEvent, InterfaceDriver, InterfaceSession, RunId, RunState,
};
use bombadil::specification::domain::Snapshot;
use bombadil::specification::extract::SnapshotExtractor;
use bombadil_schema::Time;
use serde_json as json;

use crate::action::{ExternalAction, ExternalActionTemplate};
use crate::protocol::{
    BLOB_MEDIA_TYPE, BLOBS_MAX, Blob, BombadilMessage, DriverMessage,
    PROTOCOL_VERSION, STALL_TIMEOUT_DEFAULT_MS,
};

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
                let mut stdout = BufReader::new(stdout);
                loop {
                    let received = match receive(&mut stdout) {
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
            stall_timeout: Duration::from_millis(STALL_TIMEOUT_DEFAULT_MS),
            last_timestamp: None,
        };
        session.handshake()?;
        Ok(session)
    }
}

pub struct ExternalSession {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: mpsc::Receiver<Result<Received>>,
    extractor: SnapshotExtractor,
    stall_timeout: Duration,
    last_timestamp: Option<SystemTime>,
}

#[derive(Debug)]
pub struct ExternalState {
    pub timestamp: SystemTime,
    pub value: json::Value,
    pub screenshot_png: Option<Arc<Vec<u8>>>,
    /// `false` if the driver reported the state before the app settled.
    pub settled: bool,
    /// Why the driver didn't perform the action before this state.
    pub not_applied: Option<String>,
}

/// A message from the driver, with the screenshot that followed it.
struct Received {
    message: DriverMessage,
    screenshot_png: Option<Arc<Vec<u8>>>,
}

/// Reads the driver's next message: one line of JSON and, after a `state`
/// with a blob, that blob's bytes. Returns `None` once the driver has
/// closed its stdout.
fn receive(stdout: &mut impl BufRead) -> Result<Option<Received>> {
    let mut line = String::new();
    if stdout.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let line = line.trim_end_matches(['\n', '\r']);
    let message = json::from_str::<DriverMessage>(line)
        .with_context(|| format!("invalid message from driver: {line}"))?;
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

fn read_screenshot(stdout: &mut impl BufRead, blob: &Blob) -> Result<Vec<u8>> {
    let name = &blob.name;
    if blob.media_type != BLOB_MEDIA_TYPE {
        bail!(
            "blob `{name}` is {}, but protocol version {PROTOCOL_VERSION} \
             only allows {BLOB_MEDIA_TYPE}",
            blob.media_type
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
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        bail!("blob `{name}` is not a PNG image");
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

    fn send(&mut self, message: &BombadilMessage) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("driver session is terminated"))?;
        let mut line = json::to_vec(message)?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .and_then(|()| stdin.flush())
            .with_context(|| {
                format!("failed to write to driver ({})", self.exit_status())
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
                DriverEvent::StateChanged(Arc::new(ExternalState {
                    timestamp,
                    value: state,
                    screenshot_png,
                    settled,
                    not_applied,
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

    fn apply(
        &mut self,
        action: ExternalAction,
        _state: Arc<ExternalState>,
    ) -> Result<()> {
        self.send(&BombadilMessage::ApplyAction { action: action.0 })
    }

    fn extract_snapshots(
        &mut self,
        state: Arc<ExternalState>,
        _last_action: Option<&ExternalAction>,
    ) -> Result<Vec<Snapshot>> {
        self.extractor.run(state.timestamp(), |context| {
            JsValue::from_json(&state.value, context)
                .map_err(|error| anyhow!("state is not valid JS: {error}"))
        })
    }

    fn state_timestamp(state: &ExternalState) -> SystemTime {
        state.timestamp
    }
}
