//! The gateway's punch queue lives in PSRAM, like the nodes' (psram.rs): fast,
//! no flash wear, and a backlog doesn't take the scarce internal RAM.
//!
//! PSRAM loses its contents when power drops: punches the gateway has acked
//! but the server hasn't confirmed yet are gone after a power cut, brownout
//! or crash (the nodes already deleted theirs when the ack arrived). That is
//! a decision, recorded in docs/devices/esp32-s3/setup-and-gateway.md.

use loc_gateway_core::queue::{PunchList, QueueStore, Saved, StoreError, StoredPunch};

use crate::psram::PsramAllocator;

/// Most punches held at once. Each is a 56-byte entry in PSRAM plus its
/// frame (~25 bytes) in internal RAM. Full = the gateway stops acking (the
/// nodes keep their punches) until the server takes some.
pub const CAPACITY: usize = 2000;

/// The unconfirmed punches, in PSRAM.
pub struct PsramPunches(Vec<StoredPunch, PsramAllocator>);

impl PsramPunches {
    pub fn new() -> Self {
        Self(Vec::new_in(PsramAllocator))
    }
}

impl PunchList for PsramPunches {
    fn as_slice(&self) -> &[StoredPunch] {
        &self.0
    }
    fn push(&mut self, punch: StoredPunch) {
        self.0.push(punch);
    }
    fn retain(&mut self, keep: &mut dyn FnMut(&StoredPunch) -> bool) {
        self.0.retain(|p| keep(p));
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
