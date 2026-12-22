# Contributing to relai

`relai` targets stable Rust (Edition 2024) on Linux and macOS. SQLite is compiled from source via `rusqlite` with `features = ["bundled"]`, so you do not need `libsqlite3-dev` or any OS-specific libraries installed.

## Prerequisites

Install a stable Rust toolchain with either `rustup` or `mise`:

- **rustup** (Linux and macOS): https://rustup.rs/
- **mise** (Linux and macOS): https://mise.jdx.dev/ — `.mise.toml` pins `rust = "stable"`, so `mise install` activates the toolchain automatically when entering the repo.

## Setup

Clone the repository and run the setup script:

```bash
./scripts/setup.sh
```

The script verifies `cargo` and `rustc` (activating `mise` or `~/.cargo/bin` if needed), installs missing `rustfmt` and `clippy` components via `rustup`, and runs `cargo check` and `cargo test`.

## Daily Checks

Run these locally before opening or updating a pull request:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

To verify the CLI binary directly:

```bash
cargo run -- --version
cargo run -- --help
```

## Code Conventions

- **Rust Edition 2024** on the stable toolchain.
- **Error handling**: Never call `.unwrap()` on user input or I/O in `src/`. Return `anyhow::Result<T>` with context naming what failed, the path, and the OS error. `main()` prints failures to `stderr` as `error: {err:#}` and exits with code `1`.
- **Offline and private by default**: Zero telemetry and zero network calls in the default flow. Write handoff files atomically with `0600` permissions inside a `0700` directory, and never pass transcript contents through `argv`.
- **SQLite access**: Use `rusqlite` (`bundled`) opened read-only (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`).
- **Portability**: Core code and tests must build and pass on both Linux and macOS without Omarchy binaries installed. `integrations::omarchy` is strictly opt-in.

## Pull Requests

1. Branch from `main` and keep one logical change per commit.
2. Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` locally.
3. Open a PR against `main`. CI (`.github/workflows/ci.yml`) runs the same three checks on both `ubuntu-latest` and `macos-latest`; both jobs must pass before merge.
