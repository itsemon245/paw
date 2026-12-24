use std::sync::Arc;

use paw_core::Event;
use paw_store::{Store, StoreError};
use tokio::sync::{Mutex, broadcast};

/// Bounded async event bus backed by SQLite persistence and `dedupe_key` deduplication.
#[derive(Clone)]
pub struct EventBus {
    store: Arc<Mutex<Store>>,
    tx: broadcast::Sender<Event>,
}

impl EventBus {
    pub fn new(store: Arc<Mutex<Store>>, capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        Self { store, tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// Persist `event` and broadcast it if it was not deduplicated.
    /// Returns `Ok(true)` when published, `Ok(false)` when suppressed as a duplicate.
    pub async fn publish(&self, event: Event) -> Result<bool, StoreError> {
        let inserted = {
            let store = self.store.lock().await;
            store.record_event(&event)?
        };
        if inserted {
            let _ = self.tx.send(event);
        }
        Ok(inserted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paw_core::{Redactor, TrustLevel};
    use serde_json::json;

    #[tokio::test]
    async fn deduplicated_events_are_not_broadcast_twice() {
        let store = Arc::new(Mutex::new(
            Store::open_in_memory(Redactor::default()).expect("in-memory store"),
        ));
        let bus = EventBus::new(store, 16);
        let mut rx = bus.subscribe();

        let mut e1 = Event::new("slack", "message", TrustLevel::ExternalUntrusted, json!({}));
        e1.dedupe_key = Some("slack:1".into());
        let mut e2 = Event::new("slack", "message", TrustLevel::ExternalUntrusted, json!({}));
        e2.dedupe_key = Some("slack:1".into());

        assert!(bus.publish(e1).await.expect("first publish"));
        assert!(!bus.publish(e2).await.expect("duplicate suppressed"));

        let first = rx.try_recv().expect("should receive first event");
        assert_eq!(first.dedupe_key.as_deref(), Some("slack:1"));
        assert!(rx.try_recv().is_err());
    }
}
