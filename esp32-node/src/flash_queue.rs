//! The gateway's punch queue: an append-only log (loc_gateway_core::flashlog)
//! in the `punchlog` flash partition. Each acked punch is one small record
//! appended; nothing is rewritten, so the flash isn't worn by every punch.
//!
//! The partition (partitions.csv) sits in the free gap between phy_init and
//! the first app slot, so it fits the 4 MB layout of both boards. The
//! partition table is only written when flashing over USB, never by an
//! update: a unit that was only updated over the air has no such partition.
//! It then refuses every punch (no ack, so the nodes keep them) instead of
//! acking what it can't keep.

use esp_idf_svc::sys::{
    esp_partition_erase_range, esp_partition_find_first, esp_partition_read, esp_partition_subtype_t_ESP_PARTITION_SUBTYPE_ANY,
    esp_partition_t, esp_partition_type_t_ESP_PARTITION_TYPE_DATA, esp_partition_write, ESP_OK,
};
use loc_gateway_core::flashlog::{Flash, FlashLog};
use loc_gateway_core::queue::{QueueStore, Saved, StoreError, StoredPunch};

/// The partition's name in partitions.csv.
const LABEL: &core::ffi::CStr = c"punchlog";
const SECTOR: usize = 4096;

/// Most punches held at once: each unconfirmed one also lives in RAM.
/// Full = the gateway stops acking (the nodes keep their punches) until the
/// server takes some.
pub const CAPACITY: usize = 1000;

pub struct PartitionFlash {
    part: *const esp_partition_t,
}

// The partition table entry is a constant in flash.
unsafe impl Send for PartitionFlash {}

impl PartitionFlash {
    pub fn find() -> Option<Self> {
        let part = unsafe {
            esp_partition_find_first(
                esp_partition_type_t_ESP_PARTITION_TYPE_DATA,
                esp_partition_subtype_t_ESP_PARTITION_SUBTYPE_ANY,
                LABEL.as_ptr(),
            )
        };
        (!part.is_null()).then_some(Self { part })
    }

    fn check(code: i32, what: &str) -> Result<(), String> {
        if code == ESP_OK as i32 {
            Ok(())
        } else {
            Err(format!("{what} failed ({code})"))
        }
    }
}

impl Flash for PartitionFlash {
    fn sector_size(&self) -> usize {
        SECTOR
    }
    fn sectors(&self) -> usize {
        unsafe { (*self.part).size as usize / SECTOR }
    }
    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), String> {
        Self::check(unsafe { esp_partition_read(self.part, offset, buf.as_mut_ptr().cast(), buf.len()) }, "read")
    }
    fn program(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
        Self::check(unsafe { esp_partition_write(self.part, offset, data.as_ptr().cast(), data.len()) }, "write")
    }
    fn erase(&mut self, sector: usize) -> Result<(), String> {
        Self::check(unsafe { esp_partition_erase_range(self.part, sector * SECTOR, SECTOR) }, "erase")
    }
}

/// The queue's store: the flash log, or a store that refuses everything when
/// the partition is missing.
pub enum PunchStore {
    Log(FlashLog<PartitionFlash>),
    Missing,
}

impl PunchStore {
    pub fn open() -> Self {
        match PartitionFlash::find() {
            Some(flash) => {
                log::info!("punch log: {} KB in flash", flash.sectors() * SECTOR / 1024);
                Self::Log(FlashLog::open(flash))
            }
            None => {
                log::error!("no punchlog partition: this unit's flash layout is old — flash it over USB; until then no punch is acked");
                Self::Missing
            }
        }
    }
}

impl QueueStore for PunchStore {
    fn load(&mut self) -> Saved {
        match self {
            Self::Log(l) => l.load(),
            Self::Missing => Saved::default(),
        }
    }
    fn append(&mut self, p: &StoredPunch) -> Result<(), StoreError> {
        match self {
            Self::Log(l) => l.append(p),
            Self::Missing => Err(StoreError::Failed("no punchlog partition (flash layout is old)".into())),
        }
    }
    fn confirm(&mut self, seqs: &[u64]) -> Result<(), StoreError> {
        match self {
            Self::Log(l) => l.confirm(seqs),
            Self::Missing => Ok(()),
        }
    }
}
