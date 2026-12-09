//! The gateway's punch queue lives in PSRAM, like the nodes' (psram.rs): fast,
//! no flash wear, and a backlog takes none of the scarce internal RAM — the
//! entries and the frame bytes of each punch are both allocated there.
//!
//! PSRAM loses its contents when power drops: punches the gateway has acked
//! but the server hasn't confirmed yet are gone after a power cut, brownout
//! or crash (the nodes already deleted theirs when the ack arrived). That is
//! a decision, recorded in docs/devices/esp32-s3/setup-and-gateway.md.

use loc_gateway_core::queue::{PunchList, PunchRef, QueueStore, Saved, StoreError, StoredPunch};

use crate::psram::PsramAllocator;

/// Most punches held at once. Each is a ~32-byte entry plus its frame
/// (~25 bytes), both in PSRAM: a full queue takes ~120 KB of the 2 MB and no
/// internal RAM. Full = the gateway stops acking (the nodes keep their
/// punches) until the server takes some.
pub const CAPACITY: usize = 2000;

const NO_RSSI: i16 = i16::MIN;

struct Entry {
    seq: u64,
    src: u16,
    rssi: i16,
    at_ms: u64,
    /// The frame as it came over the air.
    frame: Vec<u8, PsramAllocator>,
}

impl Entry {
    fn view(&self) -> PunchRef<'_> {
        PunchRef { seq: self.seq, src: self.src, rssi: (self.rssi != NO_RSSI).then_some(self.rssi), at_ms: self.at_ms, payload: &self.frame }
    }
}

/// The unconfirmed punches: the entries and their frame bytes, in PSRAM.
pub struct PsramPunches(Vec<Entry, PsramAllocator>);

impl PsramPunches {
    pub fn new() -> Self {
        Self(Vec::new_in(PsramAllocator))
    }
}

impl PunchList for PsramPunches {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn get(&self, i: usize) -> Option<PunchRef<'_>> {
        self.0.get(i).map(Entry::view)
    }
    fn push(&mut self, punch: StoredPunch) {
        let mut frame = Vec::with_capacity_in(punch.payload.len(), PsramAllocator);
        frame.extend_from_slice(&punch.payload);
        self.0.push(Entry { seq: punch.seq, src: punch.src, rssi: punch.rssi.unwrap_or(NO_RSSI), at_ms: punch.at_ms, frame });
    }
    fn retain(&mut self, keep: &mut dyn FnMut(&PunchRef<'_>) -> bool) {
        self.0.retain(|e| keep(&e.view()));
    }
}

/// Nothing is written anywhere: the queue starts empty at every start.
pub struct NoStore;

impl QueueStore for NoStore {
    fn load(&mut self) -> Saved {
        Saved::default()
    }
    fn append(&mut self, _: &StoredPunch) -> Result<(), StoreError> {
        Ok(())
    }
    fn confirm(&mut self, _: &[u64]) -> Result<(), StoreError> {
        Ok(())
    }
}
