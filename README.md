# ab-boot

Safe firmware updates for bare-metal boards: signed updates, two program slots (A and B), a boot log saying which slot boots, SHA-256 over each slot, a new slot booted on trial until the program confirms it, and automatic fallback to the old slot when it never does.

It is `no_std` and chip-neutral. Each board describes where things live with a layout, and each HAL supplies the storage driver and the boot-select program that reads the log and starts a slot:

- **sunxi-hal** (Allwinner H618, Orange Pi Zero 2W) boots from SPI NOR flash.
- **rockchip-hal** (Rockchip RK3566, Radxa ZERO 3W) boots from an SD card.
- The PC tools that build slot images (`sunxi-run`, `rockchip-run`) use the `alloc` feature.

The code started as sunxi-hal's `crates/sunxi-flash`; its history comes with it.

## ab-boot-loader

[`loader/`](loader) is a second crate: the USB protocol between a board's resident loader and the PC, which writes programs to DRAM, runs them, and stores slots ([`loader/PROTOCOL.md`](loader/PROTOCOL.md)). It is `no_std` and has no `unsafe`; its `std` feature adds the PC's client. Each HAL keeps its USB driver and memory map, and plugs them in.

## Formats

- **Slot:** a 256-byte header (`SXSL`, entry point, entries, length, SHA-256), then the program and its files, each copied to its DRAM address at boot. See `src/slot.rs`.
- **Update** (`ABUP`): a 256-byte header (product, version, payload length and SHA-256, key id), signed with Ed25519, then a slot image. A board takes it only for its own product, newer than what it runs, and signed by a key built into it: it checks the header first, then hashes the payload as it writes it to the spare slot. The `sign` feature makes them; `std` adds what each PC tool needs around it (`update::host`): the key from `UPDATE_SIGNING_KEY`, and the product and version from the program's `UPDATE_PRODUCT` and `UPDATE_VERSION` symbols. See `src/update.rs`. Signatures guard what reaches the board through its program (over USB, or a file it is given); without secure boot, someone holding a card or flash chip can still write a slot directly.
- **Boot log on NOR flash** (`log::NorStore`, `SXBL`): 8-byte records appended to one of two sectors, compacted into the other when full. See `src/log/nor.rs`.
- **Boot log on a block device** (`log::BlockStore`, `SXLB`): the whole state in one of two 512-byte blocks, written in turn, each with a generation and a SHA-256. See `src/log/block.rs`.

The magics are what flashed boards already carry, so a format change gets a new magic or version rather than a silent reinterpretation.

## Using it from a HAL

1. Define the board's `Layout` as a constant: slot offsets and size, the DRAM range slots may load into, and the log's two areas. `const _: () = assert!(LAYOUT.is_valid());` checks it at compile time.
1. Give it the storage: any `embedded_storage::nor_flash::NorFlash` works as is; an SD driver implements `storage::BlockDevice` (read and write whole 512-byte blocks) and wraps it in `storage::Blocks` for slots.
1. boot-select: `BootLog::open(NorStore::new(flash, LAYOUT.log))` (or `BlockStore::new(card, LAYOUT.log)`), `begin_boot`, then `slot::load` with a closure giving each entry's DRAM, `boot_failed` and the other slot if it fails, and start the program with `handoff(slot)` in `x0`.
1. The program: `SlotWriter` to write the slot not running, `finish` to check it, `try_slot`, reset; once it works, `confirm`.

## Build and test

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first use.

```sh
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --target aarch64-unknown-none-softfloat -- -D warnings
```

The tests run on the PC against in-memory storage, including power loss part way through a write.

The pre-commit hook (`pnpm install` sets it up) checks formatting with Prettier and `cargo fmt`.

## Using it

Not on crates.io yet; depend on it by git or path:

```toml
ab-boot = { git = "https://github.com/zompinc/ab-boot" }
ab-boot-loader = { git = "https://github.com/zompinc/ab-boot" }
```

## License

MIT OR Apache-2.0, at your option.
