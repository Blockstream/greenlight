use crate::credentials::{RuneProvider, TlsConfigProvider};
use crate::metrics::{savings_percent, signer_state_response_wire_bytes};
use crate::pairing;
use crate::pb::scheduler::{scheduler_client::SchedulerClient, NodeInfoRequest, UpgradeRequest};
use crate::pb::scheduler::{
    signer_request, signer_response, ApprovePairingRequest, ApprovePairingResponse, SignerResponse,
};
/// The core signer system. It runs in a dedicated thread or using the
/// caller thread, streaming incoming requests, verifying them,
/// signing if ok, and then shipping the response to the node.
use crate::pb::{node_client::NodeClient, Empty, HsmRequest, HsmRequestContext, HsmResponse};
use crate::pb::{PendingRequest, SignerStateEntry};
use crate::persist::PEER_PREFIX;
use crate::runes;
use crate::signer::resolve::Resolver;
use crate::tls::TlsConfig;
use crate::{node, node::Client};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose;
use base64::Engine;
use bytes::BufMut;
use http::uri::InvalidUri;
use lightning_signer::bitcoin::hashes::Hash;
use lightning_signer::bitcoin::secp256k1::{
    ecdsa::Signature as SecpSignature, Message as SecpMessage, PublicKey, Secp256k1, SecretKey,
};
use lightning_signer::bitcoin::Network;
use lightning_signer::lightning::types::payment::PaymentHash;
use lightning_signer::node::{Node, NodeServices};
use lightning_signer::policy::filter::FilterRule;
use lightning_signer::util::crypto_utils;
use log::{debug, error, info, trace, warn};
use ring::digest::{digest, SHA256};
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
use runeauth::{Condition, Restriction, Rune, RuneError};
use std::convert::{TryFrom, TryInto};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio::time::{sleep, Duration};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Endpoint, Uri};
use tonic::{Code, Request};
#[cfg(any(feature = "experimental-splicing", test))]
use vls_protocol::msgs::SignSpliceTx;
use vls_protocol::msgs::{DeBolt, HsmdInitReplyV4, SerBolt};
use vls_protocol::serde_bolt::Octets;
use vls_protocol_signer::approver::{Approve, MemoApprover, NegativeApprover};
use vls_protocol_signer::handler;
use vls_protocol_signer::handler::Handler;

mod approver;
mod auth;
mod device_state;
pub use device_state::DeviceStorage;
#[cfg(feature = "file-storage")]
pub use device_state::FileDeviceStorage;
#[cfg(feature = "backup")]
mod backup;
#[cfg(feature = "backup")]
pub use backup::{
    CLNBackup, CLNBackupChannel, CLNBackupOptions, PeerEntry, RecoverableBasepoints,
    RecoverableChannel, RecoverableChannelOpener, RecoverableFundingOutpoint,
    RecoverchannelRequest, RecoverchannelSkippedChannel, SignerBackupConfig, SignerBackupSnapshot,
    SignerBackupStrategy,
};
mod fee_budget;
mod routing_policy;
pub use fee_budget::FeeBudgetLimits;
pub mod model;
mod report;
#[cfg(test)]
mod request_context_tests;
mod resolve;
mod splice_policy;
mod watermark;
use watermark::WatermarkRuntime;

const VERSION: &str = "v26.06";
const GITHASH: &str = env!("GIT_HASH");
const RUNE_VERSION: &str = "gl0";
const RUNE_AUTHCODE_LEN: usize = 32;
// This is the same derivation key that is used by core lightning itself.
const RUNE_DERIVATION_SECRET: &str = "gl-commando";
const STATE_DERIVATION_SECRET: &str = "greenlight/state-signing/v1";
const STATE_SIGNING_DOMAIN: &[u8] = b"greenlight/state-signing/v1\0";
const STATE_SIGNATURE_OVERRIDE_ACK: &str = "I_ACCEPT_OPERATOR_ASSISTED_STATE_OVERRIDE";
const COMPACT_SIGNATURE_LEN: usize = 64;
#[cfg(any(feature = "experimental-splicing", test))]
const SIGN_SPLICE_TX_CAPABILITY: u32 = SignSpliceTx::TYPE as u32;

#[cfg(feature = "experimental-splicing")]
fn advertise_experimental_splicing(mut init: HsmdInitReplyV4) -> HsmdInitReplyV4 {
    // TODO: Remove this shim once VLS advertises SignSpliceTx itself.
    if !init.hsm_capabilities.0.contains(&SIGN_SPLICE_TX_CAPABILITY) {
        warn!("Advertising SignSpliceTx while VLS splice support remains fail-closed");
        init.hsm_capabilities.0.push(SIGN_SPLICE_TX_CAPABILITY);
    }
    init
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateSignatureMode {
    /// Disable signature verification (development and tests only).
    Off,
    /// Migrate one successfully processed state snapshot, then switch to Hard.
    /// Requires persistent device state storage in [`SignerConfig`].
    Soft,
    /// Reject incoming state with missing or invalid signatures (the default).
    Hard,
}

impl Default for StateSignatureMode {
    fn default() -> Self {
        Self::Hard
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateSignatureOverrideConfig {
    pub ack: String,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SignerConfig {
    pub state_signature_mode: StateSignatureMode,
    pub state_signature_override: Option<StateSignatureOverrideConfig>,
    pub fee_budget_limits: FeeBudgetLimits,
    /// Persistent device-local metadata storage, required in Hard and Soft modes.
    pub device_storage: Option<Arc<dyn DeviceStorage>>,
    #[cfg(feature = "backup")]
    pub backup: Option<SignerBackupConfig>,
}

#[derive(Debug, Default)]
struct OverrideSignatureUsage {
    missing_keys: Vec<String>,
    invalid_keys: Vec<String>,
}

impl OverrideSignatureUsage {
    fn is_used(&self) -> bool {
        !self.missing_keys.is_empty() || !self.invalid_keys.is_empty()
    }
}

struct SoftMigration {
    store: Arc<dyn DeviceStorage>,
    key: String,
}

#[derive(Clone)]
pub struct Signer {
    secret: [u8; 32],
    state_signing_secret: SecretKey,
    state_signing_pubkey: PublicKey,
    state_signature_mode: StateSignatureMode,
    soft_migration: Arc<Mutex<Option<SoftMigration>>>,
    watermark: Arc<Mutex<Option<WatermarkRuntime>>>,
    state_signature_override_enabled: bool,
    state_signature_override_note: Option<String>,
    fee_budget_limits: FeeBudgetLimits,
    master_rune: Rune,
    services: NodeServices,
    tls: TlsConfig,
    id: Vec<u8>,

    /// Cached version of the init response
    init: Vec<u8>,

    network: Network,
    state: Arc<Mutex<crate::persist::State>>,
    // Cloned signers share the same persister. Serialize merge, validation and
    // persistence so two requests cannot spend the same remaining allowance.
    request_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "backup")]
    backup_runtime: Arc<Mutex<backup::BackupRuntime>>,
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("could not connect to scheduler: ")]
    SchedulerConnection(),

    #[error("scheduler returned an error: {0}")]
    Scheduler(tonic::Status),

    #[error("could not connect to node: {0}")]
    NodeConnection(#[from] tonic::transport::Error),

    #[error("connection to node lost: {0}")]
    NodeDisconnect(#[from] tonic::Status),

    #[error("authentication error: {0}")]
    Auth(crate::Error),

    #[error("scheduler returned faulty URI: {0}")]
    InvalidUri(#[from] InvalidUri),

    #[error("resolver error: request {0:?}, context: {1:?}")]
    Resolver(Vec<u8>, Vec<crate::signer::model::Request>),

    #[error("splice policy rejected {operation}: {violation}")]
    SplicePolicy {
        operation: String,
        violation: String,
    },

    #[error("splice request {operation} requires unavailable VLS proof: {required_proof}")]
    VlsSpliceUnavailable {
        operation: String,
        required_proof: String,
    },

    #[error("hard fee budget rejected request: {0}")]
    FeeBudget(#[source] anyhow::Error),

    #[error("{0:#}")]
    WatermarkStorage(#[source] anyhow::Error),

    #[error("{0:#}")]
    WatermarkViolation(#[source] anyhow::Error),

    #[error("preapproval declined: {cause}")]
    PreapprovalDeclined {
        #[source]
        cause: Box<Error>,
        reply: Vec<u8>,
    },

    #[error("error asking node to be upgraded: {0}")]
    Upgrade(tonic::Status),

    #[error("protocol error: {0}")]
    Protocol(#[from] vls_protocol::Error),

    #[error("other: {0}")]
    Other(anyhow::Error),

    #[error("could not approve pairing request: {0}")]
    ApprovePairingRequestError(String),
}

impl Error {
    fn is_fatal_watermark_error(&self) -> bool {
        matches!(
            self,
            Self::WatermarkStorage(_) | Self::WatermarkViolation(_)
        )
    }
}

impl Signer {
    pub fn new<T>(
        secret: Vec<u8>,
        network: Network,
        creds: T,
        device_storage: Arc<dyn DeviceStorage>,
    ) -> Result<Signer, anyhow::Error>
    where
        T: TlsConfigProvider,
    {
        Self::new_with_config(
            secret,
            network,
            creds,
            SignerConfig {
                device_storage: Some(device_storage),
                ..Default::default()
            },
        )
    }

    pub fn new_with_config<T>(
        secret: Vec<u8>,
        network: Network,
        creds: T,
        config: SignerConfig,
    ) -> Result<Signer, anyhow::Error>
    where
        T: TlsConfigProvider,
    {
        use lightning_signer::policy::filter::PolicyFilter;
        use lightning_signer::signer::ClockStartingTimeFactory;
        use lightning_signer::util::clock::StandardClock;

        info!("Initializing signer for {VERSION} ({GITHASH}) (VLS)");
        let state_signature_mode = config.state_signature_mode;
        let device_storage = match (state_signature_mode, config.device_storage) {
            (StateSignatureMode::Off, _) => None,
            (_, Some(store)) => Some(store),
            (_, None) => {
                return Err(anyhow!(
                    "{state_signature_mode:?} mode requires persistent device storage"
                ))
            }
        };
        #[cfg(feature = "backup")]
        let backup_config = {
            if let Some(backup) = &config.backup {
                backup.validate()?;
            }
            config.backup.clone()
        };

        let (state_signature_override_enabled, state_signature_override_note) =
            match config.state_signature_override {
                Some(override_config) => {
                    if state_signature_mode == StateSignatureMode::Off {
                        return Err(anyhow!(
                            "state signature override is incompatible with state signature mode off"
                        ));
                    }

                    if override_config.ack != STATE_SIGNATURE_OVERRIDE_ACK {
                        return Err(anyhow!(
                            "invalid state signature override ack, expected {}",
                            STATE_SIGNATURE_OVERRIDE_ACK
                        ));
                    }

                    let note = override_config
                        .note
                        .and_then(|n| {
                            let trimmed = n.trim().to_string();
                            if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed)
                            }
                        });
                    (true, note)
                }
                None => (false, None),
            };
        let mut sec: [u8; 32] = [0; 32];
        sec.copy_from_slice(&secret[0..32]);

        // The persister takes care of persisting metadata across
        // restarts
        let persister = Arc::new(crate::persist::MemoryPersister::new());
        let mut policy =
            lightning_signer::policy::simple_validator::make_default_simple_policy(network);

        // The default floor of 253 sat/kw (~1 sat/vB) is meant for stacks
        // where the signer builds its own sweeps. In Greenlight all sweep
        // transactions, including justice sweeps, are built by CLN, which
        // applies its own backend-derived feerate floor and worth-it checks
        // before requesting the signature. During quiet-fee periods CLN's
        // estimates fall below 253 sat/kw, and the signer then hard-fails
        // `SIGN_PENALTY_TO_US` with 'feerate below minimum', stranding the
        // sweep. Keep a sanity floor that still rejects zero-fee or absurdly
        // low txs but never contradicts CLN's own fee policy.
        policy.min_feerate_per_kw = 75;

        // Preserve the existing 600 sat/vB ceiling for sweeps and withdrawals,
        // including penalty transactions during fee spikes. Commitment and
        // mutual-close fees have separate absolute caps in the handler.
        policy.max_feerate_per_kw = 150_000;

        // Static feerate limits cannot follow chain fee spikes (#538), and
        // the percentage limit has no small-payment fee exemption. Keep these
        // as diagnostics. VLS enforces the routing balance and absolute routing
        // allowance; the handler independently caps on-chain transaction fees.
        policy.filter = PolicyFilter {
            rules: vec![
                // TODO: Remove once we have fully switched over to zero-fee anchors
                FilterRule::new_warn("policy-channel-safe-type-anchors"),
                FilterRule::new_warn("policy-commitment-fee-range"),
                FilterRule::new_warn("policy-mutual-fee-range"),
                FilterRule::new_warn("policy-htlc-fee-range"),
            ],
        };

        // Increase the invoices limit. Results in a larger state, but
        // bumping into this is rather annoying.
        policy.max_invoices = 10_000usize;

        // VLS aggregates the payment hash across channels and HTLC parts.
        let validator_factory = Arc::new(routing_policy::RoutingValidatorFactory::new(
            policy,
            config.fee_budget_limits,
        ));
        let starting_time_factory = ClockStartingTimeFactory::new();
        let clock = Arc::new(StandardClock());

        let services = NodeServices {
            validator_factory,
            starting_time_factory,
            persister: persister.clone(),
            trusted_oracle_pubkeys: vec![],
            clock,
        };

        let mut handler = handler::HandlerBuilder::new(network, 0 as u64, services.clone(), sec)
            .build()
            .map_err(|e| anyhow!("building root_handler: {:?}", e))?;

        // Calling init on the `InitHandler` from above puts it into a
        // state that it can be upgraded into the `RootHandler` that
        // we need for the rest of the run.
        let init = Signer::initmsg(&mut handler)?;

        let init = HsmdInitReplyV4::from_vec(init)
            .map_err(|e| anyhow!("Failed to parse init message as HsmdInitReplyV4: {:?}", e))?;

        #[cfg(feature = "experimental-splicing")]
        let init = advertise_experimental_splicing(init);

        let id = init.node_id.0.to_vec();
        let init = init.as_vec();

        // Init master rune. We create the rune seed from the nodes
        // seed by deriving a hardened key tagged with "rune secret".
        let rune_secret = crypto_utils::hkdf_sha256(&sec, RUNE_DERIVATION_SECRET.as_bytes(), &[]);
        let mr = Rune::new_master_rune(&rune_secret, vec![], None, Some(RUNE_VERSION.to_string()))?;
        let state_signing_secret = Self::derive_state_signing_secret(&sec)?;
        let state_signing_pubkey =
            PublicKey::from_secret_key(&Secp256k1::signing_only(), &state_signing_secret);

        let device_key = format!("signer/{network}/{}", hex::encode(&id));
        let watermark = device_storage
            .as_ref()
            .map(|store| WatermarkRuntime::load(store.clone(), format!("{device_key}/watermark")))
            .transpose()?;
        let soft_migration = match (state_signature_mode, device_storage) {
            (StateSignatureMode::Soft, Some(store)) => {
                let key = format!("{device_key}/soft-migration");
                if store
                    .load(&key)
                    .context("loading Soft migration marker")?
                    .is_some()
                    || watermark
                        .as_ref()
                        .is_some_and(WatermarkRuntime::has_checkpoint)
                {
                    warn!("Device storage already has a Soft migration marker or watermark for this node; using Hard mode");
                    None
                } else {
                    Some(SoftMigration { store, key })
                }
            }
            _ => None,
        };
        // Soft remains available until processing succeeds. After migration
        // or a failed marker write, requests use the stored mode.
        let state_signature_mode = match state_signature_mode {
            StateSignatureMode::Soft => StateSignatureMode::Hard,
            mode => mode,
        };

        trace!("Initialized signer for node_id={}", hex::encode(&id));
        Ok(Signer {
            secret: sec,
            state_signing_secret,
            state_signing_pubkey,
            state_signature_mode,
            soft_migration: Arc::new(Mutex::new(soft_migration)),
            watermark: Arc::new(Mutex::new(watermark)),
            state_signature_override_enabled,
            state_signature_override_note,
            fee_budget_limits: config.fee_budget_limits,
            master_rune: mr,
            services,
            tls: creds.tls_config(),
            id,
            init,
            network,
            state: persister.state(),
            request_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(feature = "backup")]
            backup_runtime: Arc::new(Mutex::new(
                backup_config
                    .map(backup::BackupRuntime::new)
                    .unwrap_or_default(),
            )),
        })
    }

    /// Use different TLS credentials while keeping the shared signer state.
    pub fn with_credentials(&self, creds: impl TlsConfigProvider) -> Self {
        Self {
            tls: creds.tls_config(),
            ..self.clone()
        }
    }

    /// Rebuild the VLS node from the state held by `services`' persister.
    fn init_handler(
        &self,
        approver: Arc<dyn Approve>,
        services: NodeServices,
    ) -> Result<handler::InitHandler> {
        let nodes = services
            .persister
            .get_nodes()
            .map_err(|e| anyhow!("reading signer node: {e:?}"))?;
        let [(id, mut entry)] = nodes
            .try_into()
            .map_err(|_| anyhow!("expected one persisted signer node"))?;
        anyhow::ensure!(
            id.serialize().as_slice() == self.id,
            "persisted signer node ID mismatch"
        );

        // VLS 1.0.0-rc.1 resets both controls in new_full and overwrites
        // invoice payments in restore_node. Keep the persisted history while
        // VLS rebuilds the incoming and outgoing HTLCs from channel state.
        let payments = std::mem::take(&mut entry.state.payments);
        let mut velocity = entry.state.velocity_control.clone();
        let mut fees = entry.state.fee_velocity_control.clone();
        let policy = self.services.validator_factory.policy(self.network);
        let now = self.services.clock.now().as_secs();
        velocity.update_spec(&policy.global_velocity_control());
        // A signer taking over may have an earlier clock. Retain the
        // payment buckets and resume counting from its current interval.
        velocity.start_sec = velocity
            .start_sec
            .min(now - now % u64::from(velocity.bucket_interval));
        // Keep the common fee clock intact. stage_wallet_fee adjusts only
        // the scratch copy used for VLS's local-time validation.
        fees.update_spec(&policy.fee_velocity_control());
        let node = Node::restore_node(&id, entry, &self.secret, services)
            .map_err(|e| anyhow!("restoring signer node: {e}"))?;
        {
            let mut state = node.get_state();
            state.velocity_control = velocity;
            state.fee_velocity_control = fees;
            for (hash, payment) in payments {
                let restored = state
                    .payments
                    .entry(hash)
                    .or_insert_with(lightning_signer::node::RoutedPayment::new);
                restored.preimage = payment.preimage;
            }
        }
        Ok(handler::InitHandler::new(
            0,
            node,
            approver,
            vls_protocol::msgs::DEFAULT_MAX_PROTOCOL_VERSION,
        ))
    }

    fn handler(&self) -> Result<handler::RootHandler, anyhow::Error> {
        self.handler_with_approver(Arc::new(NegativeApprover()), self.services.clone())
    }

    fn handler_with_approver(
        &self,
        approver: Arc<dyn Approve>,
        services: NodeServices,
    ) -> Result<handler::RootHandler> {
        let mut h = self.init_handler(approver, services)?;
        h.handle(Signer::initreq())
            .map_err(|e| anyhow!("Failed to handle hsmd_init message: {e:?}"))?;
        Ok(h.into())
    }

    /// Create an `init` request that we can pass to the signer.
    fn initreq() -> vls_protocol::msgs::Message {
        vls_protocol::msgs::Message::HsmdInit(vls_protocol::msgs::HsmdInit {
            key_version: vls_protocol::model::Bip32KeyVersion {
                pubkey_version: 0,
                privkey_version: 0,
            },
            chain_params: lightning_signer::bitcoin::BlockHash::all_zeros(),
            encryption_key: None,
            dev_privkey: None,
            dev_bip32_seed: None,
            dev_channel_secrets: None,
            dev_channel_secrets_shaseed: None,
            hsm_wire_min_version: 4,
            hsm_wire_max_version: 6,
        })
    }

    fn initmsg(handler: &mut vls_protocol_signer::handler::InitHandler) -> Result<Vec<u8>, Error> {
        let (_req, response) = handler
            .handle(Signer::initreq())
            .map_err(|e| Error::Other(anyhow!("Failed to handle init request: {:?}", e)))?;
        Ok(response.map(|a| a.as_vec()).unwrap_or_default())
    }

    fn derive_state_signing_secret(secret: &[u8; 32]) -> Result<SecretKey, anyhow::Error> {
        let key = crypto_utils::hkdf_sha256(secret, STATE_DERIVATION_SECRET.as_bytes(), &[]);
        SecretKey::from_slice(&key).map_err(|e| anyhow!("failed to derive state signing key: {e}"))
    }

    fn state_signature_digest(key: &str, version: u64, value: &[u8]) -> [u8; 32] {
        let mut payload =
            Vec::with_capacity(STATE_SIGNING_DOMAIN.len() + 4 + key.len() + 8 + 4 + value.len());
        payload.extend_from_slice(STATE_SIGNING_DOMAIN);
        payload.extend_from_slice(&(key.len() as u32).to_be_bytes());
        payload.extend_from_slice(key.as_bytes());
        payload.extend_from_slice(&version.to_be_bytes());
        payload.extend_from_slice(&(value.len() as u32).to_be_bytes());
        payload.extend_from_slice(value);
        let hash = digest(&SHA256, &payload);
        let mut out = [0u8; 32];
        out.copy_from_slice(hash.as_ref());
        out
    }

    fn sign_state_payload(
        &self,
        key: &str,
        version: u64,
        value: &[u8],
    ) -> Result<Vec<u8>, anyhow::Error> {
        let digest = Self::state_signature_digest(key, version, &value);
        let msg = SecpMessage::from_digest_slice(&digest).map_err(|e| {
            anyhow!(
                "failed to build state signature digest for key {}: {}",
                key,
                e
            )
        })?;
        let sig = Secp256k1::signing_only().sign_ecdsa(&msg, &self.state_signing_secret);
        Ok(sig.serialize_compact().to_vec())
    }

    fn verify_state_entry_signature(&self, entry: &SignerStateEntry) -> Result<(), anyhow::Error> {
        if entry.signature.len() != COMPACT_SIGNATURE_LEN {
            return Err(anyhow!(
                "expected {} signature bytes, got {}",
                COMPACT_SIGNATURE_LEN,
                entry.signature.len()
            ));
        }
        let digest = Self::state_signature_digest(&entry.key, entry.version, &entry.value);
        let msg = SecpMessage::from_digest_slice(&digest)
            .map_err(|e| anyhow!("failed to build digest message: {}", e))?;
        let sig = SecpSignature::from_compact(&entry.signature)
            .map_err(|e| anyhow!("invalid compact signature: {}", e))?;
        Secp256k1::verification_only()
            .verify_ecdsa(&msg, &sig, &self.state_signing_pubkey)
            .map_err(|e| anyhow!("signature verification failed: {}", e))?;
        Ok(())
    }

    fn current_mode(&self) -> StateSignatureMode {
        match *self
            .soft_migration
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            Some(_) => StateSignatureMode::Soft,
            None => self.state_signature_mode,
        }
    }

    fn state_signature_mode_label(mode: StateSignatureMode) -> &'static str {
        match mode {
            StateSignatureMode::Off => "off",
            StateSignatureMode::Soft => "soft",
            StateSignatureMode::Hard => "hard",
        }
    }

    fn inspect_incoming_state_signatures(
        &self,
        mode: StateSignatureMode,
        entries: &[SignerStateEntry],
    ) -> Result<OverrideSignatureUsage, Error> {
        if mode == StateSignatureMode::Off {
            return Ok(OverrideSignatureUsage::default());
        }

        let mut usage = OverrideSignatureUsage::default();
        let mut first_error: Option<anyhow::Error> = None;

        for entry in entries.iter() {
            if entry.key.starts_with(PEER_PREFIX) {
                continue;
            }
            if entry.signature.is_empty() {
                if mode == StateSignatureMode::Hard {
                    usage.missing_keys.push(entry.key.clone());
                    if first_error.is_none() {
                        first_error = Some(anyhow!("missing state signature for key {}", entry.key));
                    }
                }
                continue;
            }

            if let Err(e) = self.verify_state_entry_signature(entry) {
                usage.invalid_keys.push(entry.key.clone());
                if first_error.is_none() {
                    first_error = Some(anyhow!("invalid state signature for key {}: {}", entry.key, e));
                }
            }
        }

        if usage.is_used() && !self.state_signature_override_enabled {
            return Err(Error::Other(
                first_error
                    .unwrap_or_else(|| anyhow!("state signature verification failed unexpectedly")),
            ));
        }

        Ok(usage)
    }

    async fn report_state_signature_override_enabled(&self) {
        if !self.state_signature_override_enabled {
            return;
        }

        let message = report::build_state_signature_override_enabled_message(
            Self::state_signature_mode_label(self.current_mode()),
            &self.id,
            self.state_signature_override_note.as_deref(),
        );
        warn!("{}", message);
        report::Reporter::report(crate::pb::scheduler::SignerRejection {
            msg: message,
            request: None,
            git_version: GITHASH.to_string(),
            node_id: self.node_id(),
        })
        .await;
    }

    async fn report_state_signature_override_usage(
        &self,
        mode: StateSignatureMode,
        req: &HsmRequest,
        usage: &OverrideSignatureUsage,
    ) {
        if !usage.is_used() || !self.state_signature_override_enabled {
            return;
        }

        let message = report::build_state_signature_override_used_message(
            Self::state_signature_mode_label(mode),
            req.request_id as u64,
            &usage.missing_keys,
            &usage.invalid_keys,
            self.state_signature_override_note.as_deref(),
        );
        warn!("{}", message);
        report::Reporter::report(crate::pb::scheduler::SignerRejection {
            msg: message,
            request: Some(req.clone()),
            git_version: GITHASH.to_string(),
            node_id: self.node_id(),
        })
        .await;
    }

    /// Filter out any request that is not signed, such that the
    /// remainder is the minimal set to reconcile state changes
    /// against.
    ///
    /// Returns an error if a signature failed verification or if the
    /// rune verification failed.
    fn check_request_auth(
        &self,
        requests: Vec<crate::pb::PendingRequest>,
    ) -> Vec<Result<crate::pb::PendingRequest, anyhow::Error>> {
        // Filter out requests lacking a required field. They are unverifiable anyway.
        // Todo: partition results to provide more detailed errors.
        requests
            .into_iter()
            .filter(|r| !r.pubkey.is_empty() && !r.signature.is_empty() && !r.rune.is_empty())
            .map(|r| {
                let pk = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &r.pubkey);
                let data = crate::request_context::payload(&r.uri, &r.request, r.timestamp);

                pk.verify(&data, &r.signature)
                    .map_err(|e| anyhow!("signature verification failed: {}", e))?;

                self.verify_rune(r.clone())
                    .map(|_| r)
                    .map_err(|e| anyhow!("rune verification failed: {}", e))
            })
            .collect()
    }

    /// Verifies that the public key of the request and the signers rune version
    /// match the corresponding restrictions of the rune.
    fn verify_rune(&self, request: crate::pb::PendingRequest) -> Result<(), anyhow::Error> {
        validate_rune_bytes(&request.rune)?;
        let rune64 = general_purpose::URL_SAFE.encode(request.rune);
        let rune = Rune::from_base64(&rune64)?;

        // A valid gl-rune must contain a pubkey field as this  is bound to the
        // signer. Against the rules of runes we do not accept a rune that has
        // no restriction on a public key.
        if !rune.to_string().contains("pubkey=") {
            return Err(anyhow!("rune is missing pubkey field"));
        }

        // Currently we only use a 0 unique_id and a pubkey field to allow
        // for delegation in the future but we could also set the public
        // key as the unique_id in the future and add a method that allows
        // to create new empty runes.
        let unique_id = rune.get_id();
        let ver_id = match unique_id {
            Some(id) => format!("{}-{}", id, RUNE_VERSION),
            None => String::default(),
        };

        // Check that the request points to `cln.Node`.
        let mut parts = request.uri.split('/');
        parts.next();
        match parts.next() {
            Some(service) => {
                if service != "cln.Node" && service != "greenlight.Node" {
                    debug!("request from unknown service {}.", service);
                    return Err(anyhow!("service {} is not valid", service));
                }
            }
            None => {
                debug!("could not extract service from the uri while verifying rune.");
                return Err(anyhow!("can not extract service from uri"));
            }
        };

        // Extract the method from the request uri: eg. `/cln.Node/CreateInvoice`
        // becomes `createinvoice`.
        let method = match parts.next() {
            Some(m) => m.to_lowercase(),
            None => {
                debug!("could not extract method from uri while verifying rune.");
                return Err(anyhow!("can not extract uri form request"));
            }
        };

        let ctx = runes::Context {
            method,
            pubkey: hex::encode(request.pubkey),
            time: SystemTime::now(),
            unique_id: ver_id,
        };

        match self.master_rune.check_with_reason(&rune64, ctx) {
            Ok(_) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Given the URI of the running node, connect to it and stream
    /// requests from it. The requests are then verified and processed
    /// using the `Hsmd`.
    pub async fn run_once(&self, node_uri: Uri) -> Result<(), Error> {
        info!("Connecting to node at {}", node_uri);

        let tls_config = if node_uri.host().unwrap_or_default().contains("blckstrm") {
            self.tls.inner.clone()
        } else {
            self.tls.inner.clone().domain_name("localhost")
        };

        let c = Endpoint::from_shared(node_uri.to_string())?
            .tls_config(tls_config)?
            .tcp_keepalive(Some(crate::TCP_KEEPALIVE))
            .http2_keep_alive_interval(crate::TCP_KEEPALIVE)
            .keep_alive_timeout(crate::TCP_KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .connect_lazy();

        let mut client = NodeClient::new(c);

        let mut stream = client
            .stream_hsm_requests(Request::new(Empty::default()))
            .await?
            .into_inner();

        info!("Starting to stream signer requests");
        loop {
            let req = match stream
                .message()
                .await
                .map_err(|e| Error::NodeDisconnect(e))?
            {
                Some(r) => r,
                None => {
                    warn!("Signer request stream ended, the node shouldn't do this.");
                    return Ok(());
                }
            };
            let hex_req = hex::encode(&req.raw);
            trace!("Received request {}", hex_req);

            let mut reports = Vec::new();
            let result = self.process_request_with_reports(&req, &mut reports).await;
            let (response, rejected) = match result {
                Ok(response) => {
                    trace!("Sending response {}", hex::encode(&response.raw));
                    (response, None)
                }
                Err(e) if e.is_fatal_watermark_error() => return Err(e),
                Err(e) => {
                    reports.push(format!("Error in run_once loop: {e:?}"));
                    warn!(
                        "Rejected request {} with error: {}. State: {:?}",
                        hex_req, e, req.signer_state,
                    );
                    let response = match &e {
                        Error::PreapprovalDeclined { reply, .. } => HsmResponse {
                            raw: reply.clone(),
                            request_id: req.request_id,
                            ..Default::default()
                        },
                        _ => HsmResponse {
                            request_id: req.request_id,
                            error: format!("{e:?}"),
                            ..Default::default()
                        },
                    };
                    (response, Some(e))
                }
            };
            // The node advances its delta baseline on send. Request a full
            // snapshot on reconnect when we discarded incoming state.
            let resync = rejected.filter(|_| !req.signer_state.is_empty());

            let sent = client.respond_hsm_request(response).await;
            // A slow scheduler must not delay the HSM reply or hold the signer lock.
            // Keep the diagnostics even if the node disconnected during the reply.
            if !reports.is_empty() {
                let node_id = self.node_id();
                tokio::spawn(async move {
                    for msg in reports {
                        let rejection = crate::pb::scheduler::SignerRejection {
                            msg,
                            request: Some(req.clone()),
                            git_version: GITHASH.to_string(),
                            node_id: node_id.clone(),
                        };
                        let _ = tokio::time::timeout(
                            Duration::from_secs(30),
                            report::Reporter::report(rejection),
                        )
                        .await;
                    }
                });
            }
            sent.map_err(Error::NodeDisconnect)?;
            if let Some(e) = resync {
                return Err(e);
            }
        }
    }

    fn authenticate_request(
        &self,
        msg: &vls_protocol::msgs::Message,
        reqs: &[model::Request],
        hsm_context: Option<&HsmRequestContext>,
        state: &crate::persist::State,
    ) -> Result<(), Error> {
        log::trace!(
            "Resolving signature request against pending grpc commands: {:?}",
            reqs
        );

        Resolver::try_resolve(msg, reqs, state, &self.id, hsm_context)?;

        Ok(())
    }

    async fn process_request_with_reports(
        &self,
        req: &HsmRequest,
        reports: &mut Vec<String>,
    ) -> Result<HsmResponse, Error> {
        use vls_protocol::msgs::{Message, PreapproveInvoiceReply, PreapproveKeysendReply};
        let msg = vls_protocol::msgs::from_vec(req.raw.clone()).map_err(Error::Protocol)?;
        let decline = match &msg {
            Message::PreapproveInvoice(_) => {
                Some(PreapproveInvoiceReply { result: false }.as_vec())
            }
            Message::PreapproveKeysend(_) => {
                Some(PreapproveKeysendReply { result: false }.as_vec())
            }
            _ => None,
        };
        let result = self
            .process_request_with_message(req, msg, decline.is_some(), reports)
            .await;
        match (result, decline) {
            (Err(e), _) if e.is_fatal_watermark_error() => Err(e),
            (Err(cause), Some(reply)) => Err(Error::PreapprovalDeclined {
                cause: Box::new(cause),
                reply,
            }),
            (result, _) => result,
        }
    }

    async fn process_request_with_message(
        &self,
        req: &HsmRequest,
        msg: vls_protocol::msgs::Message,
        preapproval: bool,
        reports: &mut Vec<String>,
    ) -> Result<HsmResponse, Error> {
        debug!("Processing request {:?}", req);

        let mode = self.current_mode();
        let signature_usage = self.inspect_incoming_state_signatures(mode, &req.signer_state)?;
        if signature_usage.is_used() {
            self.report_state_signature_override_usage(mode, req, &signature_usage)
                .await;
        }

        // Recovery can admit unverified entries. Only a verified node
        // entry can establish that a particular fee was already paid.
        let incoming_state = crate::persist::State::from_signer_request(&req.signer_state, |entry| {
            mode != StateSignatureMode::Off
                && !entry.signature.is_empty()
                && !signature_usage.invalid_keys.contains(&entry.key)
        })
        .map_err(|e| Error::Other(anyhow!("Failed to decode signer state: {e}")))?;

        // Reports are sent by the caller after the reply, outside any lock.
        let _request_guard = self.request_lock.lock().await;
        self.process_request_inner(req, msg, preapproval, incoming_state, mode, reports)
    }

    fn process_request_inner(
        &self,
        req: &HsmRequest,
        msg: vls_protocol::msgs::Message,
        preapproval: bool,
        incoming_state: crate::persist::State,
        mode: StateSignatureMode,
        reports: &mut Vec<String>,
    ) -> Result<HsmResponse, Error> {
        // Create sketch from incoming state (nodelet's view) so we can
        // send back any entries the nodelet doesn't know about yet,
        // including the initial VLS state created during Signer::new().
        let prestate_sketch = incoming_state.sketch();

        #[cfg(feature = "backup")]
        let pre_backup_state;

        // Keep snapshot and commit atomic with respect to other signer clones.
        // All processing below is synchronous; reporting happens after return.
        let mut live_state = self
            .state
            .lock()
            .map_err(|e| Error::Other(anyhow!("Failed to acquire state lock: {:?}", e)))?;
        let mut watermark = self
            .watermark
            .lock()
            .map_err(|_| Error::WatermarkStorage(anyhow!("watermark runtime lock poisoned")))?;
        let first_snapshot = watermark
            .as_ref()
            .map_or(Ok(false), |runtime| runtime.admit(&incoming_state))?;
        let candidate = if first_snapshot {
            live_state.restore_snapshot(incoming_state, &self.id)
        } else {
            let mut candidate = live_state.clone();
            let merge_res = candidate.merge(&incoming_state).map_err(Error::Other)?;
            if merge_res.has_conflicts() {
                debug!(
                    "State merge ignored stale versions (count={})",
                    merge_res.conflict_count
                );
            }
            candidate
        };
        candidate
            .validate_signer_state(&self.id)
            .map_err(Error::Other)?;
        trace!("Processing request {}", hex::encode(&req.raw));
        #[cfg(feature = "backup")]
        {
            pre_backup_state = candidate.clone();
        }
        let prestate_log = serde_json::to_string(&candidate)
            .context("serializing signer state for logging")
            .map_err(Error::Other)?;

        let persister = Arc::new(crate::persist::MemoryPersister::from_state(candidate));
        let state = persister.state();
        let mut services = self.services.clone();
        services.persister = persister.clone();

        // The first two bytes represent the message type. Check that
        // it is not a `sign-message` request (type 23).
        if let &[h, l, ..] = req.raw.as_slice() {
            let typ = ((h as u16) << 8) | (l as u16);
            if typ == 23 {
                warn!("Refusing to process sign-message request");
                return Err(Error::Other(anyhow!(
                    "Cannot process sign-message requests from node."
                )));
            }
        }

        let ctxrequests: Vec<model::Request> = self
            .check_request_auth(req.requests.clone())
            .into_iter()
            .filter_map(|r| r.ok())
            .map(|r| decode_request(r))
            .filter_map(|r| match r {
                Ok(r) => Some(r),
                Err(e) => {
                    log::error!("Unable to decode request in context: {}", e);
                    None
                }
            })
            .collect::<Vec<model::Request>>();

        log::debug!("Handling message {:?}", msg);
        log::trace!("Signer state {}", prestate_log);

        let authentication = {
            let state = state
                .lock()
                .map_err(|e| Error::Other(anyhow!("Failed to acquire scratch state lock: {e}")))?;
            self.authenticate_request(&msg, &ctxrequests, req.context.as_ref(), &state)
        };
        if let Err(e) = authentication {
            if preapproval {
                warn!("Preapproval context did not resolve: {e}");
            } else {
                reports.push(e.to_string());
            }
            #[cfg(not(feature = "permissive"))]
            return Err(e);
        };

        // If present, add the close_to_addr to the allowlist
        for parsed_request in ctxrequests.iter() {
            match parsed_request {
                model::Request::GlConfig(gl_config) => {
                    // The node is untrusted; only a valid address for this
                    // network may authorize on-chain destinations.
                    if let Err(e) = gl_config
                        .close_to_addr
                        .parse::<lightning_signer::bitcoin::Address<_>>()
                        .and_then(|a| a.require_network(self.network))
                    {
                        warn!("Ignoring Configure with invalid close_to_addr: {}", e);
                        continue;
                    }
                    let pubkey = PublicKey::from_slice(&self.id);
                    match pubkey {
                        Ok(p) => {
                            let _ = services
                                .persister
                                .update_node_allowlist(&p, vec![gl_config.close_to_addr.clone()]);
                        }
                        Err(e) => debug!("Could not parse public key {:?}: {:?}", self.id, e),
                    }
                }
                _ => {}
            }
        }

        use auth::Authorizer;
        let auth = auth::GreenlightAuthorizer {};
        let approvals = auth.authorize(&ctxrequests).map_err(|e| Error::Auth(e))?;
        debug!("Current approvals: {:?}", approvals);

        let approver = Arc::new(MemoApprover::new(approver::ReportingApprover::new(
            #[cfg(feature = "permissive")]
            vls_protocol_signer::approver::PositiveApprover(),
            #[cfg(not(feature = "permissive"))]
            vls_protocol_signer::approver::NegativeApprover(),
        )));
        approver.approve(approvals);
        let root_handler = self
            .handler_with_approver(approver, services)
            .map_err(Error::Other)?;

        fee_budget::check_payment_preapproval(&msg, &ctxrequests, self.fee_budget_limits)
            .map_err(Error::FeeBudget)?;

        let wallet_fee = if let Some(psbt) = fee_budget::wallet_psbt(&msg) {
            let scratch = state
                .lock()
                .map_err(|_| Error::Other(anyhow!("scratch state lock poisoned")))?;
            fee_budget::stage_wallet_fee(psbt, root_handler.node(), req.fee_time_sec, &scratch)
                .map_err(Error::FeeBudget)?
        } else {
            // Pending payments may accompany unrelated wallet requests.
            // Recording them during wallet signing would make the signed
            // fee entry depend on local invoice expiry and payment clocks.
            record_payment_context(&msg, &ctxrequests, root_handler.node()).map_err(Error::Other)?;
            None
        };

        // Do not put this inside authenticate_request's permissive fallback
        // or VLS's filterable policy engine.
        fee_budget::check_request(
            &msg,
            req.context.as_ref(),
            &root_handler.node(),
            self.fee_budget_limits,
        )
        .map_err(Error::FeeBudget)?;

        let response = match req.context.clone() {
            Some(HsmRequestContext { dbid: 0, .. }) | None => {
                // This is the main daemon talking to us.
                if let vls_protocol::msgs::Message::NewChannel(message) = &msg {
                    let node = root_handler.node();
                    let id = lightning_signer::channel::ChannelId::new_from_peer_id_and_oid(
                        &message.peer_id.0,
                        message.dbid,
                    );
                    if state
                        .lock()
                        .map_err(|_| Error::Other(anyhow!("scratch state lock poisoned")))?
                        .channel_is_tombstoned(&node.get_id(), &id)
                    {
                        return Err(Error::Other(anyhow!(
                            "cannot recreate a deleted signer channel"
                        )));
                    }
                    if node.get_channels().contains_key(&id) {
                        // An existing channel is a retry, even if forgetting a different
                        // channel raised the dbid high-water mark above this id.
                        Ok(Box::new(vls_protocol::msgs::NewChannelReply {}) as Box<dyn SerBolt>)
                    } else {
                        root_handler.handle(msg)
                    }
                } else {
                    root_handler.handle(msg)
                }
            }
            Some(c) => {
                let node_id_len = c.node_id.len();
                let pk: [u8; 33] = c.node_id.try_into().map_err(|_| {
                    Error::Other(anyhow!(
                        "Invalid node_id length in context: expected 33 bytes, got {}",
                        node_id_len
                    ))
                })?;
                let pk = vls_protocol::model::PubKey(pk);
                root_handler
                    .for_new_client(1 as u64, pk, c.dbid)
                    .handle(msg)
            }
        };

        let response = match response {
            Ok(r) => r,
            Err(e) if preapproval => {
                return Err(Error::Other(anyhow!("preapproving payment: {e:?}")));
            }
            Err(e) => {
                reports.push(format!("{e:?}"));
                return Err(Error::Other(anyhow!("processing request: {e:?}")));
            }
        };

        #[cfg(feature = "backup")]
        let post_backup_state;

        let signer_state = {
            debug!("Serializing state changes to report to node");
            let mut state = state.lock().map_err(|e| {
                Error::Other(anyhow!(
                    "Failed to acquire state lock for serialization: {:?}",
                    e
                ))
            })?;
            if let Some(fees) = wallet_fee {
                fees.persist(&mut state, &self.id).map_err(Error::Other)?;
            }
            state
                .resign_signatures(|key, version, value| {
                    self.sign_state_payload(key, version, value)
                })
                .map_err(|e| Error::Other(anyhow!("Failed to sign signer state entries: {e}")))?;
            let full_wire_bytes = {
                let full_entries: Vec<crate::pb::SignerStateEntry> =
                    state.clone().without_peer_hints().into();
                signer_state_response_wire_bytes(&full_entries)
            };
            let diff_state = prestate_sketch.diff_state(&state).without_peer_hints();
            let diff_entries: Vec<crate::pb::SignerStateEntry> = diff_state.into();
            let diff_wire_bytes = signer_state_response_wire_bytes(&diff_entries);
            let saved_percent = savings_percent(full_wire_bytes, diff_wire_bytes);
            trace!(
                "Signer state diff entries={}, wire_bytes={}, full_wire_bytes={}, saved {}% bandwidth syncing the state",
                diff_entries.len(),
                diff_wire_bytes,
                full_wire_bytes,
                saved_percent
            );
            #[cfg(feature = "backup")]
            {
                post_backup_state = state.clone();
            }
            diff_entries
        };
        let response = HsmResponse {
            raw: response.as_vec(),
            request_id: req.request_id,
            signer_state,
            error: "".to_owned(),
        };
        let committed_state = state
            .lock()
            .map_err(|e| {
                Error::Other(anyhow!(
                    "Failed to acquire scratch state lock for commit: {e}"
                ))
            })?
            .clone();
        if mode == StateSignatureMode::Soft {
            // Claim only after all processing and signing succeed. A request
            // checked in Soft must claim its own allowance, even if another
            // clone completed the migration while it was waiting.
            let migration = self
                .soft_migration
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or_else(|| {
                    Error::Other(anyhow!("Soft state migration has already been claimed"))
                })?;
            // A failed write may still have persisted the marker. Keep the
            // allowance consumed and publish neither state nor signatures.
            migration
                .store
                .save(&migration.key, b"used")
                .context("persisting one-time Soft migration marker")
                .map_err(Error::Other)?;
        }
        if let Some(runtime) = watermark.as_mut() {
            runtime.advance(&committed_state)?;
        }
        // Device metadata is durable before any state or signature leaves the transaction.
        *live_state = committed_state;
        drop(watermark);
        drop(live_state);

        #[cfg(feature = "backup")]
        {
            match self.backup_runtime.lock() {
                Ok(mut runtime) => runtime.observe(
                    &self.id,
                    &pre_backup_state,
                    &post_backup_state,
                ),
                Err(e) => {
                    log::error!("Signer backup runtime lock failed; skipping backup snapshot: {e}")
                }
            }
        }
        Ok(response)
    }

    pub fn node_id(&self) -> Vec<u8> {
        self.id.clone()
    }

    pub fn get_init(&self) -> Vec<u8> {
        self.init.clone()
    }

    /// Retrieve the messages we know `lightningd` will ask when
    /// starting. Since we can't be attached during startup, or on
    /// background sync runs, we need to stash them at the `scheduler`
    /// so we can start without a signer present.
    pub fn get_startup_messages(&self) -> Vec<StartupMessage> {
        let mut init_handler = self.init_handler(Arc::new(NegativeApprover()), self.services.clone()).unwrap();

        let init = StartupMessage {
            request: Signer::initreq().inner().as_vec(),
            response: init_handler
                .handle(Signer::initreq())
                .unwrap()
                .1
                .map(|a| a.as_vec())
                .unwrap_or_default(),
        };

        let requests = vec![
            // v22.11 introduced an addiotiona startup message, the
            // bolt12 key generation
            vls_protocol::msgs::Message::DeriveSecret(vls_protocol::msgs::DeriveSecret {
                info: Octets("bolt12-invoice-base".as_bytes().to_vec()),
            }),
            // SCB needs a secret derived too
            vls_protocol::msgs::Message::DeriveSecret(vls_protocol::msgs::DeriveSecret {
                info: Octets("scb secret".as_bytes().to_vec()),
            }),
            // Commando needs a secret for its runes
            vls_protocol::msgs::Message::DeriveSecret(vls_protocol::msgs::DeriveSecret {
                info: Octets("commando".as_bytes().to_vec()),
            }),
            // The node alias key
            vls_protocol::msgs::Message::DeriveSecret(vls_protocol::msgs::DeriveSecret {
                info: Octets("node-alias-base".as_bytes().to_vec()),
            }),
            vls_protocol::msgs::Message::DeriveSecret(vls_protocol::msgs::DeriveSecret {
                info: Octets("offer-blinded-path".as_bytes().to_vec()),
            }),
        ];

        let serialized: Vec<Vec<u8>> = requests.iter().map(|m| m.inner().as_vec()).collect();
        let responses: Vec<Vec<u8>> = requests
            .into_iter()
            .map(|r| self.handler().unwrap().handle(r).unwrap().as_vec())
            .collect();

        let mut msgs: Vec<StartupMessage> = serialized
            .into_iter()
            .zip(responses)
            .map(|r| {
                log::debug!("Storing canned request-response: {:?} -> {:?}", r.0, r.1);

                StartupMessage {
                    request: r.0,
                    response: r.1,
                }
            })
            .collect();

        msgs.insert(0, init);

        msgs
    }

    pub fn bip32_ext_key(&self) -> Vec<u8> {
        use vls_protocol::{msgs, msgs::Message};
        // This should never fail since we validated it during construction
        let initmsg = msgs::from_vec(self.init.clone())
            .expect("init message should be valid (validated during Signer::new)");

        match initmsg {
            Message::HsmdInit2Reply(m) => m.bip32.0.to_vec(),
            Message::HsmdInitReplyV4(m) => m.bip32.0.to_vec(),
            Message::HsmdInitReplyV2(m) => m.bip32.0.to_vec(),
            m => {
                // This should never happen, but log and return empty instead of panicking
                error!("Unknown initmsg type {:?}, cannot extract bip32 key", m);
                vec![]
            }
        }
    }

    pub fn legacy_bip32_ext_key(&self) -> Vec<u8> {
        let mut handler = match self.init_handler(Arc::new(NegativeApprover()), self.services.clone()) {
            Ok(h) => h,
            Err(e) => {
                error!("Failed to retrieve handler for legacy bip32 key: {:?}", e);
                return vec![];
            }
        };
        let req = vls_protocol::msgs::Message::HsmdInit(vls_protocol::msgs::HsmdInit {
            key_version: vls_protocol::model::Bip32KeyVersion {
                pubkey_version: 0,
                privkey_version: 0,
            },
            chain_params: lightning_signer::bitcoin::BlockHash::all_zeros(),
            encryption_key: None,
            dev_privkey: None,
            dev_bip32_seed: None,
            dev_channel_secrets: None,
            dev_channel_secrets_shaseed: None,
            hsm_wire_min_version: 1,
            hsm_wire_max_version: 2,
        });

        let initmsg = match handler.handle(req) {
            Ok((_req, response)) => response.map(|a| a.as_vec()).unwrap_or_default(),
            Err(e) => {
                error!("Failed to handle legacy init message: {:?}", e);
                return vec![];
            }
        };

        if initmsg.len() <= 35 {
            error!(
                "Legacy init message too short: expected >35 bytes, got {}",
                initmsg.len()
            );
            return vec![];
        }
        initmsg[35..].to_vec()
    }

    /// Connect to the scheduler given by the environment variable
    /// `GL_SCHEDULER_GRPC_URI` (of the default URI) and wait for the
    /// node to be scheduled. Once scheduled, connect to the node
    /// directly and start streaming and processing requests.
    pub async fn run_forever(&self, shutdown: mpsc::Receiver<()>) -> Result<(), anyhow::Error> {
        let scheduler_uri = crate::utils::scheduler_uri();
        debug!("Starting signer run loop");
        self.report_state_signature_override_enabled().await;
        let res = Self::run_forever_with_uri(&self, shutdown, scheduler_uri).await;
        debug!("Exited signer run loop");
        res
    }

    /// Create and, if necessary, upgrade the scheduler
    async fn init_scheduler(
        &self,
        scheduler_uri: String,
    ) -> Result<SchedulerClient<tonic::transport::channel::Channel>> {
        info!("Connecting to scheduler at {scheduler_uri}");

        let channel = Endpoint::from_shared(scheduler_uri.clone())?
            .tls_config(self.tls.inner.clone())?
            .tcp_keepalive(Some(crate::TCP_KEEPALIVE))
            .http2_keep_alive_interval(crate::TCP_KEEPALIVE)
            .keep_alive_timeout(crate::TCP_KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .connect_lazy();
        let mut scheduler = SchedulerClient::new(channel);

        // Upgrade node if necessary.
        // If it fails due to connection error, sleep and retry. Re-throw all other errors.
        loop {
            let call_start = tokio::time::Instant::now();
            debug!("Sending maybe_upgrade to {}", self.version());
            #[allow(deprecated)]
            let res = scheduler
                .maybe_upgrade(UpgradeRequest {
                    initmsg: self.init.clone(),
                    signer_version: self.version().to_owned(),
                    startupmsgs: self
                        .get_startup_messages()
                        .into_iter()
                        .map(|s| s.into())
                        .collect(),
                })
                .await;
            debug!(
                "Server returned {:?} after {}s",
                res,
                call_start.elapsed().as_secs()
            );

            match res {
                Err(e) => match e.code() {
                    Code::Unavailable => {
                        debug!("Cannot connect to scheduler, sleeping and retrying");
                        sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                    _ => Err(Error::Upgrade(e))?,
                },
                Ok(r) => {
                    debug!("Server reports version {}", r.into_inner().old_version)
                }
            }
            break;
        }
        Ok(scheduler)
    }

    /// The core signer loop. Connects to the signer and keeps the connection alive.
    ///
    /// Used as inner loop for `run_forever_with_uri`.
    async fn run_forever_inner(
        &self,
        mut scheduler: SchedulerClient<tonic::transport::channel::Channel>,
    ) -> Result<(), anyhow::Error> {
        loop {
            info!("Calling scheduler.get_node_info");
            let node_info_res = scheduler
                .get_node_info(NodeInfoRequest {
                    node_id: self.id.clone(),

                    // This `wait` parameter means that the scheduler will
                    // not automatically schedule the node. Rather we are
                    // telling the scheduler we want to be told as soon as
                    // the node is being scheduled so we can re-attach to
                    // that.
                    wait: true,
                })
                .await;

            let node_info = match node_info_res.map(|v| v.into_inner()) {
                Ok(v) => {
                    info!("Got node_info from scheduler: {:?}", v);
                    v
                }
                Err(e) => {
                    trace!("Got an error from the scheduler: {e}. Sleeping before retrying");
                    sleep(Duration::from_millis(1000)).await;
                    continue;
                }
            };

            if node_info.grpc_uri.is_empty() {
                trace!("Got an empty GRPC URI, node is not scheduled, sleeping and retrying");
                sleep(Duration::from_millis(1000)).await;
                continue;
            }

            if let Err(e) = self
                .run_once(Uri::from_maybe_shared(node_info.grpc_uri)?)
                .await
            {
                if e.is_fatal_watermark_error() {
                    return Err(e.into());
                }
                warn!("Error running against node: {e}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }

    pub async fn run_forever_with_uri(
        &self,
        mut shutdown: mpsc::Receiver<()>,
        scheduler_uri: String,
    ) -> Result<(), anyhow::Error> {
        let scheduler = self.init_scheduler(scheduler_uri).await?;
        tokio::select! {
            run_forever_inner_res = self.run_forever_inner(scheduler.clone()) => {
                run_forever_inner_res?;
            },
            run_forever_scheduler_res = self.run_forever_scheduler(scheduler) => {
                error!("Scheduler signer loop exited unexpectedly: {run_forever_scheduler_res:?}")
            }
            _ = shutdown.recv() => debug!("Received the signal to exit the signer loop")
        };

        info!("Exiting the signer loop");
        Ok(())
    }

    async fn run_forever_scheduler(
        &self,
        scheduler: SchedulerClient<tonic::transport::Channel>,
    ) -> Result<(), anyhow::Error> {
        loop {
            if let Err(e) = self.run_once_scheduler(scheduler.clone()).await {
                warn!("Error running schduler, trying again: {e}");
            }
        }
    }

    async fn run_once_scheduler(
        &self,
        mut scheduler: SchedulerClient<tonic::transport::Channel>,
    ) -> Result<(), anyhow::Error> {
        let (sender, rx) = mpsc::channel(1);
        let outbound = ReceiverStream::new(rx);
        // let inbound_future = scheduler.signer_requests_stream(outbound);

        let mut stream = scheduler
            .signer_requests_stream(outbound)
            .await?
            .into_inner();

        trace!("Starting to stream signer requests from scheduler");

        loop {
            match stream.message().await {
                Ok(Some(msg)) => {
                    let req_id = msg.request_id;
                    trace!("Processing scheduler request {}", req_id);
                    match msg.request {
                        Some(signer_request::Request::ApprovePairing(req)) => {
                            if let Err(e) = self
                                .process_pairing_approval(req_id, req, sender.clone())
                                .await
                            {
                                debug!("Could not process pairing approval: {:?}", e);
                            }
                        }
                        None => {
                            debug!("Received an empty signing request");
                        }
                    };
                }
                Ok(None) => {
                    debug!("End of stream, this should not happen by the server");
                    return Err(anyhow!("Scheduler closed the stream"));
                }
                Err(e) => {
                    debug!("Got an error from the scheduler {}", e);
                    return Err(anyhow!("Scheduler stream error {e:?}"));
                }
            };
        }
    }

    async fn process_pairing_approval(
        &self,
        req_id: u32,
        req: ApprovePairingRequest,
        stream: mpsc::Sender<SignerResponse>,
    ) -> Result<()> {
        // Can only sign for it's own id!
        let node_id = self.node_id();

        let mut data = vec![];
        data.put(req.device_id.as_bytes());
        data.put_u64(req.timestamp);
        data.put(&node_id[..]);
        data.put(req.device_name.as_bytes());
        data.put(req.restrictions.as_bytes());

        // Check that the signature matches
        let pk = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, req.pubkey.clone());
        pk.verify(&data, &req.sig)
            .map_err(|e| Error::ApprovePairingRequestError(e.to_string()))?;

        // Decode rune as we expect it to be in byte format in the pending request.
        let rune = general_purpose::URL_SAFE
            .decode(req.rune.clone())
            .map_err(|e| Error::ApprovePairingRequestError(e.to_string()))?;

        // Check that the rune matches
        self.verify_rune(PendingRequest {
            request: vec![],
            uri: "/cln.Node/ApprovePairing".to_string(),
            signature: req.sig,
            pubkey: req.pubkey,
            timestamp: req.timestamp,
            rune,
        })?;

        let restrictions = pairing::parse_restrictions(&req.device_id, &req.restrictions)
            .map_err(|e| Error::ApprovePairingRequestError(e.to_string()))?;
        let rune = self.mint_rune(restrictions)?;

        let _ = stream
            .send(SignerResponse {
                request_id: req_id,
                response: Some(signer_response::Response::ApprovePairing(
                    ApprovePairingResponse {
                        device_id: req.device_id,
                        node_id,
                        rune,
                    },
                )),
            })
            .await?;

        Ok(())
    }

    // TODO See comment on `sign_device_key`.
    pub fn sign_challenge(&self, challenge: Vec<u8>) -> Result<Vec<u8>, anyhow::Error> {
        if challenge.len() != 32 {
            return Err(anyhow!("challenge is not 32 bytes long"));
        }
        let (sig, _) = self.sign_message(challenge)?;
        Ok(sig)
    }

    /// Signs the devices public key. This signature is meant to be appended
    /// to any payload signed by the device so that the signer can verify that
    /// it knows the device.
    ///
    // TODO Use a lower-level API that bypasses the LN message
    // prefix. This will allow us to re-expose the sign-message API to
    // node users.
    pub fn sign_device_key(&self, key: &[u8]) -> Result<Vec<u8>, anyhow::Error> {
        if key.len() != 65 {
            return Err(anyhow!("key is not 65 bytes long"));
        }
        let (sig, _) = self.sign_message(key.to_vec())?;
        Ok(sig)
    }

    /// Signs a message with the hsmd client. Returns a tuple with the signature
    /// and the unmodified recovery id.
    pub fn sign_message(&self, msg: Vec<u8>) -> Result<(Vec<u8>, u8), anyhow::Error> {
        if msg.len() > u16::MAX as usize {
            return Err(anyhow!("Message exceeds max len of {}", u16::MAX));
        }

        let len = u16::to_be_bytes(msg.len() as u16);
        if len.len() != 2 {
            return Err(anyhow!(
                "Message to be signed has unexpected len {}",
                len.len()
            ));
        }

        let req = vls_protocol::msgs::SignMessage {
            message: Octets(msg),
        };
        let response = self
            .handler()?
            .handle(vls_protocol::msgs::Message::SignMessage(req))
            .unwrap();

        // The signature returned by VLS consists of the signature with the
        // recovery id appended.
        let complete_sig = response.as_vec();
        let sig = complete_sig[2..66].to_vec();
        let recovery_id = complete_sig[66];
        Ok((sig, recovery_id))
    }

    /// Signs an invoice.
    pub fn sign_invoice(&self, msg: Vec<u8>) -> Result<Vec<u8>, anyhow::Error> {
        if msg.len() > u16::MAX as usize {
            return Err(anyhow!("Message exceeds max len of {}", u16::MAX));
        }

        let sig = self
            .handler()?
            .handle(vls_protocol::msgs::from_vec(msg.clone())?)
            .map_err(|_| anyhow!("Sign invoice failed"))?;
        Ok(sig.as_vec()[2..67].to_vec())
    }

    /// Create a Node stub from this instance of the signer, configured to
    /// talk to the corresponding node.
    pub async fn node<Creds>(&self, creds: Creds) -> Result<Client, anyhow::Error>
    where
        Creds: TlsConfigProvider + RuneProvider,
    {
        node::Node::new(self.node_id(), creds)?.schedule().await
    }

    pub fn version(&self) -> &'static str {
        VERSION
    }

    /// Creates a base64 string called a rune which is used to authorize
    /// commands on the node and to issue signatures from the signer. Each new
    /// rune must contain a `pubkey` field that equals the public key that is
    /// used to sign-off signature requests. Nobody can remove restrictions from
    /// a rune.
    ///
    /// If a `rune` is supplied the restrictions are added to this rune. This
    /// way one can invoke a rune that only allows for a subset of commands.
    ///
    /// `restrictions` is a vector of restrictions where each restriction itself
    /// is a vector of one ore more alternatives.
    ///
    /// - =: passes if equal ie. identical. e.g. method=withdraw
    /// - /: not equals, e.g. method/withdraw
    /// - ^: starts with, e.g. id^024b9a1fa8e006f1e3937f
    /// - $: ends with, e.g. id$381df1cc449605.
    /// - ~: contains, e.g. id~006f1e3937f65f66c40.
    /// - <: is a decimal integer, and is less than. e.g. time<1656759180
    /// - \>: is a decimal integer, and is greater than. e.g. time>1656759180
    /// - {: preceeds in alphabetical order (or matches but is shorter), e.g. id{02ff.
    /// - }: follows in alphabetical order (or matches but is longer), e.g. id}02ff.
    /// - #: a comment, ignored, e.g. dumb example#.
    /// - !: only passes if the name does not exist. e.g. something!.  Every other operator except # fails if name does not exist!
    ///
    /// # Examples
    /// This creates a fresh rune that is only restricted to a pubkey:
    ///
    /// `create_rune(None, vec![vec!["pubkey=000000"]])`
    ///
    /// "wjEjvKoFJToMLBv4QVbJpSbMoGFlnYVxs8yy40PIBgs9MC1nbDAmcHVia2V5PTAwMDAwMA"
    ///
    /// This adds a restriction to the rune, in this case a restriction that only
    /// allows to call methods that start with "list" or "get", basically a
    /// read-only rune:
    ///
    /// `create_rune("wjEjvKoFJToMLBv4QVbJpSbMoGFlnYVxs8yy40PIBgs9MC1nbDAmcHVia2V5PTAwMDAwMA", vec![vec!["method^list", "method^get"]])`
    ///
    pub fn create_rune(
        &self,
        rune: Option<&str>,
        restrictions: Vec<Vec<&str>>,
    ) -> Result<String, anyhow::Error> {
        anyhow::ensure!(
            restrictions.iter().flatten().all(|alt| alt.is_ascii()),
            "rune restrictions must be ASCII"
        );

        if let Some(rune) = rune {
            // We got a rune, add restrictions to it!
            validate_rune_bytes(&general_purpose::URL_SAFE.decode(rune)?)?;
            let mut rune: Rune = Rune::from_base64(rune)?;
            restrictions.into_iter().for_each(|alts| {
                let joined = alts.join("|");
                _ = rune.add_restriction(joined.as_str())
            });
            return Ok(rune.to_base64());
        } else {
            let res: Vec<Restriction> = restrictions
                .into_iter()
                .map(|alts| {
                    let joined = alts.join("|");
                    Restriction::try_from(joined.as_str())
                })
                .collect::<Result<Vec<Restriction>, RuneError>>()?;

            // Check that at least one restriction has a `pubkey` field set.
            let has_pubkey_field = res.iter().any(|r: &Restriction| {
                r.alternatives
                    .iter()
                    .any(|a| a.get_field() == *"pubkey" && a.get_condition() == Condition::Equal)
            });
            if !has_pubkey_field {
                return Err(anyhow!("Missing a restriction on the pubkey"));
            }

            Ok(self.mint_rune(res)?)
        }
    }

    fn mint_rune(&self, restrictions: Vec<Restriction>) -> Result<String, RuneError> {
        // FIXME: Add a counter that persists in SSS.
        let unique_id = 0;
        let rune = Rune::new(
            self.master_rune.authcode(),
            restrictions,
            Some(unique_id.to_string()),
            Some(RUNE_VERSION.to_string()),
        )?;
        Ok(rune.to_base64())
    }
}

fn validate_rune_bytes(rune: &[u8]) -> Result<()> {
    let restrictions = rune
        .get(RUNE_AUTHCODE_LEN..)
        .ok_or_else(|| anyhow!("rune is missing its 32-byte authcode"))?;
    // runeauth uses byte offsets derived from character counts when parsing restrictions.
    anyhow::ensure!(restrictions.is_ascii(), "rune restrictions must be ASCII");
    Ok(())
}

fn payment_invoice(request: &model::Request) -> Option<(&str, Option<u64>)> {
    Some(match request {
        model::Request::Pay(r) => (r.bolt11.as_str(), r.amount_msat.as_ref().map(|a| a.msat)),
        model::Request::Xpay(r) => (r.invstring.as_str(), r.amount_msat.as_ref().map(|a| a.msat)),
        model::Request::TrampolinePay(r) => (r.bolt11.as_str(), Some(r.amount_msat)),
        model::Request::SendPay(r) => {
            let invoice = r.bolt11.as_deref()?;
            let amount = match (&r.amount_msat, r.partid) {
                (Some(amount), _) => Some(amount),
                // CLN defaults single-part payments to the final hop's amount.
                (None, None | Some(0)) => r.route.last().and_then(|hop| hop.amount_msat.as_ref()),
                (None, Some(_)) => None,
            };
            (invoice, amount.map(|a| a.msat))
        }
        _ => return None,
    })
}

fn record_payment_context(
    message: &vls_protocol::msgs::Message,
    requests: &[model::Request],
    node: &Node,
) -> Result<()> {
    let persister = node.get_persister();
    let now = node.get_clock().now().as_secs();
    for request in requests {
        if let Err(e) = record_invoice(request, node, persister.as_ref(), now) {
            // A failure for the invoice being preapproved must reach CLN.
            // Other pending RPCs can accompany any HSM request.
            if let vls_protocol::msgs::Message::PreapproveInvoice(m) = message {
                if payment_invoice(request)
                    .is_some_and(|(invoice, _)| auth::same_invoice(&m.invstring.0, invoice))
                {
                    return Err(e);
                }
            }
            warn!("Skipping payment context: {e:#}");
        }
    }
    Ok(())
}

fn record_invoice(
    request: &model::Request,
    node: &Node,
    persister: &dyn lightning_signer::persist::Persist,
    now_secs: u64,
) -> Result<()> {
    use lightning_signer::invoice::InvoiceAttributes;

    let Some((invoice_text, requested_amount_msat)) = payment_invoice(request) else {
        return Ok(());
    };
    let invoice = auth::parse_invoice(invoice_text)?;
    let payment_hash = invoice.payment_hash();
    let invoice_amount_msat = invoice.amount_milli_satoshis();
    let amountless = invoice_amount_msat == 0;
    let approved_invoice = node.get_state().invoices.get(&payment_hash).cloned();

    if let Some(approved) = &approved_invoice {
        if approved.invoice_hash != invoice.invoice_hash() {
            anyhow::bail!("different invoice for an already approved payment hash");
        }
        if approved.amount_msat != 0 {
            if !amountless
                || requested_amount_msat.is_none_or(|amount| amount == approved.amount_msat)
            {
                return Ok(()); // Keep the existing approval without checking expiry again.
            }
            ensure_amount_can_change(node, &payment_hash)?;
        }
    }

    let amount_msat = if amountless {
        requested_amount_msat
            .filter(|a| *a > 0)
            .ok_or_else(|| anyhow!("amountless invoice requires an authenticated payment amount"))?
    } else {
        invoice_amount_msat // Overpayments consume the routing allowance.
    };
    let mut velocity = node.get_state().velocity_control.clone();
    if amountless && !velocity.insert(now_secs, amount_msat) {
        anyhow::bail!("payment amount exceeds signer velocity limit");
    }
    if approved_invoice.is_none() && !node.add_invoice(invoice).map_err(|e| anyhow!("{e}"))? {
        anyhow::bail!("payment invoice exceeds signer velocity limit");
    }
    if !amountless {
        return Ok(());
    }

    let mut state = node.get_state();
    let approved = state
        .invoices
        .get_mut(&payment_hash)
        .ok_or_else(|| anyhow!("invoice was not recorded"))?;
    approved.amount_msat = amount_msat;
    state.velocity_control = velocity;
    persister
        .update_node(&node.get_id(), &state)
        .map_err(|e| anyhow!("persisting payment amount: {e:?}"))?;
    Ok(())
}

fn ensure_amount_can_change(node: &Node, payment_hash: &PaymentHash) -> Result<()> {
    let amount_is_locked = node
        .get_state()
        .payments
        .get(payment_hash)
        .is_some_and(|payment| {
            payment.is_fulfilled() || !payment.is_no_incoming() || !payment.is_no_outgoing()
        });
    if amount_is_locked {
        anyhow::bail!("cannot change the amount of a pending or fulfilled payment");
    }

    // Holder validation can precede VLS's payment-summary update.
    let channels: Vec<_> = node.get_channels().values().cloned().collect();
    for slot in channels {
        let slot = slot.lock().map_err(|_| anyhow!("channel lock poisoned"))?;
        let lightning_signer::channel::ChannelSlot::Ready(channel) = &*slot else {
            continue;
        };
        let Some((commitment, _)) = &channel.enforcement_state.next_holder_commit_info else {
            continue;
        };
        if commitment
            .offered_htlcs
            .iter()
            .any(|htlc| htlc.payment_hash == *payment_hash)
        {
            anyhow::bail!("cannot change the amount of a pending payment");
        }
    }
    Ok(())
}

/// Used to decode incoming requests into their corresponding protobuf
/// message. This is used by the E2E verification to verify that
/// incoming requests match up with the user intent. User intent here
/// refers to there being a user-signed command that matches the
/// effects we are being asked to sign off.
fn decode_request(r: crate::pb::PendingRequest) -> Result<model::Request, anyhow::Error> {
    let payload = grpc_payload(&r.request)?;

    crate::signer::model::cln::decode_request(&r.uri, payload)
        .or_else(|_| crate::signer::model::greenlight::decode_request(&r.uri, payload))
}

/// Returns the payload of a single uncompressed [gRPC message frame].
///
/// [gRPC message frame]: https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md#requests
fn grpc_payload(frame: &[u8]) -> Result<&[u8]> {
    let [compression, len1, len2, len3, len4, payload @ ..] = frame else {
        return Err(anyhow!("incomplete gRPC frame header"));
    };
    anyhow::ensure!(*compression == 0, "unsupported gRPC compression flag");

    let payload_len = u32::from_be_bytes([*len1, *len2, *len3, *len4]) as usize;
    anyhow::ensure!(
        payload.len() == payload_len,
        "gRPC frame length does not match payload"
    );
    Ok(payload)
}

/// A `(request, response)`-tuple passed to the scheduler to allow
/// signerless startups.
pub struct StartupMessage {
    request: Vec<u8>,
    response: Vec<u8>,
}

impl From<StartupMessage> for crate::pb::scheduler::StartupMessage {
    fn from(r: StartupMessage) -> Self {
        Self {
            request: r.request,
            response: r.response,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::device_state::MemoryDeviceStorage;
    use super::*;
    use crate::credentials;
    use crate::pb;
    use serde_json::json;
    use vls_protocol::msgs::SerBolt;

    impl Signer {
        pub(super) async fn process_request(&self, req: HsmRequest) -> Result<HsmResponse, Error> {
            self.process_request_with_reports(&req, &mut Vec::new()).await
        }
    }

    fn test_override_config(note: Option<&str>) -> StateSignatureOverrideConfig {
        StateSignatureOverrideConfig {
            ack: STATE_SIGNATURE_OVERRIDE_ACK.to_string(),
            note: note.map(str::to_string),
        }
    }

    fn mk_signer(mode: StateSignatureMode) -> Signer {
        Signer::new_with_config(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            SignerConfig {
                state_signature_mode: mode,
                state_signature_override: None,
                device_storage: Some(Arc::new(MemoryDeviceStorage::default())),
                ..SignerConfig::default()
            },
        )
        .unwrap()
    }

    fn mk_signer_with_override(mode: StateSignatureMode, note: Option<&str>) -> Signer {
        Signer::new_with_config(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            SignerConfig {
                state_signature_mode: mode,
                state_signature_override: Some(test_override_config(note)),
                device_storage: Some(Arc::new(MemoryDeviceStorage::default())),
                ..SignerConfig::default()
            },
        )
        .unwrap()
    }

    #[cfg(not(feature = "experimental-splicing"))]
    #[test]
    fn splice_signing_capability_is_not_advertised_by_default() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let init = HsmdInitReplyV4::from_vec(signer.get_init()).unwrap();

        assert!(!init.hsm_capabilities.0.contains(&SIGN_SPLICE_TX_CAPABILITY));
    }

    #[cfg(feature = "experimental-splicing")]
    #[test]
    fn splice_signing_capability_is_advertised_once() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let init = HsmdInitReplyV4::from_vec(signer.get_init()).unwrap();

        assert_eq!(
            init.hsm_capabilities
                .0
                .iter()
                .filter(|capability| **capability == SIGN_SPLICE_TX_CAPABILITY)
                .count(),
            1
        );
    }

    fn heartbeat_raw() -> Vec<u8> {
        vls_protocol::msgs::GetHeartbeat {}.as_vec()
    }

    fn mk_state_entry(key: &str, version: u64, value: serde_json::Value) -> SignerStateEntry {
        SignerStateEntry {
            version,
            key: key.to_string(),
            value: serde_json::to_vec(&value).unwrap(),
            signature: vec![],
        }
    }

    fn heartbeat_request(entries: Vec<SignerStateEntry>) -> HsmRequest {
        HsmRequest {
            fee_time_sec: 0,
            request_id: 0,
            context: None,
            raw: heartbeat_raw(),
            signer_state: entries,
            requests: vec![],
        }
    }

    fn signed_config_request(signer: &Signer, address: &str) -> pb::PendingRequest {
        use prost::Message;
        use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let pubkey = key.public_key().as_ref().to_vec();
        let payload = pb::GlConfig {
            close_to_addr: address.to_string(),
        }
        .encode_to_vec();
        let mut request = vec![0];
        request.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        request.extend_from_slice(&payload);
        let uri = "/greenlight.Node/Configure".to_string();
        // Request-context signatures cover the URI and timestamp too.
        let payload = crate::request_context::payload(&uri, &request, 0);
        let signature = key.sign(&rng, &payload).unwrap().as_ref().to_vec();
        let restriction = format!("pubkey={}", hex::encode(&pubkey));
        let rune = signer.create_rune(None, vec![vec![&restriction]]).unwrap();
        pb::PendingRequest {
            request,
            uri,
            pubkey,
            signature,
            rune: general_purpose::URL_SAFE.decode(rune).unwrap(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn rejected_messages_discard_unsigned_state_and_do_not_launder_it_later() {
        for raw in [
            hex::decode("0017000B48656c6c6f20776f726c64").unwrap(),
            vec![],
        ] {
            let signer = mk_signer(StateSignatureMode::Soft);
            let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
            let mut req = heartbeat_request(vec![mk_state_entry("state/injected", 1, json!(1))]);
            req.raw = raw;
            assert!(signer.process_request(req).await.is_err());
            assert_eq!(
                serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
                before
            );
            assert_eq!(signer.current_mode(), StateSignatureMode::Soft);
            let response = signer
                .process_request(heartbeat_request(vec![]))
                .await
                .unwrap();
            assert!(response
                .signer_state
                .iter()
                .all(|entry| entry.key != "state/injected"));
            assert_eq!(signer.current_mode(), StateSignatureMode::Hard);
        }
    }

    #[tokio::test]
    async fn failed_soft_request_can_retry_the_same_legacy_state_after_restart() {
        let store: Arc<dyn DeviceStorage> = Arc::new(MemoryDeviceStorage::default());
        let signer = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
        let key = signer
            .soft_migration
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .key
            .clone();
        let legacy = mk_state_entry("state/legacy", 1, json!(1));
        let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
        let mut req = heartbeat_request(vec![legacy.clone()]);
        req.raw = hex::decode("0017000B48656c6c6f20776f726c64").unwrap();
        assert!(signer.process_request(req).await.is_err());
        assert_eq!(
            serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
            before
        );
        assert!(store.load(&key).unwrap().is_none());
        assert_eq!(signer.current_mode(), StateSignatureMode::Soft);
        drop(signer);

        let restarted = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
        assert_eq!(restarted.current_mode(), StateSignatureMode::Soft);
        let response = restarted
            .process_request(heartbeat_request(vec![legacy]))
            .await
            .unwrap();
        let repaired = response
            .signer_state
            .iter()
            .find(|entry| entry.key == "state/legacy")
            .unwrap();
        restarted.verify_state_entry_signature(repaired).unwrap();
        assert_eq!(restarted.current_mode(), StateSignatureMode::Hard);
        assert_eq!(store.load(&key).unwrap().unwrap(), b"used");
        let next = signer_with_device_storage(store, 0, Network::Bitcoin).unwrap();
        assert_eq!(next.current_mode(), StateSignatureMode::Hard);
    }

    #[cfg(not(feature = "permissive"))]
    #[tokio::test]
    async fn failed_authorization_does_not_commit_incoming_state() {
        for mode in [StateSignatureMode::Soft, StateSignatureMode::Hard] {
            let signer = mk_signer(mode);
            let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
            let mut entry = mk_state_entry("state/incoming", 1, json!(1));
            if mode == StateSignatureMode::Hard {
                entry.signature = signer
                    .sign_state_payload(&entry.key, entry.version, &entry.value)
                    .unwrap();
            }
            let mut req = heartbeat_request(vec![entry]);
            // HsmdInit has no matching authenticated user command and is not
            // among the messages that the resolver accepts without context.
            req.raw = Signer::initreq().inner().as_vec();
            assert!(matches!(
                signer.process_request(req).await,
                Err(Error::Resolver(..))
            ));
            assert_eq!(
                serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
                before
            );
            assert_eq!(signer.current_mode(), mode);
        }
    }

    #[tokio::test]
    async fn failed_vls_handler_discards_incoming_state_and_context_updates() {
        for mode in [StateSignatureMode::Soft, StateSignatureMode::Hard] {
            let signer = mk_signer(mode);
            let address = "1BoatSLRHtKNngkdXEeobR76b53LETtpyT";
            let config = signed_config_request(&signer, address);
            assert!(signer.check_request_auth(vec![config.clone()])[0].is_ok());
            let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
            let mut entry = mk_state_entry("state/incoming", 1, json!(1));
            if mode == StateSignatureMode::Hard {
                entry.signature = signer
                    .sign_state_payload(&entry.key, entry.version, &entry.value)
                    .unwrap();
            }
            let mut req = heartbeat_request(vec![entry]);
            req.requests = vec![config.clone()];
            req.raw = vls_protocol::msgs::GetPerCommitmentPoint {
                commitment_number: 0,
            }
            .as_vec();
            req.context = Some(HsmRequestContext {
                node_id: signer.node_id(),
                dbid: 7,
                ..Default::default()
            });
            // Authorization allows this message, but VLS cannot load the missing
            // channel. The authenticated allowlist update precedes that failure.
            let err = signer.process_request(req).await.unwrap_err();
            assert!(err.to_string().contains("processing request:"), "{err}");
            assert_eq!(
                serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
                before
            );

            assert_eq!(signer.current_mode(), mode);

            let mut valid = heartbeat_request(vec![]);
            valid.requests = vec![config];
            let response = signer.process_request(valid).await.unwrap();
            let allowlist = response
                .signer_state
                .iter()
                .find(|entry| entry.key == format!("allowlists/{}", hex::encode(signer.node_id())))
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&allowlist.value).unwrap(),
                json!([address])
            );
            signer.verify_state_entry_signature(allowlist).unwrap();
            let committed: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
            assert!(committed.iter().any(|entry| entry.key == allowlist.key));
            assert!(committed.iter().all(|entry| entry.key != "state/incoming"));
            assert_eq!(signer.current_mode(), StateSignatureMode::Hard);
        }
    }

    #[tokio::test]
    async fn successful_vls_changes_are_signed_and_committed() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let mut req = heartbeat_request(vec![]);
        req.raw = vls_protocol::msgs::NewChannel {
            peer_id: vls_protocol::model::PubKey(signer.node_id().try_into().unwrap()),
            dbid: 1,
        }
        .as_vec();
        let response = signer.process_request(req).await.unwrap();
        let channel = response
            .signer_state
            .iter()
            .find(|entry| entry.key.starts_with("channels/"))
            .unwrap();
        signer.verify_state_entry_signature(channel).unwrap();
        let committed: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
        let persisted = committed
            .iter()
            .find(|entry| entry.key == channel.key)
            .unwrap();
        assert_eq!(persisted.value, channel.value);
        assert_eq!(persisted.signature, channel.signature);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn successful_requests_on_clones_do_not_lose_each_others_updates() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let spawn = |key: &'static str| {
            let signer = signer.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                let mut entry = mk_state_entry(key, 1, json!(1));
                entry.signature = signer
                    .sign_state_payload(&entry.key, entry.version, &entry.value)
                    .unwrap();
                barrier.wait().await;
                signer.process_request(heartbeat_request(vec![entry])).await
            })
        };
        let first = spawn("state/a");
        let second = spawn("state/b");
        let (a, b) = tokio::join!(first, second);
        a.unwrap().unwrap();
        b.unwrap().unwrap();
        let committed: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
        for key in ["state/a", "state/b"] {
            assert!(committed.iter().any(|entry| entry.key == key));
        }
    }

    fn signer_with_device_storage(
        store: Arc<dyn DeviceStorage>,
        secret: u8,
        network: Network,
    ) -> anyhow::Result<Signer> {
        Signer::new_with_config(
            vec![secret; 32],
            network,
            credentials::Nobody::default(),
            SignerConfig {
                state_signature_mode: StateSignatureMode::Soft,
                device_storage: Some(store),
                ..SignerConfig::default()
            },
        )
    }

    #[test]
    fn hard_is_the_default_and_both_production_modes_require_storage() {
        assert_eq!(
            SignerConfig::default().state_signature_mode,
            StateSignatureMode::Hard
        );
        for mode in [StateSignatureMode::Hard, StateSignatureMode::Soft] {
            let err = Signer::new_with_config(
                vec![0; 32],
                Network::Bitcoin,
                credentials::Nobody::default(),
                SignerConfig {
                    state_signature_mode: mode,
                    ..SignerConfig::default()
                },
            )
            .err()
            .unwrap();
            assert!(err
                .to_string()
                .contains("requires persistent device storage"));
        }
    }

    #[tokio::test]
    async fn soft_migration_rejects_subsequent_unsigned_additions_updates_and_tombstones() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let migrated = signer
            .process_request(heartbeat_request(vec![mk_state_entry(
                "state/test",
                1,
                json!(1),
            )]))
            .await
            .unwrap();
        assert_eq!(signer.current_mode(), StateSignatureMode::Hard);
        let repaired = migrated
            .signer_state
            .iter()
            .find(|e| e.key == "state/test")
            .unwrap();
        signer.verify_state_entry_signature(repaired).unwrap();

        let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
        for entry in [
            mk_state_entry("allowlists/injected", 0, json!([])),
            mk_state_entry("state/test", 2, json!(2)),
            mk_state_entry("state/test", u64::MAX, serde_json::Value::Null),
        ] {
            let err = signer
                .process_request(heartbeat_request(vec![entry]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("missing state signature"));
            assert_eq!(
                serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
                before
            );
        }
        // Signed echoes of the migration result are accepted after the switch.
        signer
            .process_request(heartbeat_request(migrated.signer_state))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn soft_migration_is_shared_across_clones() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let spawn = |key: &'static str| {
            let signer = signer.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                signer
                    .process_request(heartbeat_request(vec![mk_state_entry(key, 1, json!(1))]))
                    .await
            })
        };
        let first = spawn("state/a");
        let second = spawn("state/b");
        let (a, b) = tokio::join!(first, second);
        assert_eq!(
            usize::from(a.unwrap().is_ok()) + usize::from(b.unwrap().is_ok()),
            1
        );
    }

    #[tokio::test]
    async fn soft_migration_is_persisted_and_scoped_by_node_and_network() {
        let store: Arc<dyn DeviceStorage> = Arc::new(MemoryDeviceStorage::default());
        let signer = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
        signer
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap();
        drop(signer);
        let restarted = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
        assert_eq!(restarted.current_mode(), StateSignatureMode::Hard);
        assert_eq!(restarted.state_signature_mode, StateSignatureMode::Hard);
        assert_eq!(
            signer_with_device_storage(store.clone(), 1, Network::Bitcoin)
                .unwrap()
                .current_mode(),
            StateSignatureMode::Soft
        );
        assert_eq!(
            signer_with_device_storage(store, 0, Network::Regtest)
                .unwrap()
                .current_mode(),
            StateSignatureMode::Soft
        );
    }

    #[tokio::test]
    async fn malformed_or_invalid_snapshots_do_not_consume_soft_migration() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let mut malformed = mk_state_entry("state/test", 1, json!(1));
        malformed.value = b"{".to_vec();
        let mut invalid = mk_state_entry("state/test", 1, json!(1));
        invalid.signature = vec![1; COMPACT_SIGNATURE_LEN];
        let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
        for entry in [malformed, invalid] {
            assert!(signer
                .process_request(heartbeat_request(vec![entry]))
                .await
                .is_err());
            assert_eq!(
                serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
                before
            );
            assert_eq!(signer.current_mode(), StateSignatureMode::Soft);
        }
        signer
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn default_hard_signer_signs_its_own_initial_state() {
        let signer = Signer::new(
            vec![0; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();
        let response = signer
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap();
        assert!(!response.signer_state.is_empty());
        for entry in response.signer_state {
            signer.verify_state_entry_signature(&entry).unwrap();
        }
    }

    #[tokio::test]
    async fn any_soft_migration_marker_value_starts_in_hard() {
        for bytes in [b"".as_slice(), b"{".as_slice(), b"used".as_slice()] {
            let store: Arc<dyn DeviceStorage> = Arc::new(MemoryDeviceStorage::default());
            let signer = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
            let key = signer
                .soft_migration
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .key
                .clone();
            store.save(&key, bytes).unwrap();
            drop(signer);
            let restarted = signer_with_device_storage(store, 0, Network::Bitcoin).unwrap();
            let err = restarted
                .process_request(heartbeat_request(vec![mk_state_entry(
                    "state/injected",
                    0,
                    json!(1),
                )]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("missing state signature"));
        }
    }

    #[derive(Debug)]
    struct FailingDeviceStorage {
        fail_load: bool,
        fail_suffix: &'static str,
        saved: MemoryDeviceStorage,
    }

    impl DeviceStorage for FailingDeviceStorage {
        fn load(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
            if self.fail_load {
                return Err(anyhow!("device storage unavailable"));
            }
            self.saved.load(key)
        }

        fn save(&self, key: &str, value: &[u8]) -> anyhow::Result<()> {
            self.saved.save(key, value)?;
            // A filesystem can report an error after replacing the old bytes.
            if key.ends_with(self.fail_suffix) {
                return Err(anyhow!("device storage sync failed"));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn storage_failures_never_merge_unsigned_state_or_reopen_a_spent_migration() {
        let unavailable: Arc<dyn DeviceStorage> = Arc::new(FailingDeviceStorage {
            fail_load: true,
            fail_suffix: "/soft-migration",
            saved: MemoryDeviceStorage::default(),
        });
        assert!(signer_with_device_storage(unavailable, 0, Network::Bitcoin).is_err());

        let store: Arc<dyn DeviceStorage> = Arc::new(FailingDeviceStorage {
            fail_load: false,
            fail_suffix: "/soft-migration",
            saved: MemoryDeviceStorage::default(),
        });
        let signer = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
        let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
        let mut req = heartbeat_request(vec![mk_state_entry("state/legacy", 1, json!(1))]);
        req.raw = vls_protocol::msgs::NewChannel {
            peer_id: vls_protocol::model::PubKey(signer.node_id().try_into().unwrap()),
            dbid: 1,
        }
        .as_vec();
        let err = signer.process_request(req).await.unwrap_err();
        assert_eq!(signer.current_mode(), StateSignatureMode::Hard);
        assert!(err
            .to_string()
            .contains("persisting one-time Soft migration marker"));
        assert_eq!(
            serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
            before
        );
        signer
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap();
        let err = signer
            .process_request(heartbeat_request(vec![mk_state_entry(
                "state/injected",
                0,
                json!(1),
            )]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing state signature"));
        let restarted = signer_with_device_storage(store, 0, Network::Bitcoin).unwrap();
        assert_eq!(restarted.current_mode(), StateSignatureMode::Hard);
    }

    fn hard_signer_with_storage(device_storage: Arc<dyn DeviceStorage>) -> Signer {
        Signer::new_with_config(
            vec![0; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            SignerConfig {
                device_storage: Some(device_storage),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn signed_state_entry(
        signer: &Signer,
        key: &str,
        version: u64,
        value: serde_json::Value,
    ) -> SignerStateEntry {
        let mut entry = mk_state_entry(key, version, value);
        entry.signature = signer
            .sign_state_payload(key, version, &entry.value)
            .unwrap();
        entry
    }

    #[cfg(feature = "file-storage")]
    #[tokio::test]
    async fn watermark_survives_restart_and_checks_full_snapshots_before_merge() {
        let dir = tempfile::tempdir().unwrap();
        let open =
            || hard_signer_with_storage(Arc::new(FileDeviceStorage::new(dir.path()).unwrap()));
        let signer = open();
        let live = signed_state_entry(&signer, "state/live", 2, json!(2));
        let deleted = signed_state_entry(&signer, "state/deleted", u64::MAX, json!(null));
        let hint = mk_state_entry(
            "peers/02aa",
            0,
            json!({"peer_id": "02aa", "addr": "127.0.0.1:9735", "direction": "out"}),
        );
        let mut full = signer
            .process_request(heartbeat_request(vec![live.clone(), deleted.clone(), hint]))
            .await
            .unwrap()
            .signer_state;
        assert!(full.iter().all(|entry| !entry.key.starts_with(PEER_PREFIX)));
        full.extend([live, deleted]);
        let stale = signed_state_entry(&signer, "state/live", 1, json!(1));
        // Stale entries and omitted keys in an incremental update are safe in a warm runtime.
        signer
            .process_request(heartbeat_request(vec![stale.clone()]))
            .await
            .unwrap();
        drop(signer);

        let restarted = open();
        for (key, replacement, message) in [
            ("state/live", Some(stale), "fell from version"),
            ("state/live", None, "missing state entry"),
            (
                "state/live",
                Some(signed_state_entry(&restarted, "state/live", 2, json!(9))),
                "differs at version",
            ),
            (
                "state/deleted",
                Some(signed_state_entry(&restarted, "state/deleted", 3, json!(1))),
                "fell from version",
            ),
        ] {
            let mut candidate: Vec<_> = full
                .iter()
                .filter(|entry| entry.key != key)
                .cloned()
                .collect();
            candidate.extend(replacement);
            let error = restarted
                .process_request(heartbeat_request(candidate))
                .await
                .unwrap_err();
            assert!(matches!(error, Error::WatermarkViolation(_)));
            assert!(error.to_string().contains(message), "{error}");
        }
        let newer = signed_state_entry(&restarted, "state/live", 3, json!(3));
        *full
            .iter_mut()
            .find(|entry| entry.key == "state/live")
            .unwrap() = newer;
        restarted
            .process_request(heartbeat_request(full))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn partial_node_snapshot_is_not_repaired_with_seed_defaults() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let state: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
        let entry = state
            .into_iter()
            .find(|entry| entry.key.starts_with("nodestates/"))
            .unwrap();
        let signed = signed_state_entry(
            &signer,
            &entry.key,
            entry.version,
            serde_json::from_slice(&entry.value).unwrap(),
        );
        let error = signer
            .process_request(heartbeat_request(vec![signed]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("incomplete signer node records"));
    }

    #[tokio::test]
    async fn restored_channel_ids_distinguish_retries_from_new_channels() {
        use vls_protocol::{
            model::PubKey,
            msgs::{ForgetChannel, NewChannel},
        };

        let store = Arc::new(MemoryDeviceStorage::default());
        let open = || hard_signer_with_storage(store.clone());
        let signer = open();
        let peer = PubKey(signer.node_id().try_into().unwrap());
        let create = |dbid| HsmRequest {
            raw: NewChannel {
                peer_id: peer.clone(),
                dbid,
            }
            .as_vec(),
            ..Default::default()
        };
        signer
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap();
        signer.process_request(create(1)).await.unwrap();
        signer.process_request(create(3)).await.unwrap();
        signer
            .process_request(HsmRequest {
                raw: ForgetChannel {
                    node_id: peer.clone(),
                    dbid: 3,
                }
                .as_vec(),
                ..Default::default()
            })
            .await
            .unwrap();

        let snapshot: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
        drop(signer);
        let restarted = open();
        restarted
            .process_request(heartbeat_request(snapshot))
            .await
            .unwrap();
        assert!(restarted.process_request(create(1)).await.is_ok());
        assert!(restarted.process_request(create(2)).await.is_err());
        assert!(restarted.process_request(create(3)).await.is_err());
        assert!(restarted.process_request(create(4)).await.is_ok());
    }

    #[tokio::test]
    async fn ambiguous_watermark_write_blocks_clones_and_keeps_soft_spent() {
        let store = Arc::new(FailingDeviceStorage {
            fail_load: false,
            fail_suffix: "/watermark",
            saved: MemoryDeviceStorage::default(),
        });
        let signer = signer_with_device_storage(store.clone(), 0, Network::Bitcoin).unwrap();
        let before = serde_json::to_value(&*signer.state.lock().unwrap()).unwrap();
        let request = heartbeat_request(vec![mk_state_entry("state/legacy", 1, json!(1))]);
        let error = signer.process_request(request).await.unwrap_err();
        assert!(matches!(error, Error::WatermarkStorage(_)));
        assert_eq!(
            serde_json::to_value(&*signer.state.lock().unwrap()).unwrap(),
            before
        );
        let error = signer
            .clone()
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::WatermarkStorage(_)));
        let restarted = signer_with_device_storage(store, 0, Network::Bitcoin).unwrap();
        assert_eq!(restarted.current_mode(), StateSignatureMode::Hard);
        let error = restarted
            .process_request(heartbeat_request(vec![]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("watermark: missing state entry"));
    }

    #[tokio::test]
    async fn existing_watermark_prevents_switching_from_hard_to_soft() {
        let store = Arc::new(MemoryDeviceStorage::default());
        let hard = hard_signer_with_storage(store.clone());
        hard.process_request(heartbeat_request(vec![]))
            .await
            .unwrap();
        drop(hard);
        let signer = signer_with_device_storage(store, 0, Network::Bitcoin).unwrap();
        assert_eq!(signer.current_mode(), StateSignatureMode::Hard);
    }

    #[tokio::test]
    async fn backend_peer_hints_are_accepted_without_being_signed() {
        use crate::persist::{PeerEntry, State};

        let signer = mk_signer(StateSignatureMode::Hard);
        let mut backend = State::new();
        let mut hint = PeerEntry {
            peer_id: "02aa".into(),
            addr: "127.0.0.1:9735".into(),
            direction: "out".into(),
            features: "".into(),
        };
        backend.insert_or_update_peer(hint.clone()).unwrap();
        let response = signer
            .process_request(heartbeat_request(backend.clone().into()))
            .await
            .unwrap()
            .signer_state;
        assert!(response
            .iter()
            .all(|entry| !entry.key.starts_with(PEER_PREFIX)));
        let cached: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
        assert!(cached
            .iter()
            .any(|entry| entry.key == "peers/02aa" && entry.signature.is_empty()));
        hint.addr = "127.0.0.2:9735".into();
        backend.insert_or_update_peer(hint.clone()).unwrap();
        let mut entries: Vec<SignerStateEntry> = backend.into();
        let mut malformed = mk_state_entry("peers/02bb", 0, json!(null));
        malformed.value = b"{".to_vec();
        entries.push(malformed);
        let response = signer
            .process_request(heartbeat_request(entries))
            .await
            .unwrap();
        assert!(response
            .signer_state
            .iter()
            .all(|entry| !entry.key.starts_with(PEER_PREFIX)));
        let cached: Vec<SignerStateEntry> = signer.state.lock().unwrap().clone().into();
        let peers = cached
            .iter()
            .filter(|entry| entry.key.starts_with(PEER_PREFIX))
            .collect::<Vec<_>>();
        assert_eq!(peers.len(), 1);
        assert_eq!(
            serde_json::from_slice::<PeerEntry>(&peers[0].value).unwrap(),
            hint
        );
        assert!(peers[0].signature.is_empty());
    }

    #[cfg(feature = "backup")]
    #[test]
    fn periodic_backup_rejects_zero_updates() {
        assert!(SignerBackupConfig::periodic("backup.json", 0).is_err());

        let signer = Signer::new_with_config(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            SignerConfig {
                state_signature_mode: StateSignatureMode::Soft,
                state_signature_override: None,
                fee_budget_limits: FeeBudgetLimits::default(),
                device_storage: Some(Arc::new(MemoryDeviceStorage::default())),
                backup: Some(SignerBackupConfig {
                    path: "backup.json".into(),
                    strategy: SignerBackupStrategy::Periodic { updates: 0 },
                }),
                ..SignerConfig::default()
            },
        );

        assert!(signer
            .err()
            .unwrap()
            .to_string()
            .contains("periodic signer backup updates must be greater than zero"));
    }

    /// We should not sign messages that we get from the node, since
    /// we're using the sign_message RPC message to create TLS
    /// certificate attestations. We can remove this limitation once
    /// we switch over to a salted hash when signing those
    /// attestations.
    #[tokio::test]
    async fn test_sign_message_rejection() {
        let signer = Signer::new(
            vec![0 as u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        let msg = hex::decode("0017000B48656c6c6f20776f726c64").unwrap();
        assert!(signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: msg,
                signer_state: vec![],
                requests: Vec::new(),
            })
            .await
            .is_err());
    }

    /// We should reject a signing request with an empty message.
    #[tokio::test]
    async fn test_empty_message() {
        let signer = Signer::new(
            vec![0 as u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        assert_eq!(
            signer
                .process_request(HsmRequest {
                    fee_time_sec: 0,
                    request_id: 0,
                    context: None,
                    raw: vec![],
                    signer_state: vec![],
                    requests: Vec::new(),
                })
                .await
                .unwrap_err()
                .to_string(),
            *"protocol error: short read"
        )
    }

    #[test]
    fn test_state_signature_roundtrip() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let mut entry = mk_state_entry("state/test", 1, json!({"v": 1}));
        entry.signature = signer
            .sign_state_payload(&entry.key, entry.version, &entry.value)
            .unwrap();
        assert!(signer.verify_state_entry_signature(&entry).is_ok());
    }

    #[tokio::test]
    async fn test_soft_mode_accepts_missing_signature_and_repairs() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let key = "state/test".to_string();
        let req = HsmRequest {
            fee_time_sec: 0,
            request_id: 42,
            context: None,
            raw: heartbeat_raw(),
            signer_state: vec![mk_state_entry(&key, 1, json!({"v": 1}))],
            requests: vec![],
        };
        let response = signer.process_request(req).await.unwrap();
        let repaired = response
            .signer_state
            .iter()
            .find(|e| e.key == key)
            .expect("expected repaired entry in diff");
        assert_eq!(repaired.signature.len(), COMPACT_SIGNATURE_LEN);
    }

    #[tokio::test]
    async fn test_soft_mode_rejects_invalid_signature() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let mut entry = mk_state_entry("state/test", 1, json!({"v": 1}));
        entry.signature = vec![1u8; COMPACT_SIGNATURE_LEN];
        let err = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![entry],
                requests: vec![],
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid state signature"));
    }

    #[tokio::test]
    async fn test_hard_mode_rejects_missing_signature() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let err = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![mk_state_entry("state/test", 1, json!({"v": 1}))],
                requests: vec![],
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing state signature"));
    }

    #[tokio::test]
    async fn test_hard_mode_rejects_invalid_signature() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let mut entry = mk_state_entry("state/test", 1, json!({"v": 1}));
        entry.signature = vec![2u8; COMPACT_SIGNATURE_LEN];
        let err = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![entry],
                requests: vec![],
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid state signature"));
    }

    #[tokio::test]
    async fn test_hard_mode_accepts_valid_signature() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let mut entry = mk_state_entry("state/test", 1, json!({"v": 1}));
        entry.signature = signer
            .sign_state_payload(&entry.key, entry.version, &entry.value)
            .unwrap();

        let res = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![entry],
                requests: vec![],
            })
            .await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_off_mode_accepts_invalid_and_missing_signatures() {
        let signer = mk_signer(StateSignatureMode::Off);
        let mut invalid = mk_state_entry("state/invalid", 1, json!({"v": 1}));
        invalid.signature = vec![3u8; COMPACT_SIGNATURE_LEN];
        let missing = mk_state_entry("state/missing", 1, json!({"v": 2}));
        let res = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![invalid, missing],
                requests: vec![],
            })
            .await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_soft_mode_override_accepts_invalid_across_requests() {
        let signer = mk_signer_with_override(StateSignatureMode::Soft, Some("test override"));

        let mut invalid1 = mk_state_entry("state/invalid1", 1, json!({"v": 1}));
        invalid1.signature = vec![4u8; COMPACT_SIGNATURE_LEN];
        signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 1,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![invalid1],
            requests: vec![],
            })
            .await
            .unwrap();
        let snapshot1: Vec<SignerStateEntry> = {
            let state_guard = signer.state.lock().unwrap();
            state_guard.clone().into()
        };
        let persisted1 = snapshot1.iter().find(|e| e.key == "state/invalid1").unwrap();
        assert_eq!(persisted1.signature, vec![4u8; COMPACT_SIGNATURE_LEN]);

        let mut invalid2 = mk_state_entry("state/invalid2", 1, json!({"v": 2}));
        invalid2.signature = vec![5u8; COMPACT_SIGNATURE_LEN];
        let res2 = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 2,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![invalid2],
                requests: vec![],
            })
            .await;
        assert!(res2.is_ok());

        let snapshot2: Vec<SignerStateEntry> = {
            let state_guard = signer.state.lock().unwrap();
            state_guard.clone().into()
        };
        let persisted2 = snapshot2.iter().find(|e| e.key == "state/invalid2").unwrap();
        assert_eq!(persisted2.signature, vec![5u8; COMPACT_SIGNATURE_LEN]);
    }

    #[tokio::test]
    async fn test_hard_mode_override_accepts_missing_across_requests() {
        let signer = mk_signer_with_override(StateSignatureMode::Hard, Some("test override"));

        for (key, request_id) in [("state/missing1", 10u32), ("state/missing2", 11u32)] {
            signer
                .process_request(HsmRequest {
                    fee_time_sec: 0,
                    request_id,
                    context: None,
                    raw: heartbeat_raw(),
                    signer_state: vec![mk_state_entry(key, 1, json!({"v": request_id}))],
                    requests: vec![],
                })
                .await
                .unwrap();
            let snapshot: Vec<SignerStateEntry> = {
                let state_guard = signer.state.lock().unwrap();
                state_guard.clone().into()
            };
            let persisted = snapshot.iter().find(|entry| entry.key == key).unwrap();
            assert_eq!(persisted.signature.len(), COMPACT_SIGNATURE_LEN);
        }
    }

    #[tokio::test]
    async fn test_hard_mode_override_accepts_invalid_signature() {
        let signer = mk_signer_with_override(StateSignatureMode::Hard, Some("test override"));
        let mut invalid = mk_state_entry("state/invalid-hard", 1, json!({"v": 3}));
        invalid.signature = vec![6u8; COMPACT_SIGNATURE_LEN];

        signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 12,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![invalid],
                requests: vec![],
            })
            .await
            .unwrap();

        let snapshot: Vec<SignerStateEntry> = {
            let state_guard = signer.state.lock().unwrap();
            state_guard.clone().into()
        };
        let persisted = snapshot
            .iter()
            .find(|entry| entry.key == "state/invalid-hard")
            .unwrap();
        assert_eq!(persisted.signature, vec![6u8; COMPACT_SIGNATURE_LEN]);
    }

    #[tokio::test]
    async fn test_override_preserves_invalid_signature_without_touching_valid_signature() {
        let signer = mk_signer_with_override(StateSignatureMode::Soft, Some("repair"));

        let mut valid = mk_state_entry("state/valid", 1, json!({"v": 1}));
        valid.signature = signer
            .sign_state_payload(&valid.key, valid.version, &valid.value)
            .unwrap();
        let mut invalid = mk_state_entry("state/invalid", 1, json!({"v": 2}));
        invalid.signature = vec![7u8; COMPACT_SIGNATURE_LEN];

        signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 13,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![valid.clone(), invalid],
                requests: vec![],
            })
            .await
            .unwrap();

        let snapshot: Vec<SignerStateEntry> = {
            let state_guard = signer.state.lock().unwrap();
            state_guard.clone().into()
        };

        let persisted_valid = snapshot.iter().find(|entry| entry.key == "state/valid").unwrap();
        let preserved_invalid = snapshot
            .iter()
            .find(|entry| entry.key == "state/invalid")
            .unwrap();

        assert_eq!(persisted_valid.signature, valid.signature);
        assert_eq!(preserved_invalid.signature, vec![7u8; COMPACT_SIGNATURE_LEN]);
    }

    #[test]
    fn test_override_rejected_when_mode_off() {
        let signer = Signer::new_with_config(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            SignerConfig {
                state_signature_mode: StateSignatureMode::Off,
                state_signature_override: Some(test_override_config(Some("test"))),
                ..SignerConfig::default()
            },
        );
        let err = signer.err().unwrap().to_string();
        assert!(err.contains("incompatible with state signature mode off"));
    }

    #[test]
    fn test_override_rejected_for_invalid_ack() {
        let signer = Signer::new_with_config(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            SignerConfig {
                state_signature_mode: StateSignatureMode::Soft,
                state_signature_override: Some(StateSignatureOverrideConfig {
                    ack: "WRONG".to_string(),
                    note: None,
                }),
                device_storage: Some(Arc::new(MemoryDeviceStorage::default())),
                ..SignerConfig::default()
            },
        );
        let err = signer.err().unwrap().to_string();
        assert!(err.contains("invalid state signature override ack"));
    }

    #[tokio::test]
    async fn test_malformed_state_value_returns_error() {
        let signer = mk_signer(StateSignatureMode::Soft);
        let entry = SignerStateEntry {
            version: 1,
            key: "nodes/bad".to_string(),
            value: b"{".to_vec(),
            signature: vec![],
        };
        let err = signer
            .process_request(HsmRequest {
                fee_time_sec: 0,
                request_id: 0,
                context: None,
                raw: heartbeat_raw(),
                signer_state: vec![entry],
                requests: vec![],
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Failed to decode signer state"));
    }

    #[test]
    fn test_sign_message_max_size() {
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        // We test if we reject a message that is too long.
        let msg = [0u8; u16::MAX as usize + 1];
        assert_eq!(
            signer.sign_message(msg.to_vec()).unwrap_err().to_string(),
            format!("Message exceeds max len of {}", u16::MAX)
        );
    }

    /// Some users were relying on the broken behavior of
    /// `bip32_ext_key`. We need to ensure that the behavior remains
    /// stable for the time being until we have ensured no users of it
    /// remain.
    #[test]
    fn test_legacy_bip32_key() {
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        let bip32 = signer.legacy_bip32_ext_key();
        let expected: Vec<u8> = vec![
            4, 136, 178, 30, 2, 175, 86, 45, 251, 0, 0, 0, 0, 119, 232, 160, 181, 114, 16, 182, 23,
            70, 246, 204, 254, 122, 233, 131, 242, 174, 134, 193, 120, 104, 70, 176, 202, 168, 243,
            142, 127, 239, 60, 157, 212, 3, 162, 85, 18, 86, 240, 176, 177, 84, 94, 241, 92, 64,
            175, 69, 165, 146, 101, 79, 180, 195, 27, 117, 8, 66, 110, 100, 36, 246, 115, 48, 193,
            189, 3, 247, 195, 58, 236, 143, 230, 177, 91, 217, 66, 67, 19, 204, 22, 96, 65, 140,
            86, 195, 109, 50, 228, 94, 193, 173, 103, 252, 196, 192, 173, 243, 223,
        ];

        assert_eq!(bip32, expected);
    }

    /// We want to ensure that we can not generate a rune that is unrestricted
    /// on the public key "pubkey=<public-key-of-devices-tls-cert>".
    #[test]
    fn test_rune_expects_pubkey() {
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        let alt = "pubkey=112233";
        let wrong_alt = "pubkey^112233";

        // Check empty restrictions.
        assert!(signer.create_rune(None, vec![]).is_err());

        // Check wrong restriction.
        assert!(signer.create_rune(None, vec![vec![wrong_alt]]).is_err());

        // Check good restriction.
        assert!(signer.create_rune(None, vec![vec![alt]]).is_ok());

        // Check at least one alternative in one restriction.
        assert!(signer
            .create_rune(None, vec![vec![wrong_alt], vec![wrong_alt, alt]])
            .is_ok());
    }

    #[tokio::test]
    async fn pairing_approval_mints_a_device_bound_rune_with_the_approved_methods() {
        use ring::rand::SystemRandom;
        use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

        let signer = mk_signer(StateSignatureMode::Off);
        let rng = SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).unwrap();
        let attester = EcdsaKeyPair::from_pkcs8(algorithm, pkcs8.as_ref(), &rng).unwrap();
        let attester_key = attester.public_key().as_ref();
        let attester_binding = format!("pubkey={}", hex::encode(attester_key));
        let attester_rune = signer
            .create_rune(None, vec![vec![&attester_binding]])
            .unwrap();

        let device_key = crate::tls::generate_ecdsa_key_pair();
        let device_id = hex::encode(device_key.public_key_raw());
        let binding = format!("pubkey={device_id}");
        let request = |restrictions: String| {
            let timestamp = 0;
            let device_name = "paired device";
            let mut data = vec![];
            data.put(device_id.as_bytes());
            data.put_u64(timestamp);
            data.put(signer.node_id().as_slice());
            data.put(device_name.as_bytes());
            data.put(restrictions.as_bytes());
            let sig = attester.sign(&rng, &data).unwrap().as_ref().to_vec();
            ApprovePairingRequest {
                device_id: device_id.clone(),
                timestamp,
                device_name: device_name.to_string(),
                restrictions,
                sig,
                pubkey: attester_key.to_vec(),
                rune: attester_rune.clone(),
            }
        };

        let (tx, mut rx) = mpsc::channel(1);
        let restrictions = format!("{binding}&method^list|method=getinfo");
        signer
            .process_pairing_approval(1, request(restrictions), tx.clone())
            .await
            .unwrap();
        let Some(signer_response::Response::ApprovePairing(approval)) =
            rx.recv().await.unwrap().response
        else {
            panic!("expected a pairing approval");
        };
        assert_eq!(approval.device_id, device_id);

        let rune = general_purpose::URL_SAFE.decode(approval.rune).unwrap();
        let verify = |uri: &str, pubkey: &[u8]| {
            signer.verify_rune(PendingRequest {
                uri: uri.to_string(),
                pubkey: pubkey.to_vec(),
                rune: rune.clone(),
                ..Default::default()
            })
        };
        assert!(verify("/cln.Node/ListFunds", device_key.public_key_raw()).is_ok());
        assert!(verify("/cln.Node/Getinfo", device_key.public_key_raw()).is_ok());
        assert!(verify("/cln.Node/Pay", device_key.public_key_raw()).is_err());
        assert!(verify("/cln.Node/ListFunds", attester_key).is_err());

        let wrong_device_binding = request(attester_binding);
        let error = signer
            .process_pairing_approval(2, wrong_device_binding, tx.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::ApprovePairingRequestError(_))
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn test_rune_expansion() {
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();
        let rune = "wjEjvKoFJToMLBv4QVbJpSbMoGFlnYVxs8yy40PIBgs9MC1nbDAmcHVia2V5PTAwMDAwMA==";

        let new_rune = signer
            .create_rune(Some(rune), vec![vec!["method^get"]])
            .unwrap();
        let stream = Rune::from_base64(&new_rune).unwrap().to_string();
        assert!(stream.contains("0-gl0&pubkey=000000&method^get"))
    }

    #[test]
    fn test_rune_bytes_validate_restrictions_after_the_binary_authcode() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let authcode = [0xff; RUNE_AUTHCODE_LEN];
        assert!(validate_rune_bytes(&authcode[..RUNE_AUTHCODE_LEN - 1]).is_err());
        assert!(validate_rune_bytes(&authcode).is_ok());

        let mut rune = authcode.to_vec();
        rune.extend_from_slice("method=café&pubkey=000000".as_bytes());
        let encoded = general_purpose::URL_SAFE.encode(&rune);
        let err = signer
            .verify_rune(pb::PendingRequest {
                rune,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.to_string(), "rune restrictions must be ASCII");
        assert!(signer.create_rune(Some(&encoded), vec![]).is_err());
    }

    #[test]
    fn test_create_rune_rejects_non_ascii_restrictions() {
        let signer = mk_signer(StateSignatureMode::Hard);
        let pubkey = vec!["pubkey=000000"];
        let alternatives = vec!["method=café", "method^get"];
        assert!(signer
            .create_rune(None, vec![pubkey.clone(), alternatives.clone()])
            .is_err());

        let rune = signer.create_rune(None, vec![pubkey]).unwrap();
        assert!(signer.create_rune(Some(&rune), vec![alternatives]).is_err());
    }

    #[test]
    fn test_grpc_payload_validates_frame_header_and_length() {
        assert!(grpc_payload(&[]).is_err());
        assert!(grpc_payload(&[0; 4]).is_err());
        assert!(grpc_payload(&[1, 0, 0, 0, 0]).is_err());
        assert!(grpc_payload(&[0, 0, 0, 0, 2, 1]).is_err());
        assert!(grpc_payload(&[0, 0, 0, 0, 0, 1]).is_err());
        assert_eq!(grpc_payload(&[0; 5]).unwrap(), &[] as &[u8]);
        assert_eq!(grpc_payload(&[0, 0, 0, 0, 2, 1, 2]).unwrap(), &[1, 2]);
    }

    #[test]
    fn test_rune_checks_method() {
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            credentials::Nobody::default(),
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        // This is just a placeholder public key, could also be a different one;
        let pubkey = signer.node_id();
        let pubkey_rest = format!("pubkey={}", hex::encode(&pubkey));

        // Create a rune that allows methods that start with `create`.
        let rune = signer
            .create_rune(None, vec![vec![&pubkey_rest], vec!["method^create"]])
            .unwrap();

        // A method/uri that starts with `create` is ok.
        let uri = "/cln.Node/CreateInvoice".to_string();
        let r = pb::PendingRequest {
            request: vec![],
            uri,
            signature: vec![],
            pubkey: pubkey.clone(),
            timestamp: 0,
            rune: general_purpose::URL_SAFE.decode(&rune).unwrap(),
        };
        assert!(signer.verify_rune(r).is_ok());

        // method/uri `Pay` is not allowed by the rune.
        let uri = "/cln.Node/Pay".to_string();
        let r = pb::PendingRequest {
            request: vec![],
            uri,
            signature: vec![],
            pubkey: pubkey.clone(),
            timestamp: 0,
            rune: general_purpose::URL_SAFE.decode(&rune).unwrap(),
        };
        assert!(signer.verify_rune(r).is_err());

        // The `greenlight.Node` service also needs to be accepted for
        // setting the `close_to_addr`.
        let uri = "/greenlight.Node/CreateInvoice".to_string();
        let r = pb::PendingRequest {
            request: vec![],
            uri,
            signature: vec![],
            pubkey: pubkey.clone(),
            timestamp: 0,
            rune: general_purpose::URL_SAFE.decode(&rune).unwrap(),
        };
        assert!(signer.verify_rune(r).is_ok());

        // A service other than `cln.Node` and `greenlight.Node` is
        // not allowed.
        let uri = "/wrong.Service/CreateInvoice".to_string();
        let r = pb::PendingRequest {
            request: vec![],
            uri,
            signature: vec![],
            pubkey: pubkey.clone(),
            timestamp: 0,
            rune: general_purpose::URL_SAFE.decode(&rune).unwrap(),
        };
        assert!(signer.verify_rune(r).is_err());
    }

    #[test]
    fn test_empty_rune_is_valid() {
        let creds = credentials::Nobody::default();
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            creds,
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        // This is just a placeholder public key, could also be a different one;
        let pubkey = signer.node_id();
        let pubkey_rest = format!("pubkey={}", hex::encode(&pubkey));

        let rune = signer.create_rune(None, vec![vec![&pubkey_rest]]).unwrap();
        let uri = "/cln.Node/Pay".to_string();
        assert!(signer
            .verify_rune(crate::pb::PendingRequest {
                request: vec![],
                uri,
                signature: vec![],
                pubkey,
                timestamp: 0,
                rune: general_purpose::URL_SAFE.decode(rune).unwrap(),
            })
            .is_ok());
    }

    #[test]
    fn test_empty_rune_checks_pubkey() {
        let creds = credentials::Nobody::default();
        let signer = Signer::new(
            vec![0u8; 32],
            Network::Bitcoin,
            creds,
            Arc::new(MemoryDeviceStorage::default()),
        )
        .unwrap();

        // This is just a placeholder public key, could also be a different one;
        let pubkey = signer.node_id();
        let pubkey_rest = format!("pubkey={}", hex::encode(&pubkey));

        let rune = signer.create_rune(None, vec![vec![&pubkey_rest]]).unwrap();
        let uri = "/cln.Node/Pay".to_string();
        assert!(signer
            .verify_rune(crate::pb::PendingRequest {
                request: vec![],
                uri,
                signature: vec![],
                pubkey: hex::decode("33aabb").unwrap(),
                timestamp: 0,
                rune: general_purpose::URL_SAFE.decode(rune).unwrap(),
            })
            .is_err());
    }
}
