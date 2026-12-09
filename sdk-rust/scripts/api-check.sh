#!/bin/sh
# Public API pin: renders the API of `tradesmart` (all features) and diffs it with api/tradesmart.txt.
#   sh scripts/api-check.sh           # fails on any difference
#   sh scripts/api-check.sh --update  # rewrites api/tradesmart.txt after an intended change
# The nightly build behind `cargo public-api` must not change Cargo.lock: it fails if it did (as `--locked` would).
set -eu
cd "$(dirname "$0")/.."
NIGHTLY="${TRADESMART_NIGHTLY:-nightly-2026-12-01}"
out="$(mktemp)"
lock="$(mktemp)"
trap 'rm -f "$out" "$lock"' EXIT
cp Cargo.lock "$lock"
# Rendered without any compiler flag from the environment: the live-order driver's `--cfg tradesmart_livedriver` (its
# response tap) never reaches the API file.
env -u RUSTFLAGS -u RUSTDOCFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_ENCODED_RUSTDOCFLAGS \
    cargo "+$NIGHTLY" public-api -p tradesmart --all-features --simplified >"$out"
if grep -q -e livedriver -e tap_responses -e WireTap "$out"; then
    echo "the rendered public API shows the live-order driver's tap" >&2
    exit 1
fi
if ! cmp -s Cargo.lock "$lock"; then
    cp "$lock" Cargo.lock
    echo "cargo public-api changed Cargo.lock (restored); run it with an up-to-date lock file" >&2
    exit 1
fi
if [ "${1:-}" = "--update" ]; then
    mkdir -p api
    cp "$out" api/tradesmart.txt
    echo "api/tradesmart.txt updated"
    exit 0
fi
diff -u api/tradesmart.txt "$out"
echo "public API unchanged"
