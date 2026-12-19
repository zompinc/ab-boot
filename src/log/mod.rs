//! The boot log: which slot boots.
//!
//! Three changes make the state ([`State`]):
//!
//! - **Try** a slot `n` times: written after an update, once the new slot
//!   checks out ([`BootLog::try_slot`]).
//! - **Attempt**: boot-select is starting the slot on trial
//!   ([`BootLog::begin_boot`]). After `n` attempts with no confirmation, it
//!   goes back to the confirmed slot.
//! - **Confirm** a slot: it works; boot it from now on
//!   ([`BootLog::confirm`]).
//!
//! An empty log (never written, or erased, as after writing a whole image)
//! means slot A, confirmed.
//!
//! Where the log lives is a [`Store`]: [`NorStore`] appends records to NOR
//! flash, programming a few bytes per change instead of erasing a sector;
//! [`BlockStore`] writes the whole state to one of two blocks of an SD
//! card, in turn. Each store survives a power loss at any point: the log then reads as it
//! was before the change or after it, never anything else.

mod block;
mod nor;

pub use block::BlockStore;
pub use nor::NorStore;

use crate::Slot;
use sealed::Record;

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

/// Where a [`BootLog`] is kept: [`NorStore`] or [`BlockStore`].
///
/// Sealed: the crate's power-loss guarantees rest on each store's format.
pub trait Store: sealed::Store {}

impl<S: sealed::Store> Store for S {}

/// The parts of [`Store`] only this crate implements, in a private module
/// so other crates cannot name them (a sealed trait).
mod sealed {
    use super::State;
    use crate::Slot;

    /// One change to the state.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Record {
        Try(Slot, u8),
        Attempt,
        Confirm(Slot),
    }

    pub trait Store {
        /// What a failed read or write reports.
        type Error: core::fmt::Debug;
        /// The device the store wraps.
        type Inner;

        /// Reads the state.
        fn load(&mut self) -> Result<State, Self::Error>;

        /// Records `record`, after which the state is `after`.
        fn append(&mut self, record: Record, after: State) -> Result<(), Self::Error>;

        /// Empties the log.
        fn reset(&mut self) -> Result<(), Self::Error>;

        fn inner(&mut self) -> &mut Self::Inner;

        fn into_inner(self) -> Self::Inner;
    }
}

/// The boot log, kept in a [`Store`].
pub struct BootLog<S> {
    store: S,
    state: State,
}

/// What a [`BootLog`] on store `S` fails with.
pub type Error<S> = <S as sealed::Store>::Error;

impl<S: Store> BootLog<S> {
    /// Reads the log.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    pub fn open(mut store: S) -> Result<Self, Error<S>> {
        let state = store.load()?;
        Ok(Self { store, state })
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
    /// If the storage fails.
    pub fn begin_boot(&mut self) -> Result<Slot, Error<S>> {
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
    /// If the storage fails.
    pub fn boot_failed(&mut self, slot: Slot) -> Result<(), Error<S>> {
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
    /// If the storage fails.
    pub fn try_slot(&mut self, slot: Slot, tries: u8) -> Result<(), Error<S>> {
        self.append(Record::Try(slot, tries))
    }

    /// After an [`Installer`](crate::update::Installer) has written a
    /// signed update and it checks out: boot it next, up to `tries` times
    /// until it confirms itself.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    pub fn try_update(
        &mut self,
        installed: &crate::update::Installed,
        tries: u8,
    ) -> Result<(), Error<S>> {
        self.try_slot(installed.slot(), tries)
    }

    /// The running program works: boot `slot` from now on, ending any
    /// trial. Returns whether that changed anything; it writes nothing if
    /// `slot` is already confirmed with no trial.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    pub fn confirm(&mut self, slot: Slot) -> Result<bool, Error<S>> {
        if self.state.confirmed == slot && self.state.trial.is_none() {
            return Ok(false);
        }
        self.append(Record::Confirm(slot))?;
        Ok(true)
    }

    /// Empties the log: slot A, confirmed.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    pub fn reset(&mut self) -> Result<(), Error<S>> {
        self.store.reset()?;
        self.state = State::default();
        Ok(())
    }

    /// The device the log is on, for other reads and writes between log
    /// changes, such as loading a slot.
    pub fn storage(&mut self) -> &mut <S as sealed::Store>::Inner {
        self.store.inner()
    }

    /// Gives the device back.
    pub fn into_inner(self) -> <S as sealed::Store>::Inner {
        self.store.into_inner()
    }

    fn append(&mut self, record: Record) -> Result<(), Error<S>> {
        let mut after = self.state;
        after.apply(record);
        self.store.append(record, after)?;
        self.state = after;
        Ok(())
    }
}

/// Tests every store runs: a power loss at any point.
#[cfg(test)]
pub(crate) mod power_loss {
    use super::{BootLog, State, Store, sealed};
    use crate::Slot;
    use crate::mock::PowerCut;
    use alloc::vec::Vec;

    /// A change to the log.
    #[derive(Clone, Copy, Debug)]
    pub enum Op {
        Try(Slot, u8),
        Boot,
        Failed(Slot),
        Confirm(Slot),
        Reset,
    }

    fn run<S: Store>(log: &mut BootLog<S>, op: Op) -> Result<(), super::Error<S>> {
        match op {
            Op::Try(slot, tries) => log.try_slot(slot, tries),
            Op::Boot => log.begin_boot().map(|_| ()),
            Op::Failed(slot) => log.boot_failed(slot),
            Op::Confirm(slot) => log.confirm(slot).map(|_| ()),
            Op::Reset => log.reset(),
        }
    }

    /// An update, its trial and confirmation, one that falls back, one
    /// that fails to load, and a reset.
    pub const SCENARIO: &[Op] = &[
        Op::Try(Slot::B, 3),
        Op::Boot,
        Op::Boot,
        Op::Confirm(Slot::B),
        Op::Try(Slot::A, 2),
        Op::Boot,
        Op::Boot,
        Op::Boot,
        Op::Try(Slot::A, 1),
        Op::Boot,
        Op::Failed(Slot::A),
        Op::Reset,
        Op::Try(Slot::B, 2),
        Op::Boot,
        Op::Confirm(Slot::B),
    ];

    /// Runs `prefix`, then [`SCENARIO`] with the power lost after 0, 1, 2
    /// ... units of work, until a run finishes with no loss. After each
    /// loss the log must read as it was just before the interrupted change
    /// or just after it; the change is then made again if it was lost, and
    /// the rest of the scenario must end as an uninterrupted run does.
    /// Returns how many points it cut at.
    pub fn at_every_point<S: Store>(
        fresh: impl Fn() -> <S as sealed::Store>::Inner,
        open: impl Fn(<S as sealed::Store>::Inner) -> S,
        prefix: &[Op],
    ) -> usize
    where
        <S as sealed::Store>::Inner: PowerCut,
    {
        let start = |budget| {
            let mut log = BootLog::open(open(fresh())).unwrap();
            for &op in prefix {
                run(&mut log, op).unwrap();
            }
            log.storage().cut_after(budget);
            log
        };
        // The uninterrupted run: the state before and after each change.
        let mut log = start(None);
        let mut states: Vec<State> = Vec::from([log.state()]);
        for &op in SCENARIO {
            run(&mut log, op).unwrap();
            states.push(log.state());
        }
        let reopen = |log: BootLog<S>| {
            let mut device = log.into_inner();
            device.cut_after(None);
            BootLog::open(open(device)).unwrap()
        };
        for cut in 0.. {
            let mut log = start(Some(cut));
            let mut lost = None;
            for (k, &op) in SCENARIO.iter().enumerate() {
                if run(&mut log, op).is_err() {
                    lost = Some(k);
                    break;
                }
            }
            let Some(k) = lost else {
                return cut;
            };
            log = reopen(log);
            let (before, after) = (states[k], states[k + 1]);
            let now = log.state();
            assert!(
                now == before || now == after,
                "power lost at {cut} in {:?}: {now:?}, not {before:?} or {after:?}",
                SCENARIO[k]
            );
            if now != after {
                run(&mut log, SCENARIO[k]).unwrap();
            }
            for &op in &SCENARIO[k + 1..] {
                run(&mut log, op).unwrap();
            }
            assert_eq!(log.state(), states[SCENARIO.len()], "power lost at {cut}");
            assert_eq!(reopen(log).state(), states[SCENARIO.len()]);
        }
        unreachable!()
    }
}
