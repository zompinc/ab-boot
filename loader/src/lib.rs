//! The USB protocol between a board's resident loader and the PC.
//!
//! The loader is a program that stays in memory and shows up on USB as a
//! serial port. The PC writes a program to DRAM through it and runs it, or
//! stores an ab-boot slot image and boots it. A program the loader started
//! can hand the board back to it. `PROTOCOL.md` beside this crate has every
//! byte; this crate is that document in code:
//!
//! - this module: the header, the replies and the CRC, which both sides use;
//! - [`device`]: the loader's side, a command parser behind a [`device::Memory`]
//!   trait, and [`device::store`], which writes a slot while the PC waits;
//! - `host` (feature `std`): the PC's side, a client over any port.
//!
//! The chip-specific parts stay in each HAL: the USB device controller,
//! the memory map, how a program gets back to the loader, the watchdog and
//! the storage driver.

#![no_std]

#[cfg(feature = "std")]
extern crate std;

pub mod device;
#[cfg(feature = "std")]
pub mod host;

/// The loader's USB vendor ID: pid.codes.
pub const VID: u16 = 0x1209;
/// The loader's USB product ID: a pid.codes test ID.
pub const PID: u16 = 0x0010;
/// How a loader's USB serial number ends (`rockchip-hal-loader`,
/// `sunxi-hal-loader`): what tells it from a program's serial port with
/// the same IDs.
pub const SERIAL_SUFFIX: &str = "-loader";

/// Whether a USB serial number is a loader's, ignoring case.
#[must_use]
pub fn is_loader_serial(serial: &str) -> bool {
    let (s, suffix) = (serial.as_bytes(), SERIAL_SUFFIX.as_bytes());
    s.len() > suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// The magic that starts every header and reply, on every chip.
pub const MAGIC: [u8; 4] = *b"RKL1";
/// The protocol's version, which [`HELLO`] answers with. Version 2 added
/// [`STORE`] and [`BOOT`]; version 3 [`BUSY`] and the board in
/// [`HELLO`]'s reply.
pub const VERSION: u32 = 3;

/// Asks for the version and the board.
pub const HELLO: u32 = 1;
/// Writes the payload at `address`.
pub const WRITE: u32 = 2;
/// Runs the program at `address`: the loader stops its USB device and jumps.
pub const RUN: u32 = 3;
/// Stores the slot image of `length` bytes at `address`, written before
/// with [`WRITE`], to the slot not confirmed, to boot next on trial.
/// Replies with the slot's index.
pub const STORE: u32 = 4;
/// Boots the slot the boot log names, as at power-up with no PC.
pub const BOOT: u32 = 5;

/// The command succeeded.
pub const OK: u32 = 0;
/// The header did not start with [`MAGIC`].
pub const BAD_MAGIC: u32 = 1;
/// An unknown command.
pub const BAD_COMMAND: u32 = 2;
/// A write, run or store outside the memory programs may use.
pub const OUT_OF_RANGE: u32 = 3;
/// The payload's CRC-32 did not match.
pub const BAD_CRC: u32 = 4;
/// [`STORE`] failed: no storage, a storage error, or not a valid slot
/// image. The loader's console says which.
pub const STORE_FAILED: u32 = 5;
/// Not an answer: the command is still running, and its reply follows.
/// Sent at least each [`BUSY_INTERVAL_US`] during [`STORE`], with the
/// image's bytes written so far as the value.
pub const BUSY: u32 = 6;
/// How often a long command sends [`BUSY`], at least.
pub const BUSY_INTERVAL_US: u64 = 1_000_000;

/// A command's header.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    /// [`HELLO`], [`WRITE`], [`RUN`], [`STORE`] or [`BOOT`].
    pub command: u32,
    /// Where to write, what to run, or where the image to store is.
    pub address: u64,
    /// The payload's length, or the image's for [`STORE`].
    pub length: u32,
    /// The payload's CRC-32; 0 without one.
    pub crc: u32,
}

impl Header {
    /// Its length on the wire.
    pub const BYTES: usize = 24;

    /// Its bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[0..4].copy_from_slice(&MAGIC);
        b[4..8].copy_from_slice(&self.command.to_le_bytes());
        b[8..16].copy_from_slice(&self.address.to_le_bytes());
        b[16..20].copy_from_slice(&self.length.to_le_bytes());
        b[20..24].copy_from_slice(&self.crc.to_le_bytes());
        b
    }

    /// From its bytes.
    ///
    /// # Errors
    ///
    /// [`BAD_MAGIC`].
    pub fn parse(b: &[u8; Self::BYTES]) -> Result<Self, u32> {
        if b[0..4] != MAGIC {
            return Err(BAD_MAGIC);
        }
        Ok(Self {
            command: word(b, 4),
            address: u64::from(word(b, 8)) | u64::from(word(b, 12)) << 32,
            length: word(b, 16),
            crc: word(b, 20),
        })
    }
}

/// The little-endian word at `at`.
fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// A reply's length on the wire.
pub const REPLY_BYTES: usize = 16;

/// A reply: [`MAGIC`], a status and a value (the CRC-32 the loader computed
/// for [`WRITE`], the slot for [`STORE`]), then 4 zero bytes.
#[must_use]
pub fn reply(status: u32, value: u32) -> [u8; REPLY_BYTES] {
    let mut b = [0; REPLY_BYTES];
    b[0..4].copy_from_slice(&MAGIC);
    b[4..8].copy_from_slice(&status.to_le_bytes());
    b[8..12].copy_from_slice(&value.to_le_bytes());
    b
}

/// [`HELLO`]'s reply: [`VERSION`], then the board in the last 4 bytes.
#[must_use]
pub fn hello(board: [u8; 4]) -> [u8; REPLY_BYTES] {
    let mut b = reply(OK, VERSION);
    b[12..16].copy_from_slice(&board);
    b
}

/// A reply, read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reply {
    /// [`OK`], an error, or [`BUSY`].
    pub status: u32,
    /// What the command answers.
    pub value: u32,
    /// The board, in [`HELLO`]'s reply from version 3; zero otherwise.
    pub board: [u8; 4],
}

impl Reply {
    /// From its bytes; `None` without [`MAGIC`].
    #[must_use]
    pub fn parse(b: &[u8; REPLY_BYTES]) -> Option<Self> {
        (b[0..4] == MAGIC).then(|| Self {
            status: word(b, 4),
            value: word(b, 8),
            board: [b[12], b[13], b[14], b[15]],
        })
    }
}

/// CRC-32 (IEEE, as gzip uses), continued from `crc` (0 to start).
#[must_use]
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    #[expect(clippy::cast_possible_truncation, reason = "i is below 256")]
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    !data.iter().fold(!crc, |c, &b| {
        TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips() {
        let h = Header {
            command: WRITE,
            address: 0xfdcc_1000_0000_1234,
            length: 1234,
            crc: 0xDEAD_BEEF,
        };
        assert_eq!(Header::parse(&h.to_bytes()), Ok(h));
        let mut bad = h.to_bytes();
        bad[0] = b'X';
        assert_eq!(Header::parse(&bad), Err(BAD_MAGIC));
    }

    #[test]
    fn hello_names_the_version_and_board() {
        let r = Reply::parse(&hello(*b"RZ3W")).unwrap();
        assert_eq!((r.status, r.value, &r.board), (OK, 3, b"RZ3W"));
        assert_eq!(Reply::parse(&reply(BUSY, 7)).unwrap().board, [0; 4]);
        assert_eq!(Reply::parse(&[0; REPLY_BYTES]), None);
    }

    #[test]
    fn crc_is_gzip_s() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
    }

    #[test]
    fn loader_serials() {
        assert!(is_loader_serial("rockchip-hal-loader"));
        assert!(is_loader_serial("SUNXI-HAL-LOADER"));
        assert!(!is_loader_serial("rockchip-hal"));
        assert!(!is_loader_serial("-loader"));
    }
}
