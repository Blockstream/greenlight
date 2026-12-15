//! Fee limits for invoice preapproval and on-chain signing. VLS retains
//! payment accounting; routing_policy supplies its amount-dependent allowance.

use crate::pb::HsmRequestContext;
use anyhow::{anyhow, bail, Context, Result};
use lightning_signer::bitcoin::{psbt::Psbt, Transaction, Txid};
use lightning_signer::channel::{Channel, ChannelId, ChannelSlot};
use lightning_signer::node::Node;
use lightning_signer::util::velocity::VelocityControl;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use vls_protocol::model::Htlc;
use vls_protocol::msgs::Message;

/// Fee ceilings chosen by the signer operator. On-chain caps are independent
/// of policy filters.
/// The routing cap uses VLS's payment-balance policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeBudgetLimits {
    /// Minimum routing fee allowance per payment hash, in msat.
    pub payment_fee_exempt_msat: u64,
    /// Percentage routing fee allowance, in parts per million (5,000 = 0.5%).
    /// The effective allowance is the larger of this and the exemption.
    pub max_payment_fee_ppm: u32,
    /// Actual miner fee when accepting a commitment, including trimmed HTLC
    /// value.
    pub max_commitment_fee_sat: u64,
    /// Actual miner fee per cooperative close. Zero permits no miner fee.
    pub max_mutual_close_fee_sat: u64,
}

impl Default for FeeBudgetLimits {
    fn default() -> Self {
        Self {
            payment_fee_exempt_msat: 1_000_000,
            max_payment_fee_ppm: Self::DEFAULT_PAYMENT_FEE_PPM,
            // Provisional miner-fee ceiling: e.g. 49,600 sat base fee for an anchor
            // commitment with five HTLC outputs at 100 sat/vB, plus 50k dust.
            max_commitment_fee_sat: 100_000,
            // Provisional miner-fee ceiling: e.g. 200 vB at 250 sat/vB.
            max_mutual_close_fee_sat: 50_000,
        }
    }
}

impl FeeBudgetLimits {
    pub const DEFAULT_PAYMENT_FEE_PPM: u32 = 5_000;

    /// Maximum fee for an approved principal, shared by the signer and clients.
    pub fn payment_fee_msat(&self, amount_msat: u64) -> Result<u64> {
        Ok(self.payment_fee_exempt_msat.max(Self::fee_for_ppm_msat(
            amount_msat,
            self.max_payment_fee_ppm,
        )?))
    }

    fn fee_for_ppm_msat(amount_msat: u64, ppm: u32) -> Result<u64> {
        u64::try_from(u128::from(amount_msat) * u128::from(ppm) / 1_000_000)
            .context("routing fee overflow")
    }

    /// Normalize the wire percentage to the nearest ppm; truncate fees to msat.
    pub fn fee_for_percent_msat(amount_msat: u64, percent: f32) -> Result<u64> {
        let ppm = (f64::from(percent) * 10_000.0).round();
        if percent < 0.0 || !ppm.is_finite() || ppm > f64::from(u32::MAX) {
            bail!("invalid routing fee percentage");
        }

        Self::fee_for_ppm_msat(amount_msat, ppm as u32)
    }
}

fn cln_fee_limit_msat(amount: u64, maxfee: Option<u64>, percent: f64, exempt: u64) -> Result<u64> {
    if let Some(fee) = maxfee {
        return Ok(fee); // CLN's absolute limit replaces percentage and exemption defaults.
    }
    // CLN parses millionths of a percent, then truncates to whole ppm.
    let ppm = (percent * 1_000_000.0).round() as u64 / 100;
    if percent < 0.0 || !percent.is_finite() || ppm > u64::from(u32::MAX) {
        bail!("invalid payment fee percentage");
    }

    Ok(exempt.max(FeeBudgetLimits::fee_for_ppm_msat(amount, ppm as u32)?))
}

// Outside permissive authentication fallback: reject unsafe fee limits before
// CLN offers HTLCs, rather than rejecting the commitment that adds them.
pub(super) fn check_payment_preapproval(
    message: &Message,
    requests: &[super::model::Request],
    limits: FeeBudgetLimits,
) -> Result<()> {
    use lightning_signer::invoice::InvoiceAttributes;
    let Message::PreapproveInvoice(message) = message else {
        return Ok(());
    };
    let invoice = super::auth::parse_invoice(std::str::from_utf8(&message.invstring.0)?)?;
    let amount = |chosen| match invoice.amount_milli_satoshis() {
        0 => chosen,
        amount => amount,
    };
    for request in requests {
        use super::model::Request;
        let matches = |candidate: &str| super::auth::same_invoice(&message.invstring.0, candidate);
        let (amount, fee) = match request {
            Request::Pay(r) if matches(&r.bolt11) => {
                let amount = amount(r.amount_msat.as_ref().map_or(0, |a| a.msat));

                (
                    amount,
                    cln_fee_limit_msat(
                        amount,
                        r.maxfee.as_ref().map(|a| a.msat),
                        r.maxfeepercent.unwrap_or(0.5),
                        r.exemptfee.as_ref().map_or(5_000, |a| a.msat),
                    )?,
                )
            }
            Request::Xpay(r) if matches(&r.invstring) => {
                let amount = amount(r.amount_msat.as_ref().map_or(0, |a| a.msat));

                (
                    amount,
                    cln_fee_limit_msat(
                        r.partial_msat.as_ref().map_or(amount, |a| a.msat),
                        r.maxfee.as_ref().map(|a| a.msat),
                        1.0,
                        5_000,
                    )?,
                )
            }
            Request::TrampolinePay(r) if matches(&r.bolt11) => {
                let amount = amount(r.amount_msat);
                let percent = if r.maxfeepercent == 0.0 {
                    FeeBudgetLimits::DEFAULT_PAYMENT_FEE_PPM as f32 / 10_000.0
                } else {
                    r.maxfeepercent
                };

                (
                    amount,
                    FeeBudgetLimits::fee_for_percent_msat(amount, percent)?,
                )
            }
            _ => continue,
        };
        let cap = limits.payment_fee_msat(amount)?;
        if fee > cap {
            bail!("requested fee limit {fee} msat exceeds payment allowance {cap} msat");
        }
    }
    Ok(())
}

fn sum(values: impl IntoIterator<Item = u64>) -> Result<u64> {
    values.into_iter().try_fold(0u64, |a, b| {
        a.checked_add(b)
            .ok_or_else(|| anyhow!("fee accounting overflow"))
    })
}

fn check_fee(input_sat: u64, output_sat: u64, cap_sat: u64, kind: &str) -> Result<()> {
    let fee_sat = input_sat
        .checked_sub(output_sat)
        .ok_or_else(|| anyhow!("{kind} outputs exceed input"))?;
    if fee_sat > cap_sat {
        bail!("{kind} fee {fee_sat} sat exceeds hard budget {cap_sat} sat");
    }
    Ok(())
}

// Count the actual miner fee, including trimmed outputs. The hsmd protocol
// supplies only untrimmed HTLCs, so dust cannot be subtracted reliably here.
fn check_tx(tx: &Transaction, input_sat: u64, cap_sat: u64, kind: &str) -> Result<()> {
    check_fee(
        input_sat,
        sum(tx.output.iter().map(|o| o.value.to_sat()))?,
        cap_sat,
        kind,
    )
}

// A proposal near a boundary can cover two adjacent VLS buckets.
// This margin is shorter than half the smallest bucket (five minutes).
const FEE_BUCKET_MARGIN_SECS: u64 = 60;

#[derive(Debug, Deserialize, Serialize)]
struct FeeReceipt {
    bucket: u64,
    msat: u64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct FeeHistory {
    receipts: BTreeMap<Txid, FeeReceipt>,
    // The part of the oldest bucket still protected by clock uncertainty.
    expiring_msat: u64,
}

#[derive(Debug)]
pub(super) struct WalletFees {
    control: VelocityControl,
    history: FeeHistory,
}

impl WalletFees {
    pub(super) fn persist(self, state: &mut crate::persist::State, node_id: &[u8]) -> Result<()> {
        state.update_wallet_fees(
            node_id,
            self.control.into(),
            serde_json::to_value(self.history)?,
        )
    }

    /// Charge in the latest plausible bucket and expire only what the
    /// earliest plausible clock would expire. The node controls the proposed
    /// time, so neither backdating nor advancing it may increase the budget.
    fn advance(&mut self, proposed: u64, now: u64) -> Result<()> {
        let fees = &mut self.control;
        let interval = u64::from(fees.bucket_interval);
        let bucket = |time: u64| time - time % interval;
        let local = bucket(now);
        let (earliest, latest) = if proposed == 0 {
            (local, local) // Legacy plugin.
        } else {
            let lower = proposed.saturating_sub(FEE_BUCKET_MARGIN_SECS);
            let upper = proposed
                .checked_add(FEE_BUCKET_MARGIN_SECS)
                .context("wallet fee timestamp overflow")?;
            (bucket(lower), bucket(upper))
        };
        // A delayed request is valid throughout either proposed bucket.
        // Only the shared bounds drive the signed state transition.
        if !(earliest..=latest).contains(&local) {
            bail!("wallet fee bucket incompatible with local clock");
        }

        let window = interval * fees.buckets.len() as u64;
        if earliest >= fees.start_sec {
            let oldest = fees
                .buckets
                .last_mut()
                .context("missing wallet fee buckets")?;
            *oldest = oldest
                .checked_sub(self.history.expiring_msat)
                .context("invalid expiring wallet fees")?;
            self.history.expiring_msat = 0;
            fees.insert(earliest, 0);
        }
        // When the proposal spans two buckets, retain the outgoing fees
        // (including legacy fees) until a later proposal rules out the
        // earlier bucket.
        if latest.saturating_sub(fees.start_sec) >= interval {
            self.history.expiring_msat =
                *fees.buckets.last().context("missing wallet fee buckets")?;
            fees.insert(latest, 0);
            let oldest = fees
                .buckets
                .last_mut()
                .context("missing wallet fee buckets")?;
            *oldest = oldest
                .checked_add(self.history.expiring_msat)
                .context("wallet fee overflow")?;
        }
        self.history.receipts.retain(|_, receipt| {
            let age = fees.start_sec.saturating_sub(receipt.bucket);
            age < window || (age == window && self.history.expiring_msat != 0)
        });
        Ok(())
    }
}

pub(super) fn wallet_psbt(message: &Message) -> Option<&Psbt> {
    match message {
        Message::SignWithdrawal(m) => Some(m.psbt.0.psbt()),
        Message::SignHtlcTxMingle(m) => Some(m.psbt.0.psbt()),
        Message::SignAnchorspend(m) => Some(m.psbt.0.psbt()),
        _ => None,
    }
}

/// VLS can approve an unknown destination before it checks fee velocity.
/// Always enforce the miner fee here, then let VLS run its own checks on
/// the request-local node. Only a successful new charge is persisted.
pub(super) fn stage_wallet_fee(
    psbt: &Psbt,
    node: &Node,
    proposed: u64,
    state: &crate::persist::State,
) -> Result<Option<WalletFees>> {
    let fee_msat = psbt
        .fee()
        .context("calculating wallet transaction fee")?
        .to_sat()
        .checked_mul(1000)
        .context("wallet fee overflows msat")?;
    let txid = psbt.unsigned_tx.compute_txid();
    let now = node.get_clock().now().as_secs();
    let control = node.get_state().fee_velocity_control.clone();
    let interval = u64::from(control.bucket_interval);
    // On a policy reset VLS clears the in-memory control before
    // State::update_node can drop the corresponding persisted receipts.
    let history = if control.velocity() == 0 {
        FeeHistory::default()
    } else {
        state
            .wallet_fees(&node.get_id().serialize())
            .map(FeeHistory::deserialize)
            .transpose()?
            .unwrap_or_default()
    };
    let mut fees = WalletFees { control, history };

    let (mut validation, staged) = if let Some(receipt) = fees.history.receipts.get(&txid) {
        // The unsigned txid commits to the outpoints and outputs, but not
        // the input values supplied in the PSBT.
        if receipt.msat != fee_msat {
            bail!("wallet retry changed the transaction fee");
        }
        // VLS adds the fee during validation. Remove only this transaction's
        // prior charge from its scratch copy, even when the budget is full.
        let mut validation = fees.control;
        let age = validation
            .start_sec
            .checked_sub(receipt.bucket)
            .context("invalid wallet fee bucket")?;
        let index = (age / interval) as usize;
        // A fee awaiting expiry shares the oldest bucket.
        let bucket = if index == validation.buckets.len() && fees.history.expiring_msat >= fee_msat
        {
            validation.buckets.last_mut()
        } else {
            validation.buckets.get_mut(index)
        }
        .context("missing wallet fee bucket")?;
        *bucket = bucket
            .checked_sub(fee_msat)
            .context("missing wallet fee charge")?;
        (validation, None)
    } else if fee_msat == 0 {
        // Zero-fee requests should neither grow the receipt set nor move
        // the signed clock.
        (fees.control, None)
    } else {
        fees.advance(proposed, now)?;
        let validation = fees.control.clone();
        if !fees.control.insert(fees.control.start_sec, fee_msat) {
            bail!("wallet fee exceeds cumulative on-chain fee allowance");
        }
        fees.history.receipts.insert(
            txid,
            FeeReceipt {
                bucket: fees.control.start_sec,
                msat: fee_msat,
            },
        );
        (validation, Some(fees))
    };
    // VLS subtracts start_sec from its local clock without checking for
    // underflow. Only its temporary copy needs a local time origin.
    validation.start_sec = validation.start_sec.min(now - now % interval);
    node.get_state().fee_velocity_control = validation;
    Ok(staged)
}

// VLS builds phase-2 outputs directly from these values, including only the
// anchor outputs whose side has a balance or an untrimmed HTLC. Keys and
// commitment numbers do not affect output values and remain VLS's concern.
fn check_commitment(
    channel: &Channel,
    local_sat: u64,
    remote_sat: u64,
    htlcs: impl IntoIterator<Item = u64>,
    cap: u64,
) -> Result<()> {
    let mut htlcs = htlcs.into_iter().peekable();
    let has_htlcs = htlcs.peek().is_some();
    let anchors = if channel.setup.features().supports_anchors_zero_fee_htlc_tx() {
        330 * (u64::from(local_sat > 0 || has_htlcs) + u64::from(remote_sat > 0 || has_htlcs))
    } else {
        0
    };
    check_fee(
        channel.setup.channel_value_sat,
        sum([local_sat, remote_sat, sum(htlcs)?, anchors])?,
        cap,
        "commitment",
    )
}

fn check_phase2(
    channel: &Channel,
    local: u64,
    remote: u64,
    htlcs: &[Htlc],
    cap: u64,
) -> Result<()> {
    if htlcs
        .iter()
        .any(|h| h.side != Htlc::LOCAL && h.side != Htlc::REMOTE)
    {
        bail!("invalid HTLC side");
    }
    check_commitment(
        channel,
        local,
        remote,
        htlcs.iter().map(|h| h.amount / 1000),
        cap,
    )
}

fn check_holder_close(channel: &Channel, number: u64, cap: u64) -> Result<()> {
    let state = &channel.enforcement_state;
    let info = if number == state.next_holder_commit_num {
        state.next_holder_commit_info.as_ref().map(|(info, _)| info)
    } else if Some(number) == state.next_holder_commit_num.checked_sub(1) {
        state.current_holder_commit_info.as_ref()
    } else {
        None
    }
    .ok_or_else(|| anyhow!("no validated holder commitment for close number {number}"))?;
    if let Err(e) = check_commitment(
        channel,
        info.to_broadcaster_value_sat,
        info.to_countersigner_value_sat,
        info.offered_htlcs
            .iter()
            .chain(&info.received_htlcs)
            .map(|h| h.value_sat),
        cap,
    ) {
        // The fee was fixed when this commitment was accepted. Upgrades or
        // lower caps must not prevent recovering funds by force-closing it.
        log::warn!("Signing previously accepted holder commitment: {e:#}");
    }
    Ok(())
}

/// Check on-chain fees before VLS can sign or advance commitment state.
/// SignRemoteHtlcTx spends the peer's claim and is deliberately left to VLS.
pub(super) fn check_request(
    message: &Message,
    context: Option<&HsmRequestContext>,
    node: &Node,
    limits: FeeBudgetLimits,
) -> Result<()> {
    // A valid SegWit HTLC signature commits to the input amount. A node
    // supplying a false witness_utxo value cannot turn it into a spendable
    // signature. Check the matching output, including SIGHASH_SINGLE anchor
    // transactions, rather than letting unrelated inputs hide our fee share.
    let htlc = match message {
        Message::SignLocalHtlcTx(m) => Some((
            &m.tx.0,
            0,
            m.psbt
                .0
                .inner
                .inputs
                .first()
                .and_then(|i| i.witness_utxo.as_ref())
                .map(|o| o.value.to_sat()),
        )),
        Message::SignAnyLocalHtlcTx(m) => Some((
            &m.tx.0,
            m.input as usize,
            m.psbt
                .0
                .inner
                .inputs
                .get(m.input as usize)
                .and_then(|i| i.witness_utxo.as_ref())
                .map(|o| o.value.to_sat()),
        )),
        Message::SignLocalHtlcTx2(m) => {
            Some((&m.tx.0, m.input as usize, Some(m.htlc_amount_msat / 1000)))
        }
        _ => None,
    };
    if let Some((tx, input, amount)) = htlc {
        let amount = amount.ok_or_else(|| anyhow!("HTLC fee check requires input amount"))?;
        let output = tx
            .output
            .get(input)
            .ok_or_else(|| anyhow!("HTLC fee check requires matching output"))?;
        check_fee(
            amount,
            output.value.to_sat(),
            limits.max_commitment_fee_sat,
            "HTLC input",
        )?;
        return Ok(());
    }
    let channel_id = match message {
        Message::SignCommitmentTx(m) => ChannelId::new_from_peer_id_and_oid(&m.peer_id.0, m.dbid),
        Message::SignRemoteCommitmentTx(_)
        | Message::SignRemoteCommitmentTx2(_)
        | Message::ValidateCommitmentTx(_)
        | Message::ValidateCommitmentTx2(_)
        | Message::SignLocalCommitmentTx2(_)
        | Message::SignMutualCloseTx(_)
        | Message::SignMutualCloseTx2(_) => {
            let context = context
                .filter(|c| c.dbid != 0)
                .ok_or_else(|| anyhow!("fee check requires channel context"))?;
            let peer: [u8; 33] = context
                .node_id
                .as_slice()
                .try_into()
                .context("invalid channel peer id")?;
            ChannelId::new_from_peer_id_and_oid(&peer, context.dbid)
        }
        _ => return Ok(()),
    };
    let slot = node.get_channel(&channel_id).map_err(|e| anyhow!("{e}"))?;
    let slot = slot.lock().map_err(|_| anyhow!("channel lock poisoned"))?;
    let channel = match &*slot {
        ChannelSlot::Ready(channel) => channel,
        ChannelSlot::Stub(_) => bail!("fee check requires a ready channel"),
    };
    let funding_sat = channel.setup.channel_value_sat;
    let commitment_cap = limits.max_commitment_fee_sat;
    let close_cap = limits.max_mutual_close_fee_sat;
    match message {
        Message::SignRemoteCommitmentTx(m) => {
            check_tx(&m.tx.0, funding_sat, commitment_cap, "commitment")
        }
        Message::ValidateCommitmentTx(m) => {
            check_tx(&m.tx.0, funding_sat, commitment_cap, "commitment")
        }
        Message::SignRemoteCommitmentTx2(m) => check_phase2(
            channel,
            m.to_local_value_sat,
            m.to_remote_value_sat,
            &m.htlcs,
            commitment_cap,
        ),
        Message::ValidateCommitmentTx2(m) => check_phase2(
            channel,
            m.to_local_value_sat,
            m.to_remote_value_sat,
            &m.htlcs,
            commitment_cap,
        ),
        Message::SignCommitmentTx(m) if m.tx.0.lock_time.to_consensus_u32() == 0 => {
            check_tx(&m.tx.0, funding_sat, close_cap, "mutual close")
        }
        Message::SignCommitmentTx(m) => {
            // VLS signs its stored current or pending holder commitment,
            // rather than the transaction supplied in this message.
            check_holder_close(channel, m.commitment_number, commitment_cap)
        }
        Message::SignLocalCommitmentTx2(m) => {
            check_holder_close(channel, m.commitment_number, commitment_cap)
        }
        Message::SignMutualCloseTx(m) => check_tx(&m.tx.0, funding_sat, close_cap, "mutual close"),
        Message::SignMutualCloseTx2(m) => check_fee(
            funding_sat,
            sum([m.to_local_value_sat, m.to_remote_value_sat])?,
            close_cap,
            "mutual close",
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::{HsmRequest, HsmResponse, SignerStateEntry};
    use crate::signer::{
        auth, device_state::MemoryDeviceStorage, model, record_invoice, Signer, SignerConfig,
        StateSignatureMode, StateSignatureOverrideConfig, STATE_SIGNATURE_OVERRIDE_ACK,
    };
    use lightning_signer::bitcoin::hashes::{sha256, Hash};
    use lightning_signer::bitcoin::secp256k1::{Message as SecpMessage, Secp256k1, SecretKey};
    use lightning_signer::bitcoin::Network;
    use lightning_signer::invoice::InvoiceAttributes;
    use lightning_signer::lightning::types::payment::{
        PaymentHash, PaymentPreimage, PaymentSecret,
    };
    use lightning_signer::policy::validator::CommitmentSignatures;
    use lightning_signer::tx::tx::{CommitmentInfo2, HTLCInfo2};
    use std::sync::Arc;
    use vls_protocol::model::PubKey;
    use vls_protocol::msgs::{GetHeartbeat, SerBolt, SignWithdrawal};
    use vls_protocol::psbt::StreamedPSBT;
    use vls_protocol::serde_bolt::{Array, Octets, WithSize};
    use vls_protocol_signer::handler::Handler;

    fn open_signer(store: Arc<MemoryDeviceStorage>) -> Signer {
        Signer::new(
            vec![1; 32],
            Network::Bitcoin,
            crate::credentials::Nobody::default(),
            store,
        )
        .unwrap()
    }

    fn fixture() -> (Signer, Arc<Node>) {
        let signer = open_signer(Arc::default());
        let node = signer.handler().unwrap().node().clone();
        (signer, node)
    }

    // Small finite limits and a fixed clock keep window-boundary tests deterministic.
    fn limited_signer() -> (Signer, Arc<lightning_signer::util::clock::ManualClock>) {
        limited_signer_with_config(SignerConfig::default())
    }

    fn limited_signer_with_config(
        config: SignerConfig,
    ) -> (Signer, Arc<lightning_signer::util::clock::ManualClock>) {
        use lightning_signer::policy::simple_validator::make_default_simple_policy;
        use lightning_signer::util::clock::ManualClock;
        use lightning_signer::util::velocity::{VelocityControlIntervalType, VelocityControlSpec};
        let mut signer = Signer::new_with_config(
            vec![1; 32],
            Network::Bitcoin,
            crate::credentials::Nobody::default(),
            SignerConfig {
                device_storage: Some(Arc::new(MemoryDeviceStorage::default())),
                ..config
            },
        )
        .unwrap();
        let mut policy = make_default_simple_policy(signer.network);
        policy.global_velocity_control = VelocityControlSpec {
            interval_type: VelocityControlIntervalType::Hourly,
            limit_msat: 2_000_010,
        };
        policy.fee_velocity_control = VelocityControlSpec {
            interval_type: VelocityControlIntervalType::Hourly,
            limit_msat: 250_000,
        };
        signer.services.validator_factory =
            Arc::new(super::super::routing_policy::RoutingValidatorFactory::new(
                policy,
                signer.fee_budget_limits,
            ));
        let clock = Arc::new(ManualClock::new(signer.services.clock.now()));
        signer.services.clock = clock.clone();
        (signer, clock)
    }

    fn channel_fixture() -> (Signer, Arc<Node>, HsmRequestContext) {
        use lightning_signer::bitcoin::{bip32::DerivationPath, OutPoint};
        use lightning_signer::channel::{ChannelSetup, CommitmentType};
        let (signer, node) = fixture();
        let peer = node.get_id().serialize();
        let (id, _) = node.new_channel(1, &peer, &node).unwrap();
        let points = node
            .with_channel_base(&id, |c| Ok(c.get_channel_basepoints()))
            .unwrap();
        node.setup_channel(
            id,
            None,
            ChannelSetup {
                is_outbound: true,
                channel_value_sat: 1_000_000,
                push_value_msat: 0,
                funding_outpoint: OutPoint::null(),
                holder_selected_contest_delay: 144,
                holder_shutdown_script: None,
                counterparty_points: points,
                counterparty_selected_contest_delay: 144,
                counterparty_shutdown_script: None,
                commitment_type: CommitmentType::StaticRemoteKey,
            },
            &DerivationPath::master(),
        )
        .unwrap();
        (
            signer,
            node,
            HsmRequestContext {
                node_id: peer.to_vec(),
                dbid: 1,
                capabilities: 0,
            },
        )
    }

    fn tx(output_sat: u64) -> Transaction {
        use lightning_signer::bitcoin::{
            absolute::LockTime, transaction::Version, Amount, ScriptBuf, TxIn, TxOut,
        };
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(output_sat),
                script_pubkey: ScriptBuf::new(),
            }],
        }
    }

    fn amountless_payment() -> (model::cln::PayRequest, PaymentHash) {
        amountless_payment_at(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap(),
        )
    }

    fn amountless_payment_at(
        timestamp: std::time::Duration,
    ) -> (model::cln::PayRequest, PaymentHash) {
        use lightning_signer::lightning_invoice::{Currency, InvoiceBuilder};
        let invoice = InvoiceBuilder::new(Currency::Bitcoin)
            .description("amountless payment".to_string())
            .payment_hash(sha256::Hash::hash(&[3; 32]))
            .payment_secret(PaymentSecret([4; 32]))
            .duration_since_epoch(timestamp)
            .min_final_cltv_expiry_delta(18)
            .build_signed(|m| {
                Secp256k1::new()
                    .sign_ecdsa_recoverable(m, &SecretKey::from_slice(&[2; 32]).unwrap())
            })
            .unwrap();
        let hash = auth::parse_invoice(&invoice.to_string())
            .unwrap()
            .payment_hash();
        (
            model::cln::PayRequest {
                bolt11: invoice.to_string(),
                amount_msat: Some(model::cln::Amount { msat: 2_000_000 }),
                ..Default::default()
            },
            hash,
        )
    }

    fn commitment_signatures() -> CommitmentSignatures {
        CommitmentSignatures(
            Secp256k1::new().sign_ecdsa(
                &SecpMessage::from_digest([1; 32]),
                &SecretKey::from_slice(&[2; 32]).unwrap(),
            ),
            vec![],
        )
    }

    #[test]
    fn routing_budget_aggregates_parts_across_channels() {
        use lightning_signer::{policy::validator::BalanceDelta, prelude::Map};
        let (signer, node, context) = channel_fixture();
        let id = ChannelId::new_from_peer_id_and_oid(&node.get_id().serialize(), context.dbid);
        let other = ChannelId::new_from_peer_id_and_oid(&node.get_id().serialize(), 2);
        let (mut request, hash) = amountless_payment();
        request.amount_msat = Some(model::cln::Amount {
            msat: 1_000_000_000,
        });
        record_invoice(
            &model::Request::Pay(request),
            &node,
            signer.services.persister.as_ref(),
            signer.services.clock.now().as_secs(),
        )
        .unwrap();
        let validator = signer.services.validator_factory.make_validator(
            Network::Bitcoin,
            node.get_id(),
            Some(id.clone()),
        );
        let mut state = node.get_state();
        state
            .payments
            .get_mut(&hash)
            .unwrap()
            .outgoing
            .insert(other, 500_000);
        // A 1,000,000-sat principal gets 5,000 sat once, shared by both channels.
        for (part_sat, allowed) in [(505_000, true), (505_001, false)] {
            let outgoing = [(hash, part_sat)].into_iter().collect();
            assert_eq!(
                state
                    .validate_payments(
                        &id,
                        &Map::new(),
                        &outgoing,
                        &BalanceDelta(0, 0),
                        validator.clone()
                    )
                    .is_ok(),
                allowed
            );
        }
        // Exercise a provided trait method whose default would silently disable
        // the stock validator's configured balance enforcement.
        let mut policy = lightning_signer::policy::simple_validator::make_default_simple_policy(
            Network::Bitcoin,
        );
        policy.enforce_balance = true;
        let strict = super::super::routing_policy::RoutingValidatorFactory::new(
            policy,
            FeeBudgetLimits::default(),
        );
        use lightning_signer::policy::validator::ValidatorFactory;
        assert!(strict
            .make_validator(Network::Bitcoin, node.get_id(), None)
            .enforce_balance());
        assert!(validator.validate_payment_cltv(100, 99).is_err());
        assert!(validator
            .validate_payment_balance(1_000, 1_000, None)
            .is_ok());
        assert!(validator
            .validate_payment_balance(1_000, 1_001, None)
            .is_err());
        assert!(validator
            .validate_payment_balance(0, 0, Some(u64::MAX))
            .is_err());
    }

    #[test]
    fn trampoline_preapproval_checks_the_configured_amount_dependent_budget() {
        let (payment, _) = amountless_payment();
        let message = Message::PreapproveInvoice(vls_protocol::msgs::PreapproveInvoice {
            invstring: vls_protocol::serde_bolt::WireString(payment.bolt11.as_bytes().to_vec()),
        });
        for (percent, ppm, allowed) in [
            (0.0, 5_000, true),
            (0.25, 5_000, true),
            (1.0, 5_000, false),
            (1.0, 10_000, true),
            (f32::NAN, 5_000, false),
            (-0.00001, 5_000, false),
        ] {
            let request = model::Request::TrampolinePay(crate::pb::TrampolinePayRequest {
                bolt11: payment.bolt11.clone(),
                amount_msat: 1_000_000_000,
                maxfeepercent: percent,
                ..Default::default()
            });
            let limits = FeeBudgetLimits {
                max_payment_fee_ppm: ppm,
                ..Default::default()
            };
            assert_eq!(
                check_payment_preapproval(&message, &[request], limits).is_ok(),
                allowed
            );
        }
        let limits = FeeBudgetLimits::default();
        for (amount, fee) in [
            (1, 1_000_000),
            (200_000_000, 1_000_000),
            (200_200_000, 1_001_000),
            (1_000_000_000, 5_000_000),
        ] {
            assert_eq!(limits.payment_fee_msat(amount).unwrap(), fee);
        }
        assert!(FeeBudgetLimits {
            max_payment_fee_ppm: u32::MAX,
            ..limits
        }
        .payment_fee_msat(u64::MAX)
        .is_err());
    }

    #[test]
    fn pay_and_xpay_limits_are_checked_before_htlcs() {
        let (payment, _) = amountless_payment();
        let message = Message::PreapproveInvoice(vls_protocol::msgs::PreapproveInvoice {
            invstring: vls_protocol::serde_bolt::WireString(payment.bolt11.as_bytes().to_vec()),
        });
        let amount = 1_000_000_000;
        let cap = 5_000_000;
        assert_eq!(cln_fee_limit_msat(amount, None, 0.07, 0).unwrap(), 700_000);
        for (maxfee, percent, exempt, allowed) in [
            (None, None, None, true),
            (Some(cap), None, None, true),
            (Some(cap + 1), None, None, false),
            (None, Some(1.0), None, false),
            (None, None, Some(cap + 1), false),
            (None, Some(0.5000001), None, true),
            (None, Some(f64::NAN), None, false),
        ] {
            let request = model::Request::Pay(model::cln::PayRequest {
                bolt11: payment.bolt11.clone(),
                amount_msat: Some(model::cln::Amount { msat: amount }),
                maxfee: maxfee.map(|msat| model::cln::Amount { msat }),
                maxfeepercent: percent,
                exemptfee: exempt.map(|msat| model::cln::Amount { msat }),
                ..Default::default()
            });
            assert_eq!(
                check_payment_preapproval(&message, &[request], FeeBudgetLimits::default()).is_ok(),
                allowed
            );
        }
        for (amount, partial, maxfee, allowed) in [
            (amount, None, None, false),
            (50_000_000, None, None, true),
            (amount, Some(amount / 2), None, true),
            (amount, None, Some(cap), true),
            (amount, None, Some(cap + 1), false),
        ] {
            let request = model::Request::Xpay(model::cln::XpayRequest {
                invstring: payment.bolt11.clone(),
                amount_msat: Some(model::cln::Amount { msat: amount }),
                partial_msat: partial.map(|msat| model::cln::Amount { msat }),
                maxfee: maxfee.map(|msat| model::cln::Amount { msat }),
                ..Default::default()
            });
            assert_eq!(
                check_payment_preapproval(&message, &[request], FeeBudgetLimits::default()).is_ok(),
                allowed
            );
        }
    }

    #[test]
    fn amountless_retries_preserve_pending_and_fulfilled_amounts() {
        use lightning_signer::node::RoutedPayment;
        let (signer, node, context) = channel_fixture();
        let id =
            ChannelId::new_from_peer_id_and_oid(&context.node_id.try_into().unwrap(), context.dbid);
        let (mut request, hash) = amountless_payment();
        let record = |request: &model::cln::PayRequest| {
            record_invoice(
                &model::Request::Pay(request.clone()),
                &node,
                signer.services.persister.as_ref(),
                signer.services.clock.now().as_secs(),
            )
        };
        record(&request).unwrap();
        assert_eq!(node.get_state().invoices[&hash].amount_msat, 2_000_000);
        request.amount_msat = Some(model::cln::Amount { msat: 3_000_000 });
        record(&request).unwrap(); // No HTLCs: retrying with a new amount is allowed.

        for (incoming, outgoing, fulfilled) in [(0, 3_000, false), (3_000, 0, false), (0, 0, true)]
        {
            let mut payment = RoutedPayment::new();
            payment.apply(&id, incoming, outgoing, None, None);
            payment.preimage = fulfilled.then_some(PaymentPreimage([3; 32]));
            node.get_state().payments.insert(hash, payment);
            record(&request).unwrap(); // Reusing the existing approval does not reset its amount.
            let mut retry = request.clone();
            retry.amount_msat = Some(model::cln::Amount { msat: 4_000_000 });
            assert!(record(&retry)
                .unwrap_err()
                .to_string()
                .contains("pending or fulfilled"));
            assert_eq!(node.get_state().invoices[&hash].amount_msat, 3_000_000);
            assert_eq!(node.get_state().payments[&hash].is_fulfilled(), fulfilled);
        }

        node.get_state().payments.remove(&hash);
        node.with_channel(&id, |channel| {
            channel.enforcement_state.next_holder_commit_info = Some((
                CommitmentInfo2::new(
                    false,
                    0,
                    996_000,
                    vec![HTLCInfo2 {
                        value_sat: 3_000,
                        payment_hash: hash,
                        cltv_expiry: 100,
                    }],
                    vec![],
                    253,
                ),
                commitment_signatures(),
            ));
            Ok(())
        })
        .unwrap();
        request.amount_msat = Some(model::cln::Amount { msat: 4_000_000 });
        assert!(record(&request)
            .unwrap_err()
            .to_string()
            .contains("pending payment"));
        assert_eq!(node.get_state().invoices[&hash].amount_msat, 3_000_000);
        node.with_channel(&id, |channel| {
            channel.enforcement_state.next_holder_commit_info = None;
            Ok(())
        })
        .unwrap();
        record(&request).unwrap();
        assert_eq!(node.get_state().invoices[&hash].amount_msat, 4_000_000);
    }

    #[tokio::test]
    async fn signed_snapshot_preserves_payment_velocity_and_fulfillment() {
        let (signer, _) = limited_signer();
        let node = signer.handler().unwrap().node().clone();
        let (mut pay, hash) = amountless_payment();
        let now = signer.services.clock.now().as_secs();
        record_invoice(
            &model::Request::Pay(pay.clone()),
            &node,
            signer.services.persister.as_ref(),
            now,
        )
        .unwrap();
        assert!(node
            .add_keysend(node.get_id(), PaymentHash([8; 32]), 10)
            .unwrap());
        {
            let mut state = node.get_state();
            state.payments.get_mut(&hash).unwrap().preimage = Some(PaymentPreimage([3; 32]));
            signer
                .services
                .persister
                .update_node(&node.get_id(), &state)
                .unwrap();
        }
        let snapshot = signer
            .process_request(heartbeat(vec![]))
            .await
            .unwrap()
            .signer_state;
        let (restarted, _) = limited_signer();
        restarted
            .process_request(heartbeat(snapshot))
            .await
            .unwrap();

        let node = restarted.handler().unwrap().node().clone();
        assert_eq!(
            node.get_state().payments[&hash].preimage,
            Some(PaymentPreimage([3; 32]))
        );
        assert_eq!(node.get_state().velocity_control.velocity(), 2_000_010);
        assert!(!node
            .add_keysend(node.get_id(), PaymentHash([9; 32]), 1)
            .unwrap());
        pay.amount_msat = Some(model::cln::Amount { msat: 1 });
        let preapproval = Message::PreapproveInvoice(vls_protocol::msgs::PreapproveInvoice {
            invstring: vls_protocol::serde_bolt::WireString(pay.bolt11.as_bytes().to_vec()),
        });
        let requests = [model::Request::Pay(pay)];
        let error =
            super::super::record_payment_context(&preapproval, &requests, &node).unwrap_err();
        assert!(error.to_string().contains("pending or fulfilled"));
        super::super::record_payment_context(
            &Message::GetHeartbeat(GetHeartbeat {}),
            &requests,
            &node,
        )
        .unwrap();
        assert_eq!(node.get_state().invoices[&hash].amount_msat, 2_000_000);
    }

    #[tokio::test]
    async fn signer_with_earlier_clock_preserves_both_velocity_counters() {
        use lightning_signer::util::clock::Clock;
        use std::time::Duration;

        let (signer, clock) = limited_signer();
        let (restarted, earlier_clock) = limited_signer();
        let node = signer.handler().unwrap().node().clone();
        let earlier = earlier_clock.now();
        let interval = node.get_state().velocity_control.bucket_interval;
        clock.set(earlier + Duration::from_secs(u64::from(interval)));
        {
            let mut state = node.get_state();
            assert!(state.velocity_control.insert(clock.now().as_secs(), 1_000));
            assert!(state
                .fee_velocity_control
                .insert(clock.now().as_secs(), 2_000));
            node.get_persister()
                .update_node(&node.get_id(), &state)
                .unwrap();
        }
        let snapshot = signer
            .process_request(heartbeat(vec![]))
            .await
            .unwrap()
            .signer_state;
        restarted
            .process_request(heartbeat(snapshot))
            .await
            .unwrap();

        let handler = restarted.handler().unwrap();
        let mut state = handler.node().get_state();
        assert!(state.velocity_control.insert(earlier.as_secs(), 100));
        assert_eq!(state.velocity_control.velocity(), 1_100);
        assert_eq!(state.fee_velocity_control.velocity(), 2_000);
        drop(state);
        // Exercise VLS on the earlier clock without moving the signed fee
        // bucket backwards or losing the existing 2,000 msat.
        let mut psbt = withdrawal_psbt(&restarted);
        psbt.unsigned_tx.output[0].value = lightning_signer::bitcoin::Amount::from_sat(50_002);
        restarted
            .process_request(HsmRequest {
                raw: withdrawal(psbt).as_vec(),
                fee_time_sec: earlier.as_secs(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(fee_spent(&restarted), 250_000);
    }

    fn withdrawal_psbt(signer: &Signer) -> Psbt {
        use lightning_signer::bitcoin::{Address, Amount, ScriptBuf, TxOut};
        use lightning_signer::wallet::Wallet;
        let node = signer.handler().unwrap().node().clone();
        let destination = Address::p2wsh(&ScriptBuf::new(), signer.network);
        // Exercise VLS's explicit-approval path in the permissive build and
        // its allowlist path in the strict build.
        #[cfg(not(feature = "permissive"))]
        node.add_allowlist(&[destination.to_string()]).unwrap();
        let mut payment = tx(50_000);
        payment.output[0].script_pubkey = destination.script_pubkey();
        let mut psbt = Psbt::from_unsigned_tx(payment).unwrap();
        psbt.inputs[0].witness_utxo = Some(TxOut {
            value: Amount::from_sat(50_250),
            script_pubkey: node
                .get_native_address(&"m/1".parse().unwrap())
                .unwrap()
                .script_pubkey(),
        });
        psbt
    }

    fn withdrawal(psbt: Psbt) -> SignWithdrawal {
        use vls_protocol::model::Utxo;
        let prevout = psbt.unsigned_tx.input[0].previous_output;
        SignWithdrawal {
            utxos: Array(vec![Utxo {
                txid: prevout.txid,
                outnum: prevout.vout,
                amount: 50_250,
                keyindex: 1,
                is_p2sh: false,
                script: Octets(vec![]),
                close_info: None,
                is_in_coinbase: false,
            }]),
            psbt: WithSize(StreamedPSBT::new(psbt)),
        }
    }

    fn heartbeat(signer_state: Vec<SignerStateEntry>) -> HsmRequest {
        HsmRequest {
            raw: GetHeartbeat {}.as_vec(),
            signer_state,
            ..Default::default()
        }
    }

    fn signed_node_state(entries: &[SignerStateEntry]) -> &SignerStateEntry {
        entries
            .iter()
            .find(|e| e.key.starts_with("nodestates/"))
            .unwrap()
    }

    fn fee_spent(signer: &Signer) -> u64 {
        signer
            .handler()
            .unwrap()
            .node()
            .get_state()
            .fee_velocity_control
            .velocity()
    }

    #[tokio::test]
    async fn signed_wallet_fee_is_shared_across_handlers() {
        use lightning_signer::bitcoin::transaction::Version;
        use vls_protocol::msgs::{SignAnchorspend, SignHtlcTxMingle};

        let (signer, _) = limited_signer();
        let psbt = withdrawal_psbt(&signer);
        // The fee fits the allowance, but VLS requires a version-two transaction.
        let mut unsupported = psbt.clone();
        unsupported.unsigned_tx.version = Version::ONE;
        let rejected = signer
            .process_request(HsmRequest {
                raw: withdrawal(unsupported).as_vec(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(rejected, crate::signer::Error::Other(_)),
            "{rejected}"
        );
        assert_eq!(fee_spent(&signer), 0);
        let reply = signer
            .process_request(HsmRequest {
                raw: withdrawal(psbt.clone()).as_vec(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (restarted, _) = limited_signer();
        restarted
            .process_request(heartbeat(reply.signer_state))
            .await
            .unwrap();
        let node = restarted.handler().unwrap().node().clone();
        assert_eq!(node.get_state().fee_velocity_control.velocity(), 250_000);
        let peer_id = PubKey(node.get_id().serialize());
        let mut psbt = psbt;
        psbt.unsigned_tx.input[0].previous_output.vout = 1;
        let mut free = psbt.clone();
        free.unsigned_tx.output[0].value = lightning_signer::bitcoin::Amount::from_sat(50_250);
        assert!(
            stage_wallet_fee(&free, &node, 0, &restarted.state.lock().unwrap())
                .unwrap()
                .is_none()
        );
        let messages = [
            Message::SignWithdrawal(withdrawal(psbt.clone())),
            Message::SignHtlcTxMingle(SignHtlcTxMingle {
                peer_id: peer_id.clone(),
                dbid: 1,
                utxos: Array(vec![]),
                psbt: WithSize(StreamedPSBT::new(psbt.clone())),
            }),
            Message::SignAnchorspend(SignAnchorspend {
                peer_id,
                dbid: 1,
                utxos: Array(vec![]),
                psbt: WithSize(StreamedPSBT::new(psbt)),
            }),
        ];
        for message in &messages {
            assert!(stage_wallet_fee(
                wallet_psbt(message).unwrap(),
                &node,
                0,
                &restarted.state.lock().unwrap()
            )
            .unwrap_err()
            .to_string()
            .contains("cumulative"));
        }
    }

    #[tokio::test]
    async fn commitment_and_revocation_retries_preserve_enforcement_state() {
        use vls_protocol::model::DisclosedSecret;
        use vls_protocol::msgs::{SignRemoteCommitmentTx2, ValidateRevocation};

        let (signer, _, context) = channel_fixture();
        let snapshot = signer.process_request(heartbeat(vec![])).await.unwrap();
        let control = open_signer(Arc::default());
        control
            .process_request(heartbeat(snapshot.signer_state))
            .await
            .unwrap();
        let commit = |number, secret| {
            let key = SecretKey::from_slice(&[secret; 32]).unwrap();
            SignRemoteCommitmentTx2 {
                remote_per_commitment_point: PubKey(key.public_key(&Secp256k1::new()).serialize()),
                commitment_number: number,
                feerate: 1000,
                // 724 weight units for a commitment with no HTLCs.
                to_local_value_sat: 1_000_000 - 724,
                to_remote_value_sat: 0,
                htlcs: Array(vec![]),
            }
            .as_vec()
        };
        let revoke = ValidateRevocation {
            commitment_number: 0,
            commitment_secret: DisclosedSecret([2; 32]),
        }
        .as_vec();
        let channel = |entries: Vec<SignerStateEntry>| {
            entries
                .into_iter()
                .find(|entry| entry.key.starts_with("channels/"))
                .unwrap()
        };
        // Only one signer sees retries. Both must reach the same channel state.
        for raw in [commit(0, 2), commit(1, 3), revoke] {
            let req = HsmRequest {
                context: Some(context.clone()),
                raw,
                ..Default::default()
            };
            let once = control.process_request(req.clone()).await.unwrap();
            let first = signer.process_request(req.clone()).await.unwrap();
            let retry = signer.process_request(req).await.unwrap();
            assert_eq!(once.raw, first.raw);
            assert_eq!(first.raw, retry.raw);
            let before = channel(first.signer_state);
            let after = channel(retry.signer_state);
            assert_eq!(before.value, after.value);
            assert_eq!(after.value, channel(once.signer_state).value);
            // Persisting the same VLS state again still advances the watermark.
            assert!(after.version > before.version);
        }
    }

    #[tokio::test]
    async fn withdrawal_retry_preserves_signed_fee_state() {
        for restart in [false, true] {
            let store = Arc::new(MemoryDeviceStorage::default());
            let mut signer = open_signer(store.clone());
            let mut psbt = withdrawal_psbt(&signer);
            let req = HsmRequest {
                raw: withdrawal(psbt.clone()).as_vec(),
                ..Default::default()
            };
            let first = signer.process_request(req.clone()).await.unwrap();
            assert_eq!(fee_spent(&signer), 250_000);
            // Unrelated VLS writes must preserve the first receipt.
            {
                let node = signer.handler().unwrap().node().clone();
                node.get_persister()
                    .update_node(&node.get_id(), &node.get_state())
                    .unwrap();
            }
            psbt.unsigned_tx.input[0].previous_output.vout = 1;
            let second = signer
                .process_request(HsmRequest {
                    raw: withdrawal(psbt).as_vec(),
                    ..Default::default()
                })
                .await
                .unwrap();
            if restart {
                drop(signer);
                signer = open_signer(store);
                signer
                    .process_request(heartbeat(second.signer_state.clone()))
                    .await
                    .unwrap();
            }
            let retry = signer.process_request(req).await.unwrap();
            assert_eq!(retry.raw, first.raw);
            assert_eq!(
                signed_node_state(&retry.signer_state),
                signed_node_state(&second.signer_state)
            );
            assert_eq!(fee_spent(&signer), 500_000);
        }
    }

    #[tokio::test]
    async fn only_the_charged_transaction_can_retry_at_the_limit() {
        use lightning_signer::bitcoin::Amount;
        let (signer, _) = limited_signer();
        let psbt = withdrawal_psbt(&signer);
        let request = |psbt| HsmRequest {
            raw: withdrawal(psbt).as_vec(),
            ..Default::default()
        };
        let first = signer.process_request(request(psbt.clone())).await.unwrap();
        assert_eq!(fee_spent(&signer), 250_000);
        let retry = signer.process_request(request(psbt.clone())).await.unwrap();
        assert_eq!(first.raw, retry.raw);
        assert_eq!(
            signed_node_state(&first.signer_state),
            signed_node_state(&retry.signer_state)
        );

        let mut changed_fee = psbt.clone();
        changed_fee.inputs[0].witness_utxo.as_mut().unwrap().value = Amount::from_sat(50_000);
        let mut other = psbt.clone();
        other.unsigned_tx.input[0].previous_output.vout = 1;
        let mut replacement = psbt.clone();
        replacement.unsigned_tx.output[0].value = Amount::from_sat(50_249);
        for rejected in [changed_fee, other, replacement] {
            let error = signer.process_request(request(rejected)).await.unwrap_err();
            assert!(
                matches!(error, crate::signer::Error::FeeBudget(_)),
                "{error}"
            );
            assert_eq!(fee_spent(&signer), 250_000);
        }

        // A receipt cannot substitute for a current destination approval.
        #[cfg(not(feature = "permissive"))]
        {
            use lightning_signer::bitcoin::{Address, ScriptBuf};
            let address = Address::p2wsh(&ScriptBuf::new(), signer.network);
            signer
                .handler()
                .unwrap()
                .node()
                .remove_allowlist(&[address.to_string()])
                .unwrap();
            let err = signer.process_request(request(psbt)).await.unwrap_err();
            assert!(matches!(err, crate::signer::Error::Other(_)), "{err}");
            assert_eq!(fee_spent(&signer), 250_000);
        }
    }

    #[test]
    fn fee_proposal_accepts_only_the_buckets_covered_by_its_margin() {
        let edge = 1_800_000_000;
        let margin = FEE_BUCKET_MARGIN_SECS;
        for interval in [300, 3600] {
            let before = edge - interval;
            let after = edge + interval;
            for (proposed, first, end) in [
                (edge - margin - 1, before, edge),
                (edge - margin, before, after),
                (edge + margin - 1, before, after),
                (edge + margin, edge, after),
            ] {
                for now in [first - 1, first, end - 1, end] {
                    let mut fees = WalletFees {
                        control: VelocityControl::new_with_intervals(250_000, interval as u32, 12),
                        history: FeeHistory::default(),
                    };
                    let accepted = fees.advance(proposed, now).is_ok();
                    assert_eq!(
                        accepted,
                        (first..end).contains(&now),
                        "proposal {proposed}, clock {now}"
                    );
                    assert_eq!(
                        fees.control.start_sec,
                        if accepted { end - interval } else { 0 }
                    );
                }
            }
        }
    }

    #[test]
    fn shared_time_never_releases_fees_before_local_vls() {
        use lightning_signer::util::velocity::{VelocityControlIntervalType, VelocityControlSpec};
        for interval_type in [
            VelocityControlIntervalType::Hourly,
            VelocityControlIntervalType::Daily,
        ] {
            let mut local = VelocityControl::new(VelocityControlSpec {
                limit_msat: 1_000_000,
                interval_type,
            });
            let interval = u64::from(local.bucket_interval);
            let start = 1_800_000_000;
            // Include an existing charge from a snapshot without receipts.
            assert!(local.insert(start, 100_000));
            let mut shared = WalletFees {
                control: local.clone(),
                history: FeeHistory::default(),
            };
            for i in 1..=3 * local.buckets.len() as u64 {
                let edge = start + i * interval;
                for now in [
                    edge - 1,
                    edge,
                    edge + FEE_BUCKET_MARGIN_SECS,
                    edge + 2 * FEE_BUCKET_MARGIN_SECS,
                ] {
                    let local_start = now - now % interval;
                    for proposed in [
                        local_start - FEE_BUCKET_MARGIN_SECS,
                        local_start + interval / 2,
                        now + FEE_BUCKET_MARGIN_SECS,
                        now - FEE_BUCKET_MARGIN_SECS,
                        now,
                        0,
                    ] {
                        shared.advance(proposed, now).unwrap();
                        assert!(shared.control.insert(shared.control.start_sec, 1_000));
                        assert!(local.insert(now, 1_000));
                        assert!(shared.control.velocity() >= local.velocity());
                    }
                }
                // Once both ends of the clock range are clear of a boundary,
                // the previous expiring amount must have been released.
                assert_eq!(shared.history.expiring_msat, 0);
            }
            shared
                .advance(start + 10 * 86400, start + 10 * 86400)
                .unwrap();
            assert_eq!(shared.control.velocity(), 0);
        }
    }

    #[tokio::test]
    async fn wallet_clock_skew_cannot_buy_more_allowance() {
        use std::time::Duration;
        let (signer, clock) = limited_signer();
        let mut psbt = withdrawal_psbt(&signer);
        let request = |psbt, time| HsmRequest {
            raw: withdrawal(psbt).as_vec(),
            fee_time_sec: time,
            ..Default::default()
        };
        let start = 1_800_000_000;
        clock.set(Duration::from_secs(start));
        // Even the earliest accepted proposal must charge in the current bucket.
        let first = signer
            .process_request(request(psbt.clone(), start - FEE_BUCKET_MARGIN_SECS))
            .await
            .unwrap();
        psbt.unsigned_tx.input[0].previous_output.vout = 2;
        let expiry = start + 3600;
        clock.set(Duration::from_secs(expiry - 1));
        for time in [
            0,
            expiry - 1,
            expiry - 1 + FEE_BUCKET_MARGIN_SECS,
            expiry + 3600,
            start,
            u64::MAX,
        ] {
            let error = signer
                .process_request(request(psbt.clone(), time))
                .await
                .unwrap_err();
            assert!(
                matches!(error, crate::signer::Error::FeeBudget(_)),
                "{time}: {error}"
            );
            assert_eq!(fee_spent(&signer), 250_000);
        }
        let snapshot = signer.process_request(heartbeat(vec![])).await.unwrap();
        assert_eq!(
            signed_node_state(&first.signer_state),
            signed_node_state(&snapshot.signer_state)
        );

        // The proposal now excludes the previous bucket. The next
        // transaction can use the full budget.
        clock.set(Duration::from_secs(expiry));
        signer
            .process_request(request(psbt, expiry + FEE_BUCKET_MARGIN_SECS))
            .await
            .unwrap();
        assert_eq!(fee_spent(&signer), 250_000);
        let state = signer.state.lock().unwrap();
        let history = state.wallet_fees(&signer.id).unwrap();
        assert_eq!(history["receipts"].as_object().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn expiring_fees_survive_a_restart_and_are_released_once() {
        use lightning_signer::bitcoin::Amount;
        use std::time::Duration;
        let (signer, clock) = limited_signer();
        let start = 1_800_000_000;
        let expiry = start + 3600;
        let psbt = withdrawal_psbt(&signer);
        let request = |vout, fee_sat: u64, time| {
            let mut psbt = psbt.clone();
            psbt.unsigned_tx.input[0].previous_output.vout = vout;
            psbt.unsigned_tx.output[0].value = Amount::from_sat(50_250 - fee_sat);
            HsmRequest {
                raw: withdrawal(psbt).as_vec(),
                fee_time_sec: time,
                ..Default::default()
            }
        };
        clock.set(Duration::from_secs(start));
        signer
            .process_request(request(1, 200, start))
            .await
            .unwrap();
        clock.set(Duration::from_secs(expiry - 1));
        let snapshot = signer
            .process_request(request(2, 50, expiry - 1))
            .await
            .unwrap();
        let (restarted, clock) = limited_signer();
        clock.set(Duration::from_secs(expiry - 1));
        restarted
            .process_request(heartbeat(snapshot.signer_state))
            .await
            .unwrap();
        restarted
            .process_request(request(1, 200, expiry - 1))
            .await
            .unwrap();
        assert!(restarted
            .process_request(request(3, 1, expiry - 1))
            .await
            .is_err());
        assert_eq!(fee_spent(&restarted), 250_000);

        clock.set(Duration::from_secs(expiry + FEE_BUCKET_MARGIN_SECS));
        restarted
            .process_request(request(3, 200, expiry + FEE_BUCKET_MARGIN_SECS))
            .await
            .unwrap();
        assert_eq!(fee_spent(&restarted), 250_000);
        assert!(restarted
            .process_request(request(4, 1, expiry + FEE_BUCKET_MARGIN_SECS))
            .await
            .is_err());
    }

    fn recovery_signer(mode: StateSignatureMode, allow_override: bool) -> Signer {
        limited_signer_with_config(SignerConfig {
            state_signature_mode: mode,
            state_signature_override: allow_override.then(|| StateSignatureOverrideConfig {
                ack: STATE_SIGNATURE_OVERRIDE_ACK.to_string(),
                note: None,
            }),
            ..Default::default()
        })
        .0
    }

    #[tokio::test]
    async fn unverified_wallet_receipts_do_not_block_recovery_or_grant_credit() {
        use StateSignatureMode::{Hard, Off, Soft};
        let (signer, _) = limited_signer();
        let req = HsmRequest {
            raw: withdrawal(withdrawal_psbt(&signer)).as_vec(),
            ..Default::default()
        };
        let snapshot = signer
            .process_request(req.clone())
            .await
            .unwrap()
            .signer_state;
        for (mode, allow_override, missing) in [
            (Soft, false, true),
            (Off, false, false),
            (Off, false, true),
            (Hard, true, false),
            (Hard, true, true),
            (Soft, true, false),
        ] {
            let mut entries = snapshot.clone();
            let node = entries
                .iter_mut()
                .find(|e| e.key.starts_with("nodestates/"))
                .unwrap();
            if missing {
                node.signature.clear();
            } else {
                node.signature[0] ^= 1;
            }
            let recovering = recovery_signer(mode, allow_override);
            let reply = recovering
                .process_request(heartbeat(entries))
                .await
                .unwrap();
            assert_eq!(
                recovering.current_mode(),
                if mode == Soft { Hard } else { mode }
            );
            assert_eq!(fee_spent(&recovering), 250_000);
            if missing {
                let repaired = signed_node_state(&reply.signer_state);
                recovering.verify_state_entry_signature(repaired).unwrap();
                let value: serde_json::Value = serde_json::from_slice(&repaired.value).unwrap();
                assert!(value.get("wallet_fees").is_none());
            }
            // Neither migration nor a later request without an incoming
            // delta may turn an unverified receipt into a free retry.
            let error = recovering.process_request(req.clone()).await.unwrap_err();
            assert!(
                matches!(error, crate::signer::Error::FeeBudget(_)),
                "{error}"
            );
            assert!(error.to_string().contains("cumulative"), "{error}");
            assert_eq!(fee_spent(&recovering), 250_000);
        }
    }

    #[tokio::test]
    async fn wallet_receipt_credit_depends_on_the_node_entry_alone() {
        use StateSignatureMode::{Hard, Off, Soft};
        let (signer, _) = limited_signer();
        let req = HsmRequest {
            raw: withdrawal(withdrawal_psbt(&signer)).as_vec(),
            ..Default::default()
        };
        let first = signer.process_request(req.clone()).await.unwrap();
        for (mode, allow_override) in [(Soft, false), (Hard, true), (Off, false)] {
            let mut entries = first.signer_state.clone();
            if allow_override {
                // Invalidating a different entry must not discard valid receipts.
                entries
                    .iter_mut()
                    .find(|e| e.key.starts_with("trackers/"))
                    .unwrap()
                    .signature[0] ^= 1;
            }
            let recovering = recovery_signer(mode, allow_override);
            recovering
                .process_request(heartbeat(entries))
                .await
                .unwrap();
            let result = recovering.process_request(req.clone()).await;
            if mode == Off {
                // Off never verifies the incoming signature, even a valid one.
                assert!(matches!(result, Err(crate::signer::Error::FeeBudget(_))));
            } else {
                assert_eq!(result.unwrap().raw, first.raw);
            }
            assert_eq!(fee_spent(&recovering), 250_000);
        }
    }

    async fn run_wallet_sequence(
        time: u64,
        initial: &[SignerStateEntry],
        near_boundary: &HsmRequest,
        within_bucket: &HsmRequest,
    ) -> (Arc<MemoryDeviceStorage>, [HsmResponse; 3]) {
        use lightning_signer::util::clock::ManualClock;
        use std::time::Duration;
        let store = Arc::new(MemoryDeviceStorage::default());
        let mut signer = open_signer(store.clone());
        let clock = Arc::new(ManualClock::new(Duration::from_secs(time)));
        signer.services.clock = clock.clone();
        signer
            .process_request(heartbeat(initial.to_vec()))
            .await
            .unwrap();

        // Both sides of the boundary must retain the old charge.
        let held = signer.process_request(near_boundary.clone()).await.unwrap();
        let node = signer.handler().unwrap().node().clone();
        assert!(node.get_state().invoices.is_empty());
        assert_eq!(fee_spent(&signer), 500_000);
        let retry = signer.process_request(near_boundary.clone()).await.unwrap();
        assert_eq!(fee_spent(&signer), 500_000);

        // The next proposal retires the oldest fee and adds a new one.
        clock.set(Duration::from_secs(time.max(within_bucket.fee_time_sec)));
        let released = signer.process_request(within_bucket.clone()).await.unwrap();
        assert_eq!(fee_spent(&signer), 500_000);
        (store, [held, retry, released])
    }

    #[tokio::test]
    async fn independent_signers_across_a_fee_bucket_boundary() {
        use lightning_signer::util::clock::ManualClock;
        use std::time::Duration;

        let (mut bootstrap, node) = fixture();
        let control = node.get_state().fee_velocity_control.clone();
        let interval = u64::from(control.bucket_interval);
        let boundary = 1_800_000_000 / interval * interval;
        let psbt = withdrawal_psbt(&bootstrap);
        let request = |vout, fee_time_sec| {
            let mut psbt = psbt.clone();
            psbt.unsigned_tx.input[0].previous_output.vout = vout;
            HsmRequest {
                raw: withdrawal(psbt).as_vec(),
                fee_time_sec,
                ..Default::default()
            }
        };

        // Start with a signed charge due to expire at the boundary.
        let start = boundary - interval * control.buckets.len() as u64 + interval / 2;
        bootstrap.services.clock = Arc::new(ManualClock::new(Duration::from_secs(start)));
        let initial = bootstrap.process_request(request(1, start)).await.unwrap();
        // The same pending invoice is valid on the early signer and
        // expired on the delayed signer. It must not affect the withdrawal.
        let (payment, hash) = amountless_payment_at(Duration::from_secs(boundary - 120));
        let pending = super::super::request_context_tests::signed_pay(&bootstrap, &payment);
        let mut near_boundary = request(2, boundary - 2);
        near_boundary.requests.push(pending.clone());
        let within_bucket = request(3, boundary + interval / 2);
        let run =
            |time| run_wallet_sequence(time, &initial.signer_state, &near_boundary, &within_bucket);
        let (_, early) = run(boundary - 2).await;
        let (same_store, same) = run(boundary).await;
        let (late_store, late) = run(boundary + interval - 1).await;
        // Empty request snapshots cause the signer to return every signed
        // entry. Compare the raw replies, values, versions and signatures.
        assert_eq!(early, same);
        assert_eq!(early, late);

        // Merge the replies as the plugin would and restart both signers
        // against the winning snapshot with their own watermarks.
        let mut winner = crate::persist::State::from(initial.signer_state);
        for (first, other) in early.into_iter().zip(late) {
            winner.merge(&first.signer_state.into()).unwrap();
            winner.merge(&other.signer_state.into()).unwrap();
        }
        let snapshot = heartbeat(winner.into());
        for store in [same_store, late_store] {
            open_signer(store)
                .process_request(snapshot.clone())
                .await
                .unwrap();
        }

        // Preapproval still processes the same authenticated payment.
        bootstrap.services.clock = Arc::new(ManualClock::new(Duration::from_secs(boundary - 2)));
        bootstrap
            .process_request(HsmRequest {
                raw: vls_protocol::msgs::PreapproveInvoice {
                    invstring: vls_protocol::serde_bolt::WireString(payment.bolt11.into_bytes()),
                }
                .as_vec(),
                requests: vec![pending],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            bootstrap.handler().unwrap().node().get_state().invoices[&hash].amount_msat,
            2_000_000
        );
    }

    #[tokio::test]
    async fn failed_preapprovals_carry_negative_protocol_replies() {
        use vls_protocol::msgs::{
            PreapproveInvoice, PreapproveInvoiceReply, PreapproveKeysend, PreapproveKeysendReply,
            SerBolt,
        };
        let (signer, _) = fixture();
        for (raw, expected) in [
            (
                PreapproveInvoice {
                    invstring: vls_protocol::serde_bolt::WireString(b"invalid invoice".to_vec()),
                }
                .as_vec(),
                PreapproveInvoiceReply { result: false }.as_vec(),
            ),
            (
                PreapproveKeysend {
                    destination: vls_protocol::model::PubKey([0; 33]),
                    payment_hash: vls_protocol::model::Sha256([0; 32]),
                    amount_msat: 1_000,
                }
                .as_vec(),
                PreapproveKeysendReply { result: false }.as_vec(),
            ),
        ] {
            let error = signer
                .process_request(crate::pb::HsmRequest {
                    request_id: 42,
                    raw,
                    ..Default::default()
                })
                .await
                .unwrap_err();
            match error {
                crate::signer::Error::PreapprovalDeclined { reply, .. } => {
                    assert_eq!(reply, expected)
                }
                other => panic!("unexpected error: {other}"),
            }
        }
    }

    #[test]
    fn xpay_context_records_the_amountless_principal() {
        use prost::Message;
        let (signer, node) = fixture();
        let (payment, hash) = amountless_payment();
        let wire = model::cln::XpayRequest {
            invstring: payment.bolt11,
            amount_msat: payment.amount_msat,
            ..Default::default()
        }
        .encode_to_vec();
        let request = model::cln::decode_request("/cln.Node/Xpay", &wire).unwrap();
        record_invoice(
            &request,
            &node,
            signer.services.persister.as_ref(),
            signer.services.clock.now().as_secs(),
        )
        .unwrap();
        assert_eq!(node.get_state().invoices[&hash].amount_msat, 2_000_000);
    }

    #[test]
    fn amountless_sendpay_defaults_to_final_hop_only_for_single_part() {
        let (payment, hash) = amountless_payment();
        for (partid, explicit, expected) in [
            (None, None, Some(2_000_000)),
            (Some(0), None, Some(2_000_000)),
            (None, Some(4_000_000), Some(4_000_000)),
            (Some(1), Some(4_000_000), Some(4_000_000)),
            (Some(1), None, None),
        ] {
            let (signer, node) = fixture();
            let request = model::Request::SendPay(model::cln::SendpayRequest {
                bolt11: Some(payment.bolt11.clone()),
                partid,
                amount_msat: explicit.map(|msat| model::cln::Amount { msat }),
                route: [3_000_000, 2_000_000]
                    .into_iter()
                    .map(|msat| model::cln::SendpayRoute {
                        amount_msat: Some(model::cln::Amount { msat }),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            });
            let result = record_invoice(
                &request,
                &node,
                signer.services.persister.as_ref(),
                signer.services.clock.now().as_secs(),
            );
            match expected {
                Some(amount) => {
                    result.unwrap();
                    assert_eq!(node.get_state().invoices[&hash].amount_msat, amount);
                }
                None => {
                    assert!(result
                        .unwrap_err()
                        .to_string()
                        .contains("authenticated payment amount"));
                    assert!(!node.get_state().invoices.contains_key(&hash));
                }
            }
        }
    }

    #[test]
    fn stored_force_close_remains_signable_above_current_budget() {
        let (_, node, context) = channel_fixture();
        let id = ChannelId::new_from_peer_id_and_oid(
            &context.node_id.clone().try_into().unwrap(),
            context.dbid,
        );
        node.with_channel(&id, |channel| {
            channel.enforcement_state.next_holder_commit_num = 1;
            channel.enforcement_state.current_holder_commit_info =
                Some(CommitmentInfo2::new(false, 0, 899_999, vec![], vec![], 253));
            channel.enforcement_state.next_holder_commit_info = Some((
                CommitmentInfo2::new(false, 0, 899_998, vec![], vec![], 253),
                commitment_signatures(),
            ));
            Ok(())
        })
        .unwrap();
        for number in [0, 1] {
            let message =
                Message::SignLocalCommitmentTx2(vls_protocol::msgs::SignLocalCommitmentTx2 {
                    commitment_number: number,
                });
            check_request(&message, Some(&context), &node, FeeBudgetLimits::default()).unwrap();
        }
    }

    #[test]
    fn close_disguised_as_sign_commitment_uses_close_cap() {
        let (_, node, context) = channel_fixture();
        let tx = tx(949_999); // 50,001 sat: within commitment cap, outside close cap.
        let message = Message::SignCommitmentTx(vls_protocol::msgs::SignCommitmentTx {
            peer_id: vls_protocol::model::PubKey(context.node_id.try_into().unwrap()),
            dbid: context.dbid,
            psbt: WithSize(Psbt::from_unsigned_tx(tx.clone()).unwrap().into()),
            tx: WithSize(tx),
            remote_funding_key: vls_protocol::model::PubKey(node.get_id().serialize()),
            commitment_number: 0,
        });
        let error = check_request(&message, None, &node, FeeBudgetLimits::default()).unwrap_err();
        assert!(error.to_string().contains("mutual close fee 50001 sat"));
    }

    #[test]
    fn phase2_fee_matches_vls_outputs_for_each_channel_type() {
        use lightning_signer::channel::CommitmentType;
        let (_, node, context) = channel_fixture();
        let id =
            ChannelId::new_from_peer_id_and_oid(&context.node_id.try_into().unwrap(), context.dbid);
        node.with_channel(&id, |channel| {
            for kind in [
                CommitmentType::StaticRemoteKey,
                CommitmentType::Anchors,
                CommitmentType::AnchorsZeroFeeHtlc,
            ] {
                channel.setup.commitment_type = kind;
                for (local, remote) in [(900_000, 0), (0, 900_000), (450_000, 450_000)] {
                    let tx = channel.make_counterparty_commitment_tx(
                        &node.get_id(),
                        0,
                        253,
                        local,
                        remote,
                        vec![],
                    );
                    let fee = channel.setup.channel_value_sat
                        - tx.trust()
                            .built_transaction()
                            .transaction
                            .output
                            .iter()
                            .map(|o| o.value.to_sat())
                            .sum::<u64>();
                    assert!(check_phase2(channel, local, remote, &[], fee).is_ok());
                    assert!(check_phase2(channel, local, remote, &[], fee - 1).is_err());
                }
            }
            Ok(())
        })
        .unwrap();
    }

    #[tokio::test]
    async fn hard_cap_is_enforced_at_handler_entry_even_in_permissive_mode() {
        use lightning_signer::bitcoin::{psbt::Psbt, Amount, ScriptBuf, TxOut};
        let (signer, _) = fixture();
        let tx = tx(100_000);
        let mut psbt = Psbt::from_unsigned_tx(tx.clone()).unwrap();
        psbt.inputs[0].witness_utxo = Some(TxOut {
            value: Amount::from_sat(200_001),
            script_pubkey: ScriptBuf::new(),
        });
        let message = Message::SignAnyLocalHtlcTx(vls_protocol::msgs::SignAnyLocalHtlcTx {
            commitment_number: 0,
            tx: WithSize(tx),
            psbt: WithSize(psbt.into()),
            wscript: Octets(vec![]),
            option_anchors: false,
            input: 0,
            peer_id: vls_protocol::model::PubKey(
                signer.handler().unwrap().node().get_id().serialize(),
            ),
            dbid: 1,
        });
        let error = signer
            .process_request(crate::pb::HsmRequest {
                fee_time_sec: 0,
                request_id: 1,
                context: None,
                raw: message.inner().as_vec(),
                signer_state: vec![],
                requests: vec![],
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, crate::signer::Error::FeeBudget(_)),
            "{error}"
        );
        assert!(error.to_string().contains("HTLC input fee 100001 sat"));
    }
}
