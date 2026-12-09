//! Punches a gateway has acked but the server hasn't stored yet. Saved on
//! every change, so a power cut loses none; deleted only once the server
//! confirms them.

use serde::{Deserialize, Serialize};

use crate::sync::{to_hex, QueuedPunch};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredPunch {
    pub seq: u64,
    pub src: u16,
    pub rssi: Option<i16>,
    /// When it was heard (the gateway's monotonic ms).
    pub at_ms: u64,
    pub payload: Vec<u8>,
}

/// Everything the queue keeps across a restart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// The next seq to hand out: keeps increasing even after a restart with
    /// an empty queue, so the server never confuses an old seq with a new.
    pub next_seq: u64,
    pub punches: Vec<StoredPunch>,
    /// Payloads of the last confirmed punches, so a node's resend after a
    /// lost ack isn't queued again.
    pub recent: Vec<Vec<u8>>,
}

/// Where the queue lives: NVS on the ESP32, SQLite on the Pi.
pub trait QueueStore {
    fn load(&mut self) -> Saved;
    fn save(&mut self, saved: &Saved) -> Result<(), String>;
}

/// In-memory store (tests; shared between clones, like a file would be).
#[derive(Debug, Clone, Default)]
pub struct MemStore(std::sync::Arc<std::sync::Mutex<Saved>>);

impl QueueStore for MemStore {
    fn load(&mut self) -> Saved {
        self.0.lock().unwrap().clone()
    }
    fn save(&mut self, saved: &Saved) -> Result<(), String> {
        *self.0.lock().unwrap() = saved.clone();
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// Saved: ack the node.
    Queued(u64),
    /// Already queued or just confirmed: ack the node again, keep one copy.
    Duplicate,
    /// No room: don't ack, the node keeps it and resends.
    Full,
    /// Couldn't be saved: don't ack.
    StoreError,
}

const RECENT: usize = 64;

pub struct PunchQueue<S: QueueStore> {
    store: S,
    saved: Saved,
    capacity: usize,
}

impl<S: QueueStore> PunchQueue<S> {
    pub fn new(mut store: S, capacity: usize) -> Self {
        let mut saved = store.load();
        let max = saved.punches.iter().map(|p| p.seq).max().unwrap_or(0);
        saved.next_seq = saved.next_seq.max(max + 1).max(1);
        Self { store, saved, capacity }
    }

    pub fn len(&self) -> usize {
        self.saved.punches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.saved.punches.is_empty()
    }

    pub fn push(&mut self, src: u16, rssi: Option<i16>, payload: &[u8], now_ms: u64) -> Push {
        if self.saved.punches.iter().any(|p| p.payload == payload) || self.saved.recent.iter().any(|r| r == payload) {
            return Push::Duplicate;
        }
        if self.saved.punches.len() >= self.capacity {
            return Push::Full;
        }
        let seq = self.saved.next_seq;
        let mut next = self.saved.clone();
        next.next_seq += 1;
        next.punches.push(StoredPunch { seq, src, rssi, at_ms: now_ms, payload: payload.to_vec() });
        if self.store.save(&next).is_err() {
            return Push::StoreError;
        }
        self.saved = next;
        Push::Queued(seq)
    }

    /// The oldest `max` unconfirmed punches, for the next sync.
    pub fn pending(&self, max: usize, now_ms: u64) -> Vec<QueuedPunch> {
        self.saved
            .punches
            .iter()
            .take(max)
            .map(|p| QueuedPunch { seq: p.seq, src: p.src, rssi: p.rssi, age_ms: now_ms.saturating_sub(p.at_ms), hex: to_hex(&p.payload) })
            .collect()
    }

    /// The server stored these: delete them (remembering their payloads).
    pub fn confirm(&mut self, seqs: &[u64]) {
        let mut next = self.saved.clone();
        let (done, keep): (Vec<_>, Vec<_>) = next.punches.into_iter().partition(|p| seqs.contains(&p.seq));
        if done.is_empty() {
            return;
        }
        next.punches = keep;
        next.recent.extend(done.into_iter().map(|p| p.payload));
        let excess = next.recent.len().saturating_sub(RECENT);
        next.recent.drain(..excess);
        // Kept in memory even if saving fails: the server has them, and a
        // reload at worst sends them again (stored once by seq).
        let _ = self.store.save(&next);
        self.saved = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(store: MemStore, cap: usize) -> PunchQueue<MemStore> {
        PunchQueue::new(store, cap)
    }

    #[test]
    fn queue_push_pending_confirm() {
        let mut q = q(MemStore::default(), 10);
        assert_eq!(q.push(10, Some(-90), &[1, 2], 100), Push::Queued(1));
        assert_eq!(q.push(11, None, &[1, 3], 200), Push::Queued(2));
        q.confirm(&[1]);
        let p = q.pending(10, 1200);
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].seq, p[0].src, p[0].age_ms, p[0].hex.as_str()), (2, 11, 1000, "0103"));
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn queue_survives_reload() {
        let store = MemStore::default();
        let mut a = q(store.clone(), 10);
        for i in 0..3u8 {
            a.push(10, None, &[1, i], 0);
        }
        drop(a);
        let mut b = q(store, 10);
        assert_eq!(b.pending(10, 0).len(), 3);
        assert_eq!(b.push(10, None, &[1, 9], 0), Push::Queued(4));
    }

    #[test]
    fn seqs_keep_increasing_after_everything_is_confirmed() {
        let store = MemStore::default();
        let mut a = q(store.clone(), 10);
        a.push(10, None, &[1, 1], 0);
        a.confirm(&[1]);
        drop(a);
        assert_eq!(q(store, 10).push(10, None, &[1, 2], 0), Push::Queued(2));
    }

    #[test]
    fn duplicate_payload_not_requeued() {
        let mut q = q(MemStore::default(), 10);
        q.push(10, None, &[1, 2], 0);
        assert_eq!(q.push(10, None, &[1, 2], 5), Push::Duplicate);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn resend_after_confirm_is_not_requeued() {
        let mut q = q(MemStore::default(), 10);
        q.push(10, None, &[1, 2], 0);
        q.confirm(&[1]);
        assert_eq!(q.push(10, None, &[1, 2], 5), Push::Duplicate);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn full_queue_refuses_without_ack() {
        let mut q = q(MemStore::default(), 2);
        q.push(10, None, &[1, 1], 0);
        q.push(10, None, &[1, 2], 0);
        assert_eq!(q.push(10, None, &[1, 3], 0), Push::Full);
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn store_error_is_reported_and_nothing_queued() {
        let mut q = PunchQueue::new(FailingStore, 10);
        assert_eq!(q.push(10, None, &[1, 1], 0), Push::StoreError);
        assert_eq!(q.len(), 0);
    }

    struct FailingStore;
    impl QueueStore for FailingStore {
        fn load(&mut self) -> Saved {
            Saved::default()
        }
        fn save(&mut self, _: &Saved) -> Result<(), String> {
            Err("disk full".into())
        }
    }
}
