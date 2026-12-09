//! Punches a gateway has acked but the server hasn't stored yet. Each one is
//! appended to the store before the node is acked, so a power cut loses
//! none; they're dropped only once the server confirms them.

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

/// What the queue reads back from its store at start.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// The next seq to hand out: keeps increasing even after a restart with
    /// an empty queue, so the server never confuses an old seq with a new.
    pub next_seq: u64,
    /// The unconfirmed punches, oldest first.
    pub punches: Vec<StoredPunch>,
    /// Payloads of the last confirmed punches, so a node's resend after a
    /// lost ack isn't queued again.
    pub recent: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// No room without dropping an unconfirmed punch.
    Full,
    Failed(String),
}

/// Where the queue lives: an append-only log in flash on the ESP32
/// (flashlog.rs), SQLite rows on the Pi. Records are appended and marked
/// confirmed, never rewritten, so flash isn't worn by every punch.
pub trait QueueStore {
    fn load(&mut self) -> Saved;
    /// Durably adds an unconfirmed punch.
    fn append(&mut self, punch: &StoredPunch) -> Result<(), StoreError>;
    /// Marks these seqs confirmed: no longer unconfirmed, still remembered
    /// (the last few feed `Saved::recent`).
    fn confirm(&mut self, seqs: &[u64]) -> Result<(), StoreError>;
}

/// In-memory store (tests; shared between clones, like a file would be).
#[derive(Debug, Clone, Default)]
pub struct MemStore(std::sync::Arc<std::sync::Mutex<MemInner>>);

#[derive(Debug, Default)]
pub struct MemInner {
    next_seq: u64,
    punches: Vec<StoredPunch>,
    done: Vec<Vec<u8>>,
}

impl QueueStore for MemStore {
    fn load(&mut self) -> Saved {
        let m = self.0.lock().unwrap();
        let recent = m.done.iter().rev().take(RECENT).rev().cloned().collect();
        Saved { next_seq: m.next_seq, punches: m.punches.clone(), recent }
    }
    fn append(&mut self, p: &StoredPunch) -> Result<(), StoreError> {
        let mut m = self.0.lock().unwrap();
        m.next_seq = m.next_seq.max(p.seq + 1);
        m.punches.push(p.clone());
        Ok(())
    }
    fn confirm(&mut self, seqs: &[u64]) -> Result<(), StoreError> {
        let mut m = self.0.lock().unwrap();
        let (done, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut m.punches).into_iter().partition(|p| seqs.contains(&p.seq));
        m.punches = keep;
        m.done.extend(done.into_iter().map(|p| p.payload));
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

/// A punch in a `PunchList`, borrowed.
#[derive(Debug, Clone, Copy)]
pub struct PunchRef<'a> {
    pub seq: u64,
    pub src: u16,
    pub rssi: Option<i16>,
    pub at_ms: u64,
    /// The frame as it came over the air.
    pub payload: &'a [u8],
}

impl<'a> From<&'a StoredPunch> for PunchRef<'a> {
    fn from(p: &'a StoredPunch) -> Self {
        Self { seq: p.seq, src: p.src, rssi: p.rssi, at_ms: p.at_ms, payload: &p.payload }
    }
}

/// Where the queue keeps its unconfirmed punches in memory, and in what
/// form. A plain `Vec<StoredPunch>` by default; the ESP32 gateway keeps the
/// entries and their frame bytes in PSRAM, so a backlog takes none of its
/// scarce internal RAM.
pub trait PunchList {
    fn len(&self) -> usize;
    /// The i-th punch, oldest first.
    fn get(&self, i: usize) -> Option<PunchRef<'_>>;
    fn push(&mut self, punch: StoredPunch);
    /// Keeps the punches `keep` returns true for, in order.
    fn retain(&mut self, keep: &mut dyn FnMut(&PunchRef<'_>) -> bool);
}

impl PunchList for Vec<StoredPunch> {
    fn len(&self) -> usize {
        Vec::len(self)
    }
    fn get(&self, i: usize) -> Option<PunchRef<'_>> {
        <[StoredPunch]>::get(self, i).map(PunchRef::from)
    }
    fn push(&mut self, punch: StoredPunch) {
        Vec::push(self, punch);
    }
    fn retain(&mut self, keep: &mut dyn FnMut(&PunchRef<'_>) -> bool) {
        Vec::retain(self, |p| keep(&PunchRef::from(p)));
    }
}

pub struct PunchQueue<S: QueueStore, L: PunchList = Vec<StoredPunch>> {
    store: S,
    punches: L,
    next_seq: u64,
    /// Payloads of the last confirmed punches.
    recent: Vec<Vec<u8>>,
    capacity: usize,
}

impl<S: QueueStore> PunchQueue<S> {
    pub fn new(store: S, capacity: usize) -> Self {
        Self::with_list(store, Vec::new(), capacity)
    }
}

impl<S: QueueStore, L: PunchList> PunchQueue<S, L> {
    /// A queue whose unconfirmed punches live in `list` (empty), loaded from
    /// what the store kept.
    pub fn with_list(mut store: S, mut list: L, capacity: usize) -> Self {
        let saved = store.load();
        let max = saved.punches.iter().map(|p| p.seq).max().unwrap_or(0);
        let next_seq = saved.next_seq.max(max + 1).max(1);
        for p in saved.punches {
            list.push(p);
        }
        Self { store, punches: list, next_seq, recent: saved.recent, capacity }
    }

    pub fn list(&self) -> &L {
        &self.punches
    }

    pub fn len(&self) -> usize {
        self.punches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.punches.len() == 0
    }

    pub fn push(&mut self, src: u16, rssi: Option<i16>, payload: &[u8], now_ms: u64) -> Push {
        let queued = (0..self.punches.len()).any(|i| self.punches.get(i).is_some_and(|p| p.payload == payload));
        if queued || self.recent.iter().any(|r| r == payload) {
            return Push::Duplicate;
        }
        if self.punches.len() >= self.capacity {
            return Push::Full;
        }
        let seq = self.next_seq;
        let punch = StoredPunch { seq, src, rssi, at_ms: now_ms, payload: payload.to_vec() };
        match self.store.append(&punch) {
            Ok(()) => {}
            Err(StoreError::Full) => return Push::Full,
            Err(StoreError::Failed(e)) => {
                log::error!("punch not saved, so not acked: {e}");
                return Push::StoreError;
            }
        }
        self.next_seq += 1;
        self.punches.push(punch);
        Push::Queued(seq)
    }

    /// The oldest `max` unconfirmed punches, for the next sync.
    pub fn pending(&self, max: usize, now_ms: u64) -> Vec<QueuedPunch> {
        (0..self.punches.len().min(max))
            .filter_map(|i| self.punches.get(i))
            .map(|p| QueuedPunch { seq: p.seq, src: p.src, rssi: p.rssi, age_ms: now_ms.saturating_sub(p.at_ms), hex: to_hex(p.payload) })
            .collect()
    }

    /// The server stored these: delete them (remembering their payloads).
    pub fn confirm(&mut self, seqs: &[u64]) {
        let mut done_seqs = Vec::new();
        for p in (0..self.punches.len()).filter_map(|i| self.punches.get(i)).filter(|p| seqs.contains(&p.seq)) {
            done_seqs.push(p.seq);
            self.recent.push(p.payload.to_vec());
        }
        if done_seqs.is_empty() {
            return;
        }
        self.punches.retain(&mut |p| !done_seqs.contains(&p.seq));
        let excess = self.recent.len().saturating_sub(RECENT);
        self.recent.drain(..excess);
        // Forgotten in memory even if the store fails: the server has them,
        // and a reload at worst sends them again (stored once by seq).
        if let Err(e) = self.store.confirm(&done_seqs) {
            log::warn!("confirmed punches not marked in the store: {e:?}");
        }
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

    #[test]
    fn a_store_without_room_means_full_not_an_error() {
        let mut q = PunchQueue::new(NoRoomStore, 10);
        assert_eq!(q.push(10, None, &[1, 1], 0), Push::Full);
    }

    /// A list that records what the queue does to it (the ESP32 passes a Vec
    /// allocated in PSRAM).
    #[derive(Default)]
    struct SpyList {
        inner: Vec<StoredPunch>,
        pushed: usize,
        retains: usize,
    }
    impl PunchList for SpyList {
        fn len(&self) -> usize {
            self.inner.len()
        }
        fn get(&self, i: usize) -> Option<PunchRef<'_>> {
            self.inner.get(i).map(PunchRef::from)
        }
        fn push(&mut self, p: StoredPunch) {
            self.pushed += 1;
            self.inner.push(p);
        }
        fn retain(&mut self, keep: &mut dyn FnMut(&PunchRef<'_>) -> bool) {
            self.retains += 1;
            self.inner.retain(|p| keep(&PunchRef::from(p)));
        }
    }

    #[test]
    fn the_queue_keeps_its_punches_in_the_list_it_is_given() {
        let store = MemStore::default();
        let mut q = PunchQueue::with_list(store.clone(), SpyList::default(), 10);
        q.push(10, None, &[1, 1], 0);
        q.push(10, None, &[1, 2], 0);
        q.confirm(&[1]);
        assert_eq!((q.list().pushed, q.list().retains, q.list().inner.len()), (2, 1, 1));
        assert_eq!(q.pending(10, 0)[0].seq, 2);
        // A restart reloads what the store kept into the new list.
        drop(q);
        let q = PunchQueue::with_list(store, SpyList::default(), 10);
        assert_eq!((q.len(), q.list().pushed), (1, 1));
    }

    struct FailingStore;
    impl QueueStore for FailingStore {
        fn load(&mut self) -> Saved {
            Saved::default()
        }
        fn append(&mut self, _: &StoredPunch) -> Result<(), StoreError> {
            Err(StoreError::Failed("disk full".into()))
        }
        fn confirm(&mut self, _: &[u64]) -> Result<(), StoreError> {
            Err(StoreError::Failed("disk full".into()))
        }
    }

    struct NoRoomStore;
    impl QueueStore for NoRoomStore {
        fn load(&mut self) -> Saved {
            Saved::default()
        }
        fn append(&mut self, _: &StoredPunch) -> Result<(), StoreError> {
            Err(StoreError::Full)
        }
        fn confirm(&mut self, _: &[u64]) -> Result<(), StoreError> {
            Ok(())
        }
    }
}
