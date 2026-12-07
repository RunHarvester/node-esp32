# Contributing to RunHarvester Node firmware for ESP32

Thank you for helping. This guide explains how to propose a change and what a pull request needs to be merged.

## Where to start

- **Bug:** open an issue with the bug form. Search first; add your details to an existing issue if there is one.
- **Question or idea:** start a thread in [Discussions](https://github.com/RunHarvester/node-esp32/discussions).
- **Security problem:** never in public. Follow [SECURITY.md](SECURITY.md).
- **Larger change** (new screen or setting, new platform, new dependency, packaging): open an issue or a discussion
  first, so we can agree on the approach before you invest time.

Issues labelled `good first issue` are a good entry point.

## Development setup

Host tests of the firmware logic and of every screen need only Rust stable:

```sh
git clone https://github.com/RunHarvester/node-esp32
cd node-esp32/logic && cargo +stable test
cd ../ui && cargo +stable test
cargo +stable run --example preview -- <output dir>   # every screen as PNG, no hardware
```

Building the firmware needs the ESP Rust toolchain and ESP-IDF; QEMU runs and flashing a board are described in
[docs/BUILDING.md](docs/BUILDING.md).

### Working on core and the app together

The node logic comes from [node-core](https://github.com/RunHarvester/node-core) through a git tag in `logic/Cargo.toml` and `app/Cargo.toml`. To
try a core change here, clone both repositories side by side and create `.cargo/config.toml` at the root of this
repository (it is listed in `.gitignore`; never commit it):

```toml
[patch."https://github.com/RunHarvester/node-core"]
rh-tunnel-protocol = { path = "../node-core/crates/rh-tunnel-protocol" }
rh-node-update = { path = "../node-core/crates/rh-node-update" }
```

Core changes are released as a new node-core tag first; this repository then moves to that tag in its own pull request.

## Before you open a pull request

```sh
cargo fmt --all -- --check
cd logic && cargo +stable clippy --all-targets -- -D warnings && cargo +stable test && cargo +stable test --features dev-insecure
cd ../ui && cargo +stable clippy --all-targets -- -D warnings && cargo +stable test
```

A change to `app/` must also build for the board (`cargo build --profile rel` in `app/`, see
[docs/BUILDING.md](docs/BUILDING.md#build)); say in the pull request whether you ran it in QEMU or on a board.

- Add or update tests for the behaviour you change.
- Update the docs in `docs/` when behaviour, pins or commands change, and `CHANGELOG.md` ("Unreleased") for
  user-visible changes. Attach a screen preview for anything visible.
- Follow the rules in [AGENTS.md](AGENTS.md): English comments that explain why, no ticket IDs, no personal paths or
  hosts, product addresses only in the `config` module.

## Commit messages

We use [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):

```text
fix(ota): keep the running image when the download is cut

A cut connection left the inactive slot marked for the next boot.

Signed-off-by: Your Name <you@example.com>
```

Types: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `style`, `revert`. A breaking change adds `!` after the
type and a `BREAKING CHANGE:` footer.

The subject is at most 100 characters. CI checks every commit and the pull request title (it becomes the squash
commit on `main`). The same check runs locally before each commit once you turn on the repository's hooks:

```sh
git config core.hooksPath .githooks
```

## Developer Certificate of Origin

Every commit must be signed off. By adding a `Signed-off-by` line you certify the
[Developer Certificate of Origin 1.1](https://developercertificate.org/): that you wrote the change or otherwise have
the right to submit it under this project's license.

```sh
git commit -s                         # signs off a new commit
git rebase --signoff origin/main      # signs off the commits already on your branch
```

The name and e-mail must match the commit author. A pull request with an unsigned commit fails the `DCO` check. We do
not ask for a contributor license agreement.

## Review and merge

- CI must be green. The first workflow run of a new contributor waits for a maintainer's approval; that is a security
  measure, not a judgement of your change.
- A maintainer reviews every pull request. Expect questions about privacy, battery and data use, and both build
  configurations where they apply.
- Pull requests are squash-merged into `main`; the title becomes the commit subject, so make it a good Conventional
  Commit.

## License of contributions

Your contribution is licensed under GPL-3.0-or-later, the license of this repository. The names, logos and icons of
RunHarvester are not part of that license; see [TRADEMARKS.md](TRADEMARKS.md).
