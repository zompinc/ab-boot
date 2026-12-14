//! The boot log: which slot boots, kept as records appended to a flash
//! sector, so a change programs a few bytes instead of erasing a sector.
//!
//! Three records make the state ([`State`]):
//!
//! - **Try** a slot `n` times: written after an update, once the new slot
//!   checks out ([`BootLog::try_slot`]).
//! - **Attempt**: boot-select is starting the slot on trial
//!   ([`BootLog::begin_boot`]). After `n` attempts with no confirmation, it
//!   goes back to the confirmed slot.
//! - **Confirm** a slot: it works; boot it from now on
//!   ([`BootLog::confirm`]).
//!
//! An empty log (both sectors erased, as after writing a whole image)
//! means slot A, confirmed.
//!
//! Each of the two sectors starts with a 16-byte header: `SXBL`, a
//! generation number and its complement, then `0xFF`s. 8-byte records
//! follow until the sector fills: the kind, its complement, two arguments,
//! each followed by its complement, then `00 FF`. The complements show a
//! record whose writing was cut off (a power loss), which is ignored. When
//! a sector fills, the state is written to the other sector as a fresh log
//! with the next generation, its header last, and only then is the old
//! sector erased; the valid sector with the higher generation is current.

use crate::{LogArea, Slot};
use embedded_storage::nor_flash::NorFlash;

const MAGIC: [u8; 4] = *b"SXBL";
const HEADER: u32 = 16;
const RECORD: u32 = 8;

const TRY: u8 = 1;
const ATTEMPT: u8 = 2;
const CONFIRM: u8 = 3;

/// A slot on trial after an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trial {
    /// The new slot.
    pub slot: Slot,
    /// How many boots it gets to confirm itself.
    pub tries: u8,
    /// How many it has had.
    pub used: u8,
}

/// Which slot boots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// The slot known to work.
    pub confirmed: Slot,
    /// A new slot being tried, if any.
    pub trial: Option<Trial>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            confirmed: Slot::A,
            trial: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    Try(Slot, u8),
    Attempt,
    Confirm(Slot),
}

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

impl State {
    fn apply(&mut self, record: Record) {
        match record {
            Record::Try(slot, tries) => {
                self.trial = Some(Trial {
                    slot,
                    tries,
                    used: 0,
                });
            }
            Record::Attempt => {
                if let Some(t) = &mut self.trial {
                    t.used = t.used.saturating_add(1);
                }
            }
            Record::Confirm(slot) => {
                self.confirmed = slot;
                self.trial = None;
            }
        }
    }
}

/// The boot log on a flash.
pub struct BootLog<F> {
    flash: F,
    area: LogArea,
    /// The current sector's index in `area`, if either is valid.
    sector: Option<usize>,
    generation: u32,
    /// Where the next record goes, counted in records.
    next: u32,
    state: State,
}

impl<F: NorFlash> BootLog<F> {
    /// Reads the log from the two sectors of `area`.
    ///
    /// # Errors
    ///
    /// If the flash fails.
    pub fn open(mut flash: F, area: LogArea) -> Result<Self, F::Error> {
        let mut current: Option<(usize, u32)> = None;
        for (i, &at) in area.at.iter().enumerate() {
            let mut h = [0; HEADER as usize];
            flash.read(at, &mut h)?;
            let word = |at: usize| u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
            if h[..4] == MAGIC && word(4) == !word(8) && current.is_none_or(|(_, g)| word(4) > g) {
                current = Some((i, word(4)));
            }
        }
        let mut log = Self {
            flash,
            area,
            sector: current.map(|(i, _)| i),
            generation: current.map_or(0, |(_, g)| g),
            next: 0,
            state: State::default(),
        };
        if let Some((i, _)) = current {
            const CHUNK: u32 = 512;
            let mut chunk = [0; CHUNK as usize];
            let per_chunk = CHUNK / RECORD;
            let records = log.records();
            for first in (0..records).step_by(per_chunk as usize) {
                let n = per_chunk.min(records - first);
                let bytes = &mut chunk[..(n * RECORD) as usize];
                log.flash
                    .read(area.at[i] + HEADER + first * RECORD, bytes)?;
                for (k, r) in (first..).zip(bytes.chunks(RECORD as usize)) {
                    if r.iter().all(|&b| b == 0xFF) {
                        continue;
                    }
                    // Past anything written, even a record cut off half way:
                    // its bytes cannot be written again without an erase.
                    log.next = k + 1;
                    if let Some(record) = Record::decode(r) {
                        log.state.apply(record);
                    }
                }
            }
        }
        Ok(log)
    }

    /// Which slot boots.
    pub fn state(&self) -> State {
        self.state
    }

    /// For boot-select: the slot to start. A slot on trial with tries left
    /// uses one up (an Attempt record); one with none left ends its trial,
    /// and the confirmed slot boots again. If the slot turns out not to be
    /// bootable, call [`boot_failed`](Self::boot_failed) and start the
    /// other.
    ///
    /// # Errors
    ///
    /// If the flash fails.
    pub fn begin_boot(&mut self) -> Result<Slot, F::Error> {
        let confirmed = self.state.confirmed;
        match self.state.trial {
            Some(t) if t.used < t.tries => {
                self.append(Record::Attempt)?;
                Ok(t.slot)
            }
            Some(_) => {
                self.append(Record::Confirm(confirmed))?;
                Ok(confirmed)
            }
            None => Ok(confirmed),
        }
    }

    /// For boot-select: `slot` is not bootable. If it was on trial, the
    /// trial ends.
    ///
    /// # Errors
    ///
    /// If the flash fails.
    pub fn boot_failed(&mut self, slot: Slot) -> Result<(), F::Error> {
        if self.state.trial.is_some_and(|t| t.slot == slot) {
            self.append(Record::Confirm(self.state.confirmed))?;
        }
        Ok(())
    }

    /// After an update has written `slot` and it checks out: boot it next,
    /// up to `tries` times until it confirms itself.
    ///
    /// # Errors
    ///
    /// If the flash fails.
    pub fn try_slot(&mut self, slot: Slot, tries: u8) -> Result<(), F::Error> {
        self.append(Record::Try(slot, tries))
    }

    /// The running program works: boot `slot` from now on, ending any
    /// trial. Returns whether that changed anything; it writes nothing if
    /// `slot` is already confirmed with no trial.
    ///
    /// # Errors
    ///
    /// If the flash fails.
    pub fn confirm(&mut self, slot: Slot) -> Result<bool, F::Error> {
        if self.state.confirmed == slot && self.state.trial.is_none() {
            return Ok(false);
        }
        self.append(Record::Confirm(slot))?;
        Ok(true)
    }

    /// Erases the log: slot A, confirmed.
    ///
    /// # Errors
    ///
    /// If the flash fails.
    pub fn reset(&mut self) -> Result<(), F::Error> {
        for at in self.area.at {
            self.flash.erase(at, at + self.area.size)?;
        }
        self.sector = None;
        self.generation = 0;
        self.next = 0;
        self.state = State::default();
        Ok(())
    }

    /// The flash, for other reads and writes between log changes.
    pub fn flash(&mut self) -> &mut F {
        &mut self.flash
    }

    /// Gives the flash back.
    pub fn into_inner(self) -> F {
        self.flash
    }

    /// Records each sector holds after its header.
    fn records(&self) -> u32 {
        (self.area.size - HEADER) / RECORD
    }

    fn append(&mut self, record: Record) -> Result<(), F::Error> {
        let mut state = self.state;
        state.apply(record);
        match self.sector {
            Some(i) if self.next < self.records() => {
                let at = self.area.at[i] + HEADER + self.next * RECORD;
                self.next += 1;
                self.flash.write(at, &record.encode())?;
                self.state = state;
                Ok(())
            }
            _ => self.compact(state),
        }
    }

    /// Writes `state` to the other sector as a fresh log, then erases the
    /// old one.
    fn compact(&mut self, state: State) -> Result<(), F::Error> {
        let old = self.sector;
        let new = old.map_or(0, |i| 1 - i);
        let at = self.area.at[new];
        self.flash.erase(at, at + self.area.size)?;
        let mut records = [Record::Attempt; 2 + u8::MAX as usize];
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
        // Lossless: at most 257.
        #[expect(clippy::cast_possible_truncation, reason = "at most 257")]
        let written = n as u32;
        self.next = written;
        // Replaying the records gives `state`, minus surplus attempts.
        self.state = state;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Flash, LAYOUT};

    const LOG: [u32; 2] = LAYOUT.log.at;
    const RECORDS: u32 = (LAYOUT.log.size - HEADER) / RECORD;

    fn reopen(log: BootLog<Flash>) -> BootLog<Flash> {
        BootLog::open(log.into_inner(), LAYOUT.log).unwrap()
    }

    #[test]
    fn empty_log_boots_a() {
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
        assert_eq!(log.state(), State::default());
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
        // Writes nothing.
        assert_eq!(log.into_inner().writes, 0);
    }

    #[test]
    fn trial_runs_out_and_falls_back() {
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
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
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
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
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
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
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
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
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
        log.try_slot(Slot::B, 3).unwrap();
        let mut flash = log.into_inner();
        // An Attempt whose writing stopped after its first two bytes.
        let at = LOG[0] + HEADER + 2 * RECORD;
        flash.fill(at, &Record::Attempt.encode()[..2]);
        log = BootLog::open(flash, LAYOUT.log).unwrap();
        assert_eq!(log.state().trial.unwrap().used, 0);
        log.begin_boot().unwrap();
        assert_eq!(reopen(log).state().trial.unwrap().used, 1);
    }

    #[test]
    fn cut_off_compaction_keeps_the_old_sector() {
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
        log.try_slot(Slot::B, 3).unwrap();
        log.begin_boot().unwrap();
        let mut flash = log.into_inner();
        // A compaction into sector 1 that stopped before its header was
        // whole: records written, header magic only.
        flash.fill(LOG[1] + HEADER, &Record::Confirm(Slot::B).encode());
        flash.fill(LOG[1], &MAGIC);
        log = BootLog::open(flash, LAYOUT.log).unwrap();
        assert_eq!(log.state().confirmed, Slot::A);
        assert_eq!(log.state().trial.unwrap().used, 1);
    }

    #[test]
    fn reset_empties_it() {
        let mut log = BootLog::open(Flash::new(), LAYOUT.log).unwrap();
        log.try_slot(Slot::B, 3).unwrap();
        log.confirm(Slot::B).unwrap();
        log.reset().unwrap();
        assert_eq!(reopen(log).state(), State::default());
    }
}
