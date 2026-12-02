# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Added

- `ExternalBitcoinD` and `BITCOIND_EXTERNAL=1`: run the test harness against an already running bitcoind on regtest, signet, testnet or testnet4. GL nodes follow pyln's `TEST_NETWORK` instead of always using regtest.
- `GL_ADVERTISE_HOST`, `GL_BIND_HOST` and `GL_SCHEDULER_PORT` (`gltestserver run --advertise-host`, `--bind-host`, `--scheduler-port`): serve the scheduler and the nodes to clients on other hosts. They set the URIs handed out, the interface the nodes listen on, a fixed scheduler port, and the certificate SANs. Unset, everything stays on `localhost`.
- `Scheduler.node_started_hooks`: callables run on every node the scheduler starts, before its URI is returned to the client.
- `GL_PEERS` (`gltestserver run --peers`): comma-separated `<node_id>@<host>:<port>` peers every new GL node connects to once its signer attaches, e.g. an LSP or a faucet node.

### Changed

- The mock scheduler answers lookups of unknown nodes with gRPC `NOT_FOUND`, like the real one, instead of a generic error. `Recover` for an unknown node fails this way before signing a certificate.

## [0.4.0] - 2026-10-12

### Added

- The mock scheduler answers `CheckLightningAvailability` like the real one: unregistered nodes are reported as unavailable, registered nodes always as available.

### Changed

- Updated gl-client dependency to support CLN `v26.06` signer.
- Remove the use of `decodepay`, deprecated in v24.11, always use `decode`
  instead.

## [0.3.1] - 2026-01-16

### Changed

- Updated gl-client dependency to support CLN v25.12 signer.

[0.4.0]: https://github.com/Blockstream/greenlight/releases/tag/gl-testing-v0.4.0
[0.3.1]: https://github.com/Blockstream/greenlight/releases/tag/gl-testing-v0.3.1

