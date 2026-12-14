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

/// Storage that can lose power part way through, for the power-loss
/// tests.
pub trait PowerCut {
    /// Loses power once this many units of work are done: a byte
    /// programmed, half an erase, half a block. `None` never does.
    fn cut_after(&mut self, units: Option<usize>);
}

/// Spends `n` units of `budget`, returning how many it could: all `n`, or
/// fewer when the power goes.
fn spend(budget: &mut Option<usize>, n: usize) -> usize {
    match budget {
        None => n,
        Some(left) => {
            let done = n.min(*left);
            *left -= done;
            done
        }
    }
}

pub struct Flash {
    bytes: Vec<u8>,
    pub writes: usize,
    pub erases: usize,
    budget: Option<usize>,
}

impl Flash {
    pub fn new() -> Self {
        Self {
            bytes: vec![0xFF; 16 << 20],
            writes: 0,
            erases: 0,
            budget: None,
        }
    }

    /// The bytes at `at`.
    pub fn bytes(&self, at: u32, len: u32) -> Vec<u8> {
        self.bytes[at as usize..][..len as usize].to_vec()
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

    /// A cut erase leaves the first half erased and the rest as it was.
    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        check_erase(self, from, to)?;
        let range = from as usize..to as usize;
        let half = range.len() / 2;
        match spend(&mut self.budget, 2) {
            2 => self.bytes[range].fill(0xFF),
            1 => self.bytes[range][..half].fill(0xFF),
            _ => {}
        }
        if self.budget == Some(0) {
            return Err(NorFlashErrorKind::Other);
        }
        self.erases += 1;
        Ok(())
    }

    /// A cut write programs the bytes up to the cut.
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        check_write(self, offset, bytes.len())?;
        let done = spend(&mut self.budget, bytes.len());
        self.fill(offset, &bytes[..done]);
        if done < bytes.len() || self.budget == Some(0) {
            return Err(NorFlashErrorKind::Other);
        }
        self.writes += 1;
        Ok(())
    }
}

impl PowerCut for Flash {
    fn cut_after(&mut self, units: Option<usize>) {
        self.budget = units;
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
    budget: Option<usize>,
}

impl Card {
    pub fn new(blocks: usize) -> Self {
        Self {
            bytes: vec![0; blocks * BLOCK],
            writes: 0,
            budget: None,
        }
    }
}

impl PowerCut for Card {
    fn cut_after(&mut self, units: Option<usize>) {
        self.budget = units;
    }
}

/// Out of range, or the power went.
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

    /// A cut write leaves the block it was writing torn: its first half
    /// new, the rest as it was.
    fn write(&mut self, first: u32, blocks: &[[u8; BLOCK]]) -> Result<(), Self::Error> {
        let dst = self
            .bytes
            .get_mut(first as usize * BLOCK..)
            .and_then(|b| b.get_mut(..blocks.len() * BLOCK))
            .ok_or(OutOfRange)?;
        for (dst, src) in dst.chunks_mut(BLOCK).zip(blocks) {
            match spend(&mut self.budget, 2) {
                2 => dst.copy_from_slice(src),
                1 => dst[..BLOCK / 2].copy_from_slice(&src[..BLOCK / 2]),
                _ => {}
            }
            if self.budget == Some(0) {
                return Err(OutOfRange);
            }
            self.writes += 1;
        }
        Ok(())
    }
}
