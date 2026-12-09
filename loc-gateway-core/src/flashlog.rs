//! The punch queue as an append-only log in flash (the ESP32's `punchlog`
//! partition), instead of rewriting a blob on every punch.
//!
//! Layout: the area is a ring of erase sectors. A sector starts with a
//! header (`MAGIC`, then a counter that rises with every sector opened) and
//! then holds records back to back:
//!
//! `[len u8][done u8][seq u32][src u16][rssi i16][payload: len bytes][crc16]`
//!
//! - A record is valid when `len` is 1..=254 and the crc (over everything but
//!   `done`) matches. The crc is written with the rest in one go, so a write
//!   cut by a power loss never matches: the record is skipped, and the rest
//!   of its sector is left alone (appending resumes in the next sector).
//! - `done` is 0xFF until the server confirms the punch; confirming clears it
//!   to 0x00 — a single-byte write, no erase. Confirmed records stay until
//!   their sector is reused, which is how a node's resend of an old punch is
//!   still recognised.
//! - Room is made by erasing the *oldest* sector, only when it holds no
//!   unconfirmed punch; otherwise the log is full and the gateway doesn't ack.
//!
//! Each sector is erased once per ~150 punches and the ring spreads that over
//! all sectors, so the flash's ~100,000 erase cycles per sector last for
//! millions of punches.

use std::collections::BTreeMap;

use crate::queue::{QueueStore, Saved, StoreError, StoredPunch};

/// Raw flash as the log needs it: bits can only be cleared by `program`
/// (1 → 0); `erase` sets a whole sector back to 0xFF.
pub trait Flash {
    fn sector_size(&self) -> usize;
    fn sectors(&self) -> usize;
    fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), String>;
    fn program(&mut self, offset: usize, data: &[u8]) -> Result<(), String>;
    fn erase(&mut self, sector: usize) -> Result<(), String>;
}

const MAGIC: u32 = 0x4C4F_4331; // "LOC1"
const HEADER: usize = 8;
const RECORD_OVERHEAD: usize = 12;
const MAX_PAYLOAD: usize = 254;
const NO_RSSI: i16 = i16::MIN;
const RECENT: usize = 64;

pub struct FlashLog<F: Flash> {
    flash: F,
    /// Unconfirmed punches: seq → absolute offset of their record.
    pending: BTreeMap<u64, usize>,
    /// The sector being appended to and where its next record goes; None
    /// when the next append has to open a sector.
    head: Option<(usize, usize)>,
    newest: Option<(usize, u32)>,
    loaded: Option<Saved>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTOR: usize = 4096;

    /// Flash that follows the real rules and can lose power mid-write.
    #[derive(Clone)]
    struct SimFlash(std::rc::Rc<std::cell::RefCell<Sim>>);
    struct Sim {
        bytes: Vec<u8>,
        erases: Vec<u32>,
        /// Programs only this many more bytes, then "loses power".
        budget: Option<usize>,
    }

    impl SimFlash {
        fn new(sectors: usize) -> Self {
            Self(std::rc::Rc::new(std::cell::RefCell::new(Sim { bytes: vec![0xFF; sectors * SECTOR], erases: vec![0; sectors], budget: None })))
        }
        fn cut_power_after(&self, bytes: usize) {
            self.0.borrow_mut().budget = Some(bytes);
        }
        fn power_back(&self) {
            self.0.borrow_mut().budget = None;
        }
        fn erases(&self) -> Vec<u32> {
            self.0.borrow().erases.clone()
        }
    }

    impl Flash for SimFlash {
        fn sector_size(&self) -> usize {
            SECTOR
        }
        fn sectors(&self) -> usize {
            self.0.borrow().erases.len()
        }
        fn read(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), String> {
            buf.copy_from_slice(&self.0.borrow().bytes[offset..offset + buf.len()]);
            Ok(())
        }
        fn program(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
            let mut s = self.0.borrow_mut();
            for (i, b) in data.iter().enumerate() {
                if let Some(left) = s.budget.as_mut() {
                    if *left == 0 {
                        return Err("power lost".into());
                    }
                    *left -= 1;
                }
                // The real rule: a program can only clear bits.
                s.bytes[offset + i] &= *b;
            }
            Ok(())
        }
        fn erase(&mut self, sector: usize) -> Result<(), String> {
            let mut s = self.0.borrow_mut();
            if s.budget == Some(0) {
                return Err("power lost".into());
            }
            s.bytes[sector * SECTOR..(sector + 1) * SECTOR].fill(0xFF);
            s.erases[sector] += 1;
            Ok(())
        }
    }

    fn punch(seq: u64, len: usize) -> StoredPunch {
        StoredPunch { seq, src: 10, rssi: Some(-90), at_ms: 0, payload: (0..len).map(|i| (seq as usize + i) as u8 | 1).collect() }
    }

    fn open(flash: &SimFlash) -> (FlashLog<SimFlash>, Saved) {
        let mut log = FlashLog::open(flash.clone());
        let saved = log.load();
        (log, saved)
    }

    #[test]
    fn appended_punches_survive_a_restart() {
        let flash = SimFlash::new(4);
        let (mut log, saved) = open(&flash);
        assert_eq!((saved.next_seq, saved.punches.len()), (1, 0));
        for seq in 1..=3 {
            log.append(&punch(seq, 15)).unwrap();
        }
        let (_, saved) = open(&flash);
        assert_eq!(saved.next_seq, 4);
        assert_eq!(saved.punches.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(saved.punches[1], StoredPunch { at_ms: 0, ..punch(2, 15) });
    }

    #[test]
    fn a_punch_without_a_signal_reading_keeps_none() {
        let flash = SimFlash::new(4);
        let (mut log, _) = open(&flash);
        log.append(&StoredPunch { rssi: None, ..punch(1, 15) }).unwrap();
        assert_eq!(open(&flash).1.punches[0].rssi, None);
    }

    #[test]
    fn confirmed_punches_are_not_pending_but_are_remembered() {
        let flash = SimFlash::new(4);
        let (mut log, _) = open(&flash);
        for seq in 1..=3 {
            log.append(&punch(seq, 15)).unwrap();
        }
        log.confirm(&[1, 3]).unwrap();
        let (_, saved) = open(&flash);
        assert_eq!(saved.punches.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![2]);
        assert_eq!(saved.recent, vec![punch(1, 15).payload, punch(3, 15).payload]);
        assert_eq!(saved.next_seq, 4, "keeps counting after everything is confirmed");
    }

    #[test]
    fn long_punches_fit_and_a_too_long_one_is_refused() {
        let flash = SimFlash::new(4);
        let (mut log, _) = open(&flash);
        log.append(&punch(1, 254)).unwrap();
        assert!(matches!(log.append(&punch(2, 255)), Err(StoreError::Failed(_))));
        assert!(matches!(log.append(&punch(3, 0)), Err(StoreError::Failed(_))));
        assert_eq!(open(&flash).1.punches.len(), 1);
    }

    #[test]
    fn the_log_wraps_and_keeps_going_while_punches_are_confirmed() {
        let flash = SimFlash::new(4);
        let (mut log, _) = open(&flash);
        for seq in 1..=2000u64 {
            log.append(&punch(seq, 15)).unwrap();
            log.confirm(&[seq]).unwrap();
        }
        let (_, saved) = open(&flash);
        assert_eq!((saved.next_seq, saved.punches.len()), (2001, 0));
        assert_eq!(saved.recent.len(), 64);
        assert_eq!(saved.recent.last(), Some(&punch(2000, 15).payload));
    }

    #[test]
    fn full_when_the_oldest_sector_still_holds_an_unconfirmed_punch() {
        let flash = SimFlash::new(3);
        let (mut log, _) = open(&flash);
        let mut seq = 0u64;
        let full_at = loop {
            seq += 1;
            match log.append(&punch(seq, 15)) {
                Ok(()) => {}
                Err(StoreError::Full) => break seq,
                Err(e) => panic!("{e:?}"),
            }
            assert!(seq < 10_000);
        };
        assert!(full_at > 300, "three sectors hold hundreds of punches: {full_at}");
        let (mut log, saved) = open(&flash);
        assert_eq!(saved.punches.len() as u64, full_at - 1, "nothing was lost or dropped to make room");
        // The server confirms the oldest: room again.
        log.confirm(&(1..=200).collect::<Vec<_>>()).unwrap();
        log.append(&punch(full_at, 15)).unwrap();
    }

    #[test]
    fn a_power_cut_at_any_byte_of_an_append_loses_nothing_that_was_saved() {
        // The record is 27 bytes; cut after each byte of it (and of the header
        // that a fresh sector needs first).
        for cut in 0..40 {
            let flash = SimFlash::new(4);
            let (mut log, _) = open(&flash);
            for seq in 1..=3 {
                log.append(&punch(seq, 15)).unwrap();
            }
            flash.cut_power_after(cut);
            let acked = log.append(&punch(4, 15)).is_ok();
            flash.power_back();
            let (mut log, saved) = open(&flash);
            let seqs: Vec<u64> = saved.punches.iter().map(|p| p.seq).collect();
            assert_eq!(&seqs[..3], &[1, 2, 3], "cut {cut}");
            if acked {
                assert_eq!(seqs, vec![1, 2, 3, 4], "an acked punch is there, cut {cut}");
            } else {
                assert!(seqs == vec![1, 2, 3] || seqs == vec![1, 2, 3, 4], "cut {cut}: {seqs:?}");
            }
            // And the log is usable afterwards, with seqs that keep rising.
            let next = saved.next_seq;
            log.append(&punch(next, 15)).unwrap();
            let (_, saved) = open(&flash);
            assert_eq!(saved.punches.last().unwrap().seq, next, "cut {cut}");
        }
    }

    #[test]
    fn a_power_cut_while_a_sector_is_reused_loses_nothing_unconfirmed() {
        // `extra` unconfirmed appends after the wrap put the final, cut append
        // at different places in the ring, including right at a sector change.
        for extra in (100..=160u64).step_by(5) {
            for cut in 0..45 {
                let flash = SimFlash::new(3);
                let (mut log, _) = open(&flash);
                // Fill and confirm until every sector has been reused once.
                let mut seq = 0u64;
                while flash.erases().iter().sum::<u32>() < 3 {
                    seq += 1;
                    log.append(&punch(seq, 15)).unwrap();
                    log.confirm(&[seq]).unwrap();
                    assert!(seq < 10_000, "no wrap");
                }
                for s in seq + 1..seq + 1 + extra {
                    log.append(&punch(s, 15)).unwrap();
                }
                let last_good = seq + extra;
                flash.cut_power_after(cut);
                let _ = log.append(&punch(last_good + 1, 15));
                flash.power_back();
                let (mut log, saved) = open(&flash);
                let seqs: Vec<u64> = saved.punches.iter().map(|p| p.seq).collect();
                assert!(seqs.windows(2).all(|w| w[0] < w[1]), "extra {extra} cut {cut}: {seqs:?}");
                assert_eq!(seqs.iter().filter(|&&q| q > seq && q <= last_good).count() as u64, extra, "extra {extra} cut {cut}");
                assert!(saved.next_seq > last_good, "extra {extra} cut {cut}");
                log.append(&punch(saved.next_seq, 15)).unwrap();
            }
        }
    }

    #[test]
    fn a_corrupt_record_is_skipped_and_the_log_goes_on() {
        let flash = SimFlash::new(4);
        let (mut log, _) = open(&flash);
        for seq in 1..=3 {
            log.append(&punch(seq, 15)).unwrap();
        }
        // Flip a payload bit of record 2 (offset: header 8 + one 27-byte record + 12).
        flash.0.borrow_mut().bytes[HEADER + 27 + 14] &= !0x01;
        let (mut log, saved) = open(&flash);
        assert_eq!(saved.punches.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![1], "the rest of that sector can't be trusted");
        assert_eq!(saved.next_seq, 2);
        log.append(&punch(2, 15)).unwrap();
        assert_eq!(open(&flash).1.punches.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn stray_bits_after_the_last_record_are_never_appended_over() {
        // A write cut short in the middle of a page can leave later bytes
        // programmed while the length byte is still erased.
        let flash = SimFlash::new(4);
        let (mut log, _) = open(&flash);
        log.append(&punch(1, 15)).unwrap();
        flash.0.borrow_mut().bytes[HEADER + 27 + 5] = 0x00;
        let (mut log, saved) = open(&flash);
        assert_eq!(saved.punches.len(), 1);
        log.append(&punch(2, 15)).unwrap();
        // It went to the next sector, so the stray byte can't corrupt it.
        let (_, saved) = open(&flash);
        assert_eq!(saved.punches.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(saved.punches[1], StoredPunch { at_ms: 0, ..punch(2, 15) });
    }

    #[test]
    fn wear_is_spread_evenly_and_slow() {
        let flash = SimFlash::new(14);
        let (mut log, _) = open(&flash);
        for seq in 1..=50_000u64 {
            log.append(&punch(seq, 15)).unwrap();
            log.confirm(&[seq]).unwrap();
        }
        let erases = flash.erases();
        let (min, max) = (erases.iter().min().unwrap(), erases.iter().max().unwrap());
        assert!(max - min <= 1, "{erases:?}");
        assert!(*max < 50_000 / 140 / 14 + 3, "about one erase per ~150 punches: {erases:?}");
    }

    #[test]
    fn works_through_the_punch_queue() {
        use crate::queue::{Push, PunchQueue};
        let flash = SimFlash::new(4);
        let mut q = PunchQueue::new(FlashLog::open(flash.clone()), 1000);
        assert_eq!(q.push(10, Some(-90), &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11], 0), Push::Queued(1));
        assert_eq!(q.push(10, None, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12], 0), Push::Queued(2));
        q.confirm(&[1]);
        drop(q);
        let mut q = PunchQueue::new(FlashLog::open(flash), 1000);
        assert_eq!(q.len(), 1);
        assert_eq!(q.push(10, None, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11], 0), Push::Duplicate, "a resend of a confirmed punch");
        assert_eq!(q.push(10, None, &[9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9], 0), Push::Queued(3));
    }
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn encode(p: &StoredPunch) -> Vec<u8> {
    let mut r = vec![p.payload.len() as u8, 0xFF];
    r.extend_from_slice(&(p.seq as u32).to_be_bytes());
    r.extend_from_slice(&p.src.to_be_bytes());
    r.extend_from_slice(&p.rssi.unwrap_or(NO_RSSI).to_be_bytes());
    r.extend_from_slice(&p.payload);
    let crc = crc16(&[&r[..1], &r[2..]].concat());
    r.extend_from_slice(&crc.to_be_bytes());
    r
}

/// A record read back from a sector.
struct Record {
    punch: StoredPunch,
    done: bool,
    offset: usize,
}

/// One sector's records, and whether appending can continue after them.
struct Scanned {
    records: Vec<Record>,
    /// Where the next record would go, when the rest of the sector is still
    /// erased; None when it is full or something unreadable is in it.
    end: Option<usize>,
}

impl<F: Flash> FlashLog<F> {
    /// Reads the whole log back. Call `load()` for what it found.
    pub fn open(mut flash: F) -> Self {
        let size = flash.sector_size();
        let mut headers: Vec<Option<u32>> = Vec::new();
        let mut scans: Vec<Option<Scanned>> = Vec::new();
        for sector in 0..flash.sectors() {
            let mut buf = vec![0u8; size];
            if flash.read(sector * size, &mut buf).is_err() {
                headers.push(None);
                scans.push(None);
                continue;
            }
            let valid = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) == MAGIC;
            headers.push(valid.then(|| u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]])));
            scans.push(valid.then(|| Self::scan(&buf, sector * size)));
        }
        let newest = headers.iter().enumerate().filter_map(|(i, h)| h.map(|s| (i, s))).max_by_key(|&(_, s)| s);
        let head = newest.and_then(|(i, _)| scans[i].as_ref().and_then(|s| s.end).map(|off| (i, off)));
        let mut pending = BTreeMap::new();
        let mut all: Vec<(u64, bool, StoredPunch)> = Vec::new();
        for (i, sc) in scans.into_iter().enumerate() {
            for r in sc.into_iter().flat_map(|s| s.records) {
                if !r.done {
                    pending.insert(r.punch.seq, i * size + r.offset);
                }
                all.push((r.punch.seq, r.done, r.punch));
            }
        }
        all.sort_by_key(|(seq, ..)| *seq);
        let next_seq = all.last().map_or(1, |(seq, ..)| seq + 1);
        let recent: Vec<Vec<u8>> = all.iter().filter(|(_, done, _)| *done).map(|(.., p)| p.payload.clone()).collect();
        let recent = recent[recent.len().saturating_sub(RECENT)..].to_vec();
        let punches = all.into_iter().filter(|(_, done, _)| !*done).map(|(.., p)| p).collect();
        Self { flash, pending, head, newest, loaded: Some(Saved { next_seq, punches, recent }) }
    }

    fn scan(buf: &[u8], _base: usize) -> Scanned {
        let size = buf.len();
        let mut records = Vec::new();
        let mut off = HEADER;
        loop {
            if off + 2 > size {
                return Scanned { records, end: None };
            }
            let len = buf[off] as usize;
            if len == 0xFF {
                // The end — if everything after it is still erased. A write cut
                // short can leave bits behind that appending would corrupt.
                let clean = buf[off..].iter().all(|&b| b == 0xFF);
                return Scanned { records, end: clean.then_some(off) };
            }
            let end = off + RECORD_OVERHEAD + len;
            if len == 0 || end > size {
                return Scanned { records, end: None };
            }
            let rec = &buf[off..end];
            let crc = u16::from_be_bytes([rec[rec.len() - 2], rec[rec.len() - 1]]);
            if crc != crc16(&[&rec[..1], &rec[2..rec.len() - 2]].concat()) {
                return Scanned { records, end: None };
            }
            let rssi = i16::from_be_bytes([rec[8], rec[9]]);
            records.push(Record {
                punch: StoredPunch {
                    seq: u32::from_be_bytes([rec[2], rec[3], rec[4], rec[5]]) as u64,
                    src: u16::from_be_bytes([rec[6], rec[7]]),
                    rssi: (rssi != NO_RSSI).then_some(rssi),
                    at_ms: 0,
                    payload: rec[10..10 + len].to_vec(),
                },
                done: rec[1] != 0xFF,
                offset: off,
            });
            off = end;
        }
    }

    /// Opens the next sector of the ring for appending: the oldest one, which
    /// must hold nothing unconfirmed.
    fn open_next(&mut self) -> Result<(), StoreError> {
        let size = self.flash.sector_size();
        let n = self.flash.sectors();
        let idx = self.newest.map_or(0, |(i, _)| (i + 1) % n);
        let counter = self.newest.map_or(1, |(_, s)| s.wrapping_add(1));
        if self.pending.values().any(|off| off / size == idx) {
            return Err(StoreError::Full);
        }
        let failed = |e: String| StoreError::Failed(format!("flash: {e}"));
        let mut buf = vec![0u8; size];
        self.flash.read(idx * size, &mut buf).map_err(failed)?;
        if buf.iter().any(|&b| b != 0xFF) {
            self.flash.erase(idx).map_err(failed)?;
        }
        // Counter first, the marker last: a sector is only a log sector once
        // its header is whole.
        self.flash.program(idx * size + 4, &counter.to_be_bytes()).map_err(failed)?;
        self.flash.program(idx * size, &MAGIC.to_be_bytes()).map_err(failed)?;
        self.newest = Some((idx, counter));
        self.head = Some((idx, HEADER));
        Ok(())
    }
}

impl<F: Flash> QueueStore for FlashLog<F> {
    fn load(&mut self) -> Saved {
        self.loaded.take().unwrap_or_default()
    }

    fn append(&mut self, p: &StoredPunch) -> Result<(), StoreError> {
        if p.payload.is_empty() || p.payload.len() > MAX_PAYLOAD {
            return Err(StoreError::Failed(format!("a {}-byte punch doesn't fit a log record", p.payload.len())));
        }
        let record = encode(p);
        let size = self.flash.sector_size();
        if !matches!(self.head, Some((_, off)) if off + record.len() <= size) {
            self.open_next()?;
        }
        let (sector, off) = self.head.expect("a sector is open");
        let at = sector * size + off;
        if let Err(e) = self.flash.program(at, &record) {
            // Whatever got written stays; appending moves on to a fresh sector.
            self.head = None;
            return Err(StoreError::Failed(format!("flash: {e}")));
        }
        self.pending.insert(p.seq, at);
        self.head = Some((sector, off + record.len()));
        Ok(())
    }

    fn confirm(&mut self, seqs: &[u64]) -> Result<(), StoreError> {
        let mut failed = None;
        for seq in seqs {
            let Some(&at) = self.pending.get(seq) else { continue };
            match self.flash.program(at + 1, &[0x00]) {
                Ok(()) => {
                    self.pending.remove(seq);
                }
                Err(e) => failed = Some(e),
            }
        }
        failed.map_or(Ok(()), |e| Err(StoreError::Failed(format!("flash: {e}"))))
    }
}
