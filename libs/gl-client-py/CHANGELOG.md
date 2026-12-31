# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

## [0.5.0] - 2026-12-24

### Added

- `state_signature_mode` and `device_storage_path` keyword arguments for `Signer`, allowing explicit one-time Soft migration.

### Changed

- **Breaking:** `Signer` defaults to Hard and requires a persistent `device_storage_path` in Hard and Soft modes.

## [0.4.1] - 2026-11-18

### Changed

- Updated `gl-client` to 0.8.0. The signer enforces per-payment routing-fee and on-chain fee budgets with their default limits, and uses VLS 1.0.0-rc.1.

## [0.4.0] - 2026-10-12

### Changed

- Signer version updated from `v25.12` to `v26.06` (VLS 0.14.0 / CLN v26.06.1)
- Remove the use of `decodepay`, deprecated in v24.11.

[0.5.0]: https://github.com/Blockstream/greenlight/releases/tag/gl-client-py-v0.5.0
[0.4.1]: https://github.com/Blockstream/greenlight/releases/tag/gl-client-py-v0.4.1
[0.4.0]: https://github.com/Blockstream/greenlight/commit/97db7225e15ec13e6a917552f3f489b41ca4424c
