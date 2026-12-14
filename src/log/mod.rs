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
//! flash, programming a few bytes per change instead of erasing a sector.
//! Each store survives a power loss at any point: the log then reads as it
//! was before the change or after it, never anything else.

mod nor;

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

/// Where a [`BootLog`] is kept: [`NorStore`].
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
