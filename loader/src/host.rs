//! The PC's side: a [`Client`] over the loader's serial port, or anything
//! else that reads and writes. Finding the port is the tool's job: it has
//! the IDs [`VID`](crate::VID) and [`PID`](crate::PID) and a serial number
//! that [`is_loader_serial`](crate::is_loader_serial) accepts.

use std::fmt;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use crate::{BOOT, BUSY, HELLO, Header, OK, REPLY_BYTES, RUN, Reply, STORE, VERSION, WRITE, crc32};

/// How long the loader may take to answer, or to send
/// [`BUSY`] again. A write's reply comes after its whole
/// payload.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How much of a payload goes to the port at a time.
const PIECE: usize = 64 * 1024;

/// What went wrong.
#[derive(Debug)]
pub enum Error {
    /// The port failed.
    Io(io::Error),
    /// No reply came within [`REPLY_TIMEOUT`].
    NoAnswer {
        /// The command sent.
        command: u32,
    },
    /// What came back was not a reply: not a loader.
    NotAReply([u8; REPLY_BYTES]),
    /// The loader refused the command.
    Refused {
        /// The command sent.
        command: u32,
        /// Its address.
        address: u64,
        /// The status it answered.
        status: u32,
        /// The value it answered.
        value: u32,
    },
    /// The loader speaks a newer version than this crate.
    Version(u32),
    /// The command needs a newer loader.
    TooOld {
        /// The version the command needs.
        needs: u32,
        /// The loader's.
        have: u32,
    },
    /// A payload over 4 GiB.
    TooLong,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "the loader's port: {e}"),
            Self::NoAnswer { command } => write!(
                f,
                "the loader did not answer command {command} within {} s",
                REPLY_TIMEOUT.as_secs()
            ),
            Self::NotAReply(b) => write!(f, "the loader answered {b:02x?}, not a reply"),
            Self::Refused {
                command,
                address,
                status,
                value,
            } => write!(
                f,
                "the loader refused command {command} at {address:#x}: {} ({value:#x})",
                status_text(*status)
            ),
            Self::Version(v) => write!(
                f,
                "the loader speaks version {v}, this tool up to {VERSION}"
            ),
            Self::TooOld { needs, have } => write!(
                f,
                "this needs loader version {needs}; the board's is version {have}: update the \
                 loader"
            ),
            Self::TooLong => write!(f, "a payload over 4 GiB"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// What a status means.
#[must_use]
pub fn status_text(status: u32) -> &'static str {
    match status {
        crate::OK => "OK",
        crate::BAD_MAGIC => "bad magic",
        crate::BAD_COMMAND => "unknown command",
        crate::OUT_OF_RANGE => "outside the memory programs may use",
        crate::BAD_CRC => "CRC mismatch",
        crate::STORE_FAILED => "the store failed; the board's console says why",
        crate::BUSY => "busy",
        _ => "unknown status",
    }
}

/// Reads replies from `port` until one is not [`BUSY`],
/// calling `busy` with each one's value; `None` when nothing comes for
/// `timeout`. Reads that time out are waited through.
///
/// # Errors
///
/// The port failed.
pub fn await_reply<R: Read + ?Sized>(
    port: &mut R,
    timeout: Duration,
    mut busy: impl FnMut(u32),
) -> io::Result<Option<[u8; REPLY_BYTES]>> {
    let mut reply = [0u8; REPLY_BYTES];
    let mut got = 0;
    let mut start = Instant::now();
    loop {
        match port.read(&mut reply[got..]) {
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e),
        }
        if got == reply.len() {
            match Reply::parse(&reply) {
                Some(r) if r.status == BUSY => {
                    busy(r.value);
                    got = 0;
                    start = Instant::now();
                    continue;
                }
                _ => return Ok(Some(reply)),
            }
        }
        if start.elapsed() > timeout {
            return Ok(None);
        }
    }
}

/// The loader, through a port.
pub struct Client<P> {
    port: P,
    version: u32,
    board: Option<[u8; 4]>,
}

impl<P: Read + Write> Client<P> {
    /// Says [`HELLO`] on `port` and checks the answer. Give the port a
    /// short read timeout (100 ms, say): reads that time out are retried
    /// until [`REPLY_TIMEOUT`].
    ///
    /// # Errors
    ///
    /// Not a loader, or one newer than this crate.
    pub fn open(port: P) -> Result<Self, Error> {
        let mut client = Self {
            port,
            version: 0,
            board: None,
        };
        let reply = client.exchange(HELLO, 0, 0, &[], |_| {})?;
        if !(1..=VERSION).contains(&reply.value) {
            return Err(Error::Version(reply.value));
        }
        client.version = reply.value;
        client.board = (reply.value >= 3).then_some(reply.board);
        Ok(client)
    }

    /// The loader's protocol version.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The board, four ASCII bytes; `None` from a loader before version 3,
    /// which does not say.
    #[must_use]
    pub fn board(&self) -> Option<[u8; 4]> {
        self.board
    }

    /// Writes `data` at `address`, checked by CRC-32.
    ///
    /// # Errors
    ///
    /// The port failed, or the loader refused it.
    pub fn write(&mut self, address: u64, data: &[u8]) -> Result<(), Error> {
        let length = u32::try_from(data.len()).map_err(|_| Error::TooLong)?;
        self.command(WRITE, address, length, data, |_| {})
            .map(|_| ())
    }

    /// Runs the program at `address`, then closes the port: the loader
    /// leaves USB.
    ///
    /// # Errors
    ///
    /// The port failed, or the loader refused it.
    pub fn run(mut self, address: u64) -> Result<(), Error> {
        self.command(RUN, address, 0, &[], |_| {}).map(|_| ())
    }

    /// Stores the slot image of `length` bytes already written at
    /// `address` to the slot not confirmed, to boot next on trial, calling
    /// `busy` with the bytes written so far while it works. Returns the
    /// slot's index, 0 for A.
    ///
    /// # Errors
    ///
    /// The port failed, the loader is older than version 2, or the store
    /// failed.
    pub fn store(
        &mut self,
        address: u64,
        length: u32,
        busy: impl FnMut(u32),
    ) -> Result<u32, Error> {
        self.needs(2)?;
        self.command(STORE, address, length, &[], busy)
    }

    /// Boots the slot the boot log names, then closes the port: the loader
    /// leaves USB.
    ///
    /// # Errors
    ///
    /// The port failed, or the loader is older than version 2.
    pub fn boot(mut self) -> Result<(), Error> {
        self.needs(2)?;
        self.command(BOOT, 0, 0, &[], |_| {}).map(|_| ())
    }

    /// The port, for a tool that goes on to read it.
    pub fn into_inner(self) -> P {
        self.port
    }

    fn needs(&self, version: u32) -> Result<(), Error> {
        if self.version < version {
            return Err(Error::TooOld {
                needs: version,
                have: self.version,
            });
        }
        Ok(())
    }

    /// Sends a command; its value if the loader answered [`OK`].
    fn command(
        &mut self,
        command: u32,
        address: u64,
        length: u32,
        payload: &[u8],
        busy: impl FnMut(u32),
    ) -> Result<u32, Error> {
        let reply = self.exchange(command, address, length, payload, busy)?;
        if reply.status != OK {
            return Err(Error::Refused {
                command,
                address,
                status: reply.status,
                value: reply.value,
            });
        }
        Ok(reply.value)
    }

    /// Sends a command and reads its reply, whatever its status.
    fn exchange(
        &mut self,
        command: u32,
        address: u64,
        length: u32,
        payload: &[u8],
        busy: impl FnMut(u32),
    ) -> Result<Reply, Error> {
        let header = Header {
            command,
            address,
            length,
            crc: crc32(0, payload),
        };
        self.port.write_all(&header.to_bytes())?;
        for piece in payload.chunks(PIECE) {
            self.port.write_all(piece)?;
        }
        self.port.flush()?;
        let bytes =
            await_reply(&mut self.port, REPLY_TIMEOUT, busy)?.ok_or(Error::NoAnswer { command })?;
        Reply::parse(&bytes).ok_or(Error::NotAReply(bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::vec::Vec;

    use ab_boot::Slot;

    use super::*;
    use crate::device::{
        Action, BusyTimer, Memory, Receiver, store,
        tests::{Card, LAYOUT, RAM_AT, Ram},
    };
    use crate::{BAD_CRC, STORE_FAILED, reply};

    /// A loader on the other end of a port: what the PC writes goes through
    /// a [`Receiver`], and the replies come back to read.
    struct Board {
        rx: Receiver,
        ram: Ram,
        card: Option<Card>,
        replies: VecDeque<u8>,
        ran: Option<u64>,
        booted: bool,
        /// A clock that steps 0.3 s each storage operation.
        clock_us: u64,
    }

    impl Board {
        fn new(board: [u8; 4]) -> Self {
            Self {
                rx: Receiver::new(board),
                ram: Ram::new(),
                card: Some(Card(std::vec![0; 0x90_0000])),
                replies: VecDeque::new(),
                ran: None,
                booted: false,
                clock_us: 0,
            }
        }
    }

    impl Write for Board {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut rest = bytes;
            while !rest.is_empty() {
                let (n, action) = self.rx.feed(rest, &mut self.ram);
                rest = &rest[n..];
                let r = match action {
                    Action::None => continue,
                    Action::Reply(r) | Action::Wrote { reply: r, .. } => r,
                    Action::Run { entry, reply } => {
                        self.ran = Some(entry);
                        reply
                    }
                    Action::Boot(r) => {
                        self.booted = true;
                        r
                    }
                    Action::Store { address, length } => {
                        let image = self.ram.read(address, length as usize).to_vec();
                        let mut timer = BusyTimer::new(self.clock_us);
                        let (clock, replies) = (&mut self.clock_us, &mut self.replies);
                        let stored = store(
                            self.card.take().unwrap(),
                            &LAYOUT,
                            Slot::B,
                            &image,
                            |done| {
                                *clock += 300_000;
                                if timer.due(*clock) {
                                    replies.extend(reply(BUSY, done));
                                }
                            },
                        );
                        match stored {
                            Ok(card) => {
                                self.card = Some(card);
                                reply(OK, 1)
                            }
                            Err(_) => reply(STORE_FAILED, 0),
                        }
                    }
                };
                self.replies.extend(r);
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Board {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.replies.is_empty() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = out.len().min(self.replies.len());
            for (o, b) in out.iter_mut().zip(self.replies.drain(..n)) {
                *o = b;
            }
            Ok(n)
        }
    }

    #[test]
    fn writes_and_runs_a_program() {
        let mut c = Client::open(Board::new(*b"TEST")).unwrap();
        assert_eq!((c.version(), c.board()), (3, Some(*b"TEST")));
        let program: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        c.write(RAM_AT, &program).unwrap();
        let err = c.write(0, b"x").unwrap_err();
        assert!(matches!(
            err,
            Error::Refused {
                status: crate::OUT_OF_RANGE,
                ..
            }
        ));
        let board = {
            c.command(RUN, RAM_AT, 0, &[], |_| {}).unwrap();
            c.into_inner()
        };
        assert_eq!(board.ran, Some(RAM_AT));
        assert_eq!(board.ram.0[..program.len()], program);
    }

    #[test]
    fn stores_a_slot_through_busy_replies() {
        let program: Vec<u8> = (0..600_000u32).map(|i| (i * 13).to_le_bytes()[0]).collect();
        let image = ab_boot::slot::build(&LAYOUT, 0, &program, &[]).unwrap();
        let mut c = Client::open(Board::new(*b"TEST")).unwrap();
        c.write(RAM_AT, &image).unwrap();
        let mut progress = Vec::new();
        let length = u32::try_from(image.len()).unwrap();
        assert_eq!(c.store(RAM_AT, length, |p| progress.push(p)).unwrap(), 1);
        assert!(progress.len() >= 2, "{progress:?}");
        assert!(progress.windows(2).all(|w| w[0] <= w[1]));
        let mut board = c.into_inner();
        ab_boot::slot::verify(board.card.as_mut().unwrap(), &LAYOUT, Slot::B).unwrap();
    }

    #[test]
    fn a_failed_store_is_an_error() {
        let mut c = Client::open(Board::new(*b"TEST")).unwrap();
        c.write(RAM_AT, &[0xAB; 4096]).unwrap();
        let err = c.store(RAM_AT, 4096, |_| {}).unwrap_err();
        assert!(matches!(
            err,
            Error::Refused {
                status: STORE_FAILED,
                ..
            }
        ));
        c.boot().unwrap();
    }

    #[test]
    fn a_bad_crc_is_an_error() {
        let mut board = Board::new(*b"TEST");
        // A header whose CRC does not match its payload.
        let mut h = Header {
            command: WRITE,
            address: RAM_AT,
            length: 3,
            crc: 1,
        }
        .to_bytes()
        .to_vec();
        h.extend_from_slice(b"abc");
        board.write_all(&h).unwrap();
        let r = await_reply(&mut board, Duration::from_millis(10), |_| {})
            .unwrap()
            .unwrap();
        assert_eq!(Reply::parse(&r).unwrap().status, BAD_CRC);
    }

    #[test]
    fn an_old_loader_has_no_board_and_no_store() {
        let mut port = VecDeque::from(reply(OK, 1).to_vec());
        let mut sink = Vec::new();
        let mut c = Client::open(Duplex(&mut port, &mut sink)).unwrap();
        assert_eq!((c.version(), c.board()), (1, None));
        assert!(matches!(
            c.store(RAM_AT, 10, |_| {}),
            Err(Error::TooOld { needs: 2, have: 1 })
        ));
    }

    #[test]
    fn a_newer_loader_or_silence_is_refused() {
        let mut port = VecDeque::from(reply(OK, VERSION + 1).to_vec());
        let mut sink = Vec::new();
        let r = Client::open(Duplex(&mut port, &mut sink));
        assert!(matches!(r, Err(Error::Version(v)) if v == VERSION + 1));
        let r = await_reply(&mut VecDeque::new(), Duration::from_millis(10), |_| {}).unwrap();
        assert_eq!(r, None);
    }

    /// Replies from a queue; what is written goes to a sink.
    struct Duplex<'a>(&'a mut VecDeque<u8>, &'a mut Vec<u8>);

    impl Read for Duplex<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.0.read(out)
        }
    }

    impl Write for Duplex<'_> {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.1.write(b)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
