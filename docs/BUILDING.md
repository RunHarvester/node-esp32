# Building, running and flashing the firmware

Commands are shown for PowerShell on Windows, where the firmware is developed; on Linux and macOS the same steps work
with `export VAR=value` and forward slashes. Placeholders in angle brackets (`<tools dir>`, `<serial port>`) are yours
to choose.

## Toolchain

| Tool | Version in use | Purpose |
| --- | --- | --- |
| Rust stable | current | host tests of `logic/` and `ui/` |
| `esp` Rust toolchain via [espup](https://github.com/esp-rs/espup) 0.19 | 1.97 | Xtensa target of `app/` (selected by `app/rust-toolchain.toml`) |
| ESP-IDF | v5.5.5 (`app/.cargo/config.toml`) | downloaded by the first build (`esp-idf-sys` 0.39, `esp-idf-hal` 0.48, `esp-idf-svc` 0.54) |
| [ldproxy](https://crates.io/crates/ldproxy) | 0.3.5 | linker wrapper |
| [espflash](https://github.com/esp-rs/espflash) | 4.7.0 | images and flashing |
| esptool, espsecure | 4.14 (inside the ESP-IDF Python environment) | the production profile only |
| [Espressif QEMU](https://github.com/espressif/qemu) | 9.2.2 | emulated runs |

Install once:

```powershell
cargo install espup --version 0.19.0 --locked
espup install --targets esp32s3 --export-file <tools dir>\export-esp.ps1
cargo install ldproxy --version 0.3.5 --locked
cargo install espflash --version 4.7.0 --locked
```

On Windows `espup install` writes `LIBCLANG_PATH` and `PATH` into the user environment; if you prefer a clean
environment, remove them again and dot-source `export-esp.ps1` in the shells you build in.

Environment of every firmware build (put it in a script of your own and dot-source it):

```powershell
. <tools dir>\export-esp.ps1                                 # libclang and the Xtensa GCC on PATH
$env:ESP_IDF_TOOLS_INSTALL_DIR = 'custom:<tools dir>\idf'    # where ESP-IDF and its tools are downloaded
$env:IDF_TOOLS_PATH = '<tools dir>\idf'                      # the same directory, for esptool/espsecure lookups
$env:CARGO_TARGET_DIR = '<short dir>\t'                      # short and absolute, see below
```

Facts behind it:

- `ESP_IDF_TOOLS_INSTALL_DIR` must be `custom:<dir>` (or unset, which installs under the workspace in `.embuild`). The
  value `global` ignores `IDF_TOOLS_PATH` and writes into the user profile.
- esp-idf-sys refuses an output path over 88 characters, which is why the profile is `rel`, not `release`, and why
  the target directory must be short. `CARGO_TARGET_DIR` and `ESP_IDF_SDKCONFIG_DEFAULTS` must be **absolute**: a
  relative value is silently ignored.
- `app/rust-toolchain.toml` selects the `esp` toolchain inside `app/`; host tests run with `cargo +stable` from
  `logic/` and `ui/`, where the Xtensa target is not set.
- The first build downloads ESP-IDF, its tools and the managed component `espressif/esp_lcd_qemu_rgb`; it needs the
  network and takes a while. Later builds are incremental.
- Any sdkconfig change (an overlay in `ESP_IDF_SDKCONFIG_DEFAULTS`) rebuilds all of ESP-IDF. Give QEMU, board and
  production builds their own target directories, and do not carry `ESP_IDF_SDKCONFIG_DEFAULTS` from one kind of build
  into another in the same shell.

Firmware-specific environment variables:

| Variable | When | Meaning |
| --- | --- | --- |
| `RH_API_URL` | build | replaces the API URL of `logic/src/config.rs` |
| `RH_OTA_MANIFEST_URL` | build | replaces the OTA manifest URL (plain `http://` only in a `dev-insecure` build, only to a LAN address) |
| `RH_OTA_TEST_KEY`, `RH_OTA_FIRST_CHECK_SECS`, `RH_OTA_ROLLBACK_SECS`, `RH_OTA_TEST_CRASH` | build | OTA tests in QEMU, see [ESP32.md](ESP32.md#trying-ota-in-qemu) |
| `RH_SECURE_BOOT_SIGNING_KEY`, `RH_FW_OUT` | production build | the signing key and the output directory of `scripts/build_production.ps1` |
| `RH_FW_QEMU` | QEMU runs | path of `qemu-system-xtensa` when it is not on `PATH` (or `qemu_run.py --qemu`) |
| `ESP_PORT`, `RH_FW_LOG_DIR` | board load test | serial port of the board and where `scripts/board_load.sh` writes its logs |

## Host tests

No Xtensa toolchain or board needed:

```sh
cd logic
cargo +stable test                          # product feature set: plain ws:// to a LAN address is refused
cargo +stable test --features dev-insecure
cargo +stable test --features qemu,dev-insecure
cd ../ui
cargo +stable test
cargo +stable run --example preview -- <output dir>   # every screen as PNG (x1 and x3) and a contact sheet
```

## Build

From `app/`, in a shell with the environment above.

Board, product feature set (`wss://` and `https://` only; the USB console comes from `sdkconfig.board`):

```powershell
$env:CARGO_TARGET_DIR = '<short dir>\tb'
$env:ESP_IDF_SDKCONFIG_DEFAULTS = "$PWD\sdkconfig.defaults;$PWD\sdkconfig.board"
cargo build --profile rel
```

Add `--features lte` for the LTE modem. Add `--features dev-insecure` only for a development board that talks to a
backend on your LAN; never ship it.

QEMU (emulated Ethernet, virtual panel, serial button gestures; `board` and `qemu` exclude each other):

```powershell
Remove-Item Env:ESP_IDF_SDKCONFIG_DEFAULTS -ErrorAction SilentlyContinue
$env:CARGO_TARGET_DIR = '<short dir>\t'
cargo build --profile rel --no-default-features --features qemu
```

The board image is about 2.3 MB of the 4 MB OTA slot, the QEMU image about 2 MB.

Cargo features of `app`:

| Feature | Effect |
| --- | --- |
| `board` (default) | Wi-Fi station, ST7789 on the i80 bus, buttons on GPIO0 and GPIO14 |
| `qemu` | emulated Ethernet (`open_eth`), the virtual RGB panel of Espressif's QEMU, `btn` serial gestures |
| `lte` | the A7670E modem driver and the Wi-Fi / LTE choice in the portal |
| `dev-insecure` | plain `ws://` and `http://` to private LAN addresses and the `api`, `provision`, `dim`, `uistatus`, `memfloor`, `tlscheck` serial commands; with `qemu`, the relay may reach the emulator's host network `10.0.2.0/24` |
| `ota-test-key` | QEMU only (refused for a board): OTA trusts the key in `RH_OTA_TEST_KEY` instead of the release key |
| `c3` | headless build for the ESP32-C3, see [ESP32.md](ESP32.md#esp32-c3) |

## Flash a board

The board's USB port is the ESP32-S3's native USB (USB-Serial-JTAG); the board build routes the console there.
`partitions.csv` is what ends up in flash: `ota_0` and `ota_1` of 4 MB each and `otadata`, which the rollback needs.

```powershell
$out = '<short dir>\tb\xtensa-esp32s3-espidf\rel'
# several esp-idf-sys-* directories can exist in one target directory: take the newest bootloader
$boot = (Get-ChildItem "$out\build\esp-idf-sys-*\out\build\bootloader\bootloader.bin" | Sort-Object LastWriteTime -Descending | Select-Object -First 1).FullName
espflash list-ports
espflash flash --chip esp32s3 --flash-size 16mb --bootloader $boot --partition-table partitions.csv --port <serial port> --monitor "$out\rh-esp32s3"
```

- `espflash save-image --merge --chip esp32s3 --flash-size 16mb --bootloader $boot --partition-table partitions.csv
  "$out\rh-esp32s3" full.bin` makes the same content as one file (this is the `-full.bin` of a release);
  `espflash write-bin 0x0 full.bin` writes it.
- A board that ran other firmware: `espflash erase-flash` first (it erases flash only, never eFuses).
- After an OTA update the board boots from `ota_1`; flashing over USB writes `ota_0`, so erase `otadata` as well
  (`--erase-parts otadata`) or the whole flash, or the newer image in `ota_1` keeps starting.
- If the board does not enter the bootloader by itself, hold BOOT (GPIO0) while pressing and releasing RESET.

The console is the USB port: `espflash monitor`, any serial terminal, or `scripts/serial_log.py` (see
[ESP32.md](ESP32.md#serial-log)).

## Run in QEMU

QEMU runs the real firmware image with an emulated Ethernet, 8 MB PSRAM and a virtual RGB panel. The guest sees the
host as `10.0.2.2`; QEMU's user-mode network also reaches the internet, so an image built without `dev-insecure` talks
to the production API like a board, so the pairing code it shows is a real one for your account.

**1. The image.** Merge bootloader, partition table and firmware into one flash file. QEMU writes NVS into this file,
so a second run starts with the stored settings; delete the file (or rebuild it) for an empty flash.

```powershell
$out = '<short dir>\t\xtensa-esp32s3-espidf\rel'
$boot = (Get-ChildItem "$out\build\esp-idf-sys-*\out\build\bootloader\bootloader.bin" | Sort-Object LastWriteTime -Descending | Select-Object -First 1).FullName
espflash save-image --merge --chip esp32s3 --flash-size 16mb --bootloader $boot `
  --partition-table partitions.csv "$out\rh-esp32s3" <work dir>\qemu.bin
```

**2. Run.** `scripts/qemu_run.py` starts QEMU, logs the serial console, types commands when a log line appears, runs
host commands (`!cmd` in the background, `!!cmd` waiting), forwards ports and stops on a pattern or a file. From the
repository root:

```powershell
python scripts\qemu_run.py --image <work dir>\qemu.bin --log <work dir>\qemu-run.log `
  --hostfwd 8080:80 --timeout 150 `
  --step "setup: network=!!curl -s -d month_gb=0 http://127.0.0.1:8080/save" `
  --step "screen: pairing=!!python scripts\qemu_shot.py 5567 <work dir>\pairing.png" `
  --until "screen: pairing"
```

The serial log tells the story: `setup: network RunHarvester-0000 (...) portal on http://10.0.2.15/`,
`screen: no-wifi`, `setup: form accepted`, `setup: finished`, `pairing: code XXXX-XXXX is on the screen`,
`screen: pairing`. In QEMU the portal is on the emulated Ethernet (`http://127.0.0.1:8080/` through `--hostfwd`) and
the Wi-Fi fields are ignored. QEMU opens no window: it runs with `-display sdl` under `SDL_VIDEODRIVER=dummy` (without a
display backend the first panel flush hangs), and `scripts/qemu_shot.py <monitor port> <out.png>` takes a PNG of the
panel through the QEMU monitor (`--monitor-port`, default 5567). Exit code 0 means the `--until` or `--until-file`
condition was met, 1 a timeout.

With `dev-insecure`, the serial command `api http://10.0.2.2:<port>` points the node at a development backend on your
machine (it is stored in NVS); `provision <refresh token>` hands over a sign-in without the device flow. The log lines
to wait for are `screen: boot|main|service|revoked|update-required|pairing|dimmed|awake|no-wifi`.

QEMU-only quirks: the QEMU build wraps `adc_calc_hw_calibration_code` with an empty function (`app/build.rs`) because
QEMU does not emulate the SAR ADC and the startup calibration never returns; the emulated node occasionally panics with
a double exception right after a flash write while another thread runs on the other core. Run again; a real chip
stalls the other core during flash writes.

## Production profile (locked board)

A product board is locked: Secure Boot v2, flash encryption and encrypted NVS. **Everything from "First flash" on
cannot be undone. eFuses do not go back. After the procedure the board is a locked product board forever and stops
being a development board. Try it first on a sacrificial board; the procedure has not been run on a board yet.**

The profile is `app/sdkconfig.production` (a third overlay after `sdkconfig.defaults` and `sdkconfig.board`) and
`app/partitions.production.csv`: Secure Boot v2 (RSA-PSS 3072); flash encryption in release mode (XTS-AES-128, the key
is generated by the chip and cannot be read); NVS encryption (keys in an encrypted `nvs_keys` partition); UART ROM
download mode set to Secure; JTAG disabled. The partition table moves to `0xC000` because the signed bootloader (40 KB)
no longer fits before `0x8000`; `ota_0` and `ota_1` keep their offsets and sizes.

0. `esptool` and `espsecure` live in the ESP-IDF Python environment:
   `$env:PATH = "$env:IDF_TOOLS_PATH\python_env\<idf python env>\Scripts;$env:PATH"`. `espefuse` is in the same
   directory: **this procedure never calls it; do not.**
1. **The key (offline, once per product).** On an isolated machine:
   `espsecure generate_signing_key --version 2 --scheme rsa3072 secure_boot_signing_key.pem`. Keep at least two copies
   on different offline media; never in git, CI or on a work machine. **Losing the key means no update can ever be
   released; a leaked key means anyone can sign firmware for your boards.**
2. **Build (burns nothing).**

   ```powershell
   $env:RH_SECURE_BOOT_SIGNING_KEY = '<absolute path of the key>.pem'
   $env:CARGO_TARGET_DIR = '<short dir>\tp'
   scripts\build_production.ps1 -Out <output dir>
   ```

   The output: `bootloader-signed.bin` (flash at `0x0`), `partition-table.bin` (`0xC000`), `app-signed.bin`
   (`0x20000`); the unsigned image in `intermediate\` must never be flashed. The script takes the bootloader only from a
   build whose `sdkconfig` has the profile, makes the app image with `esptool elf2image --secure-pad-v2`, signs it,
   checks the alignment and verifies both signatures offline. Any failing command stops it with a non-zero exit code.
3. **Check that the board is new (read only).** In download mode (BOOT + reset):
   `esptool --chip esp32s3 get_security_info`. Flash encryption and Secure Boot must be off. **If anything is on, stop.**
4. **First flash (irreversible).**

   ```powershell
   esptool --chip esp32s3 write_flash --flash_mode keep --flash_freq keep --flash_size keep 0x0 bootloader-signed.bin 0xC000 partition-table.bin 0x20000 app-signed.bin
   ```

   The three `keep` options are mandatory: without them esptool rewrites the bootloader header and the signature
   breaks. On the first start the bootloader burns the eFuses and encrypts the flash in place; do not cut the power
   (up to a minute and several restarts).
5. **Check (read only).** `esptool --chip esp32s3 get_security_info` shows Secure Boot, flash encryption and Secure
   Download Mode on; the console prints `NVS partition "nvs" is encrypted.`
6. **Updates after the lock are OTA only**, with `app-signed.bin` signed by the same key. A cable cannot flash a
   locked board usefully: an unsigned or unencrypted image cannot boot.

Decisions behind the profile:

- `CONFIG_BOOTLOADER_APP_ANTI_ROLLBACK` is off: it burns a one-way counter, Secure Boot already refuses foreign images,
  and a counter would make a bad update unrecoverable.
- The OTA rollback (`CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`) is in `sdkconfig.defaults` and so in the product build.
- NVS uses the flash-encryption scheme (`nvs_keys`), not an HMAC eFuse: no extra key block, no manual burning per board.
- UART ROM download is Secure, not disabled, so `get_security_info` still works on a locked board.

Known limits: the serial commands `limits`, `pause` and `resume` work in a product build for anyone with physical access
to the USB port; the factory reset erases only `nvs` (**never touch `nvs_keys`**); booting a product image, OTA in
encrypted mode and the console after the lock have not been tested on hardware.

## Releases

Tags `v*` run `.github/workflows/release.yml`: it builds the board firmware with the product feature set, checks that no
development feature (`dev-insecure`, `qemu`, `ota-test-key`) is in it, and attaches `rh-esp32s3-<version>-full.bin`
(flash at `0x0`), `rh-esp32s3-<version>.bin` (the OTA image) and `SHA256SUMS.txt` to a draft release. Adding the image
to the signed update manifest is a manual step of the maintainer, described in node-desktop's
[release runbook](https://github.com/RunHarvester/node-desktop/blob/main/docs/RELEASING.md#esp32).
