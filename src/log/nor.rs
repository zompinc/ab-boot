//! The boot log on NOR flash: records appended to a sector, so a change
//! programs a few bytes instead of erasing a sector.
//!
//! Each of the two sectors starts with a 16-byte header: `SXBL`, a
//! generation number and its complement, then `0xFF`s. 8-byte records
//! follow until the sector fills: the kind, its complement, two arguments,
//! each followed by its complement, then `00 FF`. The complements show a
//! record whose writing was cut off (a power loss), which is ignored. When
//! a sector fills, the state is written to the other sector as a fresh log
//! with the next generation, its header last, and only then is the old
//! sector erased; the valid sector with the higher generation is current.

use super::State;
use super::sealed::{self, Record};
use crate::LogArea;
use crate::Slot;
use embedded_storage::nor_flash::NorFlash;

const MAGIC: [u8; 4] = *b"SXBL";
const HEADER: u32 = 16;
const RECORD: u32 = 8;

const TRY: u8 = 1;
const ATTEMPT: u8 = 2;
const CONFIRM: u8 = 3;

/// The most records a compaction writes: a Confirm, a Try and its
/// attempts.
const MOST_COMPACTED: u32 = 2 + u8::MAX as u32;

impl Record {
    fn encode(self) -> [u8; RECORD as usize] {
        let (kind, a, b) = match self {
            Self::Try(slot, tries) => (TRY, slot.index(), tries),
            Self::Attempt => (ATTEMPT, 0, 0),
            Self::Confirm(slot) => (CONFIRM, slot.index(), 0),
        };
        [kind, !kind, a, !a, b, !b, 0, 0xFF]
    }

    /// The record, or `None` if its writing was cut off or it is unknown.
    fn decode(r: &[u8]) -> Option<Self> {
        if r.chunks(2).any(|pair| pair[0] != !pair[1]) || r[6] != 0 {
            return None;
        }
        match r[0] {
            TRY => Some(Self::Try(Slot::from_index(r[2])?, r[4])),
            ATTEMPT => Some(Self::Attempt),
            CONFIRM => Some(Self::Confirm(Slot::from_index(r[2])?)),
            _ => None,
        }
    }
}

/// The boot log in two sectors of a NOR flash, written in turn.
pub struct NorStore<F> {
    flash: F,
    area: LogArea,
    /// The current sector's index in `area`, if either is valid.
    sector: Option<usize>,
    generation: u32,
    /// Where the next record goes, counted in records.
    next: u32,
}

impl<F: NorFlash> NorStore<F> {
    /// The log in the two sectors of `area`.
    ///
    /// # Panics
    ///
    /// If `area.size` is not a multiple of the flash's erase size, or too
    /// small for a compacted log (2 KiB and a bit).
    pub fn new(flash: F, area: LogArea) -> Self {
        assert!(
            (area.size as usize).is_multiple_of(F::ERASE_SIZE)
                && area.size >= HEADER + MOST_COMPACTED * RECORD,
            "the boot log's sectors are too small or not whole erase sectors"
        );
        Self {
            flash,
            area,
            sector: None,
            generation: 0,
            next: 0,
        }
    }

    /// Records each sector holds after its header.
    fn records(&self) -> u32 {
        (self.area.size - HEADER) / RECORD
    }

    /// Writes `state` to the other sector as a fresh log, then erases the
    /// old one.
    fn compact(&mut self, state: State) -> Result<(), F::Error> {
        let old = self.sector;
        let new = old.map_or(0, |i| 1 - i);
        let at = self.area.at[new];
        self.flash.erase(at, at + self.area.size)?;
        let mut records = [Record::Attempt; MOST_COMPACTED as usize];
        records[0] = Record::Confirm(state.confirmed);
        let mut n = 1;
        if let Some(t) = state.trial {
            records[1] = Record::Try(t.slot, t.tries);
            n = 2 + t.used.min(t.tries) as usize;
        }
        for (k, r) in (0..).zip(&records[..n]) {
            self.flash.write(at + HEADER + k * RECORD, &r.encode())?;
        }
        let generation = self.generation + 1;
        let mut h = [0xFF; HEADER as usize];
        h[..4].copy_from_slice(&MAGIC);
        h[4..8].copy_from_slice(&generation.to_le_bytes());
        h[8..12].copy_from_slice(&(!generation).to_le_bytes());
        // Last: until the header is whole, the old sector stays current.
        self.flash.write(at, &h)?;
        if let Some(i) = old {
            self.flash
                .erase(self.area.at[i], self.area.at[i] + self.area.size)?;
        }
        self.sector = Some(new);
        self.generation = generation;
        #[expect(clippy::cast_possible_truncation, reason = "at most 257")]
        let written = n as u32;
        self.next = written;
        Ok(())
    }
}

impl<F: NorFlash> sealed::Store for NorStore<F>
where
    F::Error: core::fmt::Debug,
{
    type Error = F::Error;
    type Inner = F;

    fn load(&mut self) -> Result<State, F::Error> {
        let mut current: Option<(usize, u32)> = None;
        for (i, &at) in self.area.at.iter().enumerate() {
            let mut h = [0; HEADER as usize];
            self.flash.read(at, &mut h)?;
            let word = |at: usize| u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
            if h[..4] == MAGIC && word(4) == !word(8) && current.is_none_or(|(_, g)| word(4) > g) {
                current = Some((i, word(4)));
            }
        }
        self.sector = current.map(|(i, _)| i);
        self.generation = current.map_or(0, |(_, g)| g);
        self.next = 0;
        let mut state = State::default();
        if let Some((i, _)) = current {
            const CHUNK: u32 = 512;
            let mut chunk = [0; CHUNK as usize];
            let per_chunk = CHUNK / RECORD;
            let records = self.records();
            for first in (0..records).step_by(per_chunk as usize) {
                let n = per_chunk.min(records - first);
                let bytes = &mut chunk[..(n * RECORD) as usize];
                self.flash
                    .read(self.area.at[i] + HEADER + first * RECORD, bytes)?;
                for (k, r) in (first..).zip(bytes.chunks(RECORD as usize)) {
                    if r.iter().all(|&b| b == 0xFF) {
                        continue;
                    }
                    // Past anything written, even a record cut off half way:
                    // its bytes cannot be written again without an erase.
                    self.next = k + 1;
                    if let Some(record) = Record::decode(r) {
                        state.apply(record);
                    }
                }
            }
        }
        Ok(state)
    }

    fn append(&mut self, record: Record, after: State) -> Result<(), F::Error> {
        match self.sector {
            Some(i) if self.next < self.records() => {
                let at = self.area.at[i] + HEADER + self.next * RECORD;
                self.next += 1;
                self.flash.write(at, &record.encode())
            }
            _ => self.compact(after),
        }
    }

    fn reset(&mut self) -> Result<(), F::Error> {
        // The current sector last: the other may hold an older state (a
        // compaction cut off before its erase), which must not outlive it.
        let current = self.sector.unwrap_or(1);
        for i in [1 - current, current] {
            let at = self.area.at[i];
            self.flash.erase(at, at + self.area.size)?;
        }
        self.sector = None;
        self.generation = 0;
        self.next = 0;
        Ok(())
    }

    fn inner(&mut self) -> &mut F {
        &mut self.flash
    }

    fn into_inner(self) -> F {
        self.flash
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{BootLog, Trial};
    use crate::mock::{Flash, LAYOUT, PowerCut};

    const LOG: [u32; 2] = LAYOUT.log.at;
    const RECORDS: u32 = (LAYOUT.log.size - HEADER) / RECORD;

    type Log = BootLog<NorStore<Flash>>;

    fn open(flash: Flash) -> Log {
        BootLog::open(NorStore::new(flash, LAYOUT.log)).unwrap()
    }

    fn reopen(log: Log) -> Log {
        open(log.into_inner())
    }

    #[test]
    fn empty_log_boots_a() {
        let mut log = open(Flash::new());
        assert_eq!(log.state(), State::default());
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
        // Writes nothing.
        assert_eq!(log.into_inner().writes, 0);
    }

    #[test]
    fn trial_runs_out_and_falls_back() {
        let mut log = open(Flash::new());
        log.try_slot(Slot::B, 3).unwrap();
        for _ in 0..3 {
            log = reopen(log);
            assert_eq!(log.begin_boot().unwrap(), Slot::B);
        }
        log = reopen(log);
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
        log = reopen(log);
        assert_eq!(log.state(), State::default());
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
    }

    #[test]
    fn confirmed_trial_sticks() {
        let mut log = open(Flash::new());
        log.try_slot(Slot::B, 3).unwrap();
        log.begin_boot().unwrap();
        assert!(log.confirm(Slot::B).unwrap());
        log = reopen(log);
        assert!(!log.confirm(Slot::B).unwrap());
        for _ in 0..5 {
            assert_eq!(log.begin_boot().unwrap(), Slot::B);
        }
        assert_eq!(log.state().trial, None);
    }

    #[test]
    fn failed_trial_slot_ends_the_trial() {
        let mut log = open(Flash::new());
        log.try_slot(Slot::B, 3).unwrap();
        assert_eq!(log.begin_boot().unwrap(), Slot::B);
        log.boot_failed(Slot::B).unwrap();
        log = reopen(log);
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
        // A failing confirmed slot changes nothing.
        log.boot_failed(Slot::A).unwrap();
        assert_eq!(reopen(log).state(), State::default());
    }

    #[test]
    fn survives_many_updates_across_both_sectors() {
        let mut log = open(Flash::new());
        let mut slot = Slot::A;
        for _ in 0..1000 {
            slot = slot.other();
            log.try_slot(slot, 2).unwrap();
            log = reopen(log);
            assert_eq!(log.begin_boot().unwrap(), slot);
            log.confirm(slot).unwrap();
        }
        log.try_slot(slot.other(), 4).unwrap();
        log.begin_boot().unwrap();
        log = reopen(log);
        assert_eq!(
            log.state(),
            State {
                confirmed: slot,
                trial: Some(Trial {
                    slot: slot.other(),
                    tries: 4,
                    used: 1
                })
            }
        );
        // Each compaction erases each sector once at most.
        let flash = log.into_inner();
        assert!(flash.erases < 2 * 3000 / RECORDS as usize + 4);
    }

    #[test]
    fn cut_off_record_is_ignored() {
        let mut log = open(Flash::new());
        log.try_slot(Slot::B, 3).unwrap();
        let mut flash = log.into_inner();
        // An Attempt whose writing stopped after its first two bytes.
        let at = LOG[0] + HEADER + 2 * RECORD;
        flash.fill(at, &Record::Attempt.encode()[..2]);
        log = open(flash);
        assert_eq!(log.state().trial.unwrap().used, 0);
        log.begin_boot().unwrap();
        assert_eq!(reopen(log).state().trial.unwrap().used, 1);
    }

    #[test]
    fn cut_off_compaction_keeps_the_old_sector() {
        let mut log = open(Flash::new());
        log.try_slot(Slot::B, 3).unwrap();
        log.begin_boot().unwrap();
        let mut flash = log.into_inner();
        // A compaction into sector 1 that stopped before its header was
        // whole: records written, header magic only.
        flash.fill(LOG[1] + HEADER, &Record::Confirm(Slot::B).encode());
        flash.fill(LOG[1], &MAGIC);
        log = open(flash);
        assert_eq!(log.state().confirmed, Slot::A);
        assert_eq!(log.state().trial.unwrap().used, 1);
    }

    #[test]
    fn power_loss_anywhere_leaves_the_state_before_or_after() {
        use crate::log::power_loss::{Op, at_every_point};
        // Nearly fills the first sector, so the scenario compacts.
        let prefix: alloc::vec::Vec<_> = (0..RECORDS - 6)
            .map(|i| Op::Confirm(if i % 2 == 0 { Slot::B } else { Slot::A }))
            .collect();
        let cuts = at_every_point(Flash::new, |f| NorStore::new(f, LAYOUT.log), &prefix);
        // About 110 without the compaction.
        assert!(cuts > 150, "{cuts}");
    }

    #[test]
    fn reset_cut_off_after_a_cut_off_compaction_keeps_the_current_state() {
        // Fill sector 0, compact into sector 1, fill that, and compact
        // back into sector 0, keeping sector 1 as a compaction cut off
        // before its erase leaves it: valid, with the older state.
        let mut log = open(Flash::new());
        for i in 0..2 * RECORDS - 1 {
            log.confirm(if i % 2 == 0 { Slot::B } else { Slot::A })
                .unwrap();
        }
        log.try_slot(Slot::B, 3).unwrap();
        let stale = log.storage().bytes(LOG[1], LAYOUT.log.size);
        log.begin_boot().unwrap();
        let current = log.state();
        let mut flash = log.into_inner();
        flash.fill(LOG[1], &stale);
        log = open(flash);
        assert_eq!(log.state(), current);
        // A reset whose power goes after its first erase.
        log.storage().cut_after(Some(2));
        assert!(log.reset().is_err());
        let mut flash = log.into_inner();
        flash.cut_after(None);
        let after = open(flash).state();
        assert!(after == current || after == State::default(), "{after:?}");
    }

    #[test]
    fn reset_empties_it() {
        let mut log = open(Flash::new());
        log.try_slot(Slot::B, 3).unwrap();
        log.confirm(Slot::B).unwrap();
        log.reset().unwrap();
        assert_eq!(reopen(log).state(), State::default());
    }
}
