//! Messages of the external driver protocol, version
//! [`PROTOCOL_VERSION`]. Each message is one line of JSON on the driver's
//! stdin (from Bombadil) or stdout (from the driver), where a `state` may
//! be followed by the bytes of its blobs. See `PROTOCOL.md`.

use std::fmt;

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json as json;
use serde_json::value::RawValue;

pub const PROTOCOL_VERSION: u32 = 0;

pub const STALL_TIMEOUT_DEFAULT_MS: u64 = 30_000;

/// How many blobs a `state` may carry. A trace record holds one payload.
pub const BLOBS_MAX: usize = 1;

/// Media types of screenshot blobs accepted by this protocol version.
pub const BLOB_MEDIA_TYPES: &[&str] = &["image/png", "image/jpeg"];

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
#[derive(Debug, Clone, Serialize)]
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
        /// Kept as raw JSON so `bombadil-rpc` never builds an intermediate
        /// `serde_json::Value` tree; Boa parses it directly and the trace
        /// writer emits the bytes verbatim.
        state: Box<RawValue>,
        /// Binary data that belongs to this state. The bytes of each blob
        /// follow the message's newline, as they are and in this order,
        /// before the next message. At most [`BLOBS_MAX`], of
        /// [`BLOB_MEDIA_TYPES`].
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

impl PartialEq for DriverMessage {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Initialized {
                    protocol: p1,
                    name: n1,
                    stall_timeout_ms: s1,
                },
                Self::Initialized {
                    protocol: p2,
                    name: n2,
                    stall_timeout_ms: s2,
                },
            ) => p1 == p2 && n1 == n2 && s1 == s2,
            (
                Self::State {
                    state: st1,
                    blobs: b1,
                    settled: se1,
                    not_applied: na1,
                    timestamp_us: t1,
                },
                Self::State {
                    state: st2,
                    blobs: b2,
                    settled: se2,
                    not_applied: na2,
                    timestamp_us: t2,
                },
            ) => {
                st1.get() == st2.get()
                    && b1 == b2
                    && se1 == se2
                    && na1 == na2
                    && t1 == t2
            }
            (Self::Error { message: m1 }, Self::Error { message: m2 }) => {
                m1 == m2
            }
            _ => false,
        }
    }
}

/// Custom streaming deserializer for [`DriverMessage`].
///
/// Serde's `#[serde(tag = "type")]` buffers the entire JSON object into an
/// internal `Content` tree before dispatching on `type`, which both rejects
/// `Box<RawValue>` and duplicates allocations for large state payloads.
impl<'de> Deserialize<'de> for DriverMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum MessageType {
            Initialized,
            State,
            Error,
        }

        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Type,
            Protocol,
            Name,
            StallTimeoutMs,
            State,
            Blobs,
            Settled,
            NotApplied,
            TimestampUs,
            Message,
            #[serde(other)]
            Unknown,
        }

        struct DriverMessageVisitor;

        impl<'de> Visitor<'de> for DriverMessageVisitor {
            type Value = DriverMessage;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a driver message JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind: Option<MessageType> = None;
                let mut protocol: Option<u32> = None;
                let mut name: Option<String> = None;
                let mut stall_timeout_ms: Option<Option<u64>> = None;
                let mut state: Option<Box<RawValue>> = None;
                let mut blobs: Option<Vec<Blob>> = None;
                let mut settled: Option<bool> = None;
                let mut not_applied: Option<Option<String>> = None;
                let mut timestamp_us: Option<Option<u64>> = None;
                let mut message: Option<String> = None;

                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::Type => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        Field::Protocol => {
                            if protocol.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "protocol",
                                ));
                            }
                            protocol = Some(map.next_value()?);
                        }
                        Field::Name => {
                            if name.is_some() {
                                return Err(de::Error::duplicate_field("name"));
                            }
                            name = Some(map.next_value()?);
                        }
                        Field::StallTimeoutMs => {
                            if stall_timeout_ms.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "stall_timeout_ms",
                                ));
                            }
                            stall_timeout_ms = Some(map.next_value()?);
                        }
                        Field::State => {
                            if state.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "state",
                                ));
                            }
                            state = Some(map.next_value()?);
                        }
                        Field::Blobs => {
                            if blobs.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "blobs",
                                ));
                            }
                            blobs = Some(map.next_value()?);
                        }
                        Field::Settled => {
                            if settled.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "settled",
                                ));
                            }
                            settled = Some(map.next_value()?);
                        }
                        Field::NotApplied => {
                            if not_applied.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "not_applied",
                                ));
                            }
                            not_applied = Some(map.next_value()?);
                        }
                        Field::TimestampUs => {
                            if timestamp_us.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "timestamp_us",
                                ));
                            }
                            timestamp_us = Some(map.next_value()?);
                        }
                        Field::Message => {
                            if message.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "message",
                                ));
                            }
                            message = Some(map.next_value()?);
                        }
                        Field::Unknown => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                match kind.ok_or_else(|| de::Error::missing_field("type"))? {
                    MessageType::Initialized => {
                        Ok(DriverMessage::Initialized {
                            protocol: protocol.ok_or_else(|| {
                                de::Error::missing_field("protocol")
                            })?,
                            name: name.ok_or_else(|| {
                                de::Error::missing_field("name")
                            })?,
                            stall_timeout_ms: stall_timeout_ms.flatten(),
                        })
                    }
                    MessageType::State => Ok(DriverMessage::State {
                        state: state
                            .ok_or_else(|| de::Error::missing_field("state"))?,
                        blobs: blobs.unwrap_or_default(),
                        settled: settled.unwrap_or_else(settled_default),
                        not_applied: not_applied.flatten(),
                        timestamp_us: timestamp_us.flatten(),
                    }),
                    MessageType::Error => Ok(DriverMessage::Error {
                        message: message.ok_or_else(|| {
                            de::Error::missing_field("message")
                        })?,
                    }),
                }
            }
        }

        deserializer.deserialize_map(DriverMessageVisitor)
    }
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
                state: RawValue::from_string(
                    json::to_string(&json!({
                        "count": tc.draw(integers::<i64>()),
                        "label": tc.draw(text().max_size(16)),
                    }))
                    .unwrap(),
                )
                .unwrap(),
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
