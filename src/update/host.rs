//! The PC tools' side of updates (feature `std`): the signing key from the
//! environment, and a program's product and version from its ELF, so each
//! runner (rockchip-run, sunxi-run) keeps only its slot-image build.
//!
//! A program that takes updates carries two symbols: `UPDATE_PRODUCT`, its
//! product name in 16 bytes, zero padded, and `UPDATE_VERSION`, its
//! [`version`](super::version) as a little-endian `u64`.

use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt;
use std::env;

use zeroize::Zeroizing;

use super::{PRODUCT_SIZE, VersionText, sign};

/// The environment variable that holds the signing key: its 32-byte seed
/// as 64 hex digits.
pub const KEY_VAR: &str = "UPDATE_SIGNING_KEY";

/// The symbol that holds a program's product name.
pub const PRODUCT_SYMBOL: &str = "UPDATE_PRODUCT";

/// The symbol that holds a program's version.
pub const VERSION_SYMBOL: &str = "UPDATE_VERSION";

/// Why there is no signing key. The messages never include the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// [`KEY_VAR`] is not set.
    NotSet,
    /// [`KEY_VAR`] is not 64 hex digits.
    NotHex,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSet => write!(f, "{KEY_VAR} is not set"),
            Self::NotHex => write!(f, "{KEY_VAR} is not 32 bytes in hex"),
        }
    }
}

impl std::error::Error for KeyError {}

/// The signing key from [`KEY_VAR`], wiped from memory when dropped, as
/// is the variable's text read here.
///
/// # Errors
///
/// It is not set, or not 64 hex digits.
pub fn signing_key_from_env() -> Result<Zeroizing<[u8; 32]>, KeyError> {
    let text = Zeroizing::new(env::var(KEY_VAR).map_err(|_| KeyError::NotSet)?);
    parse_key(&text).ok_or(KeyError::NotHex)
}

/// A 32-byte key from 64 hex digits, with surrounding whitespace allowed,
/// wiped from memory when dropped.
#[must_use]
pub fn parse_key(text: &str) -> Option<Zeroizing<[u8; 32]>> {
    let text = text.trim().as_bytes();
    if text.len() != 64 {
        return None;
    }
    let mut key = Zeroizing::new([0; 32]);
    for (byte, pair) in key.iter_mut().zip(text.chunks(2)) {
        *byte = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(key)
}

fn digit(c: u8) -> Option<u8> {
    #[expect(clippy::cast_possible_truncation, reason = "a hex digit is below 16")]
    char::from(c).to_digit(16).map(|d| d as u8)
}

/// What a program says it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// The product's name, 1 to 16 bytes of printable ASCII, no spaces.
    pub product: Vec<u8>,
    /// Its [`version`](super::version), not 0.
    pub version: u64,
}

impl fmt::Display for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            String::from_utf8_lossy(&self.product),
            VersionText(self.version)
        )
    }
}

/// Why a program's product and version could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramError {
    /// Not an ELF file this can read.
    NotElf(String),
    /// The symbol is missing: not a program that takes updates.
    NoSymbol(&'static str),
    /// The symbol is defined more than once.
    Twice(&'static str),
    /// The symbol is not data of the size it must be: declared with
    /// another type.
    WrongSymbol {
        /// The symbol.
        name: &'static str,
        /// The bytes it must have.
        len: usize,
    },
    /// The symbol is not in the program's loaded data.
    NotInData(&'static str),
    /// More than one segment loads over the symbol.
    Overlapping(&'static str),
    /// The product name is not printable ASCII without spaces.
    BadProduct,
    /// A big-endian program: the version would be misread.
    BigEndian,
    /// A slot image of 4 GiB or more.
    TooLarge,
    /// The product name is empty.
    NoProduct,
    /// The version is 0.
    NoVersion,
}

impl fmt::Display for ProgramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotElf(e) => write!(f, "not an ELF program: {e}"),
            Self::NoSymbol(name) => write!(f, "no {name}: not a program that takes updates"),
            Self::Twice(name) => write!(f, "{name} is defined more than once"),
            Self::WrongSymbol { name, len } => write!(f, "{name} is not {len} bytes of data"),
            Self::BigEndian => write!(f, "a big-endian program; updates are little-endian"),
            Self::TooLarge => write!(f, "a slot image of 4 GiB or more"),
            Self::Overlapping(name) => write!(f, "{name} is in more than one segment"),
            Self::BadProduct => write!(f, "{PRODUCT_SYMBOL} is not printable ASCII without spaces"),
            Self::NotInData(name) => write!(f, "{name} is not in the program's data"),
            Self::NoProduct => write!(f, "no product name ({PRODUCT_SYMBOL} is empty)"),
            Self::NoVersion => write!(f, "no version ({VERSION_SYMBOL} is 0)"),
        }
    }
}

impl std::error::Error for ProgramError {}

/// The product and version the program `elf` carries.
///
/// # Errors
///
/// Not an ELF file, a symbol missing or not in its data, an empty product
/// name, or version 0.
pub fn program(elf: &[u8]) -> Result<Program, ProgramError> {
    use object::Object as _;
    let file = object::File::parse(elf).map_err(|e| ProgramError::NotElf(e.to_string()))?;
    if !file.is_little_endian() {
        return Err(ProgramError::BigEndian);
    }
    let product = symbol(&file, PRODUCT_SYMBOL, PRODUCT_SIZE)?;
    let product: Vec<u8> = product.iter().copied().take_while(|&b| b != 0).collect();
    let version = symbol(&file, VERSION_SYMBOL, 8)?;
    let version = u64::from_le_bytes(version.try_into().unwrap_or_default());
    if product.is_empty() {
        return Err(ProgramError::NoProduct);
    }
    if !product.iter().all(u8::is_ascii_graphic) {
        return Err(ProgramError::BadProduct);
    }
    if version == 0 {
        return Err(ProgramError::NoVersion);
    }
    Ok(Program { product, version })
}

/// The program `elf`'s update: `slot_image` signed with `seed` as the
/// product and version it carries.
///
/// # Errors
///
/// As [`program`], or [`ProgramError::TooLarge`].
pub fn sign_program(
    elf: &[u8],
    slot_image: &[u8],
    seed: &[u8; 32],
) -> Result<(Vec<u8>, Program), ProgramError> {
    if u32::try_from(slot_image.len()).is_err() {
        return Err(ProgramError::TooLarge);
    }
    let program = program(elf)?;
    let update = sign(&program.product, program.version, slot_image, seed);
    Ok((update, program))
}

/// The `len` bytes of the symbol `name`, as loaded: a data symbol of
/// exactly that size, defined once.
fn symbol<'a>(
    file: &object::File<'a>,
    name: &'static str,
    len: usize,
) -> Result<&'a [u8], ProgramError> {
    use object::{Object as _, ObjectSegment as _, ObjectSymbol as _, SymbolKind};
    let mut found = file.symbols().filter(|s| s.name() == Ok(name));
    let sym = found.next().ok_or(ProgramError::NoSymbol(name))?;
    if found.next().is_some() {
        return Err(ProgramError::Twice(name));
    }
    if sym.kind() != SymbolKind::Data || sym.size() != len as u64 {
        return Err(ProgramError::WrongSymbol { name, len });
    }
    let address = sym.address();
    let end = address.saturating_add(len as u64);
    // Segments that overlap it: with two, which bytes load last is up to
    // the runner, so the version signed might not be the one that runs.
    let mut covering = file
        .segments()
        .filter(|s| address < s.address().saturating_add(s.size()) && s.address() < end);
    let segment = covering.next().ok_or(ProgramError::NotInData(name))?;
    if covering.next().is_some() {
        return Err(ProgramError::Overlapping(name));
    }
    let at = address.checked_sub(segment.address());
    at.and_then(|at| usize::try_from(at).ok())
        .and_then(|at| segment.data().ok()?.get(at..at.checked_add(len)?))
        .ok_or(ProgramError::NotInData(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{Update, public_key, version};
    const BASE: u64 = 0x4000_0000;

    /// An `AArch64` ELF whose one loaded segment, at [`BASE`], holds `data`,
    /// with symbols at the given offsets into it: just what [`program`]
    /// reads, written field by field.
    fn elf_with(data: &[u8], symbols: &[(&str, u64, u64)]) -> Vec<u8> {
        fn put(out: &mut Vec<u8>, fields: &[(u64, usize)]) {
            for &(value, size) in fields {
                out.extend_from_slice(&value.to_le_bytes()[..size]);
            }
        }
        fn pad(out: &mut Vec<u8>, to: usize) {
            out.resize(out.len().next_multiple_of(to), 0);
        }
        let mut strtab = alloc::vec![0u8];
        let mut symtab = alloc::vec![0u8; 24];
        for (name, at, size) in symbols {
            let name_at = strtab.len() as u64;
            strtab.extend_from_slice(name.as_bytes());
            strtab.push(0);
            // Global object, absolute.
            put(
                &mut symtab,
                &[
                    (name_at, 4),
                    (0x11, 1),
                    (0, 1),
                    (0xFFF1, 2),
                    (BASE + at, 8),
                    (*size, 8),
                ],
            );
        }
        // Room for a second program header ([`overlapping`]).
        let data_at = 192;
        let symtab_at = (data_at + data.len()).next_multiple_of(8);
        let strtab_at = symtab_at + symtab.len();
        let sections_at = (strtab_at + strtab.len()).next_multiple_of(8);

        let mut out = b"\x7fELF\x02\x01\x01".to_vec();
        out.resize(16, 0);
        put(
            &mut out,
            &[
                (2, 2),
                (183, 2),
                (1, 4),
                (BASE, 8),
                (64, 8),
                (sections_at as u64, 8),
            ],
        );
        put(
            &mut out,
            &[(0, 4), (64, 2), (56, 2), (1, 2), (64, 2), (3, 2), (2, 2)],
        );
        let len = data.len() as u64;
        put(
            &mut out,
            &[
                (1, 4),
                (4, 4),
                (data_at as u64, 8),
                (BASE, 8),
                (BASE, 8),
                (len, 8),
                (len, 8),
                (16, 8),
            ],
        );
        pad(&mut out, data_at);
        out.extend_from_slice(data);
        pad(&mut out, 8);
        out.extend_from_slice(&symtab);
        out.extend_from_slice(&strtab);
        pad(&mut out, 8);
        out.resize(out.len() + 64, 0); // the null section
        let section = |out: &mut Vec<u8>, kind, at: usize, size: usize, link, info, entry| {
            put(
                out,
                &[
                    (0, 4),
                    (kind, 4),
                    (0, 8),
                    (0, 8),
                    (at as u64, 8),
                    (size as u64, 8),
                ],
            );
            put(out, &[(link, 4), (info, 4), (8, 8), (entry, 8)]);
        };
        section(&mut out, 2, symtab_at, symtab.len(), 2, 1, 24); // SHT_SYMTAB
        section(&mut out, 3, strtab_at, strtab.len(), 0, 0, 0); // SHT_STRTAB, also the section names
        out
    }

    /// `elf` with its segment loaded twice, over itself.
    fn overlapping(mut elf: Vec<u8>) -> Vec<u8> {
        elf[56] = 2; // e_phnum
        elf.copy_within(64..120, 120);
        elf
    }

    /// A program with `product` at offset 0 and `version` at 16.
    fn program_elf(product: &[u8], version: u64) -> Vec<u8> {
        let mut data = [0u8; 32];
        data[..product.len()].copy_from_slice(product);
        data[16..24].copy_from_slice(&version.to_le_bytes());
        elf_with(&data, &[(PRODUCT_SYMBOL, 0, 16), (VERSION_SYMBOL, 16, 8)])
    }

    #[test]
    fn reads_the_product_and_version() {
        let p = program(&program_elf(b"call-recorder", version(1, 2, 3))).unwrap();
        assert_eq!(p.product, b"call-recorder");
        assert_eq!(p.version, version(1, 2, 3));
        assert_eq!(alloc::format!("{p}"), "call-recorder 1.2.3");
    }

    #[test]
    fn refuses_a_program_without_both() {
        assert_eq!(program(&program_elf(b"", 5)), Err(ProgramError::NoProduct));
        assert_eq!(program(&program_elf(b"x", 0)), Err(ProgramError::NoVersion));
        let only_product = elf_with(&[b'x'; 16], &[(PRODUCT_SYMBOL, 0, 16)]);
        assert_eq!(
            program(&only_product),
            Err(ProgramError::NoSymbol(VERSION_SYMBOL))
        );
        // A version symbol at the segment's end, with only 4 of its bytes.
        let cut = elf_with(
            &[b'x'; 20],
            &[(PRODUCT_SYMBOL, 0, 16), (VERSION_SYMBOL, 16, 8)],
        );
        assert_eq!(program(&cut), Err(ProgramError::NotInData(VERSION_SYMBOL)));
        assert!(matches!(
            program(b"not an elf"),
            Err(ProgramError::NotElf(_))
        ));
        let mut big = program_elf(b"x", 5);
        big[5] = 2; // EI_DATA: big-endian
        assert!(program(&big).is_err());
    }

    #[test]
    fn refuses_symbols_of_the_wrong_size_or_twice() {
        let mut data = [0u8; 32];
        data[..1].copy_from_slice(b"x");
        data[16..24].copy_from_slice(&5u64.to_le_bytes());
        // A u32 version: the next 4 bytes are not part of it.
        let short = elf_with(&data, &[(PRODUCT_SYMBOL, 0, 16), (VERSION_SYMBOL, 16, 4)]);
        assert!(program(&short).is_err(), "{:?}", program(&short));
        // A &str product: a pointer and a length, not the name.
        let pointer = elf_with(&data, &[(PRODUCT_SYMBOL, 0, 8), (VERSION_SYMBOL, 16, 8)]);
        assert!(program(&pointer).is_err(), "{:?}", program(&pointer));
        let twice = elf_with(
            &data,
            &[
                (PRODUCT_SYMBOL, 0, 16),
                (VERSION_SYMBOL, 16, 8),
                (VERSION_SYMBOL, 24, 8),
            ],
        );
        assert!(program(&twice).is_err(), "{:?}", program(&twice));
    }

    #[test]
    fn refuses_a_symbol_in_two_segments() {
        let elf = program_elf(b"x", 5);
        assert!(program(&elf).is_ok());
        let twice = overlapping(elf);
        assert!(program(&twice).is_err(), "{:?}", program(&twice));
    }

    #[test]
    fn refuses_a_product_name_that_is_not_printable() {
        for name in [
            &b"bad\x1b[2J"[..],
            b"tab\there",
            b"caf\xc3\xa9",
            b"two words",
        ] {
            let r = program(&program_elf(name, 5));
            assert!(r.is_err(), "{name:?}: {r:?}");
        }
    }

    #[test]
    fn signs_what_the_program_says_it_is() {
        let seed = [7; 32];
        let image = [0xA5; 300];
        let (update, p) =
            sign_program(&program_elf(b"orange", version(0, 4, 1)), &image, &seed).unwrap();
        let header = update[..super::super::HEADER_SIZE].try_into().unwrap();
        let parsed = Update::parse(header, b"orange", &[public_key(&seed)], 0, 1 << 20).unwrap();
        assert_eq!(parsed.version, p.version);
        assert_eq!(&update[super::super::HEADER_SIZE..], &image);
    }

    #[test]
    fn keys_are_64_hex_digits() {
        let hex = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
        let key = parse_key(&alloc::format!("  {hex}\n")).unwrap();
        assert_eq!(key[..3], [0x00, 0x11, 0x22]);
        assert_eq!(key[31], 0xFF);
        assert_eq!(parse_key(&hex[..62]), None);
        assert_eq!(parse_key(&alloc::format!("{hex}00")), None);
        assert_eq!(parse_key(&hex.replace('a', "g")), None);
        // Not ASCII: a multi-byte character where a digit pair would be.
        assert_eq!(parse_key(&alloc::format!("{}\u{e9}", &hex[..62])), None);
    }
}
