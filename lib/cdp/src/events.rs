use anyhow::{Result, anyhow};
use crossbeam_channel as mpmc;
use serde::de::DeserializeOwned;
use std::{
    marker::PhantomData,
    sync::{Arc, Mutex},
};

use cdp_types::{CdpJsonEventMessage, MethodId, MethodType};

#[derive(Debug, Clone)]
pub struct Events {
    pub(crate) subscribers: Arc<Mutex<Subscribers>>,
}

pub(crate) type Subscribers =
    browser_transport::Subscribers<CdpJsonEventMessage>;

impl Events {
    /// Receive only the selected methods, preserving their arrival order.
    pub fn methods(
        &self,
        methods: impl IntoIterator<Item = MethodId>,
    ) -> mpmc::Receiver<Arc<CdpJsonEventMessage>> {
        self.subscribers
            .lock()
            .expect("failed to acquire lock for subscribers")
            .methods(methods)
    }

    // Creates a cheap typed subscriber which can be used to iterate
    // over particular events.
    pub fn subscribe<T: MethodType + DeserializeOwned>(&self) -> Subscriber<T> {
        Subscriber {
            _phantom: PhantomData::<T>,
            rx: self.methods([T::method_id()]),
            events: self.clone(),
        }
    }

    pub fn close(&self) {
        let mut subscribers = self
            .subscribers
            .lock()
            .expect("failed to acquire lock for subscribers close");
        subscribers.close(None);
    }

    pub fn close_error(&self) -> Option<String> {
        self.subscribers
            .lock()
            .expect("failed to acquire lock for subscriber error")
            .close_error()
    }
}

#[derive(Debug)]
pub struct Subscriber<T: DeserializeOwned> {
    _phantom: PhantomData<T>,
    rx: mpmc::Receiver<Arc<CdpJsonEventMessage>>,
    events: Events,
}

impl<T: MethodType + DeserializeOwned> Subscriber<T> {
    #[hotpath::measure]
    pub fn next(&self) -> Result<Option<T>> {
        match self.rx.recv() {
            Ok(message) => {
                Ok(Some(serde_json::from_str(message.params.get())?))
            }
            Err(_) => self
                .events
                .close_error()
                .map_or(Ok(None), |error| Err(anyhow!(error))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::time::Duration;

    use hegel::{
        TestCase,
        generators::{booleans, integers},
    };
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct TestEvent;

    impl MethodType for TestEvent {
        fn method_id() -> MethodId {
            Cow::Borrowed("Test.event")
        }
    }

    fn dispatch(events: &Events) {
        let event = CdpJsonEventMessage {
            method: TestEvent::method_id(),
            session_id: None,
            params: serde_json::value::RawValue::from_string("{}".into())
                .unwrap(),
        };
        events
            .subscribers
            .lock()
            .unwrap()
            .dispatch(&TestEvent::method_id(), event);
    }

    fn events(pending_max: usize) -> Events {
        Events {
            subscribers: Arc::new(Mutex::new(Subscribers::new(pending_max))),
        }
    }

    #[test]
    fn slow_subscriber_does_not_block_dispatch() {
        let events = events(100);
        let receiver = events.methods([TestEvent::method_id()]);
        let (done_tx, done_rx) = mpmc::bounded(1);

        std::thread::spawn(move || {
            for _ in 0..100 {
                dispatch(&events);
            }
            done_tx.send(()).unwrap();
        });

        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("dispatch blocked on a slow subscriber");
        assert_eq!(receiver.len(), 100);
    }

    #[hegel::test]
    fn full_subscription_closes_all(tc: TestCase) {
        let events_pending_max =
            tc.draw(integers::<usize>().min_value(1).max_value(8));
        let events = events(events_pending_max);
        let drained = events.methods([TestEvent::method_id()]);
        let slow = events.methods([TestEvent::method_id()]);
        let mut pending = 0;

        for _ in 0..tc.draw(integers::<usize>().max_value(64)) {
            if tc.draw(booleans()) {
                dispatch(&events);
                drained.try_recv().unwrap();
                if pending == events_pending_max {
                    let error = events.close_error().unwrap();
                    assert!(error.contains("faster than"), "{error}");
                    assert!(matches!(
                        drained.try_recv(),
                        Err(mpmc::TryRecvError::Disconnected)
                    ));
                    return;
                }
                pending += 1;
            } else if pending > 0 {
                slow.try_recv().unwrap();
                pending -= 1;
            }
            assert_eq!(events.close_error(), None);
            assert_eq!(slow.len(), pending);
        }
    }

    #[test]
    fn closed_full_subscription_keeps_buffered_events() {
        let events = events(2);
        let receiver = events.methods([TestEvent::method_id()]);
        for _ in 0..3 {
            dispatch(&events);
        }

        assert_eq!(receiver.try_iter().count(), 2);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpmc::TryRecvError::Disconnected)
        ));
        assert!(
            !events
                .subscribers
                .lock()
                .unwrap()
                .is_interested_in(&TestEvent::method_id())
        );
    }

    #[test]
    fn typed_subscriber_reports_worker_error() {
        let events = events(1);
        let receiver = events.subscribe::<TestEvent>();

        events
            .subscribers
            .lock()
            .unwrap()
            .close(Some("worker failed".into()));

        let error = receiver.next().unwrap_err();
        assert_eq!(error.to_string(), "worker failed");
    }

    #[test]
    fn subscribing_after_worker_failure_returns_disconnected_receivers() {
        let events = events(1);
        events
            .subscribers
            .lock()
            .unwrap()
            .close(Some("worker failed".into()));
        assert!(matches!(
            events.methods([TestEvent::method_id()]).try_recv(),
            Err(mpmc::TryRecvError::Disconnected)
        ));
        assert_eq!(
            events
                .subscribe::<TestEvent>()
                .next()
                .unwrap_err()
                .to_string(),
            "worker failed"
        );
    }
}
