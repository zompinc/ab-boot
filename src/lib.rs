//! The SPI NOR flash layout an Orange Pi Zero 2W boots from with
//! sunxi-hal, shared by the board (`sunxi_hal::flash_boot`, the
//! boot-select program) and the PC tool that builds images (sunxi-run).
//!
//! | Offset     | Size    | Holds                                                    |
//! | ---------- | ------- | -------------------------------------------------------- |
//! | `0x000000` | 1 MiB   | U-Boot's SPL, which the boot ROM runs                    |
//! | `0x100000` | 1 MiB   | boot-select, as the U-Boot legacy image the SPL loads    |
//! | `0x200000` | 6 MiB   | [`Slot::A`]: a program and its files ([`slot`])          |
//! | `0x800000` | 6 MiB   | [`Slot::B`]                                              |
//! | `0xE00000` | 1.98 MiB | free                                                    |
//! | `0xFFC000` | 8 KiB   | the boot log ([`log`]): which slot boots                 |
//! | `0xFFE000` | 8 KiB   | Bluetooth link keys (aa-dongle's key store)              |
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

pub mod log;
pub mod slot;

#[cfg(test)]
mod mock;

use core::ops::Range;

/// The flash's erase unit.
pub const SECTOR: u32 = 4096;
/// Flash offset of U-Boot's SPL, where the boot ROM looks.
pub const BOOT: u32 = 0;
/// Flash offset of boot-select, where the SPL looks (U-Boot's
/// `CONFIG_SYS_SPI_U_BOOT_OFFS`).
pub const SELECTOR: u32 = 0x10_0000;
/// Bytes each program slot holds.
pub const SLOT_SIZE: u32 = 0x60_0000;
/// The two sectors of the boot log, written in turn.
pub const BOOT_LOG: [u32; 2] = [0xFF_C000, 0xFF_D000];
/// The two sectors aa-dongle keeps Bluetooth link keys in, written in turn.
pub const LINK_KEYS: [u32; 2] = [0xFF_E000, 0xFF_F000];
/// The DRAM a slot's files may load into: from DRAM's start up to
/// boot-select, which runs from the top 16 MiB of the smallest board's
/// 1 GiB.
pub const LOAD_RANGE: Range<u32> = 0x4000_0000..0x7F00_0000;

/// One of the two program slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// At `0x200000`; a freshly written image boots from here.
    A,
    /// At `0x800000`.
    B,
}

impl Slot {
    /// The slot's flash offset.
    #[must_use]
    pub const fn offset(self) -> u32 {
        match self {
            Self::A => 0x20_0000,
            Self::B => 0x80_0000,
        }
    }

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

/// What boot-select puts in `x0` when it starts a slot's program, for
/// `sunxi_hal::flash_boot` to read: `SXSL` in the upper half, then the
/// slot's [index](Slot::index). Anything else means the program did not
/// come from a slot (`sunxi-run` loaded it over USB).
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

    #[test]
    fn slots_fit_between_the_selector_and_the_log() {
        assert_eq!(Slot::A.offset(), SELECTOR + 0x10_0000);
        assert_eq!(Slot::B.offset(), Slot::A.offset() + SLOT_SIZE);
        assert!(Slot::B.offset() + SLOT_SIZE <= BOOT_LOG[0]);
        assert_eq!(BOOT_LOG[1] + SECTOR, LINK_KEYS[0]);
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
