# Versioning and support

## Version numbers

The crate follows semantic versioning, and its major and minor numbers track the shared behaviour contract: version
2.4.0 implements "TradeSmart SDK behaviour 2.0 — full" with the sandbox switch (contract §6.8; the Python SDK has it from 2.5.0). `tradesmart::VERSION` is
the crate version, and the `User-Agent` is `tradesmart-rust/<version>`.

## Rust versions

The minimum supported Rust version is **1.85**. The tests run on 1.85 and the newest stable Rust on Linux; the public
repository's CI also runs them natively on Windows, macOS and Linux arm64. Raising the minimum is a minor version at
least, and is written in the changelog.

Your program does not build with the SDK's own `Cargo.lock`: Cargo picks the newest versions of the SDK's dependencies
that its version requirements allow. On Rust 1.85 or newer, a project on edition 2024 (resolver 3) prefers versions
that build with its `rust-version` (or, without one, with the Rust you run). A project on edition 2021 does not, so on
Rust 1.85 it can pick a dependency version that needs a newer Rust and fails to build; set `resolver = "3"` in its `Cargo.toml` (`[package]`, or `[workspace]` in a workspace), or build with
the environment variable `CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback`, then run `cargo update`.

The minimum stays at 1.85 on purpose. Some dependency advisories (in `zip`, `time` and `chrono`) have fixes that need
Rust 1.88 or newer. The repository's `cargo deny` configuration (`deny.toml`) records each one as not applicable, with
the reason: the SDK reads the script-master archive by index and never extracts it, the affected `time` version
comes only through a test-certificate dev-dependency that ships to nobody, and the `chrono` notice is an unmaintained
notice with no fixed version. The decision will be revisited when the minimum moves to 1.88.

## What the compatibility promise covers

Within a major version: the public names, signatures and behaviour documented here and on docs.rs. Structs and enums
that may grow (`ClientConfig`, the models, the open enums, the Greeks `Model`, `Error`) are `#[non_exhaustive]`, so adding a
field, a setting or a variant is not a breaking change; keep a `_` arm in your `match`. Not covered: the text of messages,
log lines (their targets and the order outcome words are), the `Debug` output, and anything under a `#[doc(hidden)]`
module.

## Deprecation

A name is marked `#[deprecated]` for at least one minor version before it is removed in the next major one.

## A published version never moves

A crates.io version is immutable. A broken release is fixed by a new patch version and a yank, never by re-tagging.
The two crates, `tradesmart` and the login command `tradesmart-cli`, are always released together with the same
version, and the changelog has one dated entry per release.
