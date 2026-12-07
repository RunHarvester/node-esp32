# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.2] - 2026-12-07

### Changed

- Updated dependencies: async-tungstenite 0.35, ed25519-dalek 3, sha2 0.11, base64 0.23, png 0.18.1 (screen preview only).

## [0.1.1] - 2026-12-07

First public release.

### Added

- Firmware for the LilyGo T-Display-S3 (NerdMiner v2 hardware): signed tunnel to the RunHarvester gateway with up to 16
  proxied connections, UDP 443 relay, DNS over HTTPS, monthly traffic and speed limits, reconnects with backoff.
- First start without a computer: setup access point with a random WPA2 password and a captive portal, pairing through
  the OAuth device flow with a QR code on the screen, factory reset with both buttons.
- Screens for every state (online, connecting, paused, limits, pairing, revoked, update required, service details),
  two-button gestures and dimming.
- Signed over-the-air updates from the shared release manifest, with a trial boot and automatic rollback.
- Optional SIMCom A7670E LTE uplink (`lte` feature), a locked production profile (Secure Boot v2, flash encryption,
  encrypted NVS) and an experimental headless ESP32-C3 build; these have not run on hardware yet.

[Unreleased]: https://github.com/RunHarvester/node-esp32/compare/v0.1.2...HEAD
[0.1.2]: https://github.com/RunHarvester/node-esp32/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/RunHarvester/node-esp32/releases/tag/v0.1.1
