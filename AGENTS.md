# AGENTS.md

Working rules for this repository, for people and coding agents alike. Read it before the first change. When a rule
here and a habit disagree, the rule wins; when a rule blocks a sensible change, say so in the pull request instead of
working around it.

## What this repository is

The firmware of RunHarvester Node for ESP32-S3 boards (LilyGo T-Display-S3, sold as NerdMiner v2 hardware; no NerdMiner
code is included). A Cargo workspace of three crates: two plain-Rust crates tested on the host and the ESP-IDF binary.
The wire protocol and the update format come from [node-core](https://github.com/RunHarvester/node-core)
(`rh-tunnel-protocol`, `rh-node-update` without default features) through a git tag. Memory is the scarce resource:
internal RAM is counted in kilobytes, and most rules below exist because of it.

## Layout

| Path | What |
| --- | --- |
| `logic/src/` | `rh-fw-logic`: `config.rs` (product addresses), `account`, `api`, `device_flow`, `tunnel` (`MAX_STREAMS`), `relay`, `udp`, `gate`, `traffic`, `supervisor`, `model`, `ota`, `portal`, `setup`, `lte`, the `Store`/`Transport`/`Connector` traits, the serial command parser |
| `ui/src/` | `rh-fw-ui`: `screens`, `view`, `input` (gestures, dimming), `logo`, `theme`; `examples/preview.rs` renders every screen to PNG |
| `app/src/` | `rh-esp32s3`: `main.rs`, `dial.rs` (TCP/TLS), `net.rs`, `ota.rs`, `screen.rs`, `panel_board.rs`, `panel_qemu.rs`, `portal.rs`, `provision.rs`, `lte.rs`, `doh.rs` |
| `app/sdkconfig.*`, `app/partitions*.csv` | ESP-IDF configuration for the defaults, the board, the production profile and the ESP32-C3 |
| `scripts/` | `qemu_run.py`, `qemu_shot.py`, `ota_serve.py`, `serial_log.py`, `board_load.sh`, `build_production.ps1` |
| `docs/` | `BUILDING.md` (toolchain, build, flash, QEMU, production), `ESP32.md` (behaviour, memory, OTA, LTE, measurements) |

## Commands

Host checks, all must pass before a commit (Rust stable, no ESP toolchain needed):

```sh
cargo fmt --all -- --check
cd logic && cargo +stable clippy --all-targets -- -D warnings && cargo +stable test && cargo +stable test --features dev-insecure
cd ../ui && cargo +stable clippy --all-targets -- -D warnings && cargo +stable test
```

A change in `app/` must also build for the board, from `app/` with the ESP toolchain (see `docs/BUILDING.md`):
`cargo build --profile rel`, and for QEMU `cargo build --profile rel --no-default-features --features qemu`. Say in the
pull request where it ran: host only, QEMU, or a board.

## Rules

### Firmware

- Put logic in `logic` or `ui` where it can be tested on the host; keep `app` a thin layer over ESP-IDF. A decision that
  only `app` can make still gets a pure function with a host test.
- Every byte of internal RAM matters. Large buffers go to PSRAM; do not spawn threads while the node carries traffic;
  do not raise `MAX_STREAMS`, socket counts or buffer sizes without measurements on a board (see `docs/ESP32.md`).
- Keep the rules in "Rules learned on the board" of `docs/ESP32.md` (mbedTLS write retry, no half-close, DMA strips,
  socket limits, control-stream headroom). Each one fixed a crash or a broken tunnel.
- `board` and `qemu` exclude each other. `dev-insecure`, `qemu` and `ota-test-key` never go into a release image; the
  release workflow fails if they do. `ota-test-key` must stay refused for a board build.
- A sdkconfig change rebuilds all of ESP-IDF and can change memory behaviour; explain it in the pull request.
- The production profile burns eFuses on the first boot. Never add `espefuse` calls to scripts, and never make a
  production build part of CI.

### Security and privacy

- Never log or show target hosts of proxied connections; only volumes and counts.
- Never print tokens, keys or Wi-Fi passwords on the console, except the setup access point's own password on the
  screen.
- Never commit keys: Secure Boot signing keys, OTA test keys, flash encryption keys (`.gitignore` covers the usual
  names; do not work around it).
- Plain-text URLs only in `dev-insecure` builds and only to LAN addresses. Product addresses only in
  `logic/src/config.rs`, overridable at build time by `RH_API_URL` and `RH_OTA_MANIFEST_URL`.
- The OTA path verifies the signature before reading the manifest, checks the hash before switching slots, never
  downgrades and rolls back without a tunnel. Keep every one of these checks and their tests.

### Code

- Comments and doc comments are English and explain why: the measurement, the hardware quirk, the ESP-IDF behaviour.
  Do not narrate what the code does.
- No ticket, task or decision IDs anywhere: not in code, test names, comments, commit messages or docs. Name tests
  after the behaviour they prove.
- No personal or environment data: no absolute paths of a machine, user names, e-mail addresses, serial port names,
  internal hosts or IP addresses. Scripts take ports and paths from arguments or environment variables (`ESP_PORT`,
  `RH_FW_LOG_DIR`, `RH_FW_QEMU`, `RH_FW_OUT`) and fail with a clear message when they are missing. Examples use the
  documentation ranges `192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24`.
- Screen text is ASCII (ProFont). Colours come from `ui/src/theme.rs`.
- Keep dependencies few; a new one needs a reason, its memory cost and a GPL-3.0-compatible license.

### Commits and pull requests

- [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/): `feat(ui): …`, `fix(ota): …`,
  `perf(relay): …`, `build(sdkconfig): …`, `docs: …`. Scopes: `logic`, `ui`, `app`, `ota`, `lte`, `portal`, `relay`,
  `sdkconfig`, `scripts`.
- Every commit is signed off for the [DCO](https://developercertificate.org/): `git commit -s`.
- Turn on the repository hooks once per clone: `git config core.hooksPath .githooks`. The `commit-msg` hook rejects a
  subject that is not Conventional Commits or a message without a sign-off; CI checks the same and the pull request title.
- One logical change per pull request, with the commands you ran, memory figures (`MEM run` lines) for anything that
  touches buffers, and a screen preview for anything visible. User-visible changes go under "Unreleased" in
  `CHANGELOG.md`.

## What not to do

- Do not push to `main`, create tags or releases, or change repository settings; those are maintainer actions.
- Do not edit workflow permissions, add `pull_request_target`, or reference an action by tag instead of a full commit
  SHA.
- Do not commit `sdkconfig` (generated), `managed_components/`, `.embuild/`, build output, flash images, logs or a
  local `.cargo/config.toml`.
- Do not reformat or reorganise code you are not otherwise changing.
