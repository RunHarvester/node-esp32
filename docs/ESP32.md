# How the firmware works

A LilyGo T-Display-S3 (the NerdMiner v2 hardware: ESP32-S3, 16 MB flash, 8 MB PSRAM, 170 x 320 screen, two buttons) is
an exit node like the desktop app: it opens an outbound WSS tunnel to the RunHarvester gateway, carries up to 16 proxied
connections, keeps a monthly traffic limit and a speed limit, updates itself over the air with a rollback, and shows its
state on the screen. Building, flashing and QEMU are in [BUILDING.md](BUILDING.md).

Status: the board firmware (Wi-Fi) runs on real boards. The LTE modem path and the locked production profile are built
and host-tested but have not run on hardware yet.

## Why it is built this way

- **Purpose.** A cheap, always-on node that runs without a computer: a board costs a few dollars, draws about 1 W and
  gives a residential (Wi-Fi) or mobile (LTE) address. So the firmware needs pairing without a PC, signed OTA, a
  protected key and LTE.
- **Board.** The T-Display-S3 has PSRAM. Boards without it (ESP32-C3, ESP32-S2, the "CYD" ESP32-2432S028) hold only a
  few connections. An ESP32-S3 tops out at about 16 connections and a few Mbit/s; anything faster is a job for a Linux
  board with the regular `rh-node` CLI.
- **Rust on ESP-IDF (std).** One protocol crate for desktop, mobile and ESP32 means the protocol cannot drift. C++ would
  need yamux, framing and signing rewritten by hand; Rust `no_std` lacks a mature TLS stack and yamux. `rh-node-core` is
  not used (it needs reqwest, a keyring and tokio-full); the firmware has its own thin runner in `logic`.
- **Stream limit.** The gateway allows 256 streams per node, which an ESP32 cannot hold, so the board announces
  `x-rh-node-limits: streams=16` and the gateway queues extra connections instead of failing them.
- **Device flow pairing.** The board has a screen but no keyboard: a QR code and a short code are approved on a phone,
  with no redirect to a private IP address.
- **Setup access point with a random WPA2 password** shown on the screen. With an open access point, anyone nearby could
  plant their own network first.
- **No eFuse burning in development.** The locked production profile is a separate, irreversible procedure
  ([BUILDING.md](BUILDING.md#production-profile-locked-board)).

## How it fits together

- `logic` (`rh-fw-logic`) is plain Rust without ESP-IDF: account and token rotation, the API client, the device flow
  (RFC 8628), tunnel (upgrade, serve) and relay, limits (`gate`, `traffic`), the supervisor (reactions to `401`, `403`,
  `426`, `clock_skew` and `shutdown`), the node state `model`, OTA (manifest check, verified download, trial time), the
  portal (form, page, access point name and password, Wi-Fi QR, DNS answers), the first-start order of events, the LTE
  logic, the `Store`, `Transport` and `Connector` traits and the serial command parser. Tested on the host.
- `ui` (`rh-fw-ui`) draws every screen with `embedded-graphics` into any RGB565 target (320 x 170 landscape), decides
  which scene follows from the node status, and holds the button gestures and the dimming. Tested on the host.
- `app` (`rh-esp32s3`) is the binary: NVS store, ESP-IDF HTTP, TCP/TLS dialling, Wi-Fi or emulated Ethernet, SNTP,
  console, memory log, OTA partitions and rollback, the screen thread with the ST7789 (or the QEMU panel), the portal's
  HTTP and DNS servers, pairing and factory reset, the LTE modem driver.
- The wire protocol is `rh-tunnel-protocol` and the update format is `rh-node-update` (without default features) from
  [node-core](https://github.com/RunHarvester/node-core).
- Addresses: `logic/src/config.rs` holds the API URL (`https://api.runharvester.com`) and the manifest URL (the
  desktop's); `RH_API_URL` and `RH_OTA_MANIFEST_URL` replace them at build time. The gateway URL comes from the API
  (`/api/v1/node/config`).

## First start: portal and pairing

A node without `setup_done` in NVS (new, or factory-reset) raises its setup network before anything else.

1. A WPA2 access point `RunHarvester-XXXX` (XXXX is the tail of the MAC) with a random 10-character password, drawn
   after the radio started so that `esp_random` is a true random source, from an alphabet without `0 O 1 l I`. The
   password is kept in NVS until the setup is done. The "No Wi-Fi" screen shows the name, the password and the QR code
   `WIFI:T:WPA;S:..;P:..;;` that makes a phone join.
2. A DNS server answers every name with the node's address (`192.168.71.1`, also offered as DNS by the access point's
   DHCP) and the portal on port 80 redirects every other path to `/`, so a phone opens the page by itself.
3. The form: the Wi-Fi network (a scanned list, "search again") and its password, the monthly traffic limit in GB and
   the speed limit in Mbit/s (0 = no limit). With the `lte` build there is a "Connection" choice (Wi-Fi or LTE modem)
   and an APN field.
4. A wrong password, an unreachable network or a modem that does not come up ends in the portal with the reason; the
   access point stays. Only a network that really connected stores Wi-Fi, limits and `setup_done` and removes the
   access point.

**Pairing (OAuth device flow).** With no sign-in the node asks `POST /api/v1/node-auth/device`, shows the QR code of
`verification_uri_complete` and the `user_code` (`XXXX-XXXX`), and polls the token endpoint every `interval` seconds
(`slow_down` adds 5 s). An expired or refused code is replaced by a new one at once. The owner scans the QR code (or
opens the device page of the RunHarvester website), checks that the code matches and approves. The node stores the
refresh token, registers its key (`platform` `esp32s3-tdisplay`, default name `NerdMiner-XXXX`) and goes online. The
same flow runs after a lost sign-in or a revoked device ("Access revoked" shows 10 s, then the pairing screen).

The node never switches between Wi-Fi and LTE by itself: a silent switch would change its exit address. To change the
connection, factory-reset and run the setup again. The board keeps asking the Wi-Fi driver to reconnect while the
station is down (a 5 s check with a growing pause); the tunnel reconnects on its own.

## Buttons and screen

| Gesture | Does |
| --- | --- |
| Short press of either button | switch between the main and the service screen |
| Long press of the right button (GPIO14, 0.8 s) | pause or resume the tunnel |
| Both held 10 s | **factory reset**: "Resetting...", the sign-in is revoked on the server if reachable (at most 8 s), the NVS namespace is erased (tokens, device key, Wi-Fi, limits, counters, the driver's Wi-Fi settings) and the node restarts into the setup |
| Any press on a dimmed screen | only wakes it |

After 5 minutes without a press the backlight drops to 10 %. In QEMU the serial command `btn short|long|both` stands in
for the buttons.

Screens (320 x 170 landscape; the header of the main and service screens shows the chip temperature): boot with the
logo; main (status, exit address and country, a 60 s speed graph, connections like `7/16`, traffic today and this
month, uptime, signal); service (firmware version, node id, network name or LTE operator, signal in dBm, free RAM and
PSRAM, reason of the last reset, uptime, a reminder of the gestures); "No Wi-Fi"; pairing; "Access revoked"; "Update
required". **No target host is ever shown or logged.** The font (ProFont) is ASCII: other characters in a network name
show as `?` on screen; the stored name is unaffected.

Panel: ST7789 on the i80 bus (D0-D7 on GPIO39-42 and 45-48, WR 8, DC 7, CS 6, RST 5, RD 9 held high, power GPIO15,
backlight GPIO38 on LEDC; 35 px row offset after the XY swap). The frame buffer (108 800 bytes) lives in PSRAM and is
redrawn five times a second; frames go out in 10-row strips through a 6.4 KB internal DMA buffer (see "Rules learned on
the board"). The screen thread never reads flash (the node id and the network name come from a runtime task every
2 s); `draw` and `flush` times and the stack high-water mark are logged in the `screen:` line every 30 s.

## Updates (OTA)

The board updates itself from the same signed manifest as the desktop (`manifest.json` and `manifest.json.sig`, ed25519
over the exact bytes, the release key compiled in); its artifact key is `esp32s3-tdisplay`.

- **When:** 2 minutes after the start (plus up to 2 minutes at random), then every 24 hours (plus up to 1 hour), 30
  minutes after a failed check, and at once when the gateway or `/node/config` answers `426` (a mandatory update; it
  also takes a release the rollout would skip). Each check runs on its own thread pinned to the runtime's core.
- **Steps** (`logic/src/ota.rs`): fetch the manifest and the signature (256 KB and 1 KB caps), verify the signature,
  check `expires_at`, decide (never a downgrade, rollout bucket, only a release with an `esp32s3-tdisplay` artifact),
  refuse a version that went back before, then stream the image into the inactive OTA slot while counting bytes and
  SHA-256. The slot becomes the next boot only after size and hash matched; a bad signature, a cut connection or a
  wrong hash leaves the running image alone. Then the board restarts, without waiting for open connections. A node that
  is not paired installs nothing and does not even fetch the manifest.
- **Trial:** the bootloader starts a new image as "pending verify". Before the restart the running image stores
  `ota_try=<new version>`. The new image confirms itself at its first successful tunnel; without a tunnel after 10
  minutes it rolls back, and a reset or crash before confirmation is rolled back by the bootloader. The old image then
  records `ota_bad=<version> <time>` and does not install that version again; a mandatory update tries it once more
  after 6 hours, so an outage at the time of the first try does not block a board forever.
- **Flash layout:** the two 4 MB slots and `otadata` come from `partitions.csv`, which must be what is in flash (the
  full image of a release contains it). The first image written to `ota_0` has no OTA state and is not on trial.
- **Images:** a development-profile board takes the plain application image (`rh-esp32s3-<version>.bin` of a release,
  or `espflash save-image --chip esp32s3 --flash-size 16mb <elf> <file>`). A locked board accepts only `app-signed.bin`
  from `scripts/build_production.ps1`. The version is the `version` of `app/Cargo.toml`; bump it for every release.

### Trying OTA in QEMU

The OTA paths are exercised in QEMU with a build `--features qemu,dev-insecure,ota-test-key`, a test key pair made with
`rh-node-release keygen` (its public half goes in as `RH_OTA_TEST_KEY`), `RH_OTA_MANIFEST_URL=http://10.0.2.2:18099/manifest.json`
and short timers (`RH_OTA_FIRST_CHECK_SECS=25`, `RH_OTA_ROLLBACK_SECS=90`; the defaults are 120 and 600).
`scripts/ota_serve.py` serves the folder with the manifest, its signature and the images (`--cut-at N` drops the
connection after N bytes). The node also needs an API and a gateway to pair and open its tunnel; the maintainers use a
fake backend that is not part of this repository, and any development backend that speaks the
[node API](https://github.com/RunHarvester/node-core/blob/main/docs/ARCHITECTURE.md#public-node-api) works.

| Scenario | How | Expected log |
| --- | --- | --- |
| update | 0.1.0 flashed and online, 0.1.1 offered | `ota: firmware 0.1.1 installed, restarting`, boot from `0x420000`, `ota: new firmware confirmed by its first tunnel` |
| 426 | 0.0.9 flashed, the API demands 0.1.0 | `update required: checking for a new firmware now`, then the same update |
| rollback | the gateway goes down right after the install | `ota: no tunnel on the new firmware in time; rolling back`, boot from `0x20000` as 0.1.0, `0.1.1 went back (...); it is not tried again` |
| crash | the offered image is built with `RH_OTA_TEST_CRASH=1` and aborts while on trial | `ota: test build: crashing`, the bootloader boots 0.1.0, `0.1.1 failed on this board before and is not tried again` |
| cut | `ota_serve.py --cut-at 600000` | `ota: the update was not installed: download interrupted`, no restart |

## LTE modem (A7670E)

An LTE modem is the second uplink: a SIMCom A7670E (Cat-1) on UART1 with hardware flow control and PPP (the lwIP PPP
netif of ESP-IDF, no `esp_modem` component), about 3 Mbaud, roughly 2 Mbit/s. The code (`lte` feature, board only)
builds and its logic is host-tested; the modem itself has not been tried on hardware yet. The QEMU build
`--features qemu,lte` has no modem and runs on the emulated Ethernet, as a regression check only.

| Signal | ESP32-S3 | A7670E | Note |
| --- | --- | --- | --- |
| UART1 TX | GPIO1 | RXD | free header pin, no boot function |
| UART1 RX | GPIO2 | TXD | free header pin, no boot function |
| RTS (output) | GPIO10 | CTS | free header pin, not strapping |
| CTS (input) | GPIO11 | RTS | free header pin, not strapping |
| PWRKEY | GPIO12 | PWRKEY | open drain: low presses the key, released is floating; never driven high |
| GND | GND | GND | one common ground |

The screen uses GPIO 5-9, 15, 38-42 and 45-48, the buttons 0 and 14; 0, 3, 45 and 46 are strapping pins, 19 and 20 USB,
26-37 flash and PSRAM, 43 and 44 stay UART0 for debugging. GPIO13 stays free for a modem reset line. The pins are in
`app/src/net.rs` and `app/src/lte.rs`.

```text
 T-Display-S3                              A7670E module / breakout
 GPIO1  (UART1 TX) ------------------------> RXD
 GPIO2  (UART1 RX) <------------------------ TXD
 GPIO10 (RTS, out) ------------------------> CTS
 GPIO11 (CTS, in)  <------------------------ RTS
 GPIO12 (PWRKEY, open drain) --------------> PWRKEY   (or the board's power-key input)
 GND ---------------------------------------- GND
                                             VBAT <- own supply 5 V / 2 A (not the T-Display's 5 V pin),
                                                    1000 uF close to the module (LTE bursts take 2 A)
                                             antenna: LTE main antenna on the main connector, SIM in the holder
```

- **The modem has its own supply**, 5 V / 2 A, not the T-Display's 5 V pin, with a 1000 uF capacitor close to the
  module. The 5 V figure is for a breakout with its own regulator; a bare module is fed at the battery voltage of its
  datasheet. Join the grounds.
- The UART of a **bare** A7670E is **1.8 V**: a breakout without level shifters needs a 1.8 V to 3.3 V shifter on TX,
  RX, RTS and CTS. All four lines are needed: at 3 Mbaud the hardware flow control keeps the stream whole. Keep the
  wires short.
- Insert the SIM and connect the antenna before power-up. Set the monthly limit to the SIM's plan: one board can use up
  a plan in a day.

Bring-up (`app/src/lte.rs`): look for the modem at 3 Mbaud, then 115200; if it is silent, leave data mode (`+++`), press
PWRKEY (1 s), power it off and on (3 s + 1 s); then `ATE0`, `AT+IFC=2,2`, `AT+IPR=3000000` and RTS/CTS on the ESP side;
`AT+CPIN?`, `AT+CEREG?` / `AT+CREG?` (registered, up to 90 s), `AT+CSQ`, `AT+COPS?`, `AT+CGDCONT=1,"IP","<apn>"` (only
with an APN), `ATD*99#`, PPP (PAP enabled, the operator's DNS or 1.1.1.1). LCP echo (10 s, 3 failures) detects a dead
link.

Behaviour: the choice and the APN are stored in NVS (`uplink`, `lte_apn`); with LTE the Wi-Fi radio is off after the
setup. The service screen shows the operator and the signal (dBm and four bars; read at every dial and then every 5
minutes by leaving data mode for about 3 s, which costs a little traffic). A lost or changed PPP address ends the
running tunnel at once instead of waiting for the 75 s dead-peer timeout; the node dials again with a growing pause and
looks up its exit address again. The PPP address watch is `rh_fw_logic::lte::IpWatch` (host-tested): a late "address
lost" event while a newer session is up does not end that session.

## Memory

Allocations above 2 KB (relay buffers of 2 x 16 KB per connection, yamux and WebSocket frames) and mbedTLS go to PSRAM;
lwIP and Wi-Fi buffers try PSRAM first (`SPIRAM_TRY_ALLOCATE_WIFI_LWIP`); TCP windows are 8 x MSS
(`app/sdkconfig.defaults`). A new connection is refused (`Unavailable`, logged without any target) below 32 KB of free
internal RAM or 256 KB of PSRAM. With 16 busy downloads about 80 KB of internal RAM stays free. The screen thread has a
16 KB stack in PSRAM and is pinned to the runtime's core.

The `MEM run:` line (every 10 s) gives connections, free and lowest-ever-free internal RAM and PSRAM.

## Working with a real board

### Serial log

```powershell
python scripts\serial_log.py <serial port> 300 <log file> --pylib <dir with pyserial>
```

- Prefer it to `espflash monitor`, which sometimes hangs on "Connecting..." and, when killed from a script, can keep the
  port open. A leftover reader also holds the port, and then `espflash flash` fails with "access denied".
- Opening the port resets the board once; the log starts with a boot.
- Useful lines: `status: ...`, `tunnel online`, `tunnel closed: ...` and `tunnel websocket: CloseFrame(...)` (why a
  tunnel ended), `MEM run: ...` every 10 s, `chip temperature: N C` every 30 s, `screen: N frames, draw .. flush ..`,
  `refused a proxied connection: low memory`.

### Chip temperature

The on-die sensor is shown in the screen header and logged every 30 s (20-100 °C range, error under 2 °C). The
ESP32-S3R8 of this board is rated for an ambient of -40 to 65 °C (85 °C only with PSRAM ECC, which is not enabled);
the die runs warmer than the air around it.

| | idle | under proxy load |
| --- | --- | --- |
| with a small fan on 5 V | 41-42 °C | 46-54 °C |
| without a fan | 51-54 °C | 60-69 °C |

Keep a fan on a board that carries traffic all day.

### Load test

`scripts/board_load.sh` (bash) runs `WORKERS` long downloads through the RunHarvester proxy, routed to your own node,
for `DUR` seconds while it reads the serial log, and prints one summary line from each side. The proxy URL goes in
`PX`, never in a file; the serial port in `ESP_PORT`, the log directory in `RH_FW_LOG_DIR` (see the header of the
script).

- Throughput is about 2.4 Mbit/s for the whole node, reached at 4 parallel downloads; more connections only split it.
- Count tunnel drops and time offline, not failed requests: while the node reconnects, every client retries, so one drop
  becomes many failures.
- Big-file hosts answer a single address with 403 or 429 after a burst. Through CONNECT, curl reports the target's
  status: a 429 with exit code 0 is the target, not the tunnel; exit 7 (no connect) or 56 (CONNECT refused) is the
  proxy path.
- Retry with a pause (the script waits 3 s), so a failure does not turn into a storm of new connections.

### How many connections

`MAX_STREAMS = 16` (`logic/src/tunnel.rs`). Tunnel drops per 4-5 minutes by the number of busy connections (measured on
a T-Display-S3 at -47 dBm Wi-Fi; the cap was raised for the test):

| busy connections | 4 | 8 | 16 | 24 | 32-40 |
| --- | --- | --- | --- | --- | --- |
| long downloads | 0 | 0-1 | 2-3 | 3-5 | 3-6 |
| short requests | - | 0 | 1 | 3-4 | 3-6 |

- Not the limit: memory, or sockets (`LWIP_MAX_SOCKETS` can go to about 48: the VFS has `FD_SETSIZE` 64 and lwIP's
  descriptors start at 6).
- The drops: the tunnel's TCP connection goes silent for 10-35 s in both directions, then the keepalive closes it; a
  drop costs about a minute offline. More Wi-Fi buffers, bigger lwIP mailboxes, smaller yamux frames and read-ahead did
  not change it. Where the packets are lost (router or upstream) is still open.
- Above 16 there is no more throughput and more drops, so the cap stays.

### Why a tunnel ended

The firmware logs the yamux driver's result (`tunnel closed: the connection ended` means the WebSocket closed cleanly)
and every WebSocket event except ping and pong (`tunnel websocket: CloseFrame(...)`, `Error(...)`), because the byte
stream turns a close into a plain end of data. A close with code `Protocol` and "invalid opcode" or "unmasked frame"
means the bytes from the board were damaged (that was the TLS write bug below). A reconnect answered with `503` means
the gateway is temporarily unavailable; the node retries with backoff.

### Decoding a crash

```powershell
& '<tools dir>\idf\tools\xtensa-esp-elf\<version>\xtensa-esp-elf\bin\xtensa-esp32s3-elf-addr2line.exe' -pfiaC `
  -e <target dir>\xtensa-esp32s3-espidf\rel\rh-esp32s3 <addresses from the Backtrace: line>
```

Use the ELF of the image that crashed.

### Hunting heap corruption

`assert failed: tlsf_free ... block already marked as free` (or `multi_heap_free`) is reported by whoever frees the
damaged block, not by whoever damaged it. Build with heap poisoning and the damage is named at the next free
(`CORRUPT HEAP: Bad head/tail at <addr>`):

```powershell
# an overlay file, e.g. sdkconfig.heapdebug:
#   # CONFIG_HEAP_POISONING_DISABLED is not set
#   CONFIG_HEAP_POISONING_LIGHT=y
$env:CARGO_TARGET_DIR = '<short dir>\td'      # its own: a new sdkconfig rebuilds all of ESP-IDF
$env:ESP_IDF_SDKCONFIG_DEFAULTS = "$PWD\sdkconfig.defaults;$PWD\sdkconfig.board;<path>\sdkconfig.heapdebug"
cargo build --profile rel
```

A periodic `sys::heap_caps_check_integrity_all(true)` next to the `MEM run` line catches damage earlier. Then remove
causes one at a time under the same load and count crashes per 5 minutes; one variable per run.

### Rules learned on the board

Each of these cost a crash or a broken tunnel; keep them.

- **mbedTLS write retry.** `esp_mbedtls_write` cuts a write into records of 4096 bytes; after `WANT_WRITE` it returns
  the records already sent and keeps the next one queued, and the next call reports its own length. Callers retried
  with more data buffered meanwhile, so bytes were lost and the gateway closed the tunnel under load.
  `TlsIo::poll_write` (`app/src/dial.rs`) writes one record per call and retries with exactly the pending length.
- **Never half-close an lwIP socket.** `shutdown(SHUT_WR)` on a target socket followed by the close corrupted lwIP's
  heap under load. The relay does not half-close the target (test
  `the_target_is_not_half_closed_when_the_client_finishes_sending`).
- **No LCD DMA straight from PSRAM under network load.** The frame read by GDMA from PSRAM starved while Wi-Fi, lwIP and
  the relay used PSRAM, and the picture doubled and slid. Frames go out in strips through an internal DMA buffer
  (`panel_board.rs`), with the window set once per frame.
- **Sockets are bounded by the VFS.** lwIP sockets share `FD_SETSIZE` (64) with the console and tokio's eventfds.
- **yamux ends the whole session on one stream too many**: the gateway's control streams (ping, shutdown) need
  `CONTROL_STREAMS` (4) of headroom above the announced data streams.
- **No thread spawns under load.** tokio's blocking pool spawned threads with a 12 KB internal-RAM stack; with internal
  RAM fragmented the spawn failed and tokio panicked. The pool is filled at boot and never shrinks (`main.rs`).
- **Small allocations decide internal RAM.** Everything under `SPIRAM_MALLOC_ALWAYSINTERNAL` goes to internal RAM; it is
  512 bytes, so the ~1.5 KB lwIP TCP segments go to PSRAM.
- Static Wi-Fi TX buffers live in internal RAM even with `SPIRAM_TRY_ALLOCATE_WIFI_LWIP`.
- A stress thread at pthread priority 5 starves the firmware (task watchdog); use priority 1 and pin it to a core.

## UDP, DNS over HTTPS and the ESP32-C3

The numbers are constants in `logic/src/udp.rs` and `logic/src/tunnel.rs`. They come from measurements on an idle
board (about 135 KB of internal RAM free, 77 KB the lowest over 50 hours, 7.6 MiB of PSRAM free) and with 16 downloads
(about 82 KB of internal RAM left).

| | ESP32-S3 (8 MB PSRAM) | ESP32-C3 (about 400 KB RAM, no PSRAM) |
| --- | --- | --- |
| `udp` capability announced | yes | no, TCP only |
| UDP associations (among the streams) | 4 | 0 |
| destinations per association | 32 | 8 |
| a new association needs free | 48 KiB internal and 512 KiB PSRAM | 80 KiB internal |
| datagram size, packets/s per association and direction | 1500 B, 500 | 1500 B, 200 |
| `MAX_STREAMS` | 16 | 4 |
| DNS | DNS over HTTPS, one request at a time | the system resolver |

- **What a board relays.** UDP 443 only (QUIC) to public addresses (checked after the lookup; a name that mixes public
  and private answers is refused), and only other accounts' flows: the board never announces `lan`. A datagram that
  breaks a rule or the rate is dropped and the association stays. An oversized datagram is read through a 256-byte
  stack buffer and discarded without touching the heap.
- **No memory, no association, no reboot.** A new association is refused with `Unavailable` when 4 are open, when free
  memory is below the floor above, when the node is paused, or when no socket can be bound. The floor is checked
  against the live heap at the moment of the request; a name that needs a lookup while the floor is reached is dropped,
  so DoH's TLS handshake never starts on a starved board.
- **DoH.** 1.1.1.1, then 8.8.8.8, A records only (the sockets are IPv4), 3 s per request, answers cached by their TTL
  (30 s to 1 h) in at most 128 entries; while neither server answers, the system resolver is used and DoH is asked again
  after 60 s. NXDOMAIN, SERVFAIL and REFUSED are answers without addresses, so a client cannot push the board onto the
  system resolver by asking for such a name. The HTTPS runs on its own thread with a 16 KB PSRAM stack, started at boot
  (`app/src/doh.rs`).

### ESP32-C3

The limits follow the target (`riscv32` is the C3). Feature `c3` builds the board firmware without the T-Display's
screen and buttons (`screen_headless.rs`: the pairing code and the setup network go to the serial log; there is no
long-press factory reset); `.cargo/config.c3.toml` switches the target to `riscv32imc-esp-espidf`:

```powershell
$env:CARGO_TARGET_DIR = '<short dir>\tc3'
$env:ESP_IDF_SDKCONFIG_DEFAULTS = "$PWD\sdkconfig.defaults;$PWD\sdkconfig.board;$PWD\sdkconfig.c3"
cargo build --profile rel --features c3 --config .cargo/config.c3.toml
```

It builds, but nothing has run on a C3 yet. `sdkconfig.c3` sets 4 MB flash and no rollback; `partitions.c3.csv` has one
3.875 MB app slot, because two OTA slots do not fit 4 MB. Image: `espflash save-image --chip esp32c3 --flash-size 4mb
--partition-table partitions.c3.csv <elf> c3.bin`. UDP on the C3 waits for a measurement that shows at least 48 KiB of
internal RAM over the floor with 4 TCP streams and one association.

## Serial commands

| Command | Builds | Does |
| --- | --- | --- |
| `limits <month_mb> <mbit_s>` | all | change the monthly limit and the speed limit (0 = no limit; month = calendar month in UTC, speed per direction) |
| `pause`, `resume` | all | what the long press does |
| `btn short\|long\|both` | QEMU | stand in for the buttons |
| `api <url>` | `dev-insecure` | override the API URL (stored in NVS) |
| `provision <refresh token>` | `dev-insecure` | hand over a sign-in without the device flow |
| `dim <seconds>` | `dev-insecure` | change the dimming delay (0 = default) |
| `uistatus online\|connecting\|revoked\|update\|signedout\|replaced\|real` | `dev-insecure` | show a status on demand (`real` goes back to the model's own) |
| `memfloor <internal_kb> <psram_kb>` | `dev-insecure` | move the free-memory floor |
| `tlscheck <host>` | `dev-insecure` | a TLS handshake with certificate check and one HTTPS request to a public host |

Wi-Fi is set only in the portal. Anyone with physical access to the USB port can use the commands of the "all" row;
closing the console in product builds is a separate task.
