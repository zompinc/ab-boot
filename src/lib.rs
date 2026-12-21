//! A/B firmware slots for bare-metal boards, shared by each board's
//! boot-select program, the firmware it starts, and the PC tools that
//! build slot images.
//!
//! A board's storage (SPI NOR flash, an SD card) holds two program slots,
//! A and B, and a boot log. Where they are is the board's [`Layout`].
//!
//! At power-on boot-select reads the log, loads the chosen slot's files to
//! DRAM, checks their SHA-256 and starts the program. An update writes the
//! slot not running ([`slot::SlotWriter`]) and asks for it to be tried
//! ([`log::BootLog::try_slot`]); the program confirms it once it works
//! ([`log::BootLog::confirm`]), and if it never does, the board goes back
//! to the old slot after the tries run out.

#![no_std]

#[cfg(any(feature = "alloc", test))]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod log;
pub mod slot;
pub mod storage;
pub mod update;

#[cfg(test)]
mod mock;

use core::ops::Range;

/// Where a board keeps its slots and boot log, and where in DRAM a slot
/// may load. Offsets are in bytes from the start of the storage.
///
/// A HAL defines one as a constant and can check it at compile time:
///
/// ```
/// use ab_boot::{Layout, LogArea};
///
/// // The Orange Pi Zero 2W's 16 MiB SPI NOR flash.
/// const LAYOUT: Layout = Layout {
///     slots: [0x20_0000, 0x80_0000],
///     slot_size: 0x60_0000,
///     load_range: 0x4000_0000..0x7F00_0000,
///     log: LogArea { at: [0xFF_C000, 0xFF_D000], size: 0x1000 },
/// };
/// const _: () = assert!(LAYOUT.is_valid());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The offsets of slot A and slot B.
    pub slots: [u32; 2],
    /// Bytes each slot holds.
    pub slot_size: u32,
    /// The DRAM a slot's files may load into: the board's DRAM, less what
    /// boot-select runs from.
    pub load_range: Range<u32>,
    /// Where the boot log is.
    pub log: LogArea,
}

/// The boot log's two areas, written in turn: two erase sectors on NOR
/// flash ([`log::NorStore`]), two blocks on a block device
/// ([`log::BlockStore`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogArea {
    /// The offset of each area.
    pub at: [u32; 2],
    /// Bytes in each area: the erase sector size on NOR flash, 512 on a
    /// block device.
    pub size: u32,
}

impl Layout {
    /// The offset of `slot`.
    #[must_use]
    pub const fn offset(&self, slot: Slot) -> u32 {
        self.slots[slot.index() as usize]
    }

    /// Whether nothing overlaps: the two slots and the two log areas, none
    /// of them wrapping past 4 GiB, and a load range that is not empty.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        let parts = [
            (self.slots[0], self.slot_size),
            (self.slots[1], self.slot_size),
            (self.log.at[0], self.log.size),
            (self.log.at[1], self.log.size),
        ];
        // `while`, not `for`: iterators are not allowed in a `const fn`.
        let mut i = 0;
        while i < parts.len() {
            let (at, size) = parts[i];
            if size == 0 || at.checked_add(size).is_none() {
                return false;
            }
            i += 1;
        }
        let mut i = 0;
        while i < parts.len() {
            let (at, size) = parts[i];
            let mut j = i + 1;
            while j < parts.len() {
                let (other, other_size) = parts[j];
                if at < other + other_size && other < at + size {
                    return false;
                }
                j += 1;
            }
            i += 1;
        }
        self.load_range.start < self.load_range.end
    }
}

/// One of the two program slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// The first; a freshly written image boots from here.
    A,
    /// The second.
    B,
}

impl Slot {
    /// The other slot.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// 0 for A, 1 for B.
    #[must_use]
    pub const fn index(self) -> u8 {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }

    /// The slot with this [`index`](Self::index).
    #[must_use]
    pub const fn from_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::A),
            1 => Some(Self::B),
            _ => None,
        }
    }
}

impl core::fmt::Display for Slot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::A => "A",
            Self::B => "B",
        })
    }
}

/// What boot-select puts in `x0` when it starts a slot's program, for the
/// program to read: `SXSL` in the upper half, then the slot's
/// [index](Slot::index). Anything else means the program did not come
/// from a slot (a PC tool loaded it over USB).
#[must_use]
pub const fn handoff(slot: Slot) -> u64 {
    HANDOFF_MAGIC | slot.index() as u64
}

/// The slot a [`handoff`] value names, if it is one.
#[must_use]
pub const fn from_handoff(x0: u64) -> Option<Slot> {
    if x0 & !0xFF == HANDOFF_MAGIC {
        Slot::from_index((x0 & 0xFF) as u8)
    } else {
        None
    }
}

const HANDOFF_MAGIC: u64 = (u32::from_be_bytes(*b"SXSL") as u64) << 32;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::LAYOUT;

    #[test]
    fn layout_checks_for_overlaps() {
        assert!(LAYOUT.is_valid());
        let overlap = |f: &dyn Fn(&mut Layout)| {
            let mut l = LAYOUT.clone();
            f(&mut l);
            l.is_valid()
        };
        assert!(!overlap(&|l| l.slots[1] = l.slots[0] + l.slot_size - 1));
        assert!(!overlap(&|l| l.log.at[1] = l.log.at[0]));
        assert!(!overlap(&|l| l.log.at[0] = l.slots[1] + 16));
        assert!(!overlap(&|l| l.slot_size = 0));
        assert!(!overlap(&|l| l.slots[1] = u32::MAX - 16));
        assert!(!overlap(&|l| l.load_range = 0..0));
        assert!(overlap(&|l| l.slots[1] = l.slots[0] + l.slot_size));
    }

    #[test]
    fn handoff_round_trips() {
        for slot in [Slot::A, Slot::B] {
            assert_eq!(from_handoff(handoff(slot)), Some(slot));
        }
        assert_eq!(from_handoff(0), None);
        assert_eq!(from_handoff(HANDOFF_MAGIC | 2), None);
        assert_eq!(from_handoff(0x4000_0000), None);
    }
}
