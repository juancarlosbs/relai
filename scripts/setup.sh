#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

# Ensure rustup's default bin directory is on PATH if present.
if ! command -v cargo >/dev/null 2>&1 && [ -d "${HOME}/.cargo/bin" ]; then
  export PATH="${HOME}/.cargo/bin:${PATH}"
fi

# Activate mise toolchain if cargo is not yet available and mise is installed.
if ! command -v cargo >/dev/null 2>&1 && command -v mise >/dev/null 2>&1; then
  echo "Activating Rust toolchain via mise..."
  mise install rust
  eval "$(mise env -s bash)"
fi

if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
  cat >&2 <<'EOF'
error: Rust toolchain (cargo/rustc) not found.

Install Rust using either rustup or mise, then re-run ./scripts/setup.sh:

  rustup: https://rustup.rs/
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

  mise:   https://mise.jdx.dev/
    mise install
EOF
  exit 1
fi

echo "Using $(rustc --version) and $(cargo --version)"

ensure_component() {
  local component="$1"
  local check_cmd="$2"

  if cargo "$check_cmd" --version >/dev/null 2>&1; then
    return 0
  fi

  if command -v rustup >/dev/null 2>&1; then
    echo "Installing rustup component: ${component}..."
    rustup component add "$component"
  else
    echo "error: '${component}' is missing and rustup is not available to install it." >&2
    exit 1
  fi
}

ensure_component "rustfmt" "fmt"
ensure_component "clippy" "clippy"

echo "Running cargo check..."
cargo check

echo "Running cargo test..."
cargo test

echo "Development environment is ready."
