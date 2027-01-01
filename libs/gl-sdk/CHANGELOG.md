# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

## [0.5.2] - 2026-12-24

### Added

- `SignerConfig`, `StateSignatureMode`, and `Config.with_signer_config()` to configure state verification and persistent migration storage for all signers started by `NodeBuilder`.
- `Signer.new_with_config()` and `Signer.new_from_seed_with_config()` for standalone signers. Authentication preserves the configuration; existing constructors continue to use Hard by default.

### Fixed

- `Node.lnurl_withdraw` returns `ErrorStatus` with the service's reason when the service refuses the withdrawal, instead of `Ok`.

## [0.5.1] - 2026-11-18

### Changed

- Updated `gl-client` to 0.8.0, which brings VLS 1.0.0-rc.1, the signer's per-payment and on-chain fee budgets, and `lightning-invoice` 0.34.
- `Node.send` and `Node.lnurl_pay` set CLN's `maxfee` to the larger of 1,000 sat and 0.5% of the payment principal, matching the signer's default routing policy for fixed and amountless invoices.
- iOS (Kotlin and Swift): a Rust panic in the SDK reaches the app as an exception instead of aborting it, as it already does on Android. The Android and iOS libraries unwind on panic, unlike the workspace's release profile.

### Security

- JVM (Kotlin): the native library bundled in the `glsdk-jvm` artifact is loaded by its absolute path. JNA looked the library up by name first, so a library with the same name in the working directory (macOS, Windows), on `PATH` (Windows) or in `LD_LIBRARY_PATH` was loaded instead and received every call into the SDK, the mnemonic included.

### Fixed

- JVM (Kotlin): the `glsdk-jvm` artifact bundles the native library for macOS, Linux (glibc 2.17 or later) and Windows (no Visual C++ Redistributable needed), each on x86_64 and arm64. It shipped without one, so loading the SDK failed with `UnsatisfiedLinkError`.
- Android: the native libraries are built in release mode. They were unoptimized debug builds with debug assertions, and the `arm64-v8a` `libglsdk.so` shrinks from 29.9 MB to 11.0 MB.

## [0.5.0] - 2026-10-12

### Added

- `Scheduler.lightning_available(node_id)` — asks whether the Lightning account backed by `node_id` may be surfaced to the user. Intended as a feature gate for applications that offer Lightning alongside other account types. Callable before `register()` and without credentials, since the decision has to be made before a node exists. The answer is monotonic: once the node is registered it is reported as available and stays that way, whatever the node's status or the provider's capacity. Before registration the answer is advisory; treat an error as "unknown" rather than as a negative answer. Greenlight currently reports every unregistered account as unavailable while the backing Lightning Service Provider integration is being built.

### Changed

- Updated gl-client dependency to `0.7.0`, adding CLN `v26.06` signer support and channel splices.

### Fixed

- Kotlin: `UniFFI API checksum mismatch` on 32-bit ARM Android once the app is AOT-compiled. The bindings are generated with a gobley build that reads `u8`/`u16` return values correctly ([gobley#252](https://github.com/gobley/gobley/issues/252)).

## [0.4.0] - 2026-05-21

### Added

- `prepare_onchain_send()` to preview on-chain send fee, recipient amount, and UTXO selection without broadcasting
- `onchain_balance_state()` to classify wallet balance into UI-ready states (Available, ReserveOnly, PendingConfirmation, Immature, Unavailable)
- `onchain_fee_rates()` to retrieve fee rate buckets (next-block through 1-day) from the node
- New types: `PreparedOnchainSend`, `Outpoint`, `OnchainFeeRates`, `OnchainBalanceState`
- C++ bindings support via UniFFI with build tasks for generating headers and shared library
- `parse_input()` — synchronous, offline classification of user input. Recognises BOLT11 invoices, node IDs, LNURL bech32 strings (decoded to their underlying URL), and Lightning Addresses (returned as the unparsed `user@host` form). LNURL inputs are classified but not fetched; the cost contract is "no HTTP, no I/O."
- `resolve_input()` — network-touching classification that resolves LNURL/Lightning Address inputs via HTTP, returning typed pay or withdraw request data. BOLT11 invoices and node IDs pass through without I/O.
- `ParsedInput` enum (offline result): `Bolt11`, `NodeId`, `LnUrl { url }`, `LnUrlAddress { address }`
- `ResolvedInput` enum (resolved result): `Bolt11`, `NodeId`, `LnUrlPay { data }`, `LnUrlWithdraw { data }`
- Builder-style `Node` creation with signerless mode as default
- `NodeState` snapshot with hex identifiers
- `LogListener` for foreign-binding log capture
- `generate_diagnostic_data()` for support dumps
- `Node::get_info()` method for retrieving node identity and status
- `Node::list_peers()` method for listing connected peers
- `Node::list_peer_channels()` method for detailed channel information
- `Node::list_funds()` method for on-chain and channel fund balances
- `Node::stream_node_events()` for real-time event streaming (invoice payments, etc.)
- `Node::list_invoices()`, `Node::list_pays()`, and `Node::list_payments(request)` for payment history with request-based filtering
- `DeveloperCert` type and `Scheduler::with_developer_cert()` builder for runtime certificate injection
- `Signer::new_from_seed()` constructor as an alternative to raw secret bytes
- Top-level `register()`, `recover()`, `connect()`, and `register_or_recover()` convenience functions for simplified onboarding
- `Config` type for SDK configuration (network, developer cert)
- `opening_fee_msat` field to `ReceiveResponse` reporting LSP JIT channel fees
- Many new exported types: `GetInfoResponse`, `ListPeersResponse`, `ListPeerChannelsResponse`, `ListFundsResponse`, `ListInvoicesResponse`, `ListPaysResponse`, `ListPaymentsRequest`, `Invoice`, `InvoiceStatus`, `Pay`, `Payment`, `PaymentType`, `PaymentTypeFilter`, `PaymentStatus`, `ListIndex`, `Peer`, `PeerChannel`, `FundChannel`, `FundOutput`, `NodeEvent`, `NodeEventStream`, `InvoicePaidEvent`, `ChannelState`, `OutputStatus`

### Changed

- `onchain_send()` now accepts optional `sat_per_vbyte` and `utxos` parameters for fee-rate control and UTXO pinning
- Error variants now carry stable numeric `code`, human-readable `message`, and structured `values` map for i18n interpolation — replaces tuple-style error variants
- `resolve_input()` is now **synchronous** — the entire public SDK API exposed through UniFFI is blocking, with async work handled internally on a shared Tokio runtime
- Removed the `cpp-bindings` Cargo feature flag — a single build of the shared library now works for all language bindings (Python, Kotlin, Swift, Ruby, C++) without conditional compilation
- Response types migrated from `uniffi::Object` to `uniffi::Record` so struct fields are directly accessible from bindings
- Made `Credentials::load()`, `Credentials::save()`, `Node::receive()`, `Node::send()`, `Node::onchain_send()`, `Node::onchain_receive()`, `Signer::new()`, `Signer::authenticate()`, `Signer::start()`, `Signer::node_id()` public

### Removed

- `Node::resolve_lnurl()` and the `ResolvedLnUrl` enum. Use `parse_input()` (offline) or `resolve_input()` (HTTP) to obtain `LnUrlPayRequestData` / `LnUrlWithdrawRequestData`, then call `Node::lnurl_pay()` / `Node::lnurl_withdraw()`.

### Fixed

- Hardened LNURL-pay against real-world services
- Excluded unpaid invoices from `list_payments`
- `list_payments` fixes for edge cases
- Fixed msat parsing in `onchain_send` `amount_or_all` parameter

## [0.1.1] - 2026-01-16

### Changed

- Updated gl-client dependency to support CLN v25.12 signer.

[0.5.2]: https://github.com/Blockstream/greenlight/compare/gl-sdk-v0.5.1...gl-sdk-v0.5.2
[0.5.1]: https://github.com/Blockstream/greenlight/compare/gl-sdk-v0.5.0...gl-sdk-v0.5.1
[0.5.0]: https://github.com/Blockstream/greenlight/compare/gl-sdk-v0.4.0...gl-sdk-v0.5.0
[0.4.0]: https://github.com/Blockstream/greenlight/compare/gl-sdk-v0.1.1...gl-sdk-v0.4.0
[0.1.1]: https://github.com/Blockstream/greenlight/releases/tag/gl-sdk-v0.1.1
