//! What slots are read from and written to: any [`NorFlash`], or a
//! [`BlockDevice`] such as an SD card through [`Blocks`].

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};

/// Byte-addressed storage holding the slots.
///
/// Implemented for every [`NorFlash`], and for a [`BlockDevice`] through
/// [`Blocks`].
pub trait Storage {
    /// What a failed read or write reports.
    type Error: core::fmt::Debug;

    /// The erase unit: [`erase`](Self::erase) takes whole units, and
    /// bytes must be erased before they are written. 0 for storage that
    /// is written over in place, such as a block device.
    const ERASE_SIZE: u32;

    /// Reads `bytes.len()` bytes from `offset`.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error>;

    /// Erases `from..to`, both multiples of [`ERASE_SIZE`](Self::ERASE_SIZE).
    ///
    /// # Errors
    ///
    /// If the storage fails.
    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error>;

    /// Writes `bytes` at `offset`.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error>;

    /// Writes out anything held back, so it survives a power loss.
    ///
    /// # Errors
    ///
    /// If the storage fails.
    fn flush(&mut self) -> Result<(), Self::Error>;
}

impl<F: NorFlash> Storage for F
where
    F::Error: core::fmt::Debug,
{
    // Lossless: an erase size is far below 4 GiB.
    #[expect(clippy::cast_possible_truncation, reason = "a sector size")]
    const ERASE_SIZE: u32 = <F as NorFlash>::ERASE_SIZE as u32;
    type Error = F::Error;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        ReadNorFlash::read(self, offset, bytes)
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        NorFlash::erase(self, from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        NorFlash::write(self, offset, bytes)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Bytes in a block.
pub const BLOCK: usize = 512;

/// A block device, such as an SD card: reads and writes whole 512-byte
/// blocks, numbered from 0. A HAL's SD driver implements this.
pub trait BlockDevice {
    /// What a failed read or write reports.
    type Error: core::fmt::Debug;

    /// Reads `blocks.len()` blocks, starting at block `first`.
    ///
    /// # Errors
    ///
    /// If the device fails.
    fn read(&mut self, first: u32, blocks: &mut [[u8; BLOCK]]) -> Result<(), Self::Error>;

    /// Writes `blocks.len()` blocks, starting at block `first`.
    ///
    /// # Errors
    ///
    /// If the device fails.
    fn write(&mut self, first: u32, blocks: &[[u8; BLOCK]]) -> Result<(), Self::Error>;
}

impl<B: BlockDevice> BlockDevice for &mut B {
    type Error = B::Error;

    fn read(&mut self, first: u32, blocks: &mut [[u8; BLOCK]]) -> Result<(), Self::Error> {
        (**self).read(first, blocks)
    }

    fn write(&mut self, first: u32, blocks: &[[u8; BLOCK]]) -> Result<(), Self::Error> {
        (**self).write(first, blocks)
    }
}

/// A [`BlockDevice`] as byte-addressed [`Storage`]. Holds one block, so a
/// run of small writes changes it in memory and writes it once; call
/// [`flush`](Storage::flush) to write out the last one. Whole blocks in
/// the middle of a large read or write go straight to the device.
pub struct Blocks<B> {
    device: B,
    /// The block held, if any.
    held: Option<u32>,
    /// Whether the held block has changes the device has not.
    dirty: bool,
    buffer: [u8; BLOCK],
}

/// Bytes in a block, for offsets.
#[expect(clippy::cast_possible_truncation, reason = "512")]
pub(crate) const BLOCK32: u32 = BLOCK as u32;

/// A length within one read or write, which a `u32` offset bounds.
#[expect(clippy::cast_possible_truncation, reason = "offsets are u32")]
const fn len32(n: usize) -> u32 {
    n as u32
}

impl<B: BlockDevice> Blocks<B> {
    /// Wraps `device`.
    pub fn new(device: B) -> Self {
        Self {
            device,
            held: None,
            dirty: false,
            buffer: [0; BLOCK],
        }
    }

    /// The device, after writing out the held block.
    ///
    /// # Errors
    ///
    /// If the device fails.
    pub fn into_inner(mut self) -> Result<B, B::Error> {
        self.flush()?;
        Ok(self.device)
    }

    /// Makes `block` the held one, reading it unless the caller is about
    /// to overwrite all of it.
    fn hold(&mut self, block: u32, read: bool) -> Result<(), B::Error> {
        if self.held == Some(block) {
            return Ok(());
        }
        self.flush()?;
        self.held = None;
        if read {
            self.device
                .read(block, core::slice::from_mut(&mut self.buffer))?;
        }
        self.held = Some(block);
        Ok(())
    }

    /// Splits `offset..offset + len` into a head within one block, whole
    /// blocks, and a tail: `(head_len, whole_blocks)`.
    fn split(offset: u32, len: usize) -> (usize, usize) {
        let into = (offset % BLOCK32) as usize;
        let head = if into == 0 {
            0
        } else {
            (BLOCK - into).min(len)
        };
        (head, (len - head) / BLOCK)
    }
}

impl<B: BlockDevice> Storage for Blocks<B> {
    type Error = B::Error;
    const ERASE_SIZE: u32 = 0;

    fn read(&mut self, offset: u32, mut bytes: &mut [u8]) -> Result<(), Self::Error> {
        let mut at = offset;
        let (head, whole) = Self::split(offset, bytes.len());
        if whole > 0 {
            let (h, rest) = bytes.split_at_mut(head);
            self.read_partial(at, h)?;
            at += len32(head);
            // The held block may be among those read, with changes the
            // device does not have yet.
            self.flush()?;
            let (middle, tail) = rest.split_at_mut(whole * BLOCK);
            let (blocks, _) = middle.as_chunks_mut::<BLOCK>();
            self.device.read(at / BLOCK32, blocks)?;
            at += len32(middle.len());
            bytes = tail;
        }
        while !bytes.is_empty() {
            let n = (BLOCK - (at % BLOCK32) as usize).min(bytes.len());
            let (part, rest) = bytes.split_at_mut(n);
            self.read_partial(at, part)?;
            at += len32(n);
            bytes = rest;
        }
        Ok(())
    }

    fn erase(&mut self, _from: u32, _to: u32) -> Result<(), Self::Error> {
        Ok(())
    }

    fn write(&mut self, offset: u32, mut bytes: &[u8]) -> Result<(), Self::Error> {
        let mut at = offset;
        let (head, whole) = Self::split(offset, bytes.len());
        if whole > 0 {
            let (h, rest) = bytes.split_at(head);
            self.write_partial(at, h)?;
            at += len32(head);
            let first = at / BLOCK32;
            let count = len32(whole);
            // A held block among those overwritten would be stale: drop
            // it, changes and all, since the new bytes replace them.
            if self
                .held
                .is_some_and(|b| (first..first + count).contains(&b))
            {
                self.held = None;
                self.dirty = false;
            }
            let (middle, tail) = rest.split_at(whole * BLOCK);
            let (blocks, _) = middle.as_chunks::<BLOCK>();
            self.device.write(first, blocks)?;
            at += len32(middle.len());
            bytes = tail;
        }
        while !bytes.is_empty() {
            let n = (BLOCK - (at % BLOCK32) as usize).min(bytes.len());
            let (part, rest) = bytes.split_at(n);
            self.write_partial(at, part)?;
            at += len32(n);
            bytes = rest;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        if let (Some(block), true) = (self.held, self.dirty) {
            self.device
                .write(block, core::slice::from_ref(&self.buffer))?;
            self.dirty = false;
        }
        Ok(())
    }
}

impl<B: BlockDevice> Blocks<B> {
    /// Reads bytes within one block, through the held block.
    fn read_partial(&mut self, at: u32, bytes: &mut [u8]) -> Result<(), B::Error> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.hold(at / BLOCK32, true)?;
        let into = (at % BLOCK32) as usize;
        bytes.copy_from_slice(&self.buffer[into..into + bytes.len()]);
        Ok(())
    }

    /// Writes bytes within one block, into the held block.
    fn write_partial(&mut self, at: u32, bytes: &[u8]) -> Result<(), B::Error> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.hold(at / BLOCK32, bytes.len() < BLOCK)?;
        let into = (at % BLOCK32) as usize;
        self.buffer[into..into + bytes.len()].copy_from_slice(bytes);
        self.dirty = true;
        Ok(())
    }
}

/// Storage that calls `tick` before each operation, so a long write or
/// check can serve something else as it goes: a USB device, a watchdog, a
/// progress report.
pub struct Ticking<S, F> {
    storage: S,
    tick: F,
}

impl<S, F: FnMut()> Ticking<S, F> {
    /// Wraps `storage`.
    pub fn new(storage: S, tick: F) -> Self {
        Self { storage, tick }
    }

    /// The storage, unwrapped.
    pub fn into_inner(self) -> S {
        self.storage
    }
}

impl<S: Storage, F: FnMut()> Storage for Ticking<S, F> {
    type Error = S::Error;
    const ERASE_SIZE: u32 = S::ERASE_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        (self.tick)();
        self.storage.read(offset, bytes)
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        (self.tick)();
        self.storage.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        (self.tick)();
        self.storage.write(offset, bytes)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        (self.tick)();
        self.storage.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Card;

    #[test]
    fn small_writes_change_one_block_in_memory() {
        let mut s = Blocks::new(Card::new(64));
        for (i, b) in (0..1000u32).zip(b"abcdefgh".iter().cycle()) {
            s.write(100 + i, &[*b]).unwrap();
        }
        let card = s.into_inner().unwrap();
        // Blocks 0, 1 and 2, each written once.
        assert_eq!(card.writes, 3);
        assert_eq!(&card.bytes[100..108], b"abcdefgh");
        assert_eq!(card.bytes[99], 0);
        assert_eq!(card.bytes[1100], 0);
    }

    #[test]
    fn reads_and_writes_match_a_flat_array() {
        let mut s = Blocks::new(Card::new(64));
        let mut model = alloc::vec![0u8; 64 * BLOCK];
        let mut seed = 1u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..2000 {
            let at = next() % (60 * BLOCK32);
            let len = (next() % (3 * BLOCK32)) as usize;
            if next() % 2 == 0 {
                #[expect(clippy::cast_possible_truncation, reason = "test bytes")]
                let bytes: alloc::vec::Vec<u8> = (0..len).map(|_| next() as u8).collect();
                s.write(at, &bytes).unwrap();
                model[at as usize..][..len].copy_from_slice(&bytes);
            } else {
                let mut bytes = alloc::vec![0; len];
                s.read(at, &mut bytes).unwrap();
                assert_eq!(bytes, model[at as usize..][..len]);
            }
        }
        assert_eq!(s.into_inner().unwrap().bytes, model);
    }
    #[test]
    fn ticking_ticks_before_each_operation() {
        let mut ticks = 0;
        let mut s = Ticking::new(Blocks::new(Card::new(4)), || ticks += 1);
        s.write(4, b"abc").unwrap();
        let mut back = [0; 3];
        s.read(4, &mut back).unwrap();
        s.flush().unwrap();
        assert_eq!(&back, b"abc");
        drop(s);
        assert_eq!(ticks, 3);
    }
}
