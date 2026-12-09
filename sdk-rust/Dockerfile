# Development image for the TradeSmart Rust SDK: the official Rust image (Debian bookworm) plus the pinned analysis
# tools. compose.yaml mounts the repository over /repo at run time and keeps the cargo registry and the build
# folder in named volumes, so nothing is installed on the host and code changes need no rebuild.
#
# Each base image is pinned by exact tag and digest (the multi-platform index), so a re-push of the same tag never
# changes the toolchain unnoticed. The `msrv` stage (the floor, 1.85.0, the toolchain only) is the `msrv` service;
# the RUST build argument picks the toolchain of the `dev` stage (default 1.100.1: `deps`, `dev` and `live`).
ARG RUST=1.100.1

# rust:1.100.1-bookworm
FROM rust:1.100.1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS rust1.100.1
# rust:1.85.0-bookworm
FROM rust:1.85.0-bookworm@sha256:0ff31c9ffa641a62e48d543fb00b4960955ea375f40776f40f585b89e654cc5e AS rust1.85.0

# The floor: the toolchain only (the msrv service runs the tests with it).
FROM rust1.85.0 AS msrv
ENV CARGO_HOME=/cargo \
    CARGO_TARGET_DIR=/target
WORKDIR /repo/sdk-rust
CMD ["cargo", "test", "--workspace", "--locked"]

FROM rust${RUST} AS dev
# System packages: valgrind (allocation and leak checks), mingw-w64 (the Windows check build), musl-tools (the
# static build of the live-order driver, scripts/build-livedriver.sh: ring's C code), each pinned to the version the
# pinned base image's Debian release ships.
# apt reads one fixed point in time of the Debian archive (snapshot.debian.org), not the live bookworm index: the live
# index keeps only the newest version of a package, so a Debian point release that replaced one of these pins would
# make the build fail. The snapshot is the one the base image itself was built from (its debian.sources names it), so
# the pins and the base image's own packages agree. Moving it (or a pin) is a deliberate change in its own commit,
# after checking the pinned versions exist at the new date. Check-Valid-Until is off because a snapshot's Release
# file is past its validity date by design (apt still verifies every signature).
ARG DEBIAN_SNAPSHOT=20261123T000000Z
ARG VALGRIND_VERSION=1:3.19.0-1
ARG MINGW_W64_VERSION=10.0.0-3
ARG MUSL_TOOLS_VERSION=1.2.3-1
RUN printf '%s\n' \
        'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}" \
        'Suites: bookworm bookworm-updates' \
        'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
        '' \
        'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}" \
        'Suites: bookworm-security' \
        'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
        >/etc/apt/sources.list.d/debian.sources \
    && apt-get -o Acquire::Check-Valid-Until=false update \
    && apt-get install -y --no-install-recommends valgrind=${VALGRIND_VERSION} mingw-w64=${MINGW_W64_VERSION} \
       musl-tools=${MUSL_TOOLS_VERSION} \
    && rm -rf /var/lib/apt/lists/*
# Targets and components of the stable toolchain, and the pinned nightly that `cargo public-api` needs (it reads
# rustdoc JSON); the nightly is used for that check only (scripts/api-check.sh).
RUN rustup component add llvm-tools clippy rustfmt \
    && rustup target add x86_64-pc-windows-gnu x86_64-unknown-linux-musl \
    && rustup toolchain install nightly-2026-12-01 --profile minimal
# The pinned tools go to /usr/local/bin in their own layer, built with the image's default CARGO_HOME (removed
# afterwards), before CARGO_HOME points at the volume path: the volume mounted over /cargo at run time never hides them.
#   cargo-hack 0.6.47            every feature alone compiles
#   cargo-llvm-cov 0.9.4         coverage
#   cargo-deny 0.22.3            advisories, licences, bans, sources (needs network: `deps`)
#   cargo-public-api 0.53.0      the public API pin (with the nightly above)
#   cargo-semver-checks 0.52.0   the release gate from the second release on
RUN cargo install --locked --root /usr/local \
        cargo-hack@0.6.47 cargo-llvm-cov@0.9.4 cargo-deny@0.22.3 cargo-public-api@0.53.0 cargo-semver-checks@0.52.0 \
    && rm -rf /usr/local/cargo/registry /usr/local/cargo/git
# The instruction-count benchmark runner (scripts/bench-check.sh), its own layer so the tools above stay cached; its
# version must equal the `gungraun` dev-dependency's.
#   gungraun-runner 0.20.1       runs the benches under Valgrind's callgrind
RUN cargo install --locked --root /usr/local gungraun-runner@0.20.1 \
    && rm -rf /usr/local/cargo/registry /usr/local/cargo/git
# The services run as root on a checkout mounted at /repo that another user may own; git refuses such a repository.
RUN git config --system --add safe.directory /repo
ENV CARGO_HOME=/cargo \
    CARGO_TARGET_DIR=/target
# Tests read shared vectors from ../specifications, so the workspace lives one level below /repo.
WORKDIR /repo/sdk-rust
CMD ["cargo", "test", "--workspace", "--locked"]

