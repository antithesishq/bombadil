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
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Blob {
    /// What the data is, such as `screenshot`.
    pub name: String,
    pub media_type: String,
    /// The length of the data.
    pub bytes: u64,
}

/// Optional gray-box code coverage reported by the driver with a `state`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Coverage {
    /// Edge identifiers hit since the previous state (or during startup).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<u32>,
    /// Block identifiers hit since the previous state (or during startup).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<u32>,
}

// Derived struct deserializers also accept positional arrays. Require JSON
// objects while retaining serde's duplicate checks and streaming RawValue.
fn object<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(Object(std::marker::PhantomData))
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            name: String,
            media_type: String,
            bytes: u64,
        }
        let Fields {
            name,
            media_type,
            bytes,
        } = object(deserializer)?;
        Ok(Self {
            name,
            media_type,
            bytes,
        })
    }
}

impl<'de> Deserialize<'de> for Coverage {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            edges: Option<Vec<u32>>,
            blocks: Option<Vec<u32>>,
        }
        let Fields { edges, blocks } = object(deserializer)?;
        Ok(Self {
            edges: edges.unwrap_or_default(),
            blocks: blocks.unwrap_or_default(),
        })
    }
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
        /// Optional gray-box code coverage reported for this state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coverage: Option<Coverage>,
    },
    /// The driver can't continue the session.
    Error { message: String },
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

        // A present `state: null` is a value, not a missing field.
        fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(d).map(Some)
        }

        #[derive(Deserialize)]
        struct Fields {
            #[serde(rename = "type")]
            kind: MessageType,
            #[serde(default, deserialize_with = "present")]
            protocol: Option<u32>,
            #[serde(default, deserialize_with = "present")]
            name: Option<String>,
            stall_timeout_ms: Option<u64>,
            #[serde(default, deserialize_with = "present")]
            state: Option<Box<RawValue>>,
            #[serde(default)]
            blobs: Vec<Blob>,
            #[serde(default = "settled_default")]
            settled: bool,
            not_applied: Option<String>,
            timestamp_us: Option<u64>,
            coverage: Option<Coverage>,
            #[serde(default, deserialize_with = "present")]
            message: Option<String>,
        }
        let fields: Fields = object(deserializer)?;
        match fields.kind {
            MessageType::Initialized => Ok(Self::Initialized {
                protocol: fields
                    .protocol
                    .ok_or_else(|| de::Error::missing_field("protocol"))?,
                name: fields
                    .name
                    .ok_or_else(|| de::Error::missing_field("name"))?,
                stall_timeout_ms: fields.stall_timeout_ms,
            }),
            MessageType::State => Ok(Self::State {
                state: fields
                    .state
                    .ok_or_else(|| de::Error::missing_field("state"))?,
                blobs: fields.blobs,
                settled: fields.settled,
                not_applied: fields.not_applied,
                timestamp_us: fields.timestamp_us,
                coverage: fields.coverage,
            }),
            MessageType::Error => Ok(Self::Error {
                message: fields
                    .message
                    .ok_or_else(|| de::Error::missing_field("message"))?,
            }),
        }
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

    hegel::pretty_print_as_debug!(Blob, Coverage, DriverMessage);

    #[hegel::composite]
    fn blob(tc: &TestCase) -> Blob {
        Blob {
            name: tc.draw(text().max_size(16)),
            media_type: tc.draw(text().max_size(32)),
            bytes: tc.draw(integers::<u64>()),
        }
    }

    #[hegel::composite]
    fn coverage(tc: &TestCase) -> Coverage {
        Coverage {
            edges: tc.draw(vecs(integers::<u32>()).max_size(8)),
            blocks: tc.draw(vecs(integers::<u32>()).max_size(8)),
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
                coverage: tc.draw(optional(coverage())),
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
        let parsed: DriverMessage = json::from_str(&line).unwrap();
        assert_eq!(json::to_string(&parsed).unwrap(), line);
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

    #[test]
    fn state_coverage_deserialization_variants() {
        for (field, expected) in [
            (
                r#","coverage":{"edges":[12345,67890],"blocks":[111,222]}"#,
                Some((vec![12345, 67890], vec![111, 222])),
            ),
            (r#","coverage":{"edges":[42]}"#, Some((vec![42], vec![]))),
            (
                r#","coverage":{"blocks":[7,8]}"#,
                Some((vec![], vec![7, 8])),
            ),
            (r#","coverage":{}"#, Some((vec![], vec![]))),
            (r#","coverage":null"#, None),
            ("", None),
        ] {
            let line = format!(r#"{{"type":"state","state":{{}}{field}}}"#);
            let DriverMessage::State { coverage, .. } =
                json::from_str(&line).unwrap()
            else {
                panic!("{line} is not a state");
            };
            let expected =
                expected.map(|(edges, blocks)| Coverage { edges, blocks });
            assert_eq!(coverage, expected, "{line}");
        }
    }

    #[test]
    fn state_rejects_malformed_coverage_and_blobs() {
        for invalid in [
            r#"{"type":"state","state":{},"coverage":[1,2,3]}"#,
            r#"{"type":"state","state":{},"coverage":[[1],[2]]}"#,
            r#"{"type":"state","state":{},"coverage":"edges"}"#,
            r#"{"type":"state","state":{},"coverage":42}"#,
            r#"{"type":"state","state":{},"coverage":true}"#,
            r#"{"type":"state","state":{},"coverage":{"edges":[-1]}}"#,
            r#"{"type":"state","state":{},"coverage":{"edges":[4294967296]}}"#,
            r#"{"type":"state","state":{},"coverage":{"edges":["not-an-int"]}}"#,
            r#"{"type":"state","state":{},"coverage":{"edges":null,"edges":[]}}"#,
            r#"{"type":"state","state":{},"coverage":{"blocks":"bad"}}"#,
            r#"{"type":"state","state":{},"coverage":{"edges":[1],"edges":[2]}}"#,
            r#"{"type":"state","state":{},"coverage":{},"coverage":{}}"#,
            r#"{"type":"state","state":{},"blobs":[["screen","image/png",3]]}"#,
        ] {
            let result = json::from_str::<DriverMessage>(invalid);
            assert!(result.is_err(), "accepted {invalid}");
        }
    }
}
