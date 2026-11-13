//! Messages of the external driver protocol, version
//! [`PROTOCOL_VERSION`]. Each message is one line of JSON on the driver's
//! stdin (from Bombadil) or stdout (from the driver), where a `state` may
//! be followed by the bytes of its blobs. See `PROTOCOL.md`.

use serde::{Deserialize, Serialize};
use serde_json as json;

pub const PROTOCOL_VERSION: u32 = 0;

pub const STALL_TIMEOUT_DEFAULT_MS: u64 = 30_000;

/// How many blobs a `state` may carry. A trace record holds one payload.
pub const BLOBS_MAX: usize = 1;

/// The only media type of blob this version accepts.
pub const BLOB_MEDIA_TYPE: &str = "image/png";

/// Declares binary data sent after a `state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Blob {
    /// What the data is, such as `screenshot`.
    pub name: String,
    pub media_type: String,
    /// The length of the data.
    pub bytes: u64,
}

/// Sent by the driver on its stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DriverMessage {
    /// First message of every session.
    Initialized {
        protocol: u32,
        name: String,
        /// How long Bombadil waits for a `state` before considering the
        /// driver stalled. Defaults to [`STALL_TIMEOUT_DEFAULT_MS`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stall_timeout_ms: Option<u64>,
    },
    /// The app's state: once after `initialized`, and once after each
    /// `apply_action`.
    State {
        state: json::Value,
        /// Binary data that belongs to this state. The bytes of each blob
        /// follow the message's newline, as they are and in this order,
        /// before the next message. At most [`BLOBS_MAX`], of
        /// [`BLOB_MEDIA_TYPE`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blobs: Vec<Blob>,
        /// `false` if the driver gave up waiting for the app to settle and
        /// reports the state as it was.
        #[serde(default = "settled_default", skip_serializing_if = "is_true")]
        settled: bool,
        /// Why the driver didn't perform the action it was sent, if it
        /// didn't. Only valid after an `apply_action`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        not_applied: Option<String>,
        /// When the driver read the state, in microseconds since the Unix
        /// epoch. Defaults to when Bombadil receives it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_us: Option<u64>,
    },
    /// The driver can't continue the session.
    Error { message: String },
}

fn settled_default() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// Sent by Bombadil on the driver's stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BombadilMessage {
    /// Perform a concrete action, then report the resulting `state`.
    ApplyAction { action: json::Value },
    /// End the session and exit.
    Terminate,
}
