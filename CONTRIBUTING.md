# Contributing

Thanks for helping improve the TradeSmart SDK for Rust. The SDK is the Cargo workspace in
`sdk-rust/`; its contributing guide has the setup, test and style instructions:
[sdk-rust/CONTRIBUTING.md](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/sdk-rust/CONTRIBUTING.md).
Everything runs in Docker; never install Rust or cargo tools on your machine.

The behaviour contract, conformance vectors and test fixtures live at the root in
[`specifications/`](https://github.com/trade-smart/TradeSmart-Rust-SDK/tree/main/specifications).
SDKs for other languages use the same contract, so keep it free of language-specific code.

## Pull requests

- Keep changes focused and explain the reason for them.
- Add or update tests, and update the docs and the CHANGELOG.
- A change to the public API updates `sdk-rust/api/tradesmart.txt` (`sh scripts/api-check.sh --update`).
- Make sure the CI checks pass.
- No Developer Certificate of Origin sign-off is required.

## Never commit credentials

Do not commit tokens, secret keys, app keys, checksums, auth codes, or `.env` files. Tests and fixtures
must use synthetic values only. Report security issues privately as described in
[SECURITY.md](https://github.com/trade-smart/TradeSmart-Rust-SDK/blob/main/SECURITY.md).
