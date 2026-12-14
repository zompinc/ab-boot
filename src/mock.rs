//! An in-memory flash with NOR semantics, for the tests: writing only
//! clears bits, and erasing sets a whole sector back to `0xFF`.

use crate::storage::{BLOCK, BlockDevice};
use crate::{Layout, LogArea};
use alloc::vec;
use alloc::vec::Vec;
use embedded_storage::nor_flash::{
    ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash, check_erase, check_read, check_write,
};

/// The Orange Pi Zero 2W's 16 MiB SPI NOR flash, which the code was
/// written for.
pub const LAYOUT: Layout = Layout {
    slots: [0x20_0000, 0x80_0000],
    slot_size: 0x60_0000,
    load_range: 0x4000_0000..0x7F00_0000,
    log: LogArea {
        at: [0xFF_C000, 0xFF_D000],
        size: 0x1000,
    },
};

pub struct Flash {
    bytes: Vec<u8>,
    pub writes: usize,
    pub erases: usize,
}

impl Flash {
    pub fn new() -> Self {
        Self {
            bytes: vec![0xFF; 16 << 20],
            writes: 0,
            erases: 0,
        }
    }

    /// Programs bytes as a write would, without counting it.
    pub fn fill(&mut self, at: u32, bytes: &[u8]) {
        for (b, new) in self.bytes[at as usize..].iter_mut().zip(bytes) {
            *b &= new;
        }
    }
}

impl ErrorType for Flash {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for Flash {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        check_read(self, offset, bytes.len())?;
        bytes.copy_from_slice(&self.bytes[offset as usize..][..bytes.len()]);
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.bytes.len()
    }
}

impl NorFlash for Flash {
    const WRITE_SIZE: usize = 1;
    const ERASE_SIZE: usize = 4096;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        check_erase(self, from, to)?;
        self.bytes[from as usize..to as usize].fill(0xFF);
        self.erases += 1;
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        check_write(self, offset, bytes.len())?;
        self.fill(offset, bytes);
        self.writes += 1;
        Ok(())
    }
}

impl core::fmt::Debug for Flash {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Flash({} writes, {} erases)", self.writes, self.erases)
    }
}

/// An in-memory SD card: 512-byte blocks, written over in place.
pub struct Card {
    pub bytes: Vec<u8>,
    pub writes: usize,
}

impl Card {
    pub fn new(blocks: usize) -> Self {
        Self {
            bytes: vec![0; blocks * BLOCK],
            writes: 0,
        }
    }
}

#[derive(Debug)]
pub struct OutOfRange;

impl BlockDevice for Card {
    type Error = OutOfRange;

    fn read(&mut self, first: u32, blocks: &mut [[u8; BLOCK]]) -> Result<(), Self::Error> {
        let src = self
            .bytes
            .get(first as usize * BLOCK..)
            .and_then(|b| b.get(..blocks.len() * BLOCK))
            .ok_or(OutOfRange)?;
        blocks.as_flattened_mut().copy_from_slice(src);
        Ok(())
    }

    fn write(&mut self, first: u32, blocks: &[[u8; BLOCK]]) -> Result<(), Self::Error> {
        let dst = self
            .bytes
            .get_mut(first as usize * BLOCK..)
            .and_then(|b| b.get_mut(..blocks.len() * BLOCK))
            .ok_or(OutOfRange)?;
        dst.copy_from_slice(blocks.as_flattened());
        self.writes += blocks.len();
        Ok(())
    }
}
