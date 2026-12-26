#!/bin/sh
# Installs the relai binary from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/juancarlosbs/relai/main/scripts/install.sh | sh
#
# RELAI_VERSION      release to install, e.g. 0.1.0 or v0.1.0 (default: latest)
# RELAI_INSTALL_DIR  destination directory (default: ~/.local/bin)
set -eu

repo="juancarlosbs/relai"
install_dir="${RELAI_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
  echo "relai install: $*" >&2
  exit 1
}

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Darwin) os_part="apple-darwin" ;;
  Linux) os_part="unknown-linux-musl" ;;
  *) fail "unsupported OS '$os' (supported: Darwin, Linux); build from source with 'cargo install --git https://github.com/$repo'" ;;
esac
# A shell under Rosetta reports x86_64 on Apple Silicon; install the native binary.
if [ "$os" = Darwin ] && [ "$arch" = x86_64 ] &&
  [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
  arch="arm64"
fi
case "$arch" in
  arm64 | aarch64) arch_part="aarch64" ;;
  x86_64 | amd64) arch_part="x86_64" ;;
  *) fail "unsupported architecture '$arch' on $os (supported: arm64/aarch64, x86_64)" ;;
esac
target="$arch_part-$os_part"
asset="relai-$target.tar.gz"

version="${RELAI_VERSION:-latest}"
case "$version" in
  latest) base="https://github.com/$repo/releases/latest/download" ;;
  */* | *..* | *[!0-9A-Za-z._-]*)
    fail "invalid RELAI_VERSION '$version' (expected 'latest' or a version like 0.1.0 / v0.1.0)"
    ;;
  v*) base="https://github.com/$repo/releases/download/$version" ;;
  *) base="https://github.com/$repo/releases/download/v$version" ;;
esac

download() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSLg --proto '=https' --tlsv1.2 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    fail "need curl or wget to download $1"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    fail "need sha256sum or shasum to verify the download"
  fi
}

work="$(mktemp -d)"
staged=""
cleanup() {
  rm -rf "$work"
  if [ -n "$staged" ]; then rm -f "$staged"; fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

echo "relai install: downloading $asset ($base)"
download "$base/$asset" "$work/$asset" || fail "download failed: $base/$asset"
download "$base/$asset.sha256" "$work/$asset.sha256" || fail "download failed: $base/$asset.sha256"

expected="$(cut -d ' ' -f 1 <"$work/$asset.sha256")"
actual="$(sha256_of "$work/$asset")"
[ -n "$expected" ] && [ "$expected" = "$actual" ] ||
  fail "checksum mismatch for $asset (expected $expected, got $actual); nothing installed"

tar -xzf "$work/$asset" -C "$work" relai || fail "could not extract relai from $asset"
mkdir -p "$install_dir"
staged="$(mktemp "$install_dir/.relai.install.XXXXXX")"
cp "$work/relai" "$staged"
chmod 0755 "$staged"
mv -f "$staged" "$install_dir/relai"
staged=""

echo "relai install: installed $install_dir/relai"
case ":${PATH:-}:" in
  *":$install_dir:"*) ;;
  *) echo "relai install: add $install_dir to your PATH to run relai" ;;
esac
