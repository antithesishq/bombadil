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

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        TestCase,
        generators::{booleans, integers, optional, text, vecs},
    };
    use serde_json::json;

    hegel::pretty_print_as_debug!(Blob, DriverMessage);

    #[hegel::composite]
    fn blob(tc: &TestCase) -> Blob {
        Blob {
            name: tc.draw(text().max_size(16)),
            media_type: tc.draw(text().max_size(32)),
            bytes: tc.draw(integers::<u64>()),
        }
    }

    #[hegel::composite]
    fn driver_message(tc: &TestCase) -> DriverMessage {
        match tc.draw(integers::<u8>().max_value(2)) {
            0 => DriverMessage::Initialized {
                protocol: tc.draw(integers::<u32>()),
                name: tc.draw(text().max_size(32)),
                stall_timeout_ms: tc.draw(optional(integers::<u64>())),
            },
            1 => DriverMessage::State {
                state: json!({
                    "count": tc.draw(integers::<i64>()),
                    "label": tc.draw(text().max_size(16)),
                }),
                blobs: tc.draw(vecs(blob()).max_size(3)),
                settled: tc.draw(booleans()),
                not_applied: tc.draw(optional(text().max_size(32))),
                timestamp_us: tc.draw(optional(integers::<u64>())),
            },
            _ => DriverMessage::Error {
                message: tc.draw(text().max_size(64)),
            },
        }
    }

    #[hegel::test]
    fn driver_message_round_trips(tc: TestCase) {
        let message = tc.draw(driver_message());
        let line = json::to_string(&message).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(json::from_str::<DriverMessage>(&line).unwrap(), message);
    }

    #[hegel::test]
    fn bombadil_message_round_trips(tc: TestCase) {
        let message = if tc.draw(booleans()) {
            BombadilMessage::ApplyAction {
                action: json!({
                    "tag": tc.draw(text().max_size(16)),
                    "n": tc.draw(integers::<i64>()),
                }),
            }
        } else {
            BombadilMessage::Terminate
        };
        let line = json::to_string(&message).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(json::from_str::<BombadilMessage>(&line).unwrap(), message);
    }
}
