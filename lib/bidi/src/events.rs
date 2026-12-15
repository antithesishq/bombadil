use std::ops::Range;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use crossbeam_channel as mpmc;
use serde::de::DeserializeOwned;
use tungstenite::Utf8Bytes;

/// An event with its method name.
pub trait Event: DeserializeOwned {
    const METHOD: &'static str;
}

/// A received event whose params are parsed lazily by consumers.
#[derive(Debug)]
pub struct EventMessage {
    pub method: Box<str>,
    text: Utf8Bytes,
    params_range: Range<usize>,
}

impl EventMessage {
    pub(crate) fn new(
        method: Box<str>,
        text: Utf8Bytes,
        params_range: Range<usize>,
    ) -> Self {
        Self {
            method,
            text,
            params_range,
        }
    }

    pub fn params_raw(&self) -> &str {
        &self.text.as_str()[self.params_range.clone()]
    }

    /// The typed event, or `None` when this is some other event.
    pub fn parse<E: Event>(&self) -> Result<Option<E>> {
        if self.method.as_ref() != E::METHOD {
            return Ok(None);
        }
        serde_json::from_str(self.params_raw())
            .map(Some)
            .with_context(|| format!("decoding event {}", E::METHOD))
    }
}

#[derive(Debug, Clone)]
pub struct Events {
    pub(crate) subscribers: Arc<Mutex<Subscribers>>,
}

pub(crate) type Subscribers = browser_transport::Subscribers<EventMessage>;

impl Events {
    /// Receive the selected events in arrival order. This only routes events
    /// locally; the browser sends them after `session.subscribe`.
    pub fn methods<'a>(
        &self,
        methods: impl IntoIterator<Item = &'a str>,
    ) -> mpmc::Receiver<Arc<EventMessage>> {
        self.subscribers
            .lock()
            .expect("failed to acquire lock for subscribers")
            .methods(methods)
    }

    pub fn close(&self) {
        self.subscribers
            .lock()
            .expect("failed to acquire lock for subscribers close")
            .close(None);
    }

    /// Why the connection closed, if it failed.
    pub fn close_error(&self) -> Option<String> {
        self.subscribers
            .lock()
            .expect("failed to acquire lock for subscriber error")
            .close_error()
    }
}
