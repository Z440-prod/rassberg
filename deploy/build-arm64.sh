#!/bin/bash
# Cross-builds the Raspberry Pi 5 binary on an x86 Linux machine (zig supplies the ARM C toolchain).
set -euo pipefail
cd "$(dirname "$0")/.."
export CC_aarch64_unknown_linux_gnu="$HOME/.flash-toolchain/bin/zcc-aarch64"
export AR_aarch64_unknown_linux_gnu="${AR_aarch64_unknown_linux_gnu:-ar}"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$HOME/.flash-toolchain/bin/zcc-aarch64"
export RUSTFLAGS="-C target-cpu=cortex-a76"
cargo build --release --target aarch64-unknown-linux-gnu "$@"
ls -la target/aarch64-unknown-linux-gnu/release/rassberg
