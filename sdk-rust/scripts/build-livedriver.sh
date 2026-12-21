#!/bin/sh
# Builds the live-order driver for the shared live-order harness: static binaries (x86_64-unknown-linux-musl, so the
# live-testing image needs no Rust toolchain) with the response tap (`--cfg tradesmart_livedriver`, set here through
# RUSTFLAGS: never a Cargo feature, never in a user's build), copied out of the build volume to
#   bin/livedriver           the driver (the harness starts a stored copy of it)
#   bin/livedriver-offline   TEST ONLY: the same protocol loop on an offline broker (the harness's offline checks)
# The harness never runs bin/ itself: its own build steps call this script and store the result under a fingerprint of
# this source (its driver store). By hand, in the `dev` service:
#   docker compose run --rm dev sh scripts/build-livedriver.sh
# The two binaries are built one at a time, so the driver never links the offline broker (its `offline` feature).
set -eu
cd "$(dirname "$0")/.."
TARGET=x86_64-unknown-linux-musl
# The cfg build has a build folder of its own, so it never invalidates the ordinary one.
OUT="${CARGO_TARGET_DIR:-/target}/livedriver"
export RUSTFLAGS="--cfg tradesmart_livedriver"
# ring's C code is compiled with musl's compiler wrapper (musl-tools).
export CC_x86_64_unknown_linux_musl=musl-gcc
cargo build --locked --release --target "$TARGET" --target-dir "$OUT" -p livedriver --bin livedriver
cargo build --locked --release --target "$TARGET" --target-dir "$OUT" -p livedriver --bin livedriver-offline \
    --features offline
mkdir -p bin
for name in livedriver livedriver-offline; do
    cp "$OUT/$TARGET/release/$name" "bin/$name.tmp"
    chmod 755 "bin/$name.tmp"
    mv -f "bin/$name.tmp" "bin/$name"
done
echo "built bin/livedriver and bin/livedriver-offline ($TARGET, static)"
