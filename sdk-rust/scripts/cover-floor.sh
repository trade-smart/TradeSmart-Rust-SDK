#!/bin/sh
# Coverage floor: runs the whole test suite under cargo-llvm-cov and fails when the line coverage of the workspace
# is below FLOOR (the measured line coverage rounded down to a whole percent; raise it when coverage rises, never
# lower it without a recorded decision).
#   docker compose run --rm dev sh scripts/cover-floor.sh
set -eu
cd "$(dirname "$0")/.."
FLOOR=92
# The floor measures the published crates. The live-order driver (`livedriver`, test tooling, never published) is left
# out, and so are the response tap and the engine's tapped send branch (compiled only with `--cfg
# tradesmart_livedriver`): scripts/livedriver-test.sh holds all three at every gate level. There is no floor for them.
cargo llvm-cov --workspace --exclude livetests --exclude livedriver --all-features --locked --fail-under-lines "$FLOOR"
echo "line coverage at or above ${FLOOR}%"
