# The loader's USB protocol

What a board's resident loader and the PC say to each other over USB, exactly enough to write either side. Version 3. Numbers are little-endian.

The loader is a program that stays in memory and shows up on USB as a serial port. The PC writes a program to DRAM through it and runs it, or stores an ab-boot slot image and boots it. A program the loader started can hand the board back to it. The protocol is the same on every chip; each HAL has its own loader, serial number and board ID. This crate implements both sides: `ab_boot_loader` has the header, replies and CRC, `device` the loader's command parser and store, and `host` (feature `std`) the PC's client.

## USB identity

The loader is a CDC-ACM serial port, so Windows binds `usbser` with no driver to install:

- `1209:0010` (a pid.codes test ID), and a serial number ending in `-loader`: `rockchip-hal-loader`, `sunxi-hal-loader`. The host takes a port with these IDs and such a serial number for a loader (`is_loader_serial`), and `HELLO` confirms it. Programs a board runs may use the same IDs under other serial numbers, so the serial number is what says "loader".
- Interface 0: communication class, a notification endpoint (interrupt, 16 bytes). Interface 1: data class, one bulk endpoint each way, 512-byte packets at high speed.
- Line coding is accepted and ignored. DTR is not: the loader takes it dropping as the host closing the port, which it waits for after `RUN` and `BOOT`.

## Framing

Each command is a 24-byte header (`Header`), then, for `WRITE` only, its payload:

| Bytes | Field   | Meaning                                                                       |
| ----- | ------- | ----------------------------------------------------------------------------- |
| 0-3   | magic   | `RKL1`, on every chip                                                         |
| 4-7   | command | below                                                                         |
| 8-15  | address | a board address, `u64`                                                        |
| 16-19 | length  | the payload's bytes (`WRITE`), or the image's (`STORE`)                       |
| 20-23 | crc     | CRC-32 of the payload (IEEE, as gzip: reflected, `0xEDB88320`), 0 without one |

Each command gets one 16-byte reply (`Reply`): `RKL1`, a status (`u32`), a value (`u32`), then 4 bytes that are zero except in `HELLO`'s reply. A long command may send `BUSY` replies before it.

| Status | Name           | When                                                                  |
| ------ | -------------- | --------------------------------------------------------------------- |
| 0      | `OK`           |                                                                       |
| 1      | `BAD_MAGIC`    | the header did not start with `RKL1`                                  |
| 2      | `BAD_COMMAND`  | an unknown command                                                    |
| 3      | `OUT_OF_RANGE` | the address and length leave the memory programs may use              |
| 4      | `BAD_CRC`      | the payload's CRC did not match (the value is the CRC the loader got) |
| 5      | `STORE_FAILED` | the write, its read-back, or the boot log failed                      |
| 6      | `BUSY`         | not an answer: the command is still running, and its reply follows    |

The loader reads a payload whose range is refused to its end before it replies `OUT_OF_RANGE`, so the stream stays in step. After `BAD_MAGIC` it expects the next byte to start a header; a host that gets one should close and reopen the port.

## Commands

| Code | Command | Address                | Length            | Reply value                      |
| ---- | ------- | ---------------------- | ----------------- | -------------------------------- |
| 1    | `HELLO` | 0                      | 0                 | the protocol version, 3          |
| 2    | `WRITE` | where the payload goes | payload bytes     | the payload's CRC                |
| 3    | `RUN`   | the entry point        | 0                 | 0                                |
| 4    | `STORE` | the image in DRAM      | the image's bytes | the slot's index, 0 (A) or 1 (B) |
| 5    | `BOOT`  | 0                      | 0                 | 0                                |

- **`HELLO`** is the handshake: a normal program never answers `RKL1`. Bytes 12-15 of its reply name the board in four ASCII bytes, so the host knows where to stage a slot image and which layout to build it with:

  | ID     | Board                                |
  | ------ | ------------------------------------ |
  | `RZ3W` | Radxa ZERO 3W (RK3566), rockchip-hal |
  | `OZ2W` | Orange Pi Zero 2W (H618), sunxi-hal  |

  Version 1 had no `STORE` or `BOOT`, and versions before 3 have no board ID (zero there) and no `BUSY`; `Client::board` is `None` for them.

- **`WRITE`** puts the payload at the address, if the board's `Memory` allows the range: its DRAM less the loader, and any SRAM programs may run from. A host may send a whole program as one `WRITE`; the loader takes it as one stream.
- **`RUN`** replies, waits up to 0.5 s for the host to close the port (DTR dropping), stops its USB device, cleans what was written and its own memory from the caches, and jumps to the address with the MMU and caches off and `x0` = 0. The host closes the port as soon as it has the reply.
- **`STORE`** writes an image the host first sent with `WRITE` (to the board's staging address) to the slot that is not confirmed, reads it back against its digest, and sets that slot to boot next on trial with 3 tries. While it works it sends `BUSY` at least once a second, with the bytes written so far as its value (the full length during the read-back), then the final reply. A host waits for the next reply of either kind for a fixed time (`REPLY_TIMEOUT`, 10 s), so a store may take as long as its storage needs. On the Radxa's SD card a 6.3 MB image took 3.0 s with two `BUSY` replies; a NOR flash, erasing as it goes, takes about 15 s for 6 MiB.
- **`BOOT`** replies, stops USB as `RUN` does, and boots the slot the boot log names, as at power-up.

A typical update is `HELLO`, `WRITE` (image to staging), `STORE`, `BOOT`; a bench run is `HELLO`, `WRITE`, `RUN`.

## Slots

The image is ab-boot's slot image, built by `ab_boot::slot::build(&LAYOUT, load_address, program, files)`: a header with the entry point and one SHA-256 over all the parts, then the parts. The loader writes it with `device::store`, through `ab_boot::slot::SlotWriter`, then calls `BootLog::try_slot(slot, 3)`.

When the loader boots a slot it loads the parts, checks their digest, starts the watchdog and jumps with `x0` = `ab_boot::handoff(slot)`: `"SXSL"` as a big-endian `u32` in the top 32 bits, the slot's index in the low byte. A program finds its slot with `ab_boot::from_handoff(x0)` and calls the boot log's `confirm` once it works; nothing on USB confirms a slot. Until it does, each reset (a crash returning to the loader, or the watchdog) uses up a try, and after 3 the loader boots the confirmed slot.

The loader waits 3 s for a command at power-up and whenever a slot's program returns to it; then it boots a slot. Any command in those 3 s keeps it waiting for the host.

## Hand-back

A program booted from a slot is not the loader, so the host has to ask it for the loader. Any program that wants this carries a vendor interface:

- **Interface:** class `0xFF`, subclass 0, protocol 0, no endpoints.
- **Windows binding:** the device is bcdUSB 2.01 with a BOS descriptor holding a Microsoft OS 2.0 platform capability (vendor code `0x20`). Its descriptor set gives that interface the compatible ID `WINUSB` and the `DeviceInterfaceGUIDs` `{09D6326A-227C-4BF6-9C2D-FCE2484891ED}`, so Windows binds WinUSB by itself.
- **The request:** bmRequestType `0x41` (vendor, interface, host to device), bRequest `0x01`, wValue 0, wIndex the interface number, no data.

On it the program serves USB for 20 ms more (the request's status stage), stops its device, and returns to the loader, telling it not to boot a slot after 3 s but to wait for the host for as long as it takes. The host closes the interface and waits for the loader's port, up to 15 s; on Windows the port takes about a second to appear, and a host that cannot open it at once should retry.

How the program returns is the chip's business. On the RK3566 it is not a chip reset: core 0 restarts through `RMR_EL3` into a trampoline in the PMU SRAM that jumps to the loader. On another chip it may be one, with a flag that survives the reset (an RTC register, say) telling the boot-select to wait for the host. The host can't tell the difference: either way the device goes and the loader's port comes back.

## What each HAL provides

- The USB device controller and its driver, and the serial port on it.
- The board ID, and the `Memory` that says which ranges the PC may write and reads and writes them.
- What `RUN`, `STORE` and `BOOT` do on the chip: stopping USB, cleaning caches and jumping; opening the boot log and storage for `device::store`; loading a slot.
- How a program gets back to the loader, and the flag that says it came back from a slot.
- The watchdog, the storage driver, the slot layout and the staging address.
- How the loader itself is installed.

The PC's tool finds the port, opens a `host::Client` on it, and maps the board ID to the staging address and layout.
