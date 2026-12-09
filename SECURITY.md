# Security policy

## Reporting a vulnerability

Please report security problems privately. Do not open a public issue or pull request.

- Use GitHub private vulnerability reporting: open the **Security** tab of
  [trade-smart/TradeSmart-Rust-SDK](https://github.com/trade-smart/TradeSmart-Rust-SDK) and choose
  **Report a vulnerability**.
- Or email TradeSmart at `support@tradesmartonline.in`.

Never send credentials by any channel.

We will acknowledge your report, investigate, and coordinate a fix and disclosure with you.

## Supported versions

| Version | Supported |
| ------- | --------- |
| 2.x     | Yes       |

A crates.io version can never be changed. A broken release is fixed by a new patch version, and
the broken one is yanked (new projects no longer pick it; existing lock files keep working); a
release tag is never moved or deleted.

## Verifying a release

Each release is built and attested by this repository's release workflow
(`.github/workflows/rust-release.yml`) and published to crates.io either by that workflow or, for
a crate's first version (which crates.io requires to be published by hand), by a maintainer from
files checked byte for byte against the workflow's. The workflow attests the build provenance and
attaches the files to the GitHub Release: the two crate files (`tradesmart-<version>.crate`, the
library, and `tradesmart-cli-<version>.crate`, the login command), a CycloneDX SBOM of each crate
(`*.cdx.json`) and their SHA-256 list. Before it attests anything, the workflow checks that
crates.io serves either nothing or exactly these bytes for that version (their SHA-256 is the
`cksum` of the crates.io index entry); right before the upload (both crates together, or the one
left), that packing again gives exactly these bytes; and after the push, for each crate, that
crates.io serves exactly these bytes. Check a file with the [GitHub CLI](https://cli.github.com/);
`--signer-workflow` makes sure the release workflow itself attested it, not another workflow:

```sh
curl -sSfLo tradesmart-2.3.0.crate https://static.crates.io/crates/tradesmart/tradesmart-2.3.0.crate
gh attestation verify tradesmart-2.3.0.crate --repo trade-smart/TradeSmart-Rust-SDK --signer-workflow trade-smart/TradeSmart-Rust-SDK/.github/workflows/rust-release.yml
```

Cargo checks every downloaded crate against the same `cksum`, so a crate your build uses is the
attested one.

### How the release workflow is split

The jobs run in this order, each only after the ones before it pass:

1. `tag` checks the release text, and that the tag is the run's commit and the workspace version;
   `verify` and `verify-runners` run every test and check (Linux in Docker, Windows and macOS).
2. `build` packs both crates and writes their SBOMs. It holds no credential: it can read the
   repository and nothing else. It checks that packing again gives the same bytes, and passes the
   files on as a workflow artifact, with their SHA-256 list as a job output.
3. `publish` waits for a maintainer's approval. It is the only job that can request the GitHub
   OIDC token, which crates.io's official action (`rust-lang/crates-io-auth-action`, pinned by
   commit) exchanges for a short-lived publish token through Trusted Publishing (revoked when the
   job ends; no token is stored anywhere). It compiles nothing
   (`cargo publish --no-verify` runs no build script). In this order, it checks the artifact against
   the SHA-256 list; packs both crates again and compares them with the artifact, refusing any other
   bytes; reads the crates.io index, where a version already published is skipped only when its
   checksum equals the attested file's (otherwise the job fails); attests the files; and only then
   publishes what is missing, `tradesmart` before `tradesmart-cli`. `cargo publish` cannot upload a
   given file and packs again, so right before the upload the job packs exactly as it will (both
   crates together when both are missing, as `build` did; the one crate left alone after a partial
   publish) and uploads only when the bytes equal the attested files'. After the push, for each
   crate, crates.io must serve exactly those bytes.
4. `release` attaches the attested files to the GitHub Release. It is the only job that can write
   to the repository, and it builds nothing and runs no third-party action.

## Dependency advisories that do not apply

The minimum supported Rust version is 1.85. Some advisories have fixes that need Rust 1.88 or
newer, so `cargo audit` or `cargo deny` in your own project may report them against this SDK's
dependencies. Each was checked against what the SDK does; to record the same decision in your own
`deny.toml`, add the ids under `[advisories] ignore`:

| Advisory | Crate | Why it does not apply |
| --- | --- | --- |
| RUSTSEC-2026-0367 | zip 7.3.0 | `extract()` keeps SUID/SGID bits; the SDK never extracts |
| RUSTSEC-2026-0368 | zip 7.3.0 | Symbolic-link escape in `extract()`; the SDK never extracts |
| RUSTSEC-2026-0369 | zip 7.3.0 | Symbolic-link escape in `extract()`; the SDK never extracts |
| RUSTSEC-2026-0429 | zip 7.3.0 | Crash on a huge symbolic link in `extract()`; the SDK never extracts |
| RUSTSEC-2026-0545 | zip 7.3.0 | AES authentication not checked; the `aes` feature is not built |
| RUSTSEC-2026-0546 | zip 7.3.0 | Symbolic-link escape in `extract()`; the SDK never extracts |
| RUSTSEC-2026-0547 | zip 7.3.0 | The legacy decoders over-allocate; the `legacy-zip` feature is not built |
| RUSTSEC-2026-0548 | zip 7.3.0 | The stream reader trusts local headers; the SDK reads by central-directory index |
| RUSTSEC-2026-0009 | time 0.3.45 | Only in the SDK's own tests (a test-certificate dev-dependency); not in your build |
| RUSTSEC-2026-0543 | chrono | An "unmaintained" notice, not a vulnerability; chrono's types are part of the public API |

The SDK reads one member of TradeSmart's script-master archive by its central-directory index, with
a size cap, built with zip's `deflate` feature only. This list moves with the repository's
`sdk-rust/deny.toml`; it will shrink when the minimum Rust version moves to 1.88.

## What not to include

Never send real credentials in a report, issue, or log excerpt. This includes access tokens, secret
keys, app keys, checksums, auth codes, and passwords. Redact them and describe the problem with
synthetic values instead.

## If your App Key or Secret Key leaks

You can replace them yourself, straight away:

1. Remove the app on the API Dashboard (<https://web.tradesmartonline.in/api>).
2. Create a new one. It gets a new App ID (App Key) and Secret Key.
3. Update your environment variables; if `tradesmart login` saved the old keys, forget them with
   `tradesmart logout --forget-keys`.
4. Log in again.

Contact `support@tradesmartonline.in` if you need help. More on the API Dashboard:
[API access and login](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/docs/api-access.md).
