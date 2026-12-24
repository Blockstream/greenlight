use crate::config::Config;
use crate::pb::{self, node_server::Node};
use crate::storage::{JitRequestMeta, StateStore};
use crate::{messages, Event};
use crate::{stager, tramp};
use anyhow::{anyhow, Context, Error, Result};
use base64::{engine::general_purpose, Engine as _};
use bytes::BufMut;
use cln_rpc::{ClnRpc, Notification};
use gl_client::metrics::{savings_percent, signer_state_request_wire_bytes};
use gl_client::persist::{State, StateSketch};
use governor::{
    clock::MonotonicClock, state::direct::NotKeyed, state::InMemoryState, Quota, RateLimiter,
};
use lazy_static::lazy_static;
use log::{debug, error, info, trace, warn};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Mutex, OnceCell};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::ServerTlsConfig, Code, Request, Response, Status};
mod wrapper;
use gl_client::bitcoin;
use std::borrow::Borrow;
use std::str::FromStr;
pub use wrapper::WrappedNodeServer;

static LIMITER: OnceCell<RateLimiter<NotKeyed, InMemoryState, MonotonicClock>> =
    OnceCell::const_new();

static RPC_CLIENT: OnceCell<Arc<Mutex<cln_rpc::ClnRpc>>> = OnceCell::const_new();
static RPC_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Bound on a single reconnect `connect` call. An unreachable address
/// otherwise blocks until the TCP connect times out (minutes).
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How many peers to reconnect at the same time.
const RECONNECT_CONCURRENCY: usize = 8;
/// Bound on the LSPS2 invoice negotiation with the LSP (`lsps2.buy`
/// round trip plus invoice creation).
const LSP_INVOICE_TIMEOUT: Duration = Duration::from_secs(30);

#[allow(unused)]
const OPT_SUPPORTS_LSPS: usize = 729;

pub async fn get_rpc<P: AsRef<Path>>(path: P) -> Arc<Mutex<cln_rpc::ClnRpc>> {
    RPC_CLIENT
        .get_or_init(|| async {
            loop {
                match cln_rpc::ClnRpc::new(path.as_ref()).await {
                    Ok(client) => {
                        debug!("Connected to lightning-rpc.");
                        return Arc::new(Mutex::new(client));
                    }
                    Err(_) => {
                        debug!("Failed to connect to lightning-rpc. Retrying in {RPC_POLL_INTERVAL:?}...");
                        tokio::time::sleep(RPC_POLL_INTERVAL).await;
                        continue;
                    }
                }
            }
        })
        .await
        .clone()
}

lazy_static! {
    static ref HSM_ID_COUNT: AtomicUsize = AtomicUsize::new(0);

    /// The number of signers that are currently connected (best guess
    /// due to races). Allows us to determine whether we should
    /// initiate operations that might require signatures.
    static ref SIGNER_COUNT: AtomicUsize = AtomicUsize::new(0);
    static ref RPC_BCAST: broadcast::Sender<super::Event> = broadcast::channel(4).0;

    static ref SERIALIZED_CONFIGURE_REQUEST: Mutex<Option<String>> = Mutex::new(None);

    static ref RPC_READY: AtomicBool = AtomicBool::new(false);
}

/// The PluginNodeServer is the interface that is exposed to client devices
/// and is in charge of coordinating the various user-controlled
/// entities. This includes dispatching incoming RPC calls to the JSON-RPC
/// interface, as well as staging requests from the HSM so that they can be
/// streamed and replied to by devices that have access to the signing keys.
#[derive(Clone)]
pub struct PluginNodeServer {
    pub tls: ServerTlsConfig,
    pub stage: Arc<stager::Stage>,
    rpc_path: PathBuf,
    events: tokio::sync::broadcast::Sender<super::Event>,
    signer_state: Arc<Mutex<State>>,
    grpc_binding: String,
    signer_state_store: Arc<Mutex<Box<dyn StateStore>>>,
    pub ctx: crate::context::Context,
    notifications: tokio::sync::broadcast::Sender<Notification>,
}

impl PluginNodeServer {
    pub async fn new(
        stage: Arc<stager::Stage>,
        config: Config,
        events: tokio::sync::broadcast::Sender<super::Event>,
        notifications: tokio::sync::broadcast::Sender<Notification>,
        signer_state_store: Box<dyn StateStore>,
    ) -> Result<Self, Error> {
        let tls = ServerTlsConfig::new()
            .identity(config.identity.id)
            .client_ca_root(config.identity.ca);

        let mut rpc_path = std::env::current_dir().unwrap();
        rpc_path.push("lightning-rpc");
        info!("Connecting to lightning-rpc at {:?}", rpc_path);

        // Bridge the RPC_BCAST into the events queue
        let tx = events.clone();
        tokio::spawn(async move {
            let mut rx = RPC_BCAST.subscribe();
            loop {
                if let Ok(e) = rx.recv().await {
                    let _ = tx.send(e);
                }
            }
        });

        let signer_state = signer_state_store.read().await?;

        let ctx = crate::context::Context::new();

        let s = PluginNodeServer {
            ctx,
            tls,
            stage,
            events,
            rpc_path: rpc_path.clone(),
            signer_state: Arc::new(Mutex::new(signer_state)),
            signer_state_store: Arc::new(Mutex::new(signer_state_store)),
            grpc_binding: config.node_grpc_binding,
            notifications,
        };

        let signer_state = s.signer_state.clone();
        let signer_state_store = s.signer_state_store.clone();
        let mut peer_events = s.events.subscribe();
        tokio::spawn(async move {
            loop {
                match peer_events.recv().await {
                    Ok(super::Event::PeerConnected(peer)) => {
                        let mut state = signer_state.lock().await;
                        if let Err(e) = state.insert_or_update_peer(peer) {
                            warn!("Failed to update signer peer state: {e}");
                            continue;
                        }
                        let store = signer_state_store.lock().await;
                        if let Err(e) = store.write(state.clone()).await {
                            warn!("Failed to persist signer peer state: {e}");
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!("Signer peer state listener skipped {skipped} events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        tokio::spawn(async move {
            let rpc_arc = get_rpc(&rpc_path).await.clone();
            let mut rpc = rpc_arc.lock().await;
            let list_datastore_req = cln_rpc::model::requests::ListdatastoreRequest {
                key: Some(vec!["glconf".to_string(), "request".to_string()]),
            };

            let res = rpc.call_typed(&list_datastore_req).await;

            match res {
                Ok(list_datastore_res) => {
                    if list_datastore_res.datastore.len() > 0 {
                        let serialized_configure_request =
                            list_datastore_res.datastore[0].string.clone();
                        match serialized_configure_request {
                            Some(serialized_configure_request) => {
                                let mut cached_serialized_configure_request =
                                    SERIALIZED_CONFIGURE_REQUEST.lock().await;
                                *cached_serialized_configure_request =
                                    Some(serialized_configure_request);
                            }
                            None => {}
                        }
                    }
                }
                Err(_) => {}
            }
        });

        Ok(s)
    }

    // Wait for the limiter to allow a new RPC call
    pub async fn limit(&self) {
        let limiter = LIMITER
            .get_or_init(|| async {
                let quota = Quota::per_minute(core::num::NonZeroU32::new(300).unwrap());
                RateLimiter::direct_with_clock(quota, &MonotonicClock::default())
            })
            .await;

        limiter.until_ready().await
    }
}

#[tonic::async_trait]
impl Node for PluginNodeServer {
    type StreamCustommsgStream = ReceiverStream<Result<pb::Custommsg, Status>>;
    type StreamHsmRequestsStream = ReceiverStream<Result<pb::HsmRequest, Status>>;
    type StreamLogStream = ReceiverStream<Result<pb::LogEntry, Status>>;

    async fn lsp_invoice(
        &self,
        req: Request<pb::LspInvoiceRequest>,
    ) -> Result<Response<pb::LspInvoiceResponse>, Status> {
        let req: pb::LspInvoiceRequest = req.into_inner();

        // Own connection rather than the shared one: the LSPS2
        // negotiation waits on a remote LSP, and must neither block nor
        // be blocked by other calls. It also lets us time it out safely,
        // as `cln_rpc` doesn't match responses to requests, so an
        // abandoned call would desync a shared connection.
        let mut rpc = cln_rpc::ClnRpc::new(&self.rpc_path)
            .await
            .map_err(|e| Status::unavailable(format!("Could not connect to lightningd: {e}")))?;

        // Check if we have sufficient incoming capacity to skip JIT channel negotiation.
        // We require capacity + 5% buffer to account for fees and routing.
        // Only check for specific amounts (not "any" amount invoices).
        if req.amount_msat > 0 {
            let receivable = self.get_receivable_capacity(&mut rpc).await.unwrap_or(0);

            // Add 5% buffer: capacity >= amount * 1.05
            // Equivalent to: capacity * 100 >= amount * 105
            let has_sufficient_capacity = req
                .amount_msat
                .saturating_mul(105)
                .checked_div(100)
                .map(|required| receivable >= required)
                .unwrap_or(false);

            if has_sufficient_capacity {
                log::info!(
                    "Sufficient incoming capacity ({} msat) for invoice amount ({} msat), creating regular invoice",
                    receivable,
                    req.amount_msat
                );

                // Create a regular invoice without JIT channel negotiation
                let invreq = cln_rpc::model::requests::InvoiceRequest {
                    amount_msat: cln_rpc::primitives::AmountOrAny::Amount(
                        cln_rpc::primitives::Amount::from_msat(req.amount_msat),
                    ),
                    description: req.description.clone(),
                    label: req.label.clone(),
                    expiry: req.expiry,
                    fallbacks: None,
                    preimage: None,
                    cltv: Some(144),
                    deschashonly: None,
                    exposeprivatechannels: None,
                };

                let res = rpc
                    .call_typed(&invreq)
                    .await
                    .map_err(|e| Status::new(Code::Internal, e.to_string()))?;

                return Ok(Response::new(pb::LspInvoiceResponse {
                    bolt11: res.bolt11,
                    created_index: res.created_index.unwrap_or(0) as u32,
                    expires_at: res.expires_at as u32,
                    payment_hash: <cln_rpc::primitives::Sha256 as Borrow<[u8]>>::borrow(
                        &res.payment_hash,
                    )
                    .to_vec(),
                    payment_secret: res.payment_secret.to_vec(),
                    opening_fee_msat: 0,
                }));
            }

            log::info!(
                "Insufficient incoming capacity ({} msat) for invoice amount ({} msat), negotiating JIT channel",
                receivable,
                req.amount_msat
            );
        }

        // Get the CLN version to determine which RPC method to use
        let version = rpc
            .call_typed(&cln_rpc::model::requests::GetinfoRequest {})
            .await
            .map_err(|e| Status::new(Code::Internal, format!("Failed to get version: {}", e)))?
            .version;

        // In case the client did not specify an LSP to work with,
        // let's enumerate them, and select the best option ourselves.
        let mut lsps = self.get_lsps_offers(&mut rpc).await.map_err(|_e| {
            Status::not_found("Could not retrieve LSPS peers for invoice negotiation.")
        })?;

        lsps.sort_by_key(|l| l.node_id.clone());

        if lsps.is_empty() {
            return Err(Status::not_found(
                "Could not find an LSP peer to negotiate the LSPS2 channel for this invoice.",
            ));
        }

        let (lsp_id, param) = select_opening_params(lsps, chrono::Utc::now(), req.expiry)
            .ok_or_else(|| {
                Status::not_found("No opening params returned by any LSP, cannot create invoice.")
            })?;

        log::info!(
            "Selecting LSP {} with params {:?} for invoice negotiation",
            lsp_id,
            param
        );

        // Compute the expected opening fee from the LSP's fee parameters.
        let opening_fee_msat = {
            let min_fee: u64 = param.min_fee_msat.parse().unwrap_or(0);
            let proportional_fee = req
                .amount_msat
                .saturating_mul(param.proportional)
                .div_ceil(1_000_000);
            std::cmp::max(min_fee, proportional_fee)
        };

        let requested_amount_msat = req.amount_msat.clone();
        let invoice_label = req.label.clone();

        // Use the new RPC method name for versions > v25.05gl1
        let timed_out = || {
            Status::deadline_exceeded(format!(
                "LSP {} did not complete the JIT channel negotiation within {:?}",
                lsp_id, LSP_INVOICE_TIMEOUT
            ))
        };
        let mut res = if *version > *"v25.05gl1" {
            let mut invreq: crate::requests::LspInvoiceRequestV2 = req.into();
            invreq.lsp_id = lsp_id.to_owned();
            tokio::time::timeout(LSP_INVOICE_TIMEOUT, rpc.call_typed(&invreq))
                .await
                .map_err(|_| timed_out())?
                .map_err(|e| Status::new(Code::Internal, e.to_string()))?
        } else {
            let mut invreq: crate::requests::LspInvoiceRequest = req.into();
            invreq.lsp_id = lsp_id.to_owned();
            tokio::time::timeout(LSP_INVOICE_TIMEOUT, rpc.call_typed(&invreq))
                .await
                .map_err(|_| timed_out())?
                .map_err(|e| Status::new(Code::Internal, e.to_string()))?
        };

        res.opening_fee_msat = opening_fee_msat;

        // A JIT channel has now been negotiated with the LSP for this
        // invoice. So, we're storing some data with the original requested
        // amount.
        let meta = JitRequestMeta {
            label: invoice_label.clone(),
            payment_hash: res.payment_hash.clone(),
            requested_amount_msat,
            expected_amount_msat: requested_amount_msat.saturating_sub(opening_fee_msat),
            bolt11: res.bolt11.clone(),
            lsp_id,
        };

        if let Err(e) = write_lsp_invoice_meta(&mut rpc, meta).await {
            warn!("Failed to write LSP invoice meta: {}", e);
        }

        Ok(Response::new(res.into()))
    }

    async fn stream_custommsg(
        &self,
        _: Request<pb::StreamCustommsgRequest>,
    ) -> Result<Response<Self::StreamCustommsgStream>, Status> {
        log::debug!("Added a new listener for custommsg");
        let (tx, rx) = mpsc::channel(1);
        let mut stream = self.events.subscribe();
        // TODO: We can do better by returning the broadcast receiver
        // directly. Well really we should be filtering the events by
        // type, so maybe a `.map()` on the stream can work?
        tokio::spawn(async move {
            while let Ok(msg) = stream.recv().await {
                if let Event::CustomMsg(m) = msg {
                    log::trace!("Forwarding custommsg {:?} to listener", m);
                    if let Err(e) = tx.send(Ok(m)).await {
                        log::warn!("Unable to send custmmsg to listener: {:?}", e);
                        break;
                    }
                }
            }
            panic!("stream.recv loop exited...");
        });
        return Ok(Response::new(ReceiverStream::new(rx)));
    }

    async fn stream_log(
        &self,
        _: Request<pb::StreamLogRequest>,
    ) -> Result<Response<Self::StreamLogStream>, Status> {
        match async {
            let (tx, rx) = mpsc::channel(1);
            let mut lines = linemux::MuxedLines::new()?;
            lines.add_file("/tmp/log").await?;

            // TODO: Yes, this may produce duplicate lines, when new
            // log entries are produced while we're streaming the
            // backlog out, but do we care?
            use tokio::io::{AsyncBufReadExt, BufReader};
            // The nodelet uses its CWD, but CLN creates a network
            // subdirectory
            let file = tokio::fs::File::open("../log").await?;
            let mut file = BufReader::new(file).lines();

            tokio::spawn(async move {
                match async {
                    while let Some(line) = file.next_line().await? {
                        tx.send(Ok(pb::LogEntry {
                            line: line.trim().to_owned(),
                        }))
                        .await?
                    }

                    while let Ok(Some(line)) = lines.next_line().await {
                        tx.send(Ok(pb::LogEntry {
                            line: line.line().trim().to_string(),
                        }))
                        .await?;
                    }
                    Ok(())
                }
                .await as Result<(), anyhow::Error>
                {
                    Ok(()) => {}
                    Err(e) => {
                        warn!("error streaming logs to client: {}", e);
                    }
                }
            });
            Ok(ReceiverStream::new(rx))
        }
        .await as Result<Self::StreamLogStream, anyhow::Error>
        {
            Ok(v) => Ok(Response::new(v)),
            Err(e) => Err(Status::new(Code::Internal, e.to_string())),
        }
    }

    async fn stream_hsm_requests(
        &self,
        _request: Request<pb::Empty>,
    ) -> Result<Response<Self::StreamHsmRequestsStream>, Status> {
        let hsm_id = HSM_ID_COUNT.fetch_add(1, Ordering::SeqCst);
        SIGNER_COUNT.fetch_add(1, Ordering::SeqCst);
        info!(
            "New signer with hsm_id={} attached, streaming requests",
            hsm_id
        );

        let (tx, rx) = mpsc::channel(10);
        let mut stream = self.stage.mystream().await;
        let signer_state = self.signer_state.clone();
        let ctx = self.ctx.clone();

        tokio::spawn(async move {
            trace!("hsmd hsm_id={} request processor started", hsm_id);
            let mut last_sent_sketch = StateSketch::new();

            {
                // We start by immediately injecting a
                // vls_protocol::Message::GetHeartbeat. This serves two
                // purposes: already send the initial snapshot of the
                // signer state to the signer as early as possible, and
                // triggering a pruning on the signer, if enabled. In
                // incremental mode this ensures that any subsequent,
                // presumably time-critical messages, do not have to carry
                // the large state with them.

                let state_snapshot = signer_state.lock().await.clone();
                let state_entries: Vec<gl_client::pb::SignerStateEntry> =
                    state_snapshot.omit_tombstones().into();
                let state_wire_bytes = signer_state_request_wire_bytes(&state_entries);
                let state_entries: Vec<pb::SignerStateEntry> = state_entries
                    .into_iter()
                    .map(|s| pb::SignerStateEntry {
                        key: s.key,
                        version: s.version,
                        value: s.value,
                        signature: s.signature,
                    })
                    .collect();
                trace!(
                    "Signer state heartbeat to hsm_id={} entries={}, wire_bytes={}",
                    hsm_id,
                    state_entries.len(),
                    state_wire_bytes
                );
                let msg = vls_protocol::msgs::GetHeartbeat {};
                use vls_protocol::msgs::SerBolt;
                let req = crate::pb::HsmRequest {
                    // Notice that the request_counter starts at 1000, to
                    // avoid collisions.
                    request_id: 0,
                    signer_state: state_entries,
                    raw: msg.as_vec(),
                    requests: vec![], // No pending requests yet, nothing to authorize.
                    context: None,
                };

                if let Err(e) = tx.send(Ok(req)).await {
                    log::warn!("Failed to send heartbeat message to signer: {}", e);
                } else {
                    last_sent_sketch = state_snapshot.sketch();
                }
            }

            loop {
                // Also watch for the signer going away, so the stage
                // marks it silent at once rather than on the next
                // request we fail to send it.
                let next = tokio::select! {
                    next = stream.next() => next,
                    _ = tx.closed() => {
                        info!("Signer hsm_id={} closed its request stream", hsm_id);
                        break;
                    }
                };
                let mut req = match next {
                    Err(e) => {
                        error!(
                            "Could not get next request from stage: {:?} for hsm_id={}",
                            e, hsm_id
                        );
                        break;
                    }
                    Ok(r) => r,
                };
                trace!(
                    "Sending request={} to hsm_id={}",
                    req.request.request_id,
                    hsm_id
                );

                let state_snapshot = signer_state.lock().await.clone();
                // Estimate the size of the full state to calculate the bandwidth savings of sending diffs
                let full_entries: Vec<gl_client::pb::SignerStateEntry> =
                    state_snapshot.omit_tombstones().into();
                let full_wire_bytes = signer_state_request_wire_bytes(&full_entries);

                // Send only the changes since the last time we sent state to this signer.
                let diff_state = last_sent_sketch.diff_state(&state_snapshot);
                let outgoing_entries: Vec<gl_client::pb::SignerStateEntry> =
                    diff_state.clone().into();
                let outgoing_wire_bytes = signer_state_request_wire_bytes(&outgoing_entries);
                let outgoing_entry_count = outgoing_entries.len();
                last_sent_sketch.apply_state(&diff_state);

                // TODO Consolidate protos in `gl-client` and `gl-plugin`, then remove this map.
                let outgoing_entries: Vec<pb::SignerStateEntry> = outgoing_entries
                    .into_iter()
                    .map(|s| pb::SignerStateEntry {
                        key: s.key,
                        version: s.version,
                        value: s.value,
                        signature: s.signature,
                    })
                    .collect();

                let saved_percent = savings_percent(full_wire_bytes, outgoing_wire_bytes);
                trace!(
                    "Signer state diff to hsm_id={} request_id={} entries={}, wire_bytes={}, full_wire_bytes={}, saved {}% bandwidth syncing the state",
                    hsm_id,
                    req.request.request_id,
                    outgoing_entry_count,
                    outgoing_wire_bytes,
                    full_wire_bytes,
                    saved_percent
                );

                req.request.signer_state = outgoing_entries;
                req.request.requests = ctx.snapshot().await.into_iter().map(|r| r.into()).collect();

                let serialized_configure_request = SERIALIZED_CONFIGURE_REQUEST.lock().await;

                match &(*serialized_configure_request) {
                    Some(serialized_configure_request) => {
                        let configure_request = serde_json::from_str::<crate::context::Request>(
                            serialized_configure_request,
                        )
                        .unwrap();
                        req.request.requests.push(configure_request.into());
                    }
                    None => {}
                }

                debug!(
                    "Sending signer requests with {} requests and {} state entries",
                    req.request.requests.len(),
                    req.request.signer_state.len()
                );

                eprintln!("WIRE: plugin -> signer: {:?}", req);
                if let Err(e) = tx.send(Ok(req.request)).await {
                    warn!("Error streaming request {:?} to hsm_id={}", e, hsm_id);
                    break;
                }
            }
            info!("Signer hsm_id={} exited", hsm_id);
            SIGNER_COUNT.fetch_sub(1, Ordering::SeqCst);
        });

        trace!("Returning stream_hsm_request channel");
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn respond_hsm_request(
        &self,
        request: Request<pb::HsmResponse>,
    ) -> Result<Response<pb::Empty>, Status> {
        let req = request.into_inner();
        // Any reply, even an error, shows the signer is answering.
        self.stage.note_reply();

        if req.error != "" {
            log::error!("Signer reports an error: {}", req.error);
            log::warn!("The above error was returned instead of a response.");
            return Ok(Response::new(pb::Empty::default()));
        }
        eprintln!("WIRE: signer -> plugin: {:?}", req);

        // Merge diff entries returned by signer.

        // Create a state from the key-value-version tuples. Need to
        // convert here, since `pb` is duplicated in the two different
        // crates.
        let signer_state: Vec<gl_client::pb::SignerStateEntry> = req
            .signer_state
            .iter()
            .map(|i| gl_client::pb::SignerStateEntry {
                key: i.key.to_owned(),
                value: i.value.to_owned(),
                version: i.version,
                signature: i.signature.to_owned(),
            })
            .collect();
        let new_state: gl_client::persist::State = signer_state.into();

        // Apply state changes to the in-memory state
        let mut state = self.signer_state.lock().await;
        let merge_res = state.merge(&new_state).map_err(|e| {
            Status::new(
                Code::Internal,
                format!("Error updating internal state: {e}"),
            )
        })?;
        if merge_res.has_conflicts() {
            debug!(
                "State merge ignored stale versions (count={})",
                merge_res.conflict_count
            );
        }

        // Send changes to the signer_state_store for persistence
        let store = self.signer_state_store.lock().await;
        if let Err(e) = store.write(state.clone()).await {
            log::warn!(
                "The returned state could not be stored. Ignoring response for request_id={}, error={:?}",
                req.request_id, e
            );
            /* Exit here so we don't end up committing the changes
             * to CLN, but not to the state store. That'd cause
             * drifts in states that are very hard to debug, and
             * harder to correct. */
            return Ok(Response::new(pb::Empty::default()));
        }

        if let Err(e) = self.stage.respond(req).await {
            warn!("Suppressing error: {:?}", e);
        }
        Ok(Response::new(pb::Empty::default()))
    }

    type StreamIncomingStream = ReceiverStream<Result<pb::IncomingPayment, Status>>;

    async fn stream_incoming(
        &self,
        _req: tonic::Request<pb::StreamIncomingFilter>,
    ) -> Result<Response<Self::StreamIncomingStream>, Status> {
        // TODO See if we can just return the broadcast::Receiver
        // instead of pulling off broadcast and into an mpsc.
        let (tx, rx) = mpsc::channel(1);
        let mut bcast = self.events.subscribe();
        tokio::spawn(async move {
            while let Ok(p) = bcast.recv().await {
                match p {
                    super::Event::IncomingPayment(p) => {
                        let _ = tx.send(Ok(p)).await;
                    }
                    _ => {}
                }
            }
        });

        return Ok(Response::new(ReceiverStream::new(rx)));
    }

    type StreamNodeEventsStream = ReceiverStream<Result<pb::NodeEvent, Status>>;

    async fn stream_node_events(
        &self,
        _req: tonic::Request<pb::NodeEventsRequest>,
    ) -> Result<Response<Self::StreamNodeEventsStream>, Status> {
        let (tx, rx) = mpsc::channel(1);
        let mut bcast = self.events.subscribe();
        tokio::spawn(async move {
            while let Ok(event) = bcast.recv().await {
                // Convert Event to NodeEvent protobuf, if applicable
                let node_event = match &event {
                    super::Event::IncomingPayment(p) => {
                        // Extract the offchain payment details
                        if let Some(crate::pb::incoming_payment::Details::Offchain(offchain)) =
                            &p.details
                        {
                            Some(pb::NodeEvent {
                                event: Some(pb::node_event::Event::InvoicePaid(pb::InvoicePaid {
                                    payment_hash: offchain.payment_hash.clone(),
                                    bolt11: offchain.bolt11.clone(),
                                    preimage: offchain.preimage.clone(),
                                    label: offchain.label.clone(),
                                    amount_msat: offchain
                                        .amount
                                        .as_ref()
                                        .and_then(|a| a.unit.as_ref())
                                        .map(|u| match u {
                                            pb::amount::Unit::Millisatoshi(m) => *m,
                                            pb::amount::Unit::Satoshi(s) => s * 1000,
                                            pb::amount::Unit::Bitcoin(b) => b * 100_000_000_000,
                                            _ => 0,
                                        })
                                        .unwrap_or(0),
                                    extratlvs: offchain.extratlvs.clone(),
                                })),
                            })
                        } else {
                            None
                        }
                    }
                    // Other event types are not exposed to clients
                    _ => None,
                };

                if let Some(event) = node_event {
                    if tx.send(Ok(event)).await.is_err() {
                        // Client disconnected
                        break;
                    }
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn configure(
        &self,
        req: tonic::Request<pb::GlConfig>,
    ) -> Result<Response<pb::Empty>, Status> {
        self.limit().await;
        let gl_config = req.into_inner();
        let rpc_arc = get_rpc(&self.rpc_path).await;
        let mut rpc = rpc_arc.lock().await;

        let res = rpc
            .call_typed(&cln_rpc::model::requests::GetinfoRequest {})
            .await;

        let network = match res {
            Ok(get_info_response) => match get_info_response.network.parse() {
                Ok(v) => v,
                Err(_) => Err(Status::new(
                    Code::Unknown,
                    format!("Failed to parse 'network' from 'getinfo' response"),
                ))?,
            },
            Err(e) => {
                return Err(Status::new(
                        Code::Unknown,
                        format!("Failed to retrieve a response from 'getinfo' while setting the node's configuration: {}", e),
                    ));
            }
        };

        match bitcoin::Address::from_str(&gl_config.close_to_addr) {
            Ok(address) => {
                if let Err(e) = address.require_network(network) {
                    return Err(Status::new(
                        Code::Unknown,
                        format!("Network validation failed: {}", e),
                    ));
                }
            }
            Err(e) => {
                return Err(Status::new(
                    Code::Unknown,
                    format!(
                        "The address {} is not valid: {}",
                        gl_config.close_to_addr, e
                    ),
                ));
            }
        }

        let requests: Vec<crate::context::Request> = self
            .ctx
            .snapshot()
            .await
            .into_iter()
            .map(|r| r.into())
            .collect();
        let serialized_req = serde_json::to_string(&requests[0]).unwrap();
        let datastore_res = rpc
            .call_typed(&cln_rpc::model::requests::DatastoreRequest {
                key: vec!["glconf".to_string(), "request".to_string()],
                string: Some(serialized_req.clone()),
                hex: None,
                mode: None,
                generation: None,
            })
            .await;

        match datastore_res {
            Ok(_) => {
                let mut cached_gl_config = SERIALIZED_CONFIGURE_REQUEST.lock().await;
                *cached_gl_config = Some(serialized_req);

                Ok(Response::new(pb::Empty::default()))
            }
            Err(e) => {
                return Err(Status::new(
                    Code::Unknown,
                    format!(
                        "Failed to store the raw configure request in the datastore: {}",
                        e
                    ),
                ))
            }
        }
    }

    async fn trampoline_pay(
        &self,
        r: tonic::Request<pb::TrampolinePayRequest>,
    ) -> Result<tonic::Response<pb::TrampolinePayResponse>, Status> {
        tramp::trampolinepay(r.into_inner(), self.rpc_path.clone())
            .await
            .map(cln_rpc::model::responses::PayResponse::into)
            .map(|res: cln_grpc::pb::PayResponse| {
                tonic::Response::new(pb::TrampolinePayResponse {
                    payment_preimage: res.payment_preimage,
                    payment_hash: res.payment_hash,
                    created_at: res.created_at,
                    parts: res.parts,
                    amount_msat: res.amount_msat.unwrap_or_default().msat,
                    amount_sent_msat: res.amount_sent_msat.unwrap_or_default().msat,
                    destination: res.destination.unwrap_or_default(),
                })
            })
            .map_err(|err| {
                debug!("Trampoline payment failed: {}", err);
                err.into()
            })
    }
}

/// Writes `LspInvoiceMeta` using datastore request. `LspInvoiceMeta` is useful for defining
/// some additional information regarding invoice being requested trough Greenlight.
async fn write_lsp_invoice_meta(rpc: &mut ClnRpc, meta: JitRequestMeta) -> Result<()> {
    let record_serialized =
        serde_json::to_string(&meta).context("failed to serialize LspInvoiceMeta")?;

    let datastore_req = cln_rpc::model::requests::DatastoreRequest {
        key: vec!["gl".to_string(), "jit_channels".to_string(), meta.label],
        string: Some(record_serialized),
        hex: None,
        mode: Some(cln_rpc::model::requests::DatastoreMode::CREATE_OR_REPLACE),
        generation: None,
    };

    rpc.call_typed(&datastore_req).await.map_err(|e| {
        anyhow!(
            "Failed to store JIT channel negotiation data in datastore: {}",
            e
        )
    })?;

    Ok(())
}

use cln_grpc::pb::node_server::NodeServer;

#[derive(Clone, Debug)]
struct Lsps2Offer {
    node_id: String,
    #[allow(unused)]
    params: Vec<crate::responses::OpeningFeeParams>,
}

/// Select the LSP and opening fee params to use for an LSPS2 invoice
/// negotiation. Returns `None` if no LSP returned any params at all.
/// Mirrors the lsps-client logic.
fn select_opening_params(
    lsps: Vec<Lsps2Offer>,
    now: chrono::DateTime<chrono::Utc>,
    expiry: Option<u64>,
) -> Option<(String, crate::responses::OpeningFeeParams)> {
    let fut_now = now + chrono::Duration::seconds(expiry.unwrap_or(60) as i64);

    lsps.into_iter()
        .flat_map(|l| l.params.into_iter().map(move |p| (l.node_id.clone(), p)))
        .find(|(_, p)| {
            p.valid_until
                .parse::<chrono::DateTime<chrono::FixedOffset>>()
                .is_ok_and(|t| t > fut_now)
        })
}

impl PluginNodeServer {
    pub async fn run(self) -> Result<()> {
        let addr = self.grpc_binding.parse().unwrap();

        let cln_node = NodeServer::new(
            WrappedNodeServer::new(self.clone())
                .await
                .context("creating NodeServer instance")?,
        );

        let router = tonic::transport::Server::builder()
            .max_frame_size(4 * 1024 * 1024) // 4MB max request size
            .tcp_keepalive(Some(tokio::time::Duration::from_secs(1)))
            .tls_config(self.tls.clone())?
            .layer(SignatureContextLayer {
                ctx: self.ctx.clone(),
            })
            .add_service(RpcWaitService::new(cln_node, self.rpc_path.clone()))
            .add_service(crate::pb::node_server::NodeServer::new(self.clone()));

        router
            .serve(addr)
            .await
            .context("grpc interface exited with error")
    }

    /// Reconnect the peers listed in the `greenlight/peerlist`
    /// datastore, plus the connected peers. Nothing writes that list
    /// any more, so it only holds entries left over from earlier
    /// versions.
    pub async fn reconnect_peers(&self) -> Result<(), Error> {
        if SIGNER_COUNT.load(Ordering::SeqCst) < 1 {
            use anyhow::anyhow;
            return Err(anyhow!(
                "Cannot reconnect peers, no signer to complete the handshake"
            ));
        }

        log::info!("Reconnecting all peers (plugin)");
        let peers = self.get_reconnect_peers().await?;
        log::info!(
            "Found {} peers to reconnect: {:?} (plugin)",
            peers.len(),
            peers.iter().map(|p| p.id.clone())
        );

        // Reconnecting is best effort and must never stall other
        // operations: an unreachable peer (e.g. a stale peerlist entry)
        // makes `connect` hang for minutes. So each attempt gets its own
        // RPC connection instead of the shared one other calls (e.g.
        // `lsp_invoice`) wait on, a timeout, and runs next to the others.
        use futures::StreamExt;
        futures::stream::iter(peers)
            .for_each_concurrent(RECONNECT_CONCURRENCY, |r| {
                let rpc_path = self.rpc_path.clone();
                async move {
                    trace!("Calling connect: {:?} (plugin)", &r.id);
                    let res = match cln_rpc::ClnRpc::new(&rpc_path).await {
                        Ok(mut rpc) => {
                            tokio::time::timeout(RECONNECT_TIMEOUT, rpc.call_typed(&r)).await
                        }
                        Err(e) => {
                            warn!(
                                "Could not open RPC to connect to {}: {:?} (plugin)",
                                &r.id, e
                            );
                            return;
                        }
                    };
                    trace!("Connect returned: {:?} -> {:?} (plugin)", &r.id, res);

                    match res {
                        Ok(Ok(c)) => {
                            info!("Connection to {} established: {:?} (plugin)", &c.id, c)
                        }
                        Ok(Err(e)) => warn!("Could not connect to {}: {:?} (plugin)", &r.id, e),
                        Err(_) => warn!(
                            "Connecting to {} timed out after {:?} (plugin)",
                            &r.id, RECONNECT_TIMEOUT
                        ),
                    }
                }
            })
            .await;
        return Ok(());
    }

    async fn list_peers(
        &self,
        rpc: &mut cln_rpc::ClnRpc,
    ) -> Result<cln_rpc::model::responses::ListpeersResponse, Error> {
        rpc.call_typed(&cln_rpc::model::requests::ListpeersRequest {
            id: None,
            level: None,
        })
        .await
        .map_err(|e| e.into())
    }

    async fn get_lsps_offers(&self, rpc: &mut cln_rpc::ClnRpc) -> Result<Vec<Lsps2Offer>, Error> {
        // Collect peers offering LSP functionality
        let lpeers = self.list_peers(rpc).await?;

        // Filter out the ones that do not announce the LSPs features.
        // TODO: Re-enable the filtering once the cln-lsps-service plugin announces the features.
        let _lsps: Vec<cln_rpc::model::responses::ListpeersPeers> = lpeers
            .peers
            .into_iter()
            //.filter(|p| has_feature(
            //    hex::decode(p.features.clone().unwrap_or_default()).expect("featurebits are hex"),
            //    OPT_SUPPORTS_LSPS
            //))
            .collect();

        // Query all peers for their LSPS offers, but with a brief
        // timeout so the invoice creation isn't help up too long.
        let futs: Vec<
            tokio::task::JoinHandle<(
                String,
                Result<
                    Result<crate::responses::LspGetinfoResponse, cln_rpc::RpcError>,
                    tokio::time::error::Elapsed,
                >,
            )>,
        > = _lsps
            .into_iter()
            .map(|peer| {
                let rpc_path = self.rpc_path.clone();
                tokio::spawn(async move {
                    let peer_id = format!("{:x}", peer.id);
                    let mut rpc = cln_rpc::ClnRpc::new(rpc_path.clone()).await.unwrap();
                    let req = crate::requests::LspGetinfoRequest {
                        lsp_id: peer_id.clone(),
                        token: None,
                    };

                    (
                        peer_id,
                        tokio::time::timeout(
                            tokio::time::Duration::from_secs(2),
                            rpc.call_typed(&req),
                        )
                        .await,
                    )
                })
            })
            .collect();

        let mut res = vec![];
        for f in futs {
            match f.await {
                //TODO We need to drag the node_id along.
                Ok((node_id, Ok(Ok(r)))) => res.push(Lsps2Offer {
                    node_id: node_id,
                    params: r.opening_fee_params_menu,
                }),
                Ok((node_id, Err(e))) => warn!(
                    "Error fetching LSPS menu items from peer_id={}: {:?}",
                    node_id, e
                ),
                Ok((node_id, Ok(Err(e)))) => warn!(
                    "Error fetching LSPS menu items from peer_id={}: {:?}",
                    node_id, e
                ),
                Err(_) => warn!("Timeout fetching LSPS menu items"),
            }
        }

        log::info!("Gathered {} LSP menus", res.len());
        log::trace!("LSP menus: {:?}", &res);

        Ok(res)
    }

    /// Get the total receivable capacity across all active channels.
    ///
    /// Returns the sum of `receivable_msat` for all channels with a
    /// connected peer that are available, i.e., pass
    /// [`crate::channels::is_channel_available`]: this keeps channels we
    /// can actually receive over, including zeroconf JIT channels whose
    /// incoming payment was claimed, while excluding dangling channel
    /// opens that were never funded and never confirmed (abandoned JIT
    /// channels).
    async fn get_receivable_capacity(&self, rpc: &mut cln_rpc::ClnRpc) -> Result<u64, Error> {
        use cln_rpc::primitives::ChannelState;

        let res = rpc
            .call_typed(&cln_rpc::model::requests::ListpeerchannelsRequest { id: None })
            .await?;

        let total: u64 = res
            .channels
            .into_iter()
            .filter(|c| {
                c.peer_connected
                    && crate::channels::is_channel_available(
                        c.state == ChannelState::CHANNELD_NORMAL,
                        c.short_channel_id.is_some(),
                        c.max_to_us_msat.as_ref().map(|a| a.msat()).unwrap_or(0),
                    )
            })
            .filter_map(|c| c.receivable_msat)
            .map(|a| a.msat())
            .sum();

        log::debug!("Total receivable capacity: {} msat", total);
        Ok(total)
    }

    async fn get_reconnect_peers(
        &self,
    ) -> Result<Vec<cln_rpc::model::requests::ConnectRequest>, Error> {
        // Own connection: don't queue behind, or hold up, the shared one.
        let mut rpc = cln_rpc::ClnRpc::new(&self.rpc_path).await?;
        let peers = self.list_peers(&mut rpc).await?;

        let mut requests: Vec<cln_rpc::model::requests::ConnectRequest> = peers
            .peers
            .iter()
            .filter(|&p| p.connected)
            .map(|p| cln_rpc::model::requests::ConnectRequest {
                id: p.id.to_string(),
                host: None,
                port: None,
            })
            .collect();

        let mut dspeers: Vec<cln_rpc::model::requests::ConnectRequest> = rpc
            .call_typed(&cln_rpc::model::requests::ListdatastoreRequest {
                key: Some(vec!["greenlight".to_string(), "peerlist".to_string()]),
            })
            .await?
            .datastore
            .iter()
            .map(|x| {
                // We need to replace unnecessary escape characters that
                // have been added by the datastore, as serde is a bit
                // picky on that.
                let mut s = x.string.clone().unwrap();
                s = s.replace('\\', "");
                serde_json::from_str::<messages::Peer>(&s).unwrap()
            })
            .map(|x| cln_rpc::model::requests::ConnectRequest {
                id: x.id,
                host: Some(x.addr),
                port: None,
            })
            .collect();

        // Merge the two peer lists;
        requests.append(&mut dspeers);
        requests.sort_by(|a, b| a.id.cmp(&b.id));
        requests.dedup_by(|a, b| a.id.eq(&b.id));

        Ok(requests)
    }
}

use tower::{Layer, Service};

#[derive(Debug, Clone)]
pub struct SignatureContextLayer {
    ctx: crate::context::Context,
}

impl SignatureContextLayer {
    pub fn new(context: crate::context::Context) -> Self {
        SignatureContextLayer { ctx: context }
    }
}

impl<S> Layer<S> for SignatureContextLayer {
    type Service = SignatureContextService<S>;

    fn layer(&self, service: S) -> Self::Service {
        SignatureContextService {
            inner: service,
            ctx: self.ctx.clone(),
        }
    }
}

// Is the maximum message size we allow to buffer up on requests.
const MAX_MESSAGE_SIZE: usize = 4000000;

#[derive(Debug, Clone)]
pub struct SignatureContextService<S> {
    inner: S,
    ctx: crate::context::Context,
}

impl<S> Service<hyper::Request<hyper::Body>> for SignatureContextService<S>
where
    S: Service<hyper::Request<hyper::Body>, Response = hyper::Response<tonic::body::BoxBody>>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    type Response = S::Response;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = futures::future::BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, request: hyper::Request<hyper::Body>) -> Self::Future {
        // This is necessary because tonic internally uses `tower::buffer::Buffer`.
        // See https://github.com/tower-rs/tower/issues/547#issuecomment-767629149
        // for details on why this is necessary
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let reqctx = self.ctx.clone();

        Box::pin(async move {
            use tonic::codegen::Body;
            let (parts, mut body) = request.into_parts();

            let uri = parts.uri.path_and_query().unwrap();
            let _ = RPC_BCAST
                .clone()
                .send(super::Event::RpcCall(uri.to_string()));

            let pubkey = parts
                .headers
                .get("glauthpubkey")
                .and_then(|k| general_purpose::STANDARD_NO_PAD.decode(k).ok());

            let sig = parts
                .headers
                .get("glauthsig")
                .and_then(|k| general_purpose::STANDARD_NO_PAD.decode(k).ok());

            use bytes::Buf;
            let timestamp: Option<u64> = parts
                .headers
                .get("glts")
                .and_then(|k| general_purpose::STANDARD_NO_PAD.decode(k).ok())
                .map(|s| s.as_slice().get_u64());

            let rune = parts
                .headers
                .get("glrune")
                .and_then(|k| general_purpose::URL_SAFE.decode(k).ok());

            if let (Some(pk), Some(sig), Some(rune)) = (pubkey, sig, rune) {
                // Now that we know we'll be adding this to the
                // context we can start buffering the request.
                let mut buf = Vec::new();
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.unwrap();
                    // We check on the MAX_MESSAGE_SIZE to avoid an unlimited sized
                    // message buffer
                    if buf.len() + chunk.len() > MAX_MESSAGE_SIZE {
                        debug!("Message {} exceeds size limit", uri.path().to_string());
                        return Ok(tonic::Status::new(
                            tonic::Code::InvalidArgument,
                            format!("payload too large"),
                        )
                        .to_http());
                    }
                    buf.put(chunk);
                }

                trace!(
                    "Got a request for {} with pubkey={}, sig={}, rune={} and body size={:?}",
                    uri,
                    hex::encode(&pk),
                    hex::encode(&sig),
                    hex::encode(&rune),
                    &buf.len(),
                );
                let req = crate::context::Request::new(
                    uri.to_string(),
                    <bytes::Bytes>::from(buf.clone()),
                    pk,
                    sig,
                    timestamp,
                    rune,
                );

                reqctx.add_request(req.clone()).await;

                let body: hyper::Body = buf.into();
                let request = hyper::Request::from_parts(parts, body);
                let res = inner.call(request).await;

                // Defer cleanup into a separate task, otherwise we'd
                // need `res` to be `Send` which we can't
                // guarantee. This is needed since adding an await
                // point splits the state machine at that point.
                tokio::spawn(async move {
                    reqctx.remove_request(req).await;
                });
                res.map_err(Into::into)
            } else {
                // No point in buffering the request, we're not going
                // to add it to the `HsmRequestContext`
                let request = hyper::Request::from_parts(parts, body);
                inner.call(request).await.map_err(Into::into)
            }
        })
    }
}

mod rpcwait;
pub use rpcwait::RpcWaitService;

#[cfg(test)]
mod test {
    use super::*;
    use crate::responses::OpeningFeeParams;

    fn param(min_fee_msat: &str) -> OpeningFeeParams {
        OpeningFeeParams {
            min_fee_msat: min_fee_msat.to_string(),
            proportional: 0,
            valid_until: "2100-01-01T00:00:00Z".to_string(),
            min_lifetime: 144,
            max_client_to_self_delay: 1024,
            min_payment_size_msat: "0".to_string(),
            max_payment_size_msat: "1000000000".to_string(),
            promise: "promise".to_string(),
        }
    }

    fn param_with_time(min_fee_msat: &str, valid_until: String) -> OpeningFeeParams {
        OpeningFeeParams {
            min_fee_msat: min_fee_msat.to_string(),
            proportional: 0,
            valid_until,
            min_lifetime: 144,
            max_client_to_self_delay: 1024,
            min_payment_size_msat: "0".to_string(),
            max_payment_size_msat: "1000000000".to_string(),
            promise: "promise".to_string(),
        }
    }

    #[test]
    fn test_select_opening_params_empty() {
        // No LSPs at all -> nothing to select.
        assert!(select_opening_params(vec![], chrono::Utc::now(), None).is_none());
    }

    #[test]
    fn test_select_opening_params_first_lsp_empty() {
        // The first LSP got selected but returned an empty param set.
        // We must skip it and fall back to the next LSP that actually
        // returned usable params.
        let lsps = vec![
            Lsps2Offer {
                node_id: "lsp_empty".to_string(),
                params: vec![],
            },
            Lsps2Offer {
                node_id: "lsp_good".to_string(),
                params: vec![param("100")],
            },
        ];

        let (lsp_id, p) = select_opening_params(lsps, chrono::Utc::now(), None)
            .expect("should fall back to second LSP");
        assert_eq!(lsp_id, "lsp_good");
        assert_eq!(p.min_fee_msat, "100");
    }

    #[test]
    fn test_select_opening_params_all_empty() {
        // Every LSP returned an empty param set -> nothing valid to pick.
        let lsps = vec![
            Lsps2Offer {
                node_id: "lsp_empty_1".to_string(),
                params: vec![],
            },
            Lsps2Offer {
                node_id: "lsp_empty_2".to_string(),
                params: vec![],
            },
        ];

        assert!(select_opening_params(lsps, chrono::Utc::now(), None).is_none());
    }

    #[test]
    fn test_select_opening_params_with_expiry() {
        let now = chrono::Utc::now();

        // When the first LSP does return params we keep using it.
        let lsps = vec![
            Lsps2Offer {
                node_id: "lsp_first".to_string(),
                params: vec![
                    param_with_time("1", (now + chrono::Duration::hours(5)).to_string()),
                    param_with_time("2", (now + chrono::Duration::hours(3)).to_string()),
                ],
            },
            Lsps2Offer {
                node_id: "lsp_second".to_string(),
                params: vec![
                    param_with_time("3", (now + chrono::Duration::hours(7)).to_string()),
                    param_with_time("4", (now + chrono::Duration::hours(10)).to_string()),
                ],
            },
        ];

        // No expiry
        let (lsp_id, p) =
            select_opening_params(lsps.clone(), chrono::Utc::now(), None).expect("expect offer exists");
        assert_eq!(lsp_id, "lsp_first");
        assert_eq!(p.min_fee_msat, "1");

        // first valid more than 4 hors
        let (lsp_id, p) =
            select_opening_params(lsps.clone(), chrono::Utc::now(), Some(60*60*4)).expect("expect offer exists");
        assert_eq!(lsp_id, "lsp_first");
        assert_eq!(p.min_fee_msat, "1");

        // first valid more than 5 hours (also - rime range non inclusion)
        let (lsp_id, p) =
            select_opening_params(lsps.clone(), chrono::Utc::now(), Some(60*60*5)).expect("expect offer exists");
        assert_eq!(lsp_id, "lsp_second");
        assert_eq!(p.min_fee_msat, "3");
    }
}
