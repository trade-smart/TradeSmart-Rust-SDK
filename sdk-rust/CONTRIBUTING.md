# Contributing

Thank you for helping. Everything runs in Docker from `sdk-rust/`; never install Rust or tools on your machine.

```sh
docker compose build
docker compose run --rm deps                          # fills the crate registry (the only service with a network)
docker compose run --rm dev sh -c "cargo fmt --all --check && cargo clippy --workspace --all-targets --all-features --locked -- -D warnings && cargo hack --workspace --each-feature check --locked"
docker compose run --rm dev cargo clippy --workspace --all-targets --no-default-features --locked -- -D warnings   # the same lints with no feature on
docker compose run --rm dev cargo test --workspace --exclude livetests --all-features --locked
docker compose run --rm dev cargo test -p tradesmart --doc --locked   # the crate's own doctests, the package alone
docker compose run --rm dev cargo check -p livetests --locked          # the live suite compiles; it never runs here
docker compose run --rm dev cargo test -p livetests --locked --test helpers   # the live suite's offline helper tests
docker compose run --rm dev sh -c 'RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked'
docker compose run --rm dev sh -c 'RUSTDOCFLAGS="--cfg docsrs -D warnings" cargo +nightly-2026-12-01 doc -p tradesmart --all-features --no-deps --locked'   # the docs as docs.rs builds them
docker compose run --rm dev sh scripts/cross-check.sh   # Windows check build and clippy for the Windows target
docker compose run --rm dev sh scripts/api-check.sh     # the public API against api/tradesmart.txt (--update rewrites it)
docker compose run --rm dev sh scripts/package-check.sh   # what crates.io would receive: both .crate files built, verified and checked
docker compose run --rm deps sh scripts/package-check.sh --release   # release gate: also the release check and cargo publish --dry-run (network)
docker compose run --rm dev sh scripts/releasecheck.sh 2.3.0   # release gate: version numbers agree, CHANGELOG dated, no "unreleased"
docker compose run --rm dev sh scripts/bench-check.sh   # instruction-count benchmarks, within 5 % of the baseline
docker compose run --rm dev sh scripts/cover-floor.sh   # line coverage floor (the published crates)
docker compose run --rm msrv cargo test --workspace --exclude livetests --locked   # Rust 1.85
docker compose run --rm msrv cargo check -p tradesmart --no-default-features --locked
docker compose run --rm deps cargo deny check                 # advisories, licences, bans, sources (needs network)
docker compose run --rm dev cargo build -p examples --bins --locked   # the examples
docker compose run --rm dev cargo run -p tradesmart-cli --locked -- token-path   # the login command builds and runs
docker compose run --rm dev cargo test -p livedriver --locked   # the live-order driver, built without its response tap
docker compose run --rm dev sh scripts/livedriver-test.sh       # every gate level: the tap build's lints, the library's unit tests and the driver's tests
docker compose run --rm dev sh scripts/build-livedriver.sh      # the driver's static binaries in bin/ (see below)
```

**The live-order driver** (`livedriver`, never published, not a default member) is the program the shared live-order
test harness starts to place the matrix's orders with this SDK, one JSON line per call on its stdin and stdout. Its one
seam into the library, a response tap that only observes, exists only in a build with the compiler flag
`--cfg tradesmart_livedriver` (set through `RUSTFLAGS` by the two scripts above; it is not a Cargo feature, so no
dependent crate can switch it on, and the public API file is rendered without it). Without the flag the crate still
compiles (the workspace lines above build it), its tests that need no tap run, and the driver refuses to start.
`scripts/build-livedriver.sh` builds two static binaries (`x86_64-unknown-linux-musl`; the `dev` image has the target
and `musl-tools`) in a build folder of their own and copies them to `bin/` (git-ignored), since the build folder lives
in a Docker volume the harness's image does not mount: `bin/livedriver`, the driver, and `bin/livedriver-offline`, a
test-only program that runs the same protocol loop on an offline broker for the harness's offline checks. Rebuild
after every change to a `*.rs` file, a `Cargo.toml` or `Cargo.lock`: the harness refuses an older binary. The driver
refuses to start, with one line on stderr and exit status 2, unless the harness gave it its run nonce and both order
opt-ins; never set those yourself (the driver's tests check the refusal offline). Its tests run against offline brokers
on loopback only. Outside production it builds its client from the selected environment's own token file through a
second function of the same seam (`from_env_with_token_file`), so it never changes its own environment.

`scripts/livedriver-test.sh` belongs to every gate level (each change, before a merge, before a release): it is the
only run of the tap build. The coverage floor (`scripts/cover-floor.sh`) measures the published crates; the driver, the
tap and the engine's tapped send branch are held by `scripts/livedriver-test.sh` instead, with no floor of their own.

The live suite (`livetests`) runs only through `docker compose run --rm -e TRADESMART_LIVE_TESTS=1 live`, the one
test service with a network and the credentials; the gates run only its offline helper tests (`--test helpers`).

The login command (`tradesmart-cli`, the library's feature `cli`) is tested offline by the test line above: its own
tests use an isolated temporary folder, a loopback server for the token exchange and synthetic keys only. A real login
from Docker uses the `login` service (`docker compose run --rm --service-ports login --client-id <ID>`), which publishes
port 8080 on the host's loopback only and saves the login in the volume shared with the other SDKs' Docker setups;
no gate runs it.

The lint levels are in `Cargo.toml` (`[workspace.lints]`); `clippy.toml` names the guard types never held across an
`.await` (`await-holding-invalid-types`), such as the offline broker's state lock.

There is no `rust-toolchain.toml`: the toolchains are pinned by the image digests in the `Dockerfile` (the newest stable,
the 1.85 floor and the nightly used for the API pin and the docs.rs build), and every command runs in those images. The
image's system packages (valgrind, mingw-w64, musl-tools) are pinned too and installed from one fixed date of
`snapshot.debian.org` (`DEBIAN_SNAPSHOT` in the `Dockerfile`), so a Debian point release never breaks the image build.
To move the date or a pin, change it in its own commit and rebuild with `docker compose build`.

**Gates.** Three levels; quote the last lines of each command when you report a change.

- **Every change:** the tests covering it, then the format, clippy (all features) and `cargo hack` line, clippy with
  no default features, the test line, the doctest line, the live suite's check and helper tests, the rustdoc line,
  `cross-check.sh`, `api-check.sh`, `cover-floor.sh` (on a fresh build volume; the floor is never lowered),
  `bench-check.sh`, `cargo test -p livedriver` and `livedriver-test.sh`.
- **Before a merge:** add the two `msrv` lines, `docker compose run --rm deps cargo deny check`, the examples build,
  the `token-path` run, the docs.rs line and `package-check.sh`.
- **Before a release:** add `releasecheck.sh <version>` and `package-check.sh --release` (in `deps`: it needs the
  crates.io index for `cargo publish --dry-run`, and a git checkout whose changes are all committed, since cargo then
  refuses a dirty tree and records where the package came from). Both must pass on the exact commit that is tagged.

**The release text.** Until a release, the top `CHANGELOG.md` heading is `## [X.Y.Z] — unreleased` and the crate README
says "(unreleased)". The release commit dates the heading (`## [X.Y.Z] — YYYY-MM-DD`) and removes every "unreleased"
from the READMEs and the guide; `releasecheck.sh` refuses the release until it has, until that heading is the only one
for the version and the first versioned heading (an `## [Unreleased]` section may sit above it), and until the
workspace version, `tradesmart::VERSION`, the login command's requirement on the library and both `Cargo.lock` entries
name the version. `package-check.sh` checks each `.crate`'s real contents against `scripts/package-rules.sh`: a file of
a new kind (not Rust source, not one of the top-level files) or a new binary target (`src/bin/`) is refused until it is
added there on purpose, and the packed manifest may keep no path dependency. A crates.io
version can never be changed or re-uploaded, so these checks run before the tag.

Rules:

- Test first: a failing test, then the code. Every behaviour change has a test.
- Mocks and loopback by default. Live tests are opt-in and read-only. Never place a real order from a test.
- Never log or print a token, key, checksum or code. Fixtures use synthetic values only.
- Documentation is compiled: Rust blocks in `tradesmart/README.md` and `docs/guide/` are doctests; `ignore` is not allowed.
  Examples that change state are marked for a test account and are a dry run unless `--place` is passed.
- Generated files (`*_gen.rs`) are never edited by hand; run the generator.
- No other broker's name anywhere, and no internal paths in public files.
