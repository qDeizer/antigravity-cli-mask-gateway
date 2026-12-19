#!/bin/sh
# Cross-build a static Linux aarch64 (musl) binary from macOS (or build natively on Linux).
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add aarch64-unknown-linux-musl >/dev/null
if [ "$(uname -s)" = "Darwin" ]; then
  rustup component add llvm-tools >/dev/null
  AR_aarch64_unknown_linux_musl="$(ls -d "$(rustc --print sysroot)"/lib/rustlib/*/bin | head -1)/llvm-ar"
  export AR_aarch64_unknown_linux_musl
fi
cargo build --release --target aarch64-unknown-linux-musl
file target/aarch64-unknown-linux-musl/release/agy-gateway 2>/dev/null || true
