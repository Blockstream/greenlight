# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

## [0.4.2] - 2026-12-24

### Changed

- Updated `gl-sdk` to 0.6.0.

## [0.4.1] - 2026-11-18

### Changed

- Updated `gl-sdk` to 0.5.1.

## [0.4.0] - 2026-10-12

### Changed

- Updated gl-sdk dependency to `0.5.0` (CLN `v26.06` signer, `Scheduler.lightning_available`)

## [0.3.0] - 2026-05-21

### Added

- Initial release with CLI wrapper for gl-sdk
- `glsdk` binary with subcommands for node management

### Changed

- Updated gl-sdk dependency (builder-style Node creation, LNURL support, diagnostic data, on-chain preview, error codes)
- Adapted `onchain_send` command for new optional `sat_per_vbyte` and `utxos` parameters

[0.4.2]: https://github.com/Blockstream/greenlight/releases/tag/gl-sdk-cli-v0.4.2
[0.4.1]: https://github.com/Blockstream/greenlight/releases/tag/gl-sdk-cli-v0.4.1
[0.4.0]: https://github.com/Blockstream/greenlight/releases/tag/gl-sdk-cli-v0.4.0
[0.3.0]: https://github.com/Blockstream/greenlight/releases/tag/gl-sdk-cli-v0.3.0
