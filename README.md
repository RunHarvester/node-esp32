# RunHarvester Node firmware for ESP32

[![CI](https://github.com/RunHarvester/node-esp32/actions/workflows/ci.yml/badge.svg)](https://github.com/RunHarvester/node-esp32/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/RunHarvester/node-esp32)](https://github.com/RunHarvester/node-esp32/releases/latest)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](LICENSE)

Firmware that turns a small ESP32-S3 board into an always-on RunHarvester Node: about 1 W, no computer needed, your
RunHarvester jobs reach websites through the board's Wi-Fi (or an LTE modem). It runs on **NerdMiner v2 / LilyGo
T-Display-S3 hardware**; it contains no NerdMiner code, the default device name `NerdMiner-XXXX` only names the board.

<p align="center">
  <img src="docs/images/board-photo-placeholder.svg" alt="Placeholder for a photo of the board" width="420">
</p>

<p align="center">
  <img src="docs/images/screen-main.png" alt="Main screen: online, exit address, speed graph, 7 of 16 connections, traffic today and this month" width="400">
  <img src="docs/images/screen-pairing.png" alt="Pairing screen with a QR code and a short code to approve on a phone" width="400">
</p>

- **Pairs without a computer.** The screen shows a QR code and a short code; approve it on your phone.
- **Outbound only.** The board opens one encrypted tunnel to RunHarvester and never accepts connections from the
  internet. It relays only web traffic (TCP 80/443, UDP 443) to public addresses, never into your local network.
- **Your limits.** A monthly traffic limit and a speed limit, set in the setup portal; a long press pauses the node.
- **Signed over-the-air updates with rollback.** A new image must open a tunnel within 10 minutes or the board goes
  back to the previous one.
- **Same protocol as the desktop.** The tunnel and update format come from
  [node-core](https://github.com/RunHarvester/node-core); the firmware is Rust on ESP-IDF.

## Hardware

| | |
| --- | --- |
| Board | LilyGo T-Display-S3 (ESP32-S3R8: 16 MB flash, 8 MB PSRAM, 1.9" 170 x 320 ST7789 screen, two buttons), sold as NerdMiner v2 hardware |
| Power | USB-C, 5 V; about 1 W. A small fan keeps the chip 10-15 °C cooler under load ([docs/ESP32.md](docs/ESP32.md#chip-temperature)) |
| Optional uplink | SIMCom A7670E LTE modem on UART1 (firmware built with the `lte` feature), see [docs/ESP32.md](docs/ESP32.md#lte-modem-a7670e) |
| Capacity | up to 16 proxied connections, about 2.5 Mbit/s over Wi-Fi |

Boards without PSRAM hold only a few connections; an experimental headless ESP32-C3 build exists (TCP only, 4
connections), see [docs/ESP32.md](docs/ESP32.md#esp32-c3).

## Install

1. Download `rh-esp32s3-<version>-full.bin` from the [latest release](https://github.com/RunHarvester/node-esp32/releases/latest)
   and check it against `SHA256SUMS.txt`.
2. Install [espflash](https://github.com/esp-rs/espflash) (`cargo install espflash --locked`, or a release binary).
3. Connect the board by USB and flash the whole image at address 0:

   ```sh
   espflash erase-flash                                  # once, if the board ran other firmware before
   espflash write-bin 0x0 rh-esp32s3-<version>-full.bin
   ```

   `esptool --chip esp32s3 write_flash 0x0 rh-esp32s3-<version>-full.bin` works too. If the board does not enter the
   bootloader by itself, hold BOOT while pressing and releasing RESET.

After that, the board updates itself over the air. Each release also publishes `rh-esp32s3-<version>.bin`, the
application image the updater installs; you do not need to flash it by hand.

## First start

1. The board raises a Wi-Fi network `RunHarvester-XXXX` with a random password; the screen shows the name, the
   password and a QR code. Join it from your phone; the setup page opens by itself (otherwise browse to
   `http://192.168.71.1/`).
2. Pick your Wi-Fi network, enter its password, and set the monthly traffic limit (GB) and the speed limit (Mbit/s);
   0 means no limit. A wrong password brings you back to the page with the reason.
3. The board joins your network and shows a pairing QR code and a code like `BCDF-GHJK`. Scan it, sign in to
   RunHarvester, check that the code matches and approve. The board registers itself and goes online.

Buttons: a short press of either button switches between the main and the service screen; holding the right button
for 0.8 s pauses or resumes; holding both for 10 s is a factory reset (sign-in revoked, Wi-Fi and settings erased, back
to step 1). After 5 minutes without a press the screen dims; the first press only wakes it.

## Build from source

Host tests of the firmware logic and every screen need only Rust stable:

```sh
cd logic && cargo +stable test
cd ../ui && cargo +stable test
cargo +stable run --example preview -- <output dir>      # every screen as PNG, no hardware
```

The firmware itself needs the ESP Rust toolchain (`espup`), ESP-IDF v5.5 (downloaded by the first build) and
`ldproxy`; QEMU runs need Espressif's QEMU. From `app/`:

```sh
cargo build --profile rel                                            # the board (Wi-Fi)
cargo build --profile rel --features lte                             # the board with the LTE modem
cargo build --profile rel --no-default-features --features qemu      # the QEMU emulator
```

Toolchain setup, environment variables, flashing, QEMU runs and the locked production profile are in
[docs/BUILDING.md](docs/BUILDING.md).

## Architecture

| Path | What |
| --- | --- |
| `logic/` | `rh-fw-logic`: sign-in and token rotation, API client, device flow, tunnel and relay, limits, supervisor, node state, OTA decisions, setup portal, LTE logic. Plain Rust, tested on the host |
| `ui/` | `rh-fw-ui`: every screen drawn with `embedded-graphics` into any RGB565 target, button gestures, dimming. Tested on the host |
| `app/` | `rh-esp32s3`: the ESP-IDF binary: NVS, HTTP, TCP/TLS, Wi-Fi or emulated Ethernet, SNTP, console, OTA, screen thread, portal, LTE modem driver |
| `app/sdkconfig.*`, `app/partitions*.csv` | ESP-IDF configuration: defaults, board, production (Secure Boot), ESP32-C3 |
| `scripts/` | QEMU runner and panel snapshots, OTA test server, serial log reader, board load test, production build |

Product addresses are in [`logic/src/config.rs`](logic/src/config.rs): `RH_API_URL` and `RH_OTA_MANIFEST_URL` replace
them at build time (plain `http://` only in a `dev-insecure` build, only to a LAN address).

How the firmware behaves (screens, memory, OTA, LTE, UDP) is in [docs/ESP32.md](docs/ESP32.md); the tunnel and the
update format in node-core's [architecture document](https://github.com/RunHarvester/node-core/blob/main/docs/ARCHITECTURE.md).

## Related repositories

| Repository | What |
| --- | --- |
| [node-core](https://github.com/RunHarvester/node-core) | shared core: protocol and update format |
| [node-desktop](https://github.com/RunHarvester/node-desktop) | desktop app and CLI; the `rh-node-release` manifest tooling and the release runbook |
| [node-mobile](https://github.com/RunHarvester/node-mobile) | Android app |
| [Documentation](https://docs.runharvester.com/node) | installation, updates, security and privacy, FAQ |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) (commits need a DCO sign-off) and the [Code of Conduct](CODE_OF_CONDUCT.md).
Rules for working in this codebase, for people and coding agents alike, are in [AGENTS.md](AGENTS.md). Report
security problems privately as described in [SECURITY.md](SECURITY.md).

## License

Copyright (C) 2026 Isentró Kft. Licensed under [GPL-3.0-or-later](LICENSE); see [NOTICE](NOTICE).

"RunHarvester", the logo and the icons are trademarks of Isentró Kft. and are not covered by the GPL
([TRADEMARKS.md](TRADEMARKS.md)). Forks must use their own name and logo.
