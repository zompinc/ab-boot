# fw-slots

Safe firmware updates for bare-metal boards: two program slots (A and B), a boot log saying which slot boots, SHA-256 over each slot, a new slot booted on trial until the program confirms it, and automatic fallback to the old slot when it never does.

It is `no_std` and chip-neutral. Each board describes where things live with a layout, and each HAL supplies the storage driver and the boot-select program that reads the log and starts a slot:

- **sunxi-hal** (Allwinner H618, Orange Pi Zero 2W) boots from SPI NOR flash.
- **rockchip-hal** (Rockchip RK3566, Radxa ZERO 3W) boots from an SD card.
- The PC tools that build slot images (`sunxi-run`, `rockchip-run`) use the `alloc` feature.

The code started as sunxi-hal's `crates/sunxi-flash`; its history comes with it.

## Formats

- **Slot:** a 256-byte header (`SXSL`, entry point, entries, length, SHA-256), then the program and its files, each copied to its DRAM address at boot. See `src/slot.rs`.
- **Boot log:** which slot is confirmed and which, if any, is on trial. See `src/log.rs`.

The magics are what flashed boards already carry, so a format change gets a new magic or version rather than a silent reinterpretation.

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
fw-slots = { git = "https://github.com/zompinc/fw-slots" }
```

## License

MIT OR Apache-2.0, at your option.
