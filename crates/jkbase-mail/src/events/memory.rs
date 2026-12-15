//! [`MemoryQueue`]: the event queue in memory, for tests and the on-box e2e. It models what the
//! poller relies on, on its own clock ([`MemoryQueue::advance`]): a received message is hidden
//! until deleted or until its visibility (set on the receive, changed by
//! [`EventQueue::change_visibility`]) runs out, when it can be received again under a new receipt
//! and the old one no longer works; and the redrive policy moves it to the dead-letter queue once
//! it has been received `max_receives` times.

use std::sync::Mutex;

use async_trait::async_trait;

use super::{EventQueue, QueueMessage};

struct Entry {
    id: String,
    body: String,
    receives: u32,
    receipt: Option<String>,
    /// When (on the queue's clock) it can be received again.
    visible_at: u64,
    /// Last visibility the poller set, if any.
    visibility: Option<u32>,
}

impl Entry {
    fn in_flight(&self, now: u64) -> bool {
        self.receipt.is_some() && self.visible_at > now
    }
}

#[derive(Default)]
struct Inner {
    next: u64,
    /// The queue's clock, in seconds.
    now: u64,
    /// Waiting or in flight (`receipt` set).
    entries: Vec<Entry>,
    dead: Vec<String>,
    deleted: Vec<String>,
}

pub struct MemoryQueue {
    max_receives: u32,
    inner: Mutex<Inner>,
}

impl MemoryQueue {
    /// A queue whose redrive policy has `maxReceiveCount = max_receives`.
    pub fn new(max_receives: u32) -> Self {
        Self {
            max_receives,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Enqueue `body`, as SNS would; its queue id.
    pub fn push(&self, body: impl Into<String>) -> String {
        let mut q = self.inner.lock().unwrap();
        q.next += 1;
        let id = format!("sqs-{}", q.next);
        q.entries.push(Entry {
            id: id.clone(),
            body: body.into(),
            receives: 0,
            receipt: None,
            visible_at: 0,
            visibility: None,
        });
        id
    }

    /// Every in-flight message's visibility timeout passes.
    pub fn expire_visibility(&self) {
        let mut q = self.inner.lock().unwrap();
        let now = q.now;
        for e in &mut q.entries {
            e.visible_at = e.visible_at.min(now);
        }
    }

    /// `d` passes on the queue's clock: visibility that runs out in it does.
    pub fn advance(&self, d: std::time::Duration) {
        self.inner.lock().unwrap().now += d.as_secs();
    }

    /// Whether message `id` is hidden now.
    pub fn in_flight(&self, id: &str) -> bool {
        let q = self.inner.lock().unwrap();
        q.entries.iter().any(|e| e.id == id && e.in_flight(q.now))
    }

    /// Messages still in the queue (waiting or in flight), by id.
    pub fn ids(&self) -> Vec<String> {
        let q = self.inner.lock().unwrap();
        q.entries.iter().map(|e| e.id.clone()).collect()
    }

    pub fn deleted(&self) -> Vec<String> {
        self.inner.lock().unwrap().deleted.clone()
    }

    /// Bodies moved to the dead-letter queue.
    pub fn dead(&self) -> Vec<String> {
        self.inner.lock().unwrap().dead.clone()
    }

    /// How many times message `id` has been received.
    pub fn receives(&self, id: &str) -> Option<u32> {
        let q = self.inner.lock().unwrap();
        Some(q.entries.iter().find(|e| e.id == id)?.receives)
    }

    /// The visibility the poller last set on message `id`.
    pub fn visibility(&self, id: &str) -> Option<u32> {
        let q = self.inner.lock().unwrap();
        q.entries.iter().find(|e| e.id == id)?.visibility
    }
}

#[async_trait]
impl EventQueue for MemoryQueue {
    async fn receive(&self) -> anyhow::Result<Vec<QueueMessage>> {
        let mut q = self.inner.lock().unwrap();
        let max = self.max_receives;
        let now = q.now;
        let Inner { entries, dead, .. } = &mut *q;
        entries.retain(|e| {
            let gone = !e.in_flight(now) && e.receives >= max;
            if gone {
                dead.push(e.body.clone());
            }
            !gone
        });
        let mut out = Vec::new();
        for e in entries.iter_mut().filter(|e| !e.in_flight(now)).take(10) {
            e.receives += 1;
            let receipt = format!("{}#{}", e.id, e.receives);
            e.receipt = Some(receipt.clone());
            // As `SqsQueue` asks on every receive.
            e.visibility = Some(super::IN_HAND_SECS);
            e.visible_at = now + u64::from(super::IN_HAND_SECS);
            out.push(QueueMessage {
                id: e.id.clone(),
                receipt,
                body: e.body.clone(),
                receive_count: e.receives,
            });
        }
        Ok(out)
    }

    async fn delete(&self, receipt: &str) -> anyhow::Result<()> {
        let mut q = self.inner.lock().unwrap();
        let i = q
            .entries
            .iter()
            .position(|e| e.receipt.as_deref() == Some(receipt));
        match i {
            Some(i) => {
                let e = q.entries.remove(i);
                q.deleted.push(e.id);
                Ok(())
            }
            None => anyhow::bail!("receipt handle is no longer valid"),
        }
    }

    async fn change_visibility(&self, receipt: &str, secs: u32) -> anyhow::Result<()> {
        let mut q = self.inner.lock().unwrap();
        let now = q.now;
        // SQS refuses a visibility change for a message that isn't in flight under this receipt.
        let Some(e) = q
            .entries
            .iter_mut()
            .find(|e| e.receipt.as_deref() == Some(receipt) && e.in_flight(now))
        else {
            anyhow::bail!("message is not in flight under this receipt");
        };
        e.visibility = Some(secs);
        e.visible_at = now + u64::from(secs);
        Ok(())
    }
}
