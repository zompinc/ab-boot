//! The loader's side: a parser that takes the bytes the PC sends and says
//! what to do, and [`store`], which writes a slot while the PC waits.
//!
//! The loader feeds [`Receiver::feed`] what its USB serial port receives,
//! and acts on each [`Action`]: sends a reply, or stops USB and runs a
//! program, stores a slot, boots one. Memory is reached through the board's
//! [`Memory`], so this crate needs no `unsafe`.

use core::cell::Cell;

use ab_boot::{
    Layout, Slot,
    slot::{SlotWriter, WriteError},
    storage::{Storage, Ticking},
};

use crate::{
    BAD_COMMAND, BAD_CRC, BOOT, HELLO, Header, OK, OUT_OF_RANGE, REPLY_BYTES, RUN, STORE, WRITE,
    crc32, hello, reply,
};

/// The memory the PC may write programs and slot images to: the board's
/// map, less the loader itself.
pub trait Memory {
    /// Whether `len` bytes at `address` lie in memory programs may use.
    fn allowed(&self, address: u64, len: u64) -> bool;

    /// Writes `bytes` at `address`, a range [`allowed`](Self::allowed)
    /// accepted.
    fn write(&mut self, address: u64, bytes: &[u8]);

    /// The `len` bytes at `address`, a range [`allowed`](Self::allowed)
    /// accepted: the slot image to store.
    fn read(&self, address: u64, len: usize) -> &[u8];
}

/// What a command asks of the loader.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Nothing yet: the command is not all here.
    None,
    /// Send the reply.
    Reply([u8; REPLY_BYTES]),
    /// A write arrived whole and its CRC matched: send the reply.
    Wrote {
        /// Where it went.
        address: u64,
        /// How many bytes.
        length: u32,
        /// The reply to send.
        reply: [u8; REPLY_BYTES],
    },
    /// Send the reply, let the PC close the port, stop USB and run the
    /// program at `entry` with `x0` = 0.
    Run {
        /// Where the program starts.
        entry: u64,
        /// The reply to send first.
        reply: [u8; REPLY_BYTES],
    },
    /// Store the slot image at `address` (see [`store`]), then send its
    /// reply: [`STORE_FAILED`](crate::STORE_FAILED), or [`OK`] with the
    /// slot's index. The range is checked.
    Store {
        /// Where the image is.
        address: u64,
        /// Its length.
        length: u32,
    },
    /// Send the reply, let the PC close the port, stop USB and boot the
    /// slot the boot log names.
    Boot([u8; REPLY_BYTES]),
}

/// What the bytes from the PC are building.
#[derive(Clone, Copy, Debug)]
enum State {
    /// A header, `got` bytes of it so far.
    Header {
        got: usize,
        bytes: [u8; Header::BYTES],
    },
    /// A write's payload: `done` bytes so far, and their CRC; `keep` false
    /// to read past one whose range was refused.
    Payload {
        header: Header,
        done: u32,
        crc: u32,
        keep: bool,
    },
}

const NEW_HEADER: State = State::Header {
    got: 0,
    bytes: [0; Header::BYTES],
};

/// Parses the stream from the PC.
#[derive(Clone, Debug)]
pub struct Receiver {
    board: [u8; 4],
    state: State,
}

impl Receiver {
    /// A parser for a loader on `board`, which [`HELLO`] answers with:
    /// four ASCII bytes, such as `RZ3W` for the Radxa ZERO 3W.
    #[must_use]
    pub const fn new(board: [u8; 4]) -> Self {
        Self {
            board,
            state: NEW_HEADER,
        }
    }

    /// Takes bytes from the start of `bytes` until a command is complete:
    /// how many it took, and what to do. Call it again with the rest.
    pub fn feed<M: Memory>(&mut self, bytes: &[u8], memory: &mut M) -> (usize, Action) {
        let mut taken = 0;
        while taken < bytes.len() {
            let rest = &bytes[taken..];
            match &mut self.state {
                State::Header { got, bytes: header } => {
                    let n = (Header::BYTES - *got).min(rest.len());
                    header[*got..*got + n].copy_from_slice(&rest[..n]);
                    *got += n;
                    taken += n;
                    if *got == Header::BYTES {
                        let parsed = Header::parse(header);
                        self.state = NEW_HEADER;
                        let action = self.command(parsed, memory);
                        if action != Action::None {
                            return (taken, action);
                        }
                    }
                }
                State::Payload {
                    header,
                    done,
                    crc,
                    keep,
                } => {
                    // Lossless: the rest of a u32 length.
                    let n = ((header.length - *done) as usize).min(rest.len());
                    let chunk = &rest[..n];
                    if *keep {
                        memory.write(header.address + u64::from(*done), chunk);
                        *crc = crc32(*crc, chunk);
                    }
                    #[expect(clippy::cast_possible_truncation, reason = "n <= length, a u32")]
                    {
                        *done += n as u32;
                    }
                    taken += n;
                    if *done == header.length {
                        let action = if !*keep {
                            Action::Reply(reply(OUT_OF_RANGE, 0))
                        } else if *crc == header.crc {
                            Action::Wrote {
                                address: header.address,
                                length: header.length,
                                reply: reply(OK, *crc),
                            }
                        } else {
                            Action::Reply(reply(BAD_CRC, *crc))
                        };
                        self.state = NEW_HEADER;
                        return (taken, action);
                    }
                }
            }
        }
        (taken, Action::None)
    }

    /// Acts on a header.
    fn command<M: Memory>(&mut self, parsed: Result<Header, u32>, memory: &M) -> Action {
        let header = match parsed {
            Ok(h) => h,
            Err(status) => return Action::Reply(reply(status, 0)),
        };
        let fits = memory.allowed(header.address, u64::from(header.length));
        match header.command {
            HELLO => Action::Reply(hello(self.board)),
            WRITE if header.length == 0 => {
                Action::Reply(reply(if fits { OK } else { OUT_OF_RANGE }, 0))
            }
            WRITE => {
                self.state = State::Payload {
                    header,
                    done: 0,
                    crc: 0,
                    keep: fits,
                };
                Action::None
            }
            RUN if memory.allowed(header.address, 4) => Action::Run {
                entry: header.address,
                reply: reply(OK, 0),
            },
            STORE if header.length > 0 && fits => Action::Store {
                address: header.address,
                length: header.length,
            },
            RUN | STORE => Action::Reply(reply(OUT_OF_RANGE, 0)),
            BOOT => Action::Boot(reply(OK, 0)),
            _ => Action::Reply(reply(BAD_COMMAND, 0)),
        }
    }
}

/// How much of a slot image goes to storage at a time.
pub const STORE_PIECE: usize = 64 * 1024;

/// Writes `image` to `slot` and checks it there, calling `tick` with the
/// bytes written so far before each storage operation. The loader serves
/// USB in `tick`, and sends [`BUSY`](crate::BUSY) once a
/// [`BUSY_INTERVAL_US`](crate::BUSY_INTERVAL_US) has passed since the last.
/// Ask the boot log to try the slot only once this succeeds.
///
/// # Errors
///
/// As [`SlotWriter`]: the storage failed, or the image is not a slot.
pub fn store<S: Storage>(
    storage: S,
    layout: &Layout,
    slot: Slot,
    image: &[u8],
    mut tick: impl FnMut(u32),
) -> Result<S, WriteError<S::Error>> {
    let progress = Cell::new(0);
    let ticking = Ticking::new(storage, || tick(progress.get()));
    let mut writer = SlotWriter::new(ticking, layout, slot);
    for piece in image.chunks(STORE_PIECE) {
        writer.write(piece)?;
        progress.set(writer.written());
    }
    let (storage, _) = writer.finish()?;
    Ok(storage.into_inner())
}

/// When the next [`BUSY`](crate::BUSY) is due.
#[derive(Clone, Copy, Debug)]
pub struct BusyTimer {
    next_us: u64,
}

impl BusyTimer {
    /// Starts at `now_us`, a microsecond clock.
    #[must_use]
    pub const fn new(now_us: u64) -> Self {
        Self {
            next_us: now_us + crate::BUSY_INTERVAL_US,
        }
    }

    /// Whether to send [`BUSY`](crate::BUSY) now; if so, the next is due an
    /// interval later.
    pub fn due(&mut self, now_us: u64) -> bool {
        let due = now_us >= self.next_us;
        if due {
            self.next_us = now_us + crate::BUSY_INTERVAL_US;
        }
        due
    }
}

#[cfg(test)]
pub(crate) mod tests {
    extern crate alloc;
    use alloc::vec::Vec;

    use super::*;
    use crate::{BAD_MAGIC, Reply};

    /// 1 MiB at 0x1000, the rest refused.
    pub(crate) struct Ram(pub Vec<u8>);

    pub(crate) const RAM_AT: u64 = 0x1000;

    impl Ram {
        pub(crate) fn new() -> Self {
            Self(alloc::vec![0; 1 << 20])
        }
    }

    impl Memory for Ram {
        fn allowed(&self, address: u64, len: u64) -> bool {
            address >= RAM_AT
                && address
                    .checked_add(len)
                    .is_some_and(|end| end <= RAM_AT + self.0.len() as u64)
        }

        fn write(&mut self, address: u64, bytes: &[u8]) {
            let at = usize::try_from(address - RAM_AT).unwrap();
            self.0[at..at + bytes.len()].copy_from_slice(bytes);
        }

        fn read(&self, address: u64, len: usize) -> &[u8] {
            let at = usize::try_from(address - RAM_AT).unwrap();
            &self.0[at..at + len]
        }
    }

    fn header(command: u32, address: u64, payload: &[u8]) -> [u8; Header::BYTES] {
        Header {
            command,
            address,
            length: u32::try_from(payload.len()).unwrap(),
            crc: crc32(0, payload),
        }
        .to_bytes()
    }

    /// Feeds all of `bytes`, a byte at a time, and collects the actions.
    fn actions(rx: &mut Receiver, bytes: &[u8], ram: &mut Ram) -> Vec<Action> {
        let mut out = Vec::new();
        for b in bytes.chunks(1) {
            let (n, a) = rx.feed(b, ram);
            assert_eq!(n, 1);
            if a != Action::None {
                out.push(a);
            }
        }
        out
    }

    #[test]
    fn hello_answers_with_the_board() {
        let mut rx = Receiver::new(*b"TEST");
        let a = actions(&mut rx, &header(HELLO, 0, &[]), &mut Ram::new());
        let [Action::Reply(r)] = a[..] else {
            panic!("{a:?}")
        };
        let r = Reply::parse(&r).unwrap();
        assert_eq!((r.status, r.value, &r.board), (OK, 3, b"TEST"));
    }

    #[test]
    fn a_write_lands_and_is_checked() {
        let (mut rx, mut ram) = (Receiver::new(*b"TEST"), Ram::new());
        let mut stream = header(WRITE, RAM_AT + 16, b"hello").to_vec();
        stream.extend_from_slice(b"hello");
        let a = actions(&mut rx, &stream, &mut ram);
        assert_eq!(
            a,
            [Action::Wrote {
                address: RAM_AT + 16,
                length: 5,
                reply: reply(OK, crc32(0, b"hello")),
            }]
        );
        assert_eq!(&ram.0[16..21], b"hello");
    }

    #[test]
    fn a_bad_crc_is_refused() {
        let (mut rx, mut ram) = (Receiver::new(*b"TEST"), Ram::new());
        let mut stream = header(WRITE, RAM_AT, b"hello").to_vec();
        stream.extend_from_slice(b"jello");
        let a = actions(&mut rx, &stream, &mut ram);
        assert_eq!(a, [Action::Reply(reply(BAD_CRC, crc32(0, b"jello")))]);
    }

    #[test]
    fn a_refused_write_is_read_past() {
        let (mut rx, mut ram) = (Receiver::new(*b"TEST"), Ram::new());
        let mut stream = header(WRITE, 0, b"hello").to_vec();
        stream.extend_from_slice(b"hello");
        stream.extend_from_slice(&header(HELLO, 0, &[]));
        let a = actions(&mut rx, &stream, &mut ram);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0], Action::Reply(reply(OUT_OF_RANGE, 0)));
        assert_eq!(a[1], Action::Reply(hello(*b"TEST")));
        assert!(ram.0.iter().all(|&b| b == 0));
    }

    #[test]
    fn feed_stops_at_each_command() {
        let (mut rx, mut ram) = (Receiver::new(*b"TEST"), Ram::new());
        let mut stream = header(HELLO, 0, &[]).to_vec();
        stream.extend_from_slice(&header(BOOT, 0, &[]));
        let (n, a) = rx.feed(&stream, &mut ram);
        assert_eq!((n, a), (Header::BYTES, Action::Reply(hello(*b"TEST"))));
        let (n, a) = rx.feed(&stream[n..], &mut ram);
        assert_eq!((n, a), (Header::BYTES, Action::Boot(reply(OK, 0))));
    }

    #[test]
    fn run_and_store_check_their_range() {
        let (mut rx, mut ram) = (Receiver::new(*b"TEST"), Ram::new());
        let mut run = |address| {
            let mut h = header(RUN, address, &[]);
            h[16..20].fill(0);
            actions(&mut rx, &h, &mut ram)
        };
        assert_eq!(
            run(RAM_AT),
            [Action::Run {
                entry: RAM_AT,
                reply: reply(OK, 0)
            }]
        );
        assert_eq!(run(0), [Action::Reply(reply(OUT_OF_RANGE, 0))]);
        let mut store = |address, length: u32| {
            let mut h = header(STORE, address, &[]);
            h[16..20].copy_from_slice(&length.to_le_bytes());
            actions(&mut rx, &h, &mut ram)
        };
        assert_eq!(
            store(RAM_AT, 100),
            [Action::Store {
                address: RAM_AT,
                length: 100
            }]
        );
        assert_eq!(store(RAM_AT, 0), [Action::Reply(reply(OUT_OF_RANGE, 0))]);
        assert_eq!(
            store(RAM_AT, 2 << 20),
            [Action::Reply(reply(OUT_OF_RANGE, 0))]
        );
    }

    #[test]
    fn bad_magic_and_unknown_commands() {
        let (mut rx, mut ram) = (Receiver::new(*b"TEST"), Ram::new());
        let a = actions(&mut rx, &[0; Header::BYTES], &mut ram);
        assert_eq!(a, [Action::Reply(reply(BAD_MAGIC, 0))]);
        let a = actions(&mut rx, &header(99, 0, &[]), &mut ram);
        assert_eq!(a, [Action::Reply(reply(BAD_COMMAND, 0))]);
    }

    /// An SD card's worth of blocks, in memory.
    pub(crate) struct Card(pub Vec<u8>);

    impl Storage for Card {
        type Error = ();
        const ERASE_SIZE: u32 = 0;

        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), ()> {
            let at = offset as usize;
            bytes.copy_from_slice(&self.0[at..at + bytes.len()]);
            Ok(())
        }

        fn erase(&mut self, _: u32, _: u32) -> Result<(), ()> {
            Ok(())
        }

        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), ()> {
            let at = offset as usize;
            self.0[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), ()> {
            Ok(())
        }
    }

    pub(crate) const LAYOUT: Layout = Layout {
        slots: [0x1_0000, 0x50_0000],
        slot_size: 0x40_0000,
        load_range: 0..0x1000_0000,
        log: ab_boot::LogArea {
            at: [0, 0x8000],
            size: 512,
        },
    };

    #[test]
    fn store_writes_a_slot_and_reports_progress() {
        let program: Vec<u8> = (0..300_000u32).map(|i| (i * 7).to_le_bytes()[0]).collect();
        let image = ab_boot::slot::build(&LAYOUT, 0, &program, &[]).unwrap();
        let mut seen = Vec::new();
        let card = store(
            Card(alloc::vec![0; 0x90_0000]),
            &LAYOUT,
            Slot::B,
            &image,
            |p| {
                seen.push(p);
            },
        )
        .unwrap();
        let mut card = card;
        ab_boot::slot::verify(&mut card, &LAYOUT, Slot::B).unwrap();
        // Progress starts at 0, grows a piece at a time, and ends whole
        // for the read-back.
        assert_eq!(seen[0], 0);
        assert!(seen.windows(2).all(|w| w[0] <= w[1]));
        assert!(seen.contains(&u32::try_from(STORE_PIECE).unwrap()));
        assert_eq!(*seen.last().unwrap(), u32::try_from(image.len()).unwrap());
    }

    #[test]
    fn store_refuses_what_is_not_a_slot() {
        let junk = alloc::vec![0xAB; 5000];
        let r = store(
            Card(alloc::vec![0; 0x90_0000]),
            &LAYOUT,
            Slot::A,
            &junk,
            |_| {},
        );
        assert!(matches!(r, Err(WriteError::Slot(_))));
    }

    #[test]
    fn busy_comes_each_interval() {
        let mut t = BusyTimer::new(0);
        assert!(!t.due(999_999));
        assert!(t.due(1_000_000));
        assert!(!t.due(1_500_000));
        assert!(t.due(2_000_001));
    }
}
