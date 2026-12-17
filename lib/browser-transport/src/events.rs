use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crossbeam_channel as mpmc;

#[derive(Debug)]
pub struct Subscribers<E> {
    by_method: HashMap<Box<str>, Vec<mpmc::Sender<Arc<E>>>>,
    pending_max: usize,
    closed: bool,
    close_error: Option<String>,
}

impl<E> Default for Subscribers<E> {
    fn default() -> Self {
        Self::new(1 << 16)
    }
}

impl<E> Subscribers<E> {
    pub fn new(pending_max: usize) -> Self {
        Self {
            by_method: HashMap::new(),
            pending_max,
            closed: false,
            close_error: None,
        }
    }

    pub fn methods(
        &mut self,
        methods: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> mpmc::Receiver<Arc<E>> {
        let (tx, rx) = mpmc::bounded(self.pending_max);
        if !self.closed {
            let mut unique = HashSet::new();
            for method in methods {
                unique.insert(Box::<str>::from(method.as_ref()));
            }
            for method in unique {
                self.by_method.entry(method).or_default().push(tx.clone());
            }
        }
        rx
    }

    pub fn is_interested_in(&self, method: &str) -> bool {
        self.by_method.contains_key(method)
    }

    #[hotpath::measure]
    pub fn dispatch(&mut self, method: &str, event: E) {
        let Some(subscriptions) = self.by_method.get_mut(method) else {
            return;
        };
        let event = Arc::new(event);
        // Never block on a slow subscriber: the WebSocket worker must keep
        // reading command responses. A full subscription closes them all.
        let mut overflowed = false;
        subscriptions.retain(|sender| match sender.try_send(event.clone()) {
            Ok(()) => true,
            Err(mpmc::TrySendError::Full(_)) => {
                overflowed = true;
                true
            }
            Err(mpmc::TrySendError::Disconnected(_)) => false,
        });
        if subscriptions.is_empty() {
            self.by_method.remove(method);
        }
        if overflowed {
            let error = format!(
                "more than {} unprocessed events: the page likely emits events faster than they can be processed",
                self.pending_max
            );
            log::error!("{error}");
            self.close(Some(error));
        }
    }

    pub fn close(&mut self, error: Option<String>) {
        if !self.closed {
            self.closed = true;
            self.close_error = error;
            self.by_method.clear();
        }
    }

    pub fn close_error(&self) -> Option<String> {
        self.close_error.clone()
    }
}
