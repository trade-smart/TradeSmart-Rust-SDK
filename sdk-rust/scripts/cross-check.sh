#!/bin/sh
# Windows build check: the library and its tests compile for x86_64-pc-windows-gnu (mingw-w64 is in the image), and
# clippy lints that build with the gate's lints. The Linux clippy line never compiles the `#[cfg(windows)]` code (the
# access-list and console calls), so this is the only lint of it before a native Windows run.
set -eu
cd "$(dirname "$0")/.."
cargo check --workspace --all-features --all-targets --locked --target x86_64-pc-windows-gnu
cargo clippy --workspace --all-targets --all-features --locked --target x86_64-pc-windows-gnu -- -D warnings
