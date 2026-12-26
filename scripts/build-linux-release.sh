#!/usr/bin/env bash
# Use the same static musl configuration for installation tests and tagged builds.
set -euo pipefail
triple=$1
shift
if (( $# == 0 )); then set -- --features voice; fi
sysroot=$(rustc --print sysroot)
export RUSTFLAGS="--remap-path-prefix=$PWD=/cataly --remap-path-prefix=$HOME/.cargo=/cargo --remap-path-prefix=$sysroot=/rustc"
# Rust builds a static PIE on x64. Its ARM64 musl target is already a static
# executable with no dynamic relocation table to compress.
if [[ $triple == x86_64-unknown-linux-musl ]]; then
  RUSTFLAGS+=" -C link-arg=-Wl,-z,pack-relative-relocs"
fi
cargo build --locked --release "$@" --target "$triple" \
  --config 'profile.release.incremental=false'
binary="${CARGO_TARGET_DIR:-target}/$triple/release/cataly"
case "$triple" in
  x86_64-unknown-linux-musl) readelf -d "$binary" | grep -F '(RELR)' ;;
  aarch64-unknown-linux-musl) file "$binary" | grep -F 'statically linked' ;;
  *) echo "unsupported Linux release target: $triple" >&2; exit 1 ;;
esac
