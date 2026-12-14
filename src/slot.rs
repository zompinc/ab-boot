//! A program slot: a header, then the program and its files, each copied
//! to its DRAM address at boot.
//!
//! The header, all words little-endian:
//!
//! | Offset     | Contents                                                   |
//! | ---------- | ---------------------------------------------------------- |
//! | 0          | `SXSL`                                                     |
//! | 4          | the program's entry point: the DRAM address of one entry   |
//! | 8          | number of entries, at most [`MAX_ENTRIES`]                 |
//! | 12         | the slot's length in bytes, header included                |
//! | 16         | SHA-256 of the header (with these 32 bytes zero), then of each entry's bytes in order |
//! | 48 + 12 * i | entry `i`: DRAM address, length, offset of its bytes in the slot |
//!
//! Files are stored the way `sunxi-run --data` puts them in DRAM (a 32-bit
//! length, then the bytes), so a program reads them the same way however it
//! was started; the program itself is stored as it is.

use crate::storage::Storage;
use crate::{Layout, Slot};
use sha2::{Digest as _, Sha256};

/// The header's size; the first entry's bytes start at or after it.
pub const HEADER_SIZE: usize = 256;
/// The most entries a slot has: the program and 15 files.
pub const MAX_ENTRIES: usize = 16;
const MAGIC: [u8; 4] = *b"SXSL";
const DIGEST: core::ops::Range<usize> = 16..48;

/// Something to copy to DRAM at boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    /// Where it goes in DRAM.
    pub addr: u32,
    /// Its length in bytes.
    pub len: u32,
    /// Where its bytes start in the slot.
    pub offset: u32,
}

/// Why a slot is not bootable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No slot header: never written, or erased.
    Empty,
    /// The length is shorter than the header or longer than a slot.
    BadLength,
    /// Entry `n` lies outside the slot or outside the layout's
    /// [`load_range`](Layout::load_range), is not word aligned, or there
    /// are more than [`MAX_ENTRIES`].
    BadEntry(usize),
    /// No entry starts at the entry point.
    NoProgram,
    /// The bytes do not match the digest: the slot was not fully written,
    /// or has changed since.
    Digest,
}

/// A parsed, checked slot header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// The program's entry point.
    pub entry: u32,
    /// The slot's length in bytes, header included.
    pub length: u32,
    digest: [u8; 32],
    count: usize,
    entries: [Entry; MAX_ENTRIES],
}

impl Header {
    /// Reads and checks a header against the board's layout: everything
    /// but the digest, which needs the entries' bytes ([`Verifier`]).
    ///
    /// # Errors
    ///
    /// [`Error`] if it is not a valid header.
    pub fn parse(bytes: &[u8; HEADER_SIZE], layout: &Layout) -> Result<Self, Error> {
        let word = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        if bytes[..4] != MAGIC {
            return Err(Error::Empty);
        }
        let (entry, count, length) = (word(4), word(8) as usize, word(12));
        if count > MAX_ENTRIES {
            return Err(Error::BadEntry(MAX_ENTRIES));
        }
        if (length as usize) < HEADER_SIZE || length > layout.slot_size {
            return Err(Error::BadLength);
        }
        let mut entries = [Entry::default(); MAX_ENTRIES];
        for (i, e) in entries.iter_mut().enumerate().take(count) {
            let at = 48 + 12 * i;
            *e = Entry {
                addr: word(at),
                len: word(at + 4),
                offset: word(at + 8),
            };
            let in_slot = e.offset as usize >= HEADER_SIZE
                && e.offset.checked_add(e.len).is_some_and(|end| end <= length);
            let in_dram = e.addr >= layout.load_range.start
                && e.addr
                    .checked_add(e.len)
                    .is_some_and(|end| end <= layout.load_range.end);
            if !in_slot || !in_dram || e.addr % 4 != 0 {
                return Err(Error::BadEntry(i));
            }
        }
        if !entries[..count].iter().any(|e| e.addr == entry) {
            return Err(Error::NoProgram);
        }
        let mut digest = [0; 32];
        digest.copy_from_slice(&bytes[DIGEST]);
        Ok(Self {
            entry,
            length,
            digest,
            count,
            entries,
        })
    }

    /// What to copy to DRAM, in order.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries[..self.count]
    }

    /// Starts checking the digest: feed it each entry's bytes in order.
    #[must_use]
    pub fn verifier(&self) -> Verifier {
        let mut sha = Sha256::new();
        sha.update(self.to_bytes(&[0; 32]));
        Verifier {
            sha,
            digest: self.digest,
        }
    }

    fn to_bytes(&self, digest: &[u8; 32]) -> [u8; HEADER_SIZE] {
        let mut out = [0xFF; HEADER_SIZE];
        out[..4].copy_from_slice(&MAGIC);
        out[4..8].copy_from_slice(&self.entry.to_le_bytes());
        // Lossless: at most MAX_ENTRIES.
        #[expect(clippy::cast_possible_truncation, reason = "at most 16")]
        out[8..12].copy_from_slice(&(self.count as u32).to_le_bytes());
        out[12..16].copy_from_slice(&self.length.to_le_bytes());
        out[DIGEST].copy_from_slice(digest);
        for (i, e) in self.entries().iter().enumerate() {
            let at = 48 + 12 * i;
            out[at..at + 4].copy_from_slice(&e.addr.to_le_bytes());
            out[at + 4..at + 8].copy_from_slice(&e.len.to_le_bytes());
            out[at + 8..at + 12].copy_from_slice(&e.offset.to_le_bytes());
        }
        out
    }
}

/// Checks a slot's digest as its entries' bytes go by.
pub struct Verifier {
    sha: Sha256,
    digest: [u8; 32],
}

impl Verifier {
    /// Adds the next bytes, in entry order.
    pub fn update(&mut self, bytes: &[u8]) {
        self.sha.update(bytes);
    }

    /// Whether everything added matches the header's digest.
    ///
    /// # Errors
    ///
    /// [`Error::Digest`] if not.
    pub fn finish(self) -> Result<(), Error> {
        let digest: [u8; 32] = self.sha.finalize().into();
        if digest == self.digest {
            Ok(())
        } else {
            Err(Error::Digest)
        }
    }
}

/// Builds a slot for a board with this layout: the program, to load at
/// and start from `entry`, and files to load as `sunxi-run --data
/// ADDR=FILE` would, given as `(ADDR, bytes)`.
///
/// # Errors
///
/// [`Error`] if it does not fit a slot or an address is outside the
/// layout's [`load_range`](Layout::load_range) or unaligned.
#[cfg(any(feature = "alloc", test))]
pub fn build(
    layout: &Layout,
    entry: u32,
    program: &[u8],
    files: &[(u32, &[u8])],
) -> Result<alloc::vec::Vec<u8>, Error> {
    use alloc::vec::Vec;
    let too_big = |_| Error::BadLength;
    if files.len() >= MAX_ENTRIES {
        return Err(Error::BadEntry(MAX_ENTRIES));
    }
    let mut header = Header {
        entry,
        length: 0,
        digest: [0; 32],
        count: 1 + files.len(),
        entries: [Entry::default(); MAX_ENTRIES],
    };
    let mut body = Vec::new();
    let mut add = |i: usize, addr: u32, bytes: &[u8]| -> Result<(), Error> {
        let offset = u32::try_from(HEADER_SIZE + body.len()).map_err(too_big)?;
        body.extend_from_slice(bytes);
        let len = u32::try_from(HEADER_SIZE + body.len()).map_err(too_big)? - offset;
        header.entries[i] = Entry { addr, len, offset };
        body.resize(body.len().next_multiple_of(4), 0xFF);
        Ok(())
    };
    add(0, entry, program)?;
    for (i, (addr, bytes)) in files.iter().enumerate() {
        add(1 + i, *addr, &data_file(bytes)?)?;
    }
    header.length = u32::try_from(HEADER_SIZE + body.len()).map_err(too_big)?;
    let mut sha = Sha256::new();
    sha.update(header.to_bytes(&[0; 32]));
    for e in header.entries() {
        let at = e.offset as usize - HEADER_SIZE;
        sha.update(&body[at..at + e.len as usize]);
    }
    let digest: [u8; 32] = sha.finalize().into();
    let bytes = header.to_bytes(&digest);
    // The same checks the board makes, so a bad image fails here instead.
    Header::parse(&bytes, layout)?;
    let mut out = bytes.to_vec();
    out.extend(body);
    Ok(out)
}

/// A file as `sunxi-run --data` puts it in DRAM, and a slot stores it: its
/// length as a 32-bit little-endian word, then its bytes.
///
/// # Errors
///
/// [`Error::BadLength`] from 4 GiB up.
#[cfg(any(feature = "alloc", test))]
pub fn data_file(bytes: &[u8]) -> Result<alloc::vec::Vec<u8>, Error> {
    let len = u32::try_from(bytes.len()).map_err(|_| Error::BadLength)?;
    let mut out = len.to_le_bytes().to_vec();
    out.extend_from_slice(bytes);
    Ok(out)
}

/// A failed slot write or check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError<E> {
    /// The storage failed.
    Flash(E),
    /// More bytes than a slot holds.
    TooLong,
    /// What was written is not a bootable slot.
    Slot(Error),
}

/// Reads a slot's header and checks it against the layout.
///
/// # Errors
///
/// [`WriteError::Slot`] if it is not a valid header, [`WriteError::Flash`]
/// if the storage fails.
pub fn read_header<S: Storage>(
    storage: &mut S,
    layout: &Layout,
    slot: Slot,
) -> Result<Header, WriteError<S::Error>> {
    let mut bytes = [0; HEADER_SIZE];
    storage
        .read(layout.offset(slot), &mut bytes)
        .map_err(WriteError::Flash)?;
    Header::parse(&bytes, layout).map_err(WriteError::Slot)
}

/// For boot-select: copies `slot`'s program and files to DRAM, then checks
/// them against the slot's digest there. `dram` gives the memory for an
/// entry: `entry.len` bytes at `entry.addr`, which the header check has
/// confirmed lie in the layout's [`load_range`](Layout::load_range).
///
/// # Errors
///
/// [`WriteError::Slot`] if the slot is not bootable, [`WriteError::Flash`]
/// if the storage fails.
pub fn load<S: Storage, D: AsMut<[u8]>>(
    storage: &mut S,
    layout: &Layout,
    slot: Slot,
    mut dram: impl FnMut(&Entry) -> D,
) -> Result<Header, WriteError<S::Error>> {
    let header = read_header(storage, layout, slot)?;
    let mut verifier = header.verifier();
    for e in header.entries() {
        let mut dest = dram(e);
        let dest = dest.as_mut();
        storage
            .read(layout.offset(slot) + e.offset, dest)
            .map_err(WriteError::Flash)?;
        verifier.update(dest);
    }
    verifier.finish().map_err(WriteError::Slot)?;
    Ok(header)
}

/// Reads a slot's header and checks its digest against the entries' bytes
/// in storage, without loading them anywhere.
///
/// # Errors
///
/// [`WriteError::Slot`] if it is not bootable, [`WriteError::Flash`] if
/// the storage fails.
pub fn verify<S: Storage>(
    storage: &mut S,
    layout: &Layout,
    slot: Slot,
) -> Result<Header, WriteError<S::Error>> {
    let header = read_header(storage, layout, slot)?;
    let mut verifier = header.verifier();
    // Several blocks a read, so a block device reads most of them in one
    // go rather than one at a time.
    let mut chunk = [0; 4096];
    for e in header.entries() {
        let mut at = layout.offset(slot) + e.offset;
        let end = at + e.len;
        while at < end {
            // Lossless: at most 4096.
            #[expect(clippy::cast_possible_truncation, reason = "at most 4096")]
            let n = (end - at).min(chunk.len() as u32);
            let part = &mut chunk[..n as usize];
            storage.read(at, part).map_err(WriteError::Flash)?;
            verifier.update(part);
            at += n;
        }
    }
    verifier.finish().map_err(WriteError::Slot)?;
    Ok(header)
}

/// Writes a slot image from the start, in pieces as they arrive (from the
/// network, say). On NOR flash it erases each sector just before it is
/// first written.
pub struct SlotWriter<S> {
    storage: S,
    layout: Layout,
    slot: Slot,
    written: u32,
    erased: u32,
}

impl<S: Storage> SlotWriter<S> {
    /// Starts writing `slot`. Nothing changes on the flash until the first
    /// [`write`](Self::write); from then on the slot no longer boots until
    /// [`finish`](Self::finish) succeeds.
    pub fn new(storage: S, layout: &Layout, slot: Slot) -> Self {
        Self {
            storage,
            layout: layout.clone(),
            slot,
            written: 0,
            erased: 0,
        }
    }

    /// The slot being written.
    pub fn slot(&self) -> Slot {
        self.slot
    }

    /// Bytes written so far.
    pub fn written(&self) -> u32 {
        self.written
    }

    /// Writes the next bytes of the image.
    ///
    /// # Errors
    ///
    /// [`WriteError::TooLong`] past the end of the slot,
    /// [`WriteError::Flash`] if the storage fails.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), WriteError<S::Error>> {
        let end = u32::try_from(bytes.len())
            .ok()
            .and_then(|n| self.written.checked_add(n))
            .filter(|&end| end <= self.layout.slot_size)
            .ok_or(WriteError::TooLong)?;
        let erase = S::ERASE_SIZE;
        while erase > 0 && self.erased < end {
            let at = self.layout.offset(self.slot) + self.erased;
            self.storage
                .erase(at, at + erase)
                .map_err(WriteError::Flash)?;
            self.erased += erase;
        }
        self.storage
            .write(self.layout.offset(self.slot) + self.written, bytes)
            .map_err(WriteError::Flash)?;
        self.written = end;
        Ok(())
    }

    /// Writes out anything held back, checks that what was written is a
    /// whole, bootable slot, and gives the storage back with the slot's
    /// header. Ask for the slot to be tried
    /// next ([`BootLog::try_slot`](crate::log::BootLog::try_slot)) only
    /// after this succeeds.
    ///
    /// # Errors
    ///
    /// [`WriteError::Slot`] if the slot is not bootable or not all of it
    /// was written, [`WriteError::Flash`] if the storage fails.
    pub fn finish(mut self) -> Result<(S, Header), WriteError<S::Error>> {
        self.storage.flush().map_err(WriteError::Flash)?;
        let header = verify(&mut self.storage, &self.layout, self.slot)?;
        if header.length != self.written {
            return Err(WriteError::Slot(Error::BadLength));
        }
        Ok((self.storage, header))
    }

    /// Gives the storage back, abandoning the write.
    pub fn into_inner(self) -> S {
        self.storage
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Card, Flash, LAYOUT};
    use crate::storage::Blocks;

    const ENTRY: u32 = 0x4000_0000;

    fn image() -> alloc::vec::Vec<u8> {
        build(
            &LAYOUT,
            ENTRY,
            b"program!",
            &[(0x4100_0000, b"firmware"), (0x4120_0000, b"ini")],
        )
        .unwrap()
    }

    #[test]
    fn built_slot_parses_and_verifies() {
        let image = image();
        let header = Header::parse(image[..HEADER_SIZE].try_into().unwrap(), &LAYOUT).unwrap();
        assert_eq!(header.entry, ENTRY);
        assert_eq!(header.length as usize, image.len());
        let e = header.entries();
        assert_eq!(e.len(), 3);
        assert_eq!(
            &image[e[0].offset as usize..][..e[0].len as usize],
            b"program!"
        );
        // Files carry their length, as sunxi-run's --data puts them.
        assert_eq!(
            &image[e[2].offset as usize..][..e[2].len as usize],
            b"\x03\0\0\0ini"
        );
        let mut v = header.verifier();
        for e in e {
            v.update(&image[e.offset as usize..][..e.len as usize]);
        }
        assert_eq!(v.finish(), Ok(()));
    }

    #[test]
    fn writer_writes_a_slot_that_verifies() {
        let image = image();
        let mut w = SlotWriter::new(Flash::new(), &LAYOUT, Slot::B);
        for piece in image.chunks(5) {
            w.write(piece).unwrap();
        }
        let (mut flash, header) = w.finish().unwrap();
        assert_eq!(header.length as usize, image.len());
        assert!(
            verify(&mut flash, &LAYOUT, Slot::A)
                .is_err_and(|e| e == WriteError::Slot(Error::Empty))
        );
    }

    #[test]
    fn writer_writes_a_slot_to_a_block_device() {
        let image = image();
        // The slots at the same offsets as on the flash: 16 MiB of card.
        let mut w = SlotWriter::new(Blocks::new(Card::new(32 * 1024)), &LAYOUT, Slot::B);
        for piece in image.chunks(700) {
            w.write(piece).unwrap();
        }
        let (mut card, header) = w.finish().unwrap();
        assert_eq!(header.length as usize, image.len());
        assert_eq!(verify(&mut card, &LAYOUT, Slot::B).unwrap(), header);
        let at = LAYOUT.offset(Slot::B) as usize;
        assert_eq!(
            &card.into_inner().unwrap().bytes[at..][..image.len()],
            image
        );
    }

    #[test]
    fn load_copies_each_entry_and_checks_them() {
        let image = image();
        let mut w = SlotWriter::new(Flash::new(), &LAYOUT, Slot::A);
        w.write(&image).unwrap();
        let (mut flash, header) = w.finish().unwrap();
        let mut dram: alloc::vec::Vec<_> = header
            .entries()
            .iter()
            .map(|e| alloc::vec![0; e.len as usize])
            .collect();
        let mut next = dram.iter_mut();
        let mut asked = alloc::vec::Vec::new();
        let loaded = load(&mut flash, &LAYOUT, Slot::A, |e| {
            asked.push(e.addr);
            next.next().unwrap().as_mut_slice()
        });
        assert_eq!(loaded, Ok(header));
        assert_eq!(asked, [ENTRY, 0x4100_0000, 0x4120_0000]);
        assert_eq!(dram[0], b"program!");
        assert_eq!(dram[2], b"\x03\0\0\0ini");
    }

    #[test]
    fn load_fails_a_slot_changed_since_it_was_written() {
        let mut image = image();
        let last = image.len() - 2;
        image[last] ^= 1;
        let mut flash = Flash::new();
        flash.fill(LAYOUT.offset(Slot::B), &image);
        let loaded = load(
            &mut flash,
            &LAYOUT,
            Slot::B,
            |e| alloc::vec![0; e.len as usize],
        );
        assert_eq!(loaded, Err(WriteError::Slot(Error::Digest)));
    }

    #[test]
    fn a_changed_byte_fails_the_digest() {
        let mut image = image();
        // The last byte is padding, outside the digest; this one is not.
        let last = image.len() - 2;
        image[last] ^= 1;
        let mut w = SlotWriter::new(Flash::new(), &LAYOUT, Slot::A);
        w.write(&image).unwrap();
        assert_eq!(w.finish().unwrap_err(), WriteError::Slot(Error::Digest));
    }

    #[test]
    fn a_short_write_does_not_verify() {
        let image = image();
        let mut w = SlotWriter::new(Flash::new(), &LAYOUT, Slot::A);
        w.write(&image[..image.len() - 3]).unwrap();
        assert_eq!(w.finish().unwrap_err(), WriteError::Slot(Error::Digest));
    }

    #[test]
    fn overwriting_a_slot_erases_it_first() {
        let mut flash = Flash::new();
        flash.fill(LAYOUT.offset(Slot::A), &[0; 8192]);
        let mut w = SlotWriter::new(flash, &LAYOUT, Slot::A);
        w.write(&image()).unwrap();
        assert!(w.finish().is_ok());
    }

    #[test]
    fn bad_headers_are_refused() {
        let good = image();
        let header = |f: &dyn Fn(&mut [u8])| {
            let mut h: [u8; HEADER_SIZE] = good[..HEADER_SIZE].try_into().unwrap();
            f(&mut h);
            Header::parse(&h, &LAYOUT)
        };
        assert_eq!(header(&|h| h.fill(0xFF)), Err(Error::Empty));
        assert_eq!(header(&|h| h[4] = 4), Err(Error::NoProgram));
        assert_eq!(
            header(&|h| h[12..16].copy_from_slice(&(LAYOUT.slot_size + 1).to_le_bytes())),
            Err(Error::BadLength)
        );
        // An entry into boot-select's own DRAM.
        assert_eq!(
            header(&|h| h[48 + 12..52 + 12].copy_from_slice(&0x7F00_0000u32.to_le_bytes())),
            Err(Error::BadEntry(1))
        );
        assert_eq!(
            build(&LAYOUT, ENTRY, b"x", &[(0x4100_0002, b"y")]),
            Err(Error::BadEntry(1))
        );
        assert_eq!(
            build(&LAYOUT, 0x3000_0000, b"x", &[]),
            Err(Error::BadEntry(0))
        );
    }
}
