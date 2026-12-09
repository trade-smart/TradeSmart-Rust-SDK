#!/bin/sh
# The live-order driver's gate, at every gate level: the build with its response tap (`--cfg tradesmart_livedriver`),
# in a build folder of its own. Clippy on the library and the driver; the library's whole unit suite in that build (the
# tap's own tests, and every client test through the engine's tapped send path); the driver's tests (the protocol
# loop against offline brokers, the value encoding, the masking, the environment plan).
#   docker compose run --rm dev sh scripts/livedriver-test.sh
# A plain `cargo test -p livedriver --locked` (also part of the workspace run) builds the driver without the tap: it
# runs every test that needs no tap, and the driver then refuses to start. The coverage floor measures the published
# crates only; the driver, the tap and the engine's tapped branch are held by this script.
set -eu
cd "$(dirname "$0")/.."
export RUSTFLAGS="--cfg tradesmart_livedriver"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}/livedriver-test"
cargo clippy --locked -p tradesmart -p livedriver --all-targets --features tradesmart/testing,livedriver/offline \
    -- -D warnings
cargo test --locked -p tradesmart --features testing --lib
cargo test --locked -p livedriver --features offline
