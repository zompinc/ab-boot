//! A signed update: a slot image ([`crate::slot`]) behind a header that
//! says which product and version it is, signed with Ed25519, so that a
//! board installs only what its maker built for it, and only newer.
//!
//! The header, all words little-endian:
//!
//! | Offset | Contents                                                      |
//! | ------ | ------------------------------------------------------------- |
//! | 0      | `ABUP`                                                        |
//! | 4      | the format, [`FORMAT`]                                        |
//! | 8      | the product's name, 1 to 16 bytes, none zero, zero padded     |
//! | 24     | the version: a higher number is newer                         |
//! | 32     | the payload's length in bytes                                 |
//! | 36     | zero                                                          |
//! | 40     | the signing key's id ([`key_id`])                             |
//! | 48     | SHA-256 of the payload                                        |
//! | 80     | zero, to 192                                                  |
//! | 192    | the Ed25519 signature of bytes 0 to 192                       |
//!
//! The payload follows. The signature covers the header only, and the
//! header holds the payload's digest: a board checks the header before
//! taking any of the payload, then writes it to the spare slot through an
//! [`Installer`], which hashes the same bytes it writes, and only a slot
//! whose digest matched can be tried ([`BootLog::try_update`]).
//!
//! Versions are [`version`]s: major, minor and patch in one number.
//!
//! [`BootLog::try_update`]: crate::log::BootLog::try_update

use crate::Slot;
use crate::slot::{Header, SlotWriter, WriteError};
use crate::storage::Storage;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest as _, Sha256};

/// The header's size; the payload starts after it.
pub const HEADER_SIZE: usize = 256;
/// The header format this code reads and writes.
pub const FORMAT: u32 = 1;
/// The longest product name.
pub const PRODUCT_SIZE: usize = 16;
const MAGIC: [u8; 4] = *b"ABUP";
const SIGNED: usize = 192;

/// An Ed25519 public key, as built into a board's firmware.
pub type PublicKey = [u8; 32];

/// Why an update is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not an update: no `ABUP`.
    NotAnUpdate,
    /// A header format this code does not know, or nonzero reserved bytes.
    Format,
    /// Made for another product.
    Product,
    /// Signed with a key the board does not have.
    UnknownKey,
    /// The signature does not match the header.
    Signature,
    /// Not newer than the program running.
    NotNewer,
    /// No payload, or longer than the board takes.
    BadLength,
    /// The payload does not match its digest, or is longer or shorter
    /// than the header says.
    Digest,
}

/// A header whose signature checked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    /// Its version.
    pub version: u64,
    /// The payload's length in bytes.
    pub length: u32,
    digest: [u8; 32],
}

impl Update {
    /// Reads a header and checks it: made for `product`, signed by one of
    /// `keys`, newer than `running`, and a payload of at most `max_length`
    /// bytes.
    ///
    /// # Errors
    ///
    /// [`Error`] saying why the update is refused.
    pub fn parse(
        header: &[u8; HEADER_SIZE],
        product: &[u8],
        keys: &[PublicKey],
        running: u64,
        max_length: u32,
    ) -> Result<Self, Error> {
        if header[..4] != MAGIC {
            return Err(Error::NotAnUpdate);
        }
        if word(header, 4) != FORMAT
            || header[36..40] != [0; 4]
            || header[80..SIGNED].iter().any(|&b| b != 0)
        {
            return Err(Error::Format);
        }
        if product.is_empty()
            || product.len() > PRODUCT_SIZE
            || product.contains(&0)
            || header[8..24] != padded(product)
        {
            return Err(Error::Product);
        }
        let key = keys
            .iter()
            .find(|k| header[40..48] == key_id(k))
            .ok_or(Error::UnknownKey)?;
        let key = VerifyingKey::from_bytes(key).map_err(|_| Error::UnknownKey)?;
        let mut signature = [0; 64];
        signature.copy_from_slice(&header[SIGNED..]);
        // Strict: no small-order keys, no second signature for the same
        // header.
        key.verify_strict(&header[..SIGNED], &Signature::from_bytes(&signature))
            .map_err(|_| Error::Signature)?;
        let version = u64::from_le_bytes(header[24..32].try_into().unwrap_or_default());
        if version <= running {
            return Err(Error::NotNewer);
        }
        let length = word(header, 32);
        if length == 0 || length > max_length {
            return Err(Error::BadLength);
        }
        let mut digest = [0; 32];
        digest.copy_from_slice(&header[48..80]);
        Ok(Self {
            version,
            length,
            digest,
        })
    }

    /// Starts checking the payload: feed it every byte, in order.
    #[must_use]
    pub fn verifier(&self) -> Verifier {
        Verifier {
            sha: Sha256::new(),
            digest: self.digest,
            left: Some(self.length),
        }
    }
}

/// Checks a payload against its header's digest, a piece at a time.
#[derive(Clone, Debug)]
pub struct Verifier {
    sha: Sha256,
    digest: [u8; 32],
    /// Bytes still to come; `None` once more came than the header said.
    left: Option<u32>,
}

impl Verifier {
    /// Feeds the next bytes of the payload.
    pub fn update(&mut self, bytes: &[u8]) {
        self.left = self
            .left
            .and_then(|left| left.checked_sub(u32::try_from(bytes.len()).ok()?));
        self.sha.update(bytes);
    }

    /// Whether the payload was all of it, and matches.
    ///
    /// # Errors
    ///
    /// [`Error::Digest`] if not.
    pub fn finish(self) -> Result<(), Error> {
        if self.left == Some(0) && self.sha.finalize()[..] == self.digest {
            Ok(())
        } else {
            Err(Error::Digest)
        }
    }
}

/// Writes an update's payload to a slot, hashing exactly the bytes it
/// writes, so that what was checked is what will boot.
pub struct Installer<S> {
    writer: SlotWriter<S>,
    verifier: Verifier,
}

/// Why an install failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallError<E> {
    /// The payload is not the one signed for.
    Update(Error),
    /// The slot failed to write, or what was written is not bootable.
    Slot(WriteError<E>),
}

impl<S: Storage> Installer<S> {
    /// Starts installing `update` through `writer`, which writes the spare
    /// slot.
    pub fn new(update: &Update, writer: SlotWriter<S>) -> Self {
        Self {
            writer,
            verifier: update.verifier(),
        }
    }

    /// Writes the next bytes of the payload.
    ///
    /// # Errors
    ///
    /// As [`SlotWriter::write`].
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), WriteError<S::Error>> {
        self.verifier.update(bytes);
        self.writer.write(bytes)
    }

    /// Checks that the payload was all of the one signed for and that the
    /// slot is bootable: the storage back, and the proof to try the slot
    /// with.
    ///
    /// # Errors
    ///
    /// [`InstallError`] saying why not.
    pub fn finish(self) -> Result<(S, Installed), InstallError<S::Error>> {
        let slot = self.writer.slot();
        self.verifier.finish().map_err(InstallError::Update)?;
        let (storage, header) = self.writer.finish().map_err(InstallError::Slot)?;
        Ok((storage, Installed { slot, header }))
    }

    /// Gives the storage back, abandoning the install.
    pub fn into_inner(self) -> S {
        self.writer.into_inner()
    }
}

/// A slot that an [`Installer`] wrote and checked: only this can be
/// tried as an update.
#[derive(Debug)]
pub struct Installed {
    slot: Slot,
    header: Header,
}

impl Installed {
    /// The slot written.
    #[must_use]
    pub fn slot(&self) -> Slot {
        self.slot
    }

    /// Its header.
    #[must_use]
    pub fn header(&self) -> &Header {
        &self.header
    }
}

/// A version as updates carry it: `major`, `minor` and `patch` in one
/// number that grows with each.
#[must_use]
pub const fn version(major: u16, minor: u16, patch: u32) -> u64 {
    ((major as u64) << 48) | ((minor as u64) << 32) | patch as u64
}

/// The [`version`] of a version string, `major.minor.patch` and anything
/// after a `+` or `-` (as `0.1.76+703495f`): `None` if it is not one.
#[must_use]
pub fn parse_version(text: &str) -> Option<u64> {
    let core = text.split(['+', '-']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts.next().is_none().then(|| version(major, minor, patch))
}

/// Shows a [`version`] as `major.minor.patch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VersionText(pub u64);

impl core::fmt::Display for VersionText {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let v = self.0;
        write!(f, "{}.{}.{}", v >> 48, (v >> 32) & 0xFFFF, v & 0xFFFF_FFFF)
    }
}

/// A public key's id, as the header carries it: the first 8 bytes of its
/// SHA-256.
#[must_use]
pub fn key_id(key: &PublicKey) -> [u8; 8] {
    let mut id = [0; 8];
    id.copy_from_slice(&Sha256::digest(key)[..8]);
    id
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn padded(product: &[u8]) -> [u8; PRODUCT_SIZE] {
    let mut out = [0; PRODUCT_SIZE];
    out[..product.len()].copy_from_slice(product);
    out
}

/// The public key of the signing key `seed`, to build into a board.
#[cfg(any(feature = "sign", test))]
#[must_use]
pub fn public_key(seed: &[u8; 32]) -> PublicKey {
    ed25519_dalek::SigningKey::from_bytes(seed)
        .verifying_key()
        .to_bytes()
}

/// Signs `payload` (a slot image) as version `version` of `product`, with
/// the signing key `seed`: the update, header then payload.
///
/// # Panics
///
/// If `product` is empty, longer than [`PRODUCT_SIZE`] or has a zero
/// byte, or `payload` is 4 GiB or more.
#[cfg(any(feature = "sign", test))]
#[must_use]
pub fn sign(product: &[u8], version: u64, payload: &[u8], seed: &[u8; 32]) -> alloc::vec::Vec<u8> {
    use ed25519_dalek::Signer as _;
    assert!(
        !product.is_empty() && product.len() <= PRODUCT_SIZE && !product.contains(&0),
        "a product name of 1 to 16 bytes, none zero"
    );
    let length = u32::try_from(payload.len()).expect("a payload under 4 GiB");
    let key = ed25519_dalek::SigningKey::from_bytes(seed);
    let mut header = [0; HEADER_SIZE];
    header[..4].copy_from_slice(&MAGIC);
    header[4..8].copy_from_slice(&FORMAT.to_le_bytes());
    header[8..24].copy_from_slice(&padded(product));
    header[24..32].copy_from_slice(&version.to_le_bytes());
    header[32..36].copy_from_slice(&length.to_le_bytes());
    header[40..48].copy_from_slice(&key_id(&key.verifying_key().to_bytes()));
    header[48..80].copy_from_slice(&Sha256::digest(payload));
    let signature = key.sign(&header[..SIGNED]);
    header[SIGNED..].copy_from_slice(&signature.to_bytes());
    let mut out = alloc::vec::Vec::with_capacity(HEADER_SIZE + payload.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    out
}

#[cfg(feature = "std")]
pub mod host;

#[cfg(test)]
mod tests;
