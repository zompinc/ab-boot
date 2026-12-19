extern crate std;

use super::*;
use alloc::vec::Vec;

const SEED: [u8; 32] = [7; 32];
const OTHER: [u8; 32] = [9; 32];
const PRODUCT: &[u8] = b"call-recorder";
const MAX: u32 = 1 << 20;

fn payload() -> Vec<u8> {
    (0..5000u32).map(|i| (i * 31 % 251) as u8).collect()
}

fn header(update: &[u8]) -> &[u8; HEADER_SIZE] {
    update[..HEADER_SIZE].try_into().unwrap()
}

fn check(update: &[u8], running: u64) -> Result<Update, Error> {
    Update::parse(header(update), PRODUCT, &[public_key(&SEED)], running, MAX)
}

/// The payload through a verifier, in pieces of `piece` bytes.
fn verify(parsed: &Update, payload: &[u8], piece: usize) -> Result<(), Error> {
    let mut v = parsed.verifier();
    for chunk in payload.chunks(piece) {
        v.update(chunk);
    }
    v.finish()
}

#[test]
fn a_signed_update_checks_out() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    let parsed = check(&update, 4).unwrap();
    assert_eq!((parsed.version, parsed.length), (5, 5000));
    assert_eq!(verify(&parsed, &update[HEADER_SIZE..], 333), Ok(()));
}

#[test]
fn any_changed_header_byte_is_refused() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    for at in 0..HEADER_SIZE {
        let mut bad = update.clone();
        bad[at] ^= 1;
        assert!(check(&bad, 4).is_err(), "byte {at}");
    }
}

#[test]
fn a_changed_payload_is_refused() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    let parsed = check(&update, 4).unwrap();
    for at in [0, 2500, 4999] {
        let mut bad = update[HEADER_SIZE..].to_vec();
        bad[at] ^= 0x80;
        assert_eq!(verify(&parsed, &bad, 333), Err(Error::Digest));
    }
}

#[test]
fn a_payload_cut_short_or_extended_is_refused() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    let parsed = check(&update, 4).unwrap();
    let body = &update[HEADER_SIZE..];
    assert_eq!(verify(&parsed, &body[..4999], 100), Err(Error::Digest));
    let mut longer = body.to_vec();
    longer.push(0);
    assert_eq!(verify(&parsed, &longer, 100), Err(Error::Digest));
    // Extra bytes that leave the digest's input the same length overall
    // are still more than the header said.
    let mut v = parsed.verifier();
    v.update(body);
    v.update(&[]);
    v.update(&[1]);
    assert_eq!(v.finish(), Err(Error::Digest));
}

#[test]
fn only_newer_versions_are_taken() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    assert_eq!(check(&update, 5), Err(Error::NotNewer));
    assert_eq!(check(&update, 6), Err(Error::NotNewer));
    assert_eq!(check(&update, u64::MAX), Err(Error::NotNewer));
    assert!(check(&update, 0).is_ok());
}

#[test]
fn another_key_is_refused() {
    let update = sign(PRODUCT, 5, &payload(), &OTHER);
    assert_eq!(check(&update, 4), Err(Error::UnknownKey));
    // Its id copied in, so that the board's key is tried against it.
    let mut forged = update.clone();
    forged[40..48].copy_from_slice(&key_id(&public_key(&SEED)));
    assert_eq!(check(&forged, 4), Err(Error::Signature));
    // Any of the board's keys will do.
    let keys = [public_key(&SEED), public_key(&OTHER)];
    assert!(Update::parse(header(&update), PRODUCT, &keys, 4, MAX).is_ok());
}

#[test]
fn another_product_is_refused() {
    let update = sign(b"call-recorder-2", 5, &payload(), &SEED);
    assert_eq!(check(&update, 4), Err(Error::Product));
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    let keys = [public_key(&SEED)];
    for product in [&b"call-recorde"[..], b"", b"call-recorder\0"] {
        assert_eq!(
            Update::parse(header(&update), product, &keys, 4, MAX),
            Err(Error::Product),
            "{product:?}"
        );
    }
}

#[test]
fn a_payload_longer_than_the_board_takes_is_refused() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    let keys = [public_key(&SEED)];
    assert_eq!(
        Update::parse(header(&update), PRODUCT, &keys, 4, 4999),
        Err(Error::BadLength)
    );
    assert!(Update::parse(header(&update), PRODUCT, &keys, 4, 5000).is_ok());
}

#[test]
fn other_files_are_not_updates() {
    let mut update = sign(PRODUCT, 5, &payload(), &SEED);
    update[..4].copy_from_slice(b"SXSL");
    assert_eq!(check(&update, 4), Err(Error::NotAnUpdate));
    assert_eq!(check(&[0; HEADER_SIZE], 4), Err(Error::NotAnUpdate));
    assert_eq!(check(&[0xFF; HEADER_SIZE], 4), Err(Error::NotAnUpdate));
}

#[test]
fn no_key_takes_nothing() {
    let update = sign(PRODUCT, 5, &payload(), &SEED);
    assert_eq!(
        Update::parse(header(&update), PRODUCT, &[], 4, MAX),
        Err(Error::UnknownKey)
    );
}

#[test]
fn a_signature_for_a_known_vector_checks_out() {
    // RFC 8032, section 7.1, test 1: the key and the empty message's
    // signature, so that this is Ed25519 and not something like it.
    let seed: [u8; 32] = hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
    let public: [u8; 32] = hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
    assert_eq!(public_key(&seed), public);
    let key = VerifyingKey::from_bytes(&public).unwrap();
    let signature: [u8; 64] = hex(
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
         5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
    );
    key.verify_strict(&[], &Signature::from_bytes(&signature))
        .unwrap();
}

fn hex<const N: usize>(s: &str) -> [u8; N] {
    let s: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
    core::array::from_fn(|i| {
        u8::from_str_radix(core::str::from_utf8(&s[2 * i..2 * i + 2]).unwrap(), 16).unwrap()
    })
}

#[test]
fn an_empty_payload_is_refused() {
    let update = sign(PRODUCT, 5, &[], &SEED);
    assert_eq!(check(&update, 4), Err(Error::BadLength));
}

mod install {
    use super::*;
    use crate::log::{BootLog, NorStore};
    use crate::mock::{Flash, LAYOUT};
    use crate::slot::{self, SlotWriter};

    fn image() -> Vec<u8> {
        slot::build(&LAYOUT, 0x4000_0000, b"program!", &[(0x4100_0000, b"data")]).unwrap()
    }

    /// Installs `payload` under `update`'s header, `piece` bytes a write.
    fn install(
        update: &Update,
        payload: &[u8],
        piece: usize,
    ) -> Result<(Flash, Installed), InstallError<<Flash as crate::storage::Storage>::Error>> {
        let mut i = Installer::new(update, SlotWriter::new(Flash::new(), &LAYOUT, Slot::B));
        for chunk in payload.chunks(piece) {
            i.write(chunk).map_err(InstallError::Slot)?;
        }
        i.finish()
    }

    #[test]
    fn a_signed_slot_installs_and_is_tried() {
        let image = image();
        let update = sign(PRODUCT, 5, &image, &SEED);
        let parsed = check(&update, 4).unwrap();
        let (flash, installed) = install(&parsed, &update[HEADER_SIZE..], 100).unwrap();
        assert_eq!(installed.slot(), Slot::B);
        assert_eq!(installed.header().length as usize, image.len());
        let mut log = BootLog::open(NorStore::new(flash, LAYOUT.log)).unwrap();
        log.try_update(&installed, 3).unwrap();
        assert_eq!(log.state().trial.unwrap().slot, Slot::B);
    }

    #[test]
    fn a_payload_other_than_the_signed_one_is_not_installed() {
        let image = image();
        let update = sign(PRODUCT, 5, &image, &SEED);
        let parsed = check(&update, 4).unwrap();
        // Another valid slot: it would boot, but it is not what was signed.
        let other = slot::build(&LAYOUT, 0x4000_0000, b"program?", &[]).unwrap();
        assert_eq!(
            install(&parsed, &other, 100).unwrap_err(),
            InstallError::Update(Error::Digest)
        );
        let mut cut = update[HEADER_SIZE..].to_vec();
        cut.pop();
        assert_eq!(
            install(&parsed, &cut, 100).unwrap_err(),
            InstallError::Update(Error::Digest)
        );
    }

    #[test]
    fn a_signed_payload_that_is_not_a_slot_is_not_installed() {
        let update = sign(PRODUCT, 5, &payload(), &SEED);
        let parsed = check(&update, 4).unwrap();
        assert!(matches!(
            install(&parsed, &update[HEADER_SIZE..], 100).unwrap_err(),
            InstallError::Slot(_)
        ));
    }
}

#[test]
fn versions_order_by_major_then_minor_then_patch() {
    assert!(version(0, 1, 76) < version(0, 1, 77));
    assert!(version(0, 1, u32::MAX) < version(0, 2, 0));
    assert!(version(0, u16::MAX, u32::MAX) < version(1, 0, 0));
    assert_eq!(parse_version("0.1.76+703495f877"), Some(version(0, 1, 76)));
    assert_eq!(parse_version("1.2.3"), Some(version(1, 2, 3)));
    assert_eq!(parse_version("1.2.3-beta"), Some(version(1, 2, 3)));
    for bad in [
        "",
        "1.2",
        "1.2.3.4",
        "a.b.c",
        "1.2.x",
        "70000.0.0",
        "v1.2.3",
    ] {
        assert_eq!(parse_version(bad), None, "{bad}");
    }
}
