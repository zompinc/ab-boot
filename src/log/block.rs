//! The boot log on a block device such as an SD card, where a write
//! replaces a whole 512-byte block and a power loss can leave that block
//! torn.
//!
//! Two blocks, written in turn, each hold the whole state:
//!
//! | Offset | Contents                                                  |
//! | ------ | --------------------------------------------------------- |
//! | 0      | `SXLB`                                                    |
//! | 4      | format version, 1                                         |
//! | 8      | generation, a 32-bit little-endian word                   |
//! | 12     | the confirmed slot's index                                |
//! | 13     | 1 if a slot is on trial, else 0                           |
//! | 14     | the trial's slot index, tries and tries used              |
//! | 32     | SHA-256 of bytes 0 to 31                                  |
//!
//! The rest is zero. A change writes the next generation over the block
//! not current, so a power loss tears at most that one, whose digest then
//! fails, and the current one still holds the state from before. The valid
//! block with the later generation is current.
//!
//! An SD card's controller maps blocks onto flash pages behind the scenes,
//! and a cheap card may disturb other blocks in the same erase unit when
//! power fails mid-write. Put the two blocks in different allocation units
//! (4 MiB apart covers most cards) so one survives that too.

use super::State;
use super::Trial;
use super::sealed::{self, Record};
use crate::storage::{BLOCK, BLOCK32, BlockDevice};
use crate::{LogArea, Slot};
use sha2::{Digest as _, Sha256};

const MAGIC: [u8; 4] = *b"SXLB";
const VERSION: u8 = 1;
/// The bytes the digest covers, and where it is.
const BODY: usize = 32;
const DIGEST: core::ops::Range<usize> = 32..64;

/// The boot log in two blocks of a block device, written in turn.
pub struct BlockStore<B> {
    device: B,
    /// The two blocks' numbers.
    blocks: [u32; 2],
    /// The current block's index in `blocks`, if either is valid.
    current: Option<usize>,
    generation: u32,
}

impl<B: BlockDevice> BlockStore<B> {
    /// The log in the two blocks of `area`.
    ///
    /// # Panics
    ///
    /// If `area` is not two whole blocks: a size of 512 and offsets that
    /// are multiples of it.
    pub fn new(device: B, area: LogArea) -> Self {
        assert!(
            area.size == BLOCK32 && area.at.iter().all(|at| at.is_multiple_of(BLOCK32)),
            "the boot log's areas are not single blocks"
        );
        Self {
            device,
            blocks: area.at.map(|at| at / BLOCK32),
            current: None,
            generation: 0,
        }
    }

    fn write(&mut self, i: usize, block: &[u8; BLOCK]) -> Result<(), B::Error> {
        self.device
            .write(self.blocks[i], core::slice::from_ref(block))
    }
}

fn encode(state: State, generation: u32) -> [u8; BLOCK] {
    let mut b = [0; BLOCK];
    b[..4].copy_from_slice(&MAGIC);
    b[4] = VERSION;
    b[8..12].copy_from_slice(&generation.to_le_bytes());
    b[12] = state.confirmed.index();
    if let Some(t) = state.trial {
        b[13..17].copy_from_slice(&[1, t.slot.index(), t.tries, t.used]);
    }
    let digest: [u8; 32] = Sha256::digest(&b[..BODY]).into();
    b[DIGEST].copy_from_slice(&digest);
    b
}

/// The generation and state a block holds, or `None` if it holds none: it
/// was never written, or its writing was cut off.
fn decode(b: &[u8; BLOCK]) -> Option<(u32, State)> {
    if b[..4] != MAGIC || b[4] != VERSION || Sha256::digest(&b[..BODY])[..] != b[DIGEST] {
        return None;
    }
    let generation = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    let trial = match b[13] {
        0 => None,
        1 => Some(Trial {
            slot: Slot::from_index(b[14])?,
            tries: b[15],
            used: b[16],
        }),
        _ => return None,
    };
    let confirmed = Slot::from_index(b[12])?;
    Some((generation, State { confirmed, trial }))
}

/// Whether generation `a` comes after `b`, counting across the wrap at
/// 2^32 (never reached in practice, but cheap to get right).
fn later(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 1 << 31
}

impl<B: BlockDevice> sealed::Store for BlockStore<B> {
    type Error = B::Error;
    type Inner = B;

    fn load(&mut self) -> Result<State, B::Error> {
        let mut blocks = [[0; BLOCK]; 2];
        for (i, block) in blocks.iter_mut().enumerate() {
            self.device
                .read(self.blocks[i], core::slice::from_mut(block))?;
        }
        let mut best: Option<(usize, u32, State)> = None;
        for (i, block) in blocks.iter().enumerate() {
            if let Some((g, state)) = decode(block)
                && best.is_none_or(|(_, b, _)| later(g, b))
            {
                best = Some((i, g, state));
            }
        }
        self.current = best.map(|(i, ..)| i);
        self.generation = best.map_or(0, |(_, g, _)| g);
        Ok(best.map_or_else(State::default, |(.., state)| state))
    }

    fn append(&mut self, _record: Record, after: State) -> Result<(), B::Error> {
        let next = self.current.map_or(0, |i| 1 - i);
        let generation = self.generation.wrapping_add(1);
        self.write(next, &encode(after, generation))?;
        self.current = Some(next);
        self.generation = generation;
        Ok(())
    }

    fn reset(&mut self) -> Result<(), B::Error> {
        // The current block last: the other holds the state before it,
        // which must not outlive it.
        let current = self.current.unwrap_or(1);
        for i in [1 - current, current] {
            self.write(i, &[0; BLOCK])?;
        }
        self.current = None;
        self.generation = 0;
        Ok(())
    }

    fn inner(&mut self) -> &mut B {
        &mut self.device
    }

    fn into_inner(self) -> B {
        self.device
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::BootLog;
    use crate::log::power_loss::at_every_point;
    use crate::mock::{Card, PowerCut};

    /// Blocks 8 MiB apart, past the boot area.
    const AREA: LogArea = LogArea {
        at: [0x80_0000, 0x100_0000],
        size: 512,
    };

    type Log = BootLog<BlockStore<Card>>;

    fn card() -> Card {
        Card::new((0x100_0000 + 512) / BLOCK)
    }

    fn open(card: Card) -> Log {
        BootLog::open(BlockStore::new(card, AREA)).unwrap()
    }

    #[test]
    fn empty_or_zeroed_card_boots_a() {
        let mut log = open(card());
        assert_eq!(log.state(), State::default());
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
        assert_eq!(log.into_inner().writes, 0);
        let mut ff = card();
        ff.bytes.fill(0xFF);
        assert_eq!(open(ff).state(), State::default());
    }

    #[test]
    fn each_change_writes_one_block_in_turn() {
        let mut log = open(card());
        log.try_slot(Slot::B, 3).unwrap();
        log.begin_boot().unwrap();
        log.confirm(Slot::B).unwrap();
        let card = log.into_inner();
        assert_eq!(card.writes, 3);
        let block =
            |at: u32| -> [u8; BLOCK] { card.bytes[at as usize..][..BLOCK].try_into().unwrap() };
        assert_eq!(decode(&block(AREA.at[0])).unwrap().0, 3);
        assert_eq!(decode(&block(AREA.at[1])).unwrap().0, 2);
        assert_eq!(
            open(card).state(),
            State {
                confirmed: Slot::B,
                trial: None
            }
        );
    }

    #[test]
    fn trial_runs_out_and_falls_back() {
        let mut log = open(card());
        log.try_slot(Slot::B, 2).unwrap();
        for _ in 0..2 {
            log = open(log.into_inner());
            assert_eq!(log.begin_boot().unwrap(), Slot::B);
        }
        log = open(log.into_inner());
        assert_eq!(log.begin_boot().unwrap(), Slot::A);
        assert_eq!(open(log.into_inner()).state(), State::default());
    }

    #[test]
    fn a_changed_byte_invalidates_a_block() {
        let mut log = open(card());
        log.try_slot(Slot::B, 3).unwrap();
        log.begin_boot().unwrap();
        let mut card = log.into_inner();
        // The current block is the second; spoil its trial count.
        card.bytes[AREA.at[1] as usize + 16] ^= 1;
        let state = open(card).state();
        assert_eq!(state.trial.unwrap().used, 0);
    }

    #[test]
    fn generations_compare_across_the_wrap() {
        assert!(later(1, 0));
        assert!(later(0, u32::MAX));
        assert!(!later(u32::MAX, 0));
        assert!(!later(5, 5));
    }

    #[test]
    fn power_loss_anywhere_leaves_the_state_before_or_after() {
        let cuts = at_every_point(card, |c| BlockStore::new(c, AREA), &[]);
        // Two units a block, for 14 changes and a reset's two blocks, and
        // one loss just after the last.
        assert_eq!(cuts, 2 * (14 + 2) + 1);
    }

    #[test]
    fn reset_cut_off_keeps_the_current_state() {
        let mut log = open(card());
        log.try_slot(Slot::B, 3).unwrap();
        log.begin_boot().unwrap();
        let current = log.state();
        log.storage().cut_after(Some(2));
        assert!(log.reset().is_err());
        let mut card = log.into_inner();
        card.cut_after(None);
        assert_eq!(open(card).state(), current);
    }

    #[test]
    #[should_panic(expected = "not single blocks")]
    fn area_must_be_single_blocks() {
        let _ = BlockStore::new(
            card(),
            LogArea {
                at: [0, 4096],
                size: 4096,
            },
        );
    }
}
