use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use crossbeam_channel as mpmc;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

/// An event with its method name.
pub trait Event: DeserializeOwned {
    const METHOD: &'static str;
}

/// A received event whose params are parsed lazily by consumers.
#[derive(Debug, Clone)]
pub struct EventMessage {
    pub method: Box<str>,
    pub params: Box<RawValue>,
}

impl EventMessage {
    /// The typed event, or `None` when this is some other event.
    pub fn parse<E: Event>(&self) -> Result<Option<E>> {
        if self.method.as_ref() != E::METHOD {
            return Ok(None);
        }
        serde_json::from_str(self.params.get())
            .map(Some)
            .with_context(|| format!("decoding event {}", E::METHOD))
    }
}

#[derive(Debug, Clone)]
pub struct Events {
    pub(crate) subscribers: Arc<Mutex<Subscribers>>,
}

/// How many unread events a subscription can hold before we give up.
const EVENTS_PENDING_MAX: usize = 1 << 16;

#[derive(Debug)]
pub(crate) struct Subscribers {
    closed: bool,
    close_error: Option<String>,
    by_method: HashMap<Box<str>, Vec<mpmc::Sender<Arc<EventMessage>>>>,
    events_pending_max: usize,
}

impl Default for Subscribers {
    fn default() -> Self {
        Self {
            closed: false,
            close_error: None,
            by_method: HashMap::new(),
            events_pending_max: EVENTS_PENDING_MAX,
        }
    }
}

impl Subscribers {
    pub(crate) fn is_interested_in(&self, method: &str) -> bool {
        !self.closed && self.by_method.contains_key(method)
    }

    pub(crate) fn dispatch(&mut self, event: EventMessage) {
        let event = Arc::new(event);
        // Never block on a slow subscriber: the WebSocket worker must keep
        // reading command responses. A full subscription closes them all.
        let mut overflowed = false;
        if let Some(subscriptions) = self.by_method.get_mut(&event.method) {
            subscriptions.retain(|sender| {
                match sender.try_send(event.clone()) {
                    Ok(()) => true,
                    Err(mpmc::TrySendError::Full(_)) => {
                        overflowed = true;
                        true
                    }
                    Err(mpmc::TrySendError::Disconnected(_)) => false,
                }
            });
            if subscriptions.is_empty() {
                self.by_method.remove(&event.method);
            }
        }
        if overflowed {
            let error = format!(
                "more than {} unprocessed BiDi events: the page likely emits \
                 events faster than they can be processed",
                self.events_pending_max
            );
            log::error!("{error}");
            self.close(Some(error));
        }
    }

    pub(crate) fn close(&mut self, error: Option<String>) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.close_error = error;
        self.by_method.clear();
    }
}

impl Events {
    /// Receive the selected events in arrival order. This only routes events
    /// locally; the browser sends them after `session.subscribe`.
    pub fn methods<'a>(
        &self,
        methods: impl IntoIterator<Item = &'a str>,
    ) -> mpmc::Receiver<Arc<EventMessage>> {
        let mut subscribers = self
            .subscribers
            .lock()
            .expect("failed to acquire lock for subscribers");
        let (tx, rx) = mpmc::bounded(subscribers.events_pending_max);
        if !subscribers.closed {
            let mut unique = HashSet::new();
            for method in methods {
                if unique.insert(method) {
                    subscribers
                        .by_method
                        .entry(method.into())
                        .or_default()
                        .push(tx.clone());
                }
            }
        }
        rx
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
            .close_error
            .clone()
    }
}
