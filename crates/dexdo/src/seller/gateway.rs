//! Seller gateway: accepting buyer connections, stream-session
//! authorization, and relaying each consumer request to the upstream and its response back.

use crate::api_format::{forwarded_request_headers, ApiFormat, RequestBody};
use crate::seller::auth::{challenge_bytes, AuthRegistry, HEALTH_CHALLENGE_TC};
use crate::seller::capacity::{
    lock_or_recover, CapacityManager, CapacityReservation, CapacitySnapshot, ReserveError,
    POISONED_LOCK_MESSAGE,
};
use crate::seller::upstream::{ProviderRequest, UpstreamConfig, UpstreamEvent};
use anyhow::{anyhow, Result as AnyResult};
use dexdo_core::note::Signature;
use dexdo_core::params::{
    BUYER_API_REQUEST_BODY_MAX_BYTES, GATEWAY_CLIENT_CHANNEL_CAPACITY, GATEWAY_REQUEST_MAX_BYTES,
    GATEWAY_UPSTREAM_CHANNEL_CAPACITY,
};
use dexdo_core::{DealChainState, DealSubscription};
use dexdo_proto::{
    BillingUsage, Challenge, ChallengeRequest, Gateway, GatewayServer, StreamFrame, StreamRequest,
};
use rand::RngCore;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};
use tonic::{Request, Response, Status};

const DELIVERY_UPDATE_LOCK: &str = "seller gateway delivery update";
const GATEWAY_LIMITS_LOCK: &str = "seller gateway limits";
const GATEWAY_DELIVERED_LOCK: &str = "seller gateway delivered";
const GATEWAY_UPSTREAMS_LOCK: &str = "seller gateway upstreams";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChainUnavailableAction {
    #[default]
    Stop,
    KeepServing,
}

impl ChainUnavailableAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::KeepServing => "keep_serving",
        }
    }

    pub fn from_config(value: &str) -> Option<Self> {
        match value {
            "stop" => Some(Self::Stop),
            "keep_serving" => Some(Self::KeepServing),
            _ => None,
        }
    }

    pub fn supported_values() -> &'static [&'static str] {
        &["stop", "keep_serving"]
    }
}

#[derive(Clone, Debug)]
pub struct UpstreamFailure {
    pub token_contract: String,
    pub error_class: &'static str,
    pub retryable: bool,
    pub grpc_status: String,
    pub http_status: Option<u16>,
    event_sequence: Arc<AtomicU64>,
}

impl UpstreamFailure {
    fn from_status(token_contract: &str, status: &Status, event_sequence: Arc<AtomicU64>) -> Self {
        let http_status = status
            .message()
            .strip_prefix("upstream HTTP ")
            .and_then(|suffix| suffix.split_whitespace().next())
            .and_then(|code| code.parse::<u16>().ok());
        let message = status.message().to_ascii_lowercase();
        let error_class = if matches!(http_status, Some(401 | 403))
            || matches!(
                status.code(),
                tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            ) {
            "auth"
        } else if status.code() == tonic::Code::DeadlineExceeded
            || message.contains("timeout")
            || message.contains("timed out")
        {
            "timeout"
        } else if message.starts_with("upstream connect failed") {
            "connect"
        } else if http_status.is_some() {
            "http"
        } else {
            "upstream"
        };
        let retryable = error_class != "auth"
            && (dexdo_proto::is_retryable_upstream(status)
                || http_status.map_or_else(
                    || {
                        matches!(
                            status.code(),
                            tonic::Code::DeadlineExceeded
                                | tonic::Code::ResourceExhausted
                                | tonic::Code::Aborted
                                | tonic::Code::Unavailable
                        )
                    },
                    |code| code == 408 || code == 429 || code >= 500,
                ));
        let grpc_code = crate::telemetry::grpc_status_name(status.code());
        tracing::event!(
            name: "dexdo.seller.upstream.failed", target: module_path!(), tracing::Level::WARN, {
            "rpc.system.name" = "grpc",
            "rpc.method" = "dexdo.v1.Gateway/OpenStream",
            "rpc.status_code" = grpc_code,
            "error.type" = grpc_code,
            "http.response.status_code" = http_status,
            }, "seller upstream failed"
        );
        Self {
            token_contract: token_contract.to_string(),
            error_class,
            retryable,
            grpc_status: format!("{:?}", status.code()),
            http_status,
            event_sequence,
        }
    }

    /// A provider error answer relayed to the buyer as received.
    fn from_http_status(
        token_contract: &str,
        http_status: u16,
        event_sequence: Arc<AtomicU64>,
    ) -> Self {
        tracing::event!(
            name: "dexdo.seller.upstream.failed", target: module_path!(), tracing::Level::WARN, {
            "http.response.status_code" = http_status,
            "error.type" = %http_status,
            }, "seller upstream returned an error response"
        );
        Self {
            token_contract: token_contract.to_string(),
            error_class: if matches!(http_status, 401 | 403) {
                "auth"
            } else {
                "http"
            },
            retryable: http_status == 408 || http_status == 429 || http_status >= 500,
            grpc_status: format!("{:?}", tonic::Code::Unavailable),
            http_status: Some(http_status),
            event_sequence,
        }
    }

    pub fn next_event_seq(&self) -> u64 {
        self.event_sequence.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// Per-deal payment tracking. `count` is the cumulative accepted payment in
/// provider-token units across all of this deal's gRPC streams. Each clean request terminal adds its
/// charged portion exactly once. `done` means no more billable usage will arrive for the session.
/// `billing_exhausted` requests a seller stop after a subscription overrun beyond the probe.
/// Ordinary deals reconcile request overruns in the capacity record while claims keep running.
/// The seller's `drive_advance` reads `count` and `done` so finalized ticks stay within accepted usage.
#[derive(Clone, Default)]
pub struct DealDelivery {
    pub count: Arc<AtomicU64>,
    pub done: Arc<AtomicBool>,
    pub billing_exhausted: Arc<AtomicBool>,
    update_lock: Arc<Mutex<()>>,
    event_sequence: Arc<AtomicU64>,
    terminal_trail_emitted: Arc<AtomicBool>,
    changed: Arc<tokio::sync::Notify>,
}

impl DealDelivery {
    pub fn changed(&self) -> &tokio::sync::Notify {
        &self.changed
    }

    pub fn next_event_seq(&self) -> u64 {
        self.event_sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn claim_terminal_trail(&self) -> bool {
        self.terminal_trail_emitted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Terminal classification for one request's authoritative delivery accounting.

/// Capacity consumers use this only to reconcile an already-created request reservation. Provider-specific
/// counting remains entirely inside [`crate::seller::upstream`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthoritativeDeliveryFinish {
    /// The request ended before forwarding output and before accepting terminal usage.
    Interrupted,
    /// Some non-empty output was forwarded without a valid clean terminal usage record.
    AmbiguousUsage,
}

fn unfinished_delivery_finish(saw_output: bool) -> AuthoritativeDeliveryFinish {
    if saw_output {
        AuthoritativeDeliveryFinish::AmbiguousUsage
    } else {
        AuthoritativeDeliveryFinish::Interrupted
    }
}

/// Request-scoped accounting event emitted by the gateway relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthoritativeDeliveryEvent {
    /// One validated terminal request total, committed atomically with reservation completion.
    Completed(NonZeroU64),
    /// Emitted exactly once when the relay fails before a valid clean completion.
    Finished(AuthoritativeDeliveryFinish),
}

/// Narrow seam for consumers that must durably reconcile request reservations with authoritative delivery.

/// Implementations must record each event before returning. Temporary accounting storage failures
/// pause completion of the same validated bill; permanent failures terminate the stream fail-closed.
/// The gateway never derives tokens from text, bytes, words or frames.
#[allow(clippy::result_large_err)]
pub trait AuthoritativeDeliveryRecorder: Send + Sync {
    fn record_authoritative_delivery(
        &self,
        event: AuthoritativeDeliveryEvent,
    ) -> Result<(), Status>;

    /// Whether admission and failure reconciliation use the shared request budget.
    fn shared_budget(&self) -> bool {
        false
    }

    /// Commit the accepted amount together with any provider overrun beyond its grant.
    fn complete_billing(&self, tokens: NonZeroU64, over_grant: bool) -> Result<u64, Status> {
        self.record_authoritative_delivery(AuthoritativeDeliveryEvent::Completed(tokens))?;
        if over_grant {
            self.mark_billing_exhausted();
        }
        Ok(tokens.get())
    }

    fn complete_response(
        &self,
        tokens: NonZeroU64,
        over_grant: bool,
    ) -> Result<(u64, Option<u64>), Status> {
        self.complete_billing(tokens, over_grant)
            .map(|charged| (charged, None))
    }

    /// Mark that the provider's terminal bill exceeded this request's authorized reservation.
    /// The accepted amount is recorded first; `done` then tells the existing advance driver that no
    /// later request may add billable usage to this deal.
    fn mark_billing_exhausted(&self) {}
}

impl AuthoritativeDeliveryRecorder for DealDelivery {
    fn record_authoritative_delivery(
        &self,
        event: AuthoritativeDeliveryEvent,
    ) -> Result<(), Status> {
        match event {
            AuthoritativeDeliveryEvent::Completed(tokens) => {
                let _guard = self.update_lock.lock().map_err(|_| {
                    capacity_status(anyhow!("{POISONED_LOCK_MESSAGE}: {DELIVERY_UPDATE_LOCK}"))
                })?;
                let next = checked_authoritative_tokens(&self.count, tokens.get())?;
                self.count.store(next, Ordering::Release);
                self.changed.notify_one();
                Ok(())
            }
            AuthoritativeDeliveryEvent::Finished(_) => Ok(()),
        }
    }

    fn mark_billing_exhausted(&self) {
        self.billing_exhausted.store(true, Ordering::Release);
        self.done.store(true, Ordering::Release);
        self.changed.notify_one();
    }
}

struct CapacityDeliveryRecorder {
    reservation: CapacityReservation,
    delivery: DealDelivery,
}

impl AuthoritativeDeliveryRecorder for CapacityDeliveryRecorder {
    fn shared_budget(&self) -> bool {
        self.reservation.is_shared()
    }

    fn complete_billing(&self, tokens: NonZeroU64, over_grant: bool) -> Result<u64, Status> {
        self.complete_response(tokens, over_grant)
            .map(|(charged, _)| charged)
    }

    fn complete_response(
        &self,
        tokens: NonZeroU64,
        over_grant: bool,
    ) -> Result<(u64, Option<u64>), Status> {
        self.complete_allocation(tokens, over_grant)
    }

    fn record_authoritative_delivery(
        &self,
        event: AuthoritativeDeliveryEvent,
    ) -> Result<(), Status> {
        match event {
            AuthoritativeDeliveryEvent::Completed(tokens) => {
                self.complete_billing(tokens, false).map(|_| ())
            }
            AuthoritativeDeliveryEvent::Finished(finish) => {
                let _guard = self.delivery.update_lock.lock().map_err(|_| {
                    capacity_status(anyhow!("{POISONED_LOCK_MESSAGE}: {DELIVERY_UPDATE_LOCK}"))
                })?;
                let durable = match finish {
                    AuthoritativeDeliveryFinish::Interrupted => self.reservation.finish_exact(),
                    AuthoritativeDeliveryFinish::AmbiguousUsage => {
                        self.reservation.finish_ambiguous()
                    }
                }
                .map_err(capacity_status)?;
                if durable > 0 {
                    let next = checked_authoritative_tokens(&self.delivery.count, durable)?;
                    self.delivery.count.store(next, Ordering::Release);
                }
                if self.delivery.billing_exhausted.load(Ordering::Acquire)
                    && self.reservation.active_shared_requests() == 0
                {
                    self.delivery.done.store(true, Ordering::Release);
                }
                self.delivery.changed.notify_one();
                Ok(())
            }
        }
    }
}

#[allow(clippy::result_large_err)]
impl CapacityDeliveryRecorder {
    fn complete_allocation(
        &self,
        tokens: NonZeroU64,
        over_grant: bool,
    ) -> Result<(u64, Option<u64>), Status> {
        let _guard = self.delivery.update_lock.lock().map_err(|_| {
            capacity_status(anyhow!("{POISONED_LOCK_MESSAGE}: {DELIVERY_UPDATE_LOCK}"))
        })?;
        // Admission and completion share this lock: close admission before publishing done.
        // It also serializes the durable allocation and its claim counter.
        // Check the wider sum before persistence, including the zero-charge case.
        let before = self.delivery.count.load(Ordering::Acquire);
        checked_authoritative_tokens(&self.delivery.count, tokens.get())?;
        let (charged, cumulative) = self
            .reservation
            .finish_response(tokens.get(), over_grant)
            .map_err(capacity_status)?;
        self.delivery
            .count
            .store(before + charged, Ordering::Release);
        if self.reservation.stop_on_overrun() && (over_grant || charged < tokens.get()) {
            self.delivery
                .billing_exhausted
                .store(true, Ordering::Release);
        }
        if self.delivery.billing_exhausted.load(Ordering::Acquire)
            && self.reservation.active_shared_requests() == 0
        {
            self.delivery.done.store(true, Ordering::Release);
        }
        self.delivery.changed.notify_one();
        Ok((charged, cumulative))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamLimits {
    mock_token_count: u64,
    deal: DealSubscription,
    retry: CapacityRetry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CapacityRetry {
    bounds: dexdo_core::ClaimBounds,
    state: DealChainState,
    next_attempt: tokio::time::Instant,
}

impl CapacityRetry {
    fn delay(
        self,
        unix_now: std::time::Duration,
        now: tokio::time::Instant,
    ) -> std::time::Duration {
        use std::time::Duration;
        let allowed = if self.state.probe_accepted {
            Duration::from_secs(self.state.last_claim_time).saturating_add(
                self.bounds
                    .min_claim_interval
                    .max(self.bounds.min_seconds_per_tick),
            )
        } else {
            // Registration precedes open(): until its first readback, allow a full probe window.
            let anchor = if self.state.probe_time == 0 {
                unix_now
            } else {
                Duration::from_secs(self.state.probe_time)
            };
            anchor.saturating_add(self.bounds.probe_window)
        };
        allowed
            .saturating_sub(unix_now)
            .max(self.next_attempt.saturating_duration_since(now))
            // One existing confirmation/readback poll, not a guarantee of transaction inclusion.
            .saturating_add(dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval)
            .max(dexdo_core::params::CAPACITY_RETRY_DEFAULT)
    }
}

type DealPauses = HashSet<(String, &'static str)>;

/// Gateway state, shared across gRPC calls.
pub struct GatewayState {
    pub auth: AuthRegistry,
    /// Per-deal limits. An empty/zero mock entry = seller no-show in mock mode.
    limits: Mutex<HashMap<String, StreamLimits>>,
    /// Per-deal accepted billable-usage tracking, created on first access.
    delivered: Mutex<HashMap<String, DealDelivery>>,
    /// Durable per-TC capacity derived only from strict on-chain deal state.
    capacity: CapacityManager,

    /// Upstream choice (mock model vs the real adapter). Immutable for the gateway's lifetime.
    upstream: UpstreamConfig,
    upstreams: Mutex<HashMap<String, UpstreamConfig>>,
    upstream_uptime_tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    upstream_failure_tx: mpsc::UnboundedSender<UpstreamFailure>,
    upstream_failure_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<UpstreamFailure>>,
    chain_unavailable: watch::Sender<DealPauses>,
    keep_serving_when_chain_unavailable: AtomicBool,
    max_concurrent_requests_per_deal: AtomicU32,
}

impl Drop for GatewayState {
    fn drop(&mut self) {
        for task in lock_or_recover(&self.upstream_uptime_tasks, "upstream uptime tasks").values() {
            task.abort();
        }
    }
}

impl GatewayState {
    /// Gateway with the mock model.
    pub fn new() -> Self {
        Self::with_upstream(UpstreamConfig::Mock)
    }

    /// Gateway with the chosen upstream.
    pub fn with_upstream(upstream: UpstreamConfig) -> Self {
        Self::with_capacity(upstream, CapacityManager::in_memory())
    }

    pub fn with_upstream_and_deals_dir(upstream: UpstreamConfig, deals_dir: PathBuf) -> Self {
        Self::with_capacity(upstream, CapacityManager::in_deals_dir(deals_dir))
    }

    fn with_capacity(upstream: UpstreamConfig, capacity: CapacityManager) -> Self {
        let (upstream_failure_tx, upstream_failure_rx) = mpsc::unbounded_channel();
        let (chain_unavailable, _) = watch::channel(HashSet::new());
        Self {
            auth: AuthRegistry::new(),
            limits: Mutex::new(HashMap::new()),
            delivered: Mutex::new(HashMap::new()),
            capacity,

            upstream,
            upstreams: Mutex::new(HashMap::new()),
            upstream_uptime_tasks: Mutex::new(HashMap::new()),
            upstream_failure_tx,
            upstream_failure_rx: tokio::sync::Mutex::new(upstream_failure_rx),
            chain_unavailable,
            keep_serving_when_chain_unavailable: AtomicBool::new(false),
            max_concurrent_requests_per_deal: AtomicU32::new(
                dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL.get(),
            ),
        }
    }

    pub fn set_max_concurrent_requests_per_deal(&self, limit: std::num::NonZeroU32) {
        self.max_concurrent_requests_per_deal
            .store(limit.get(), Ordering::Release);
    }

    pub fn active_requests(&self, token_contract: &str) -> u32 {
        self.capacity
            .active_shared_requests(&token_contract.to_string())
    }

    pub fn set_chain_unavailable_action(&self, action: ChainUnavailableAction) {
        self.keep_serving_when_chain_unavailable.store(
            action == ChainUnavailableAction::KeepServing,
            Ordering::Release,
        );
    }

    pub fn report_chain_unavailable(&self, token_contract: &str) -> ChainUnavailableAction {
        self.report_chain_unavailable_for(token_contract, "claim")
    }

    pub fn report_chain_unavailable_for(
        &self,
        token_contract: &str,
        source: &'static str,
    ) -> ChainUnavailableAction {
        if self
            .keep_serving_when_chain_unavailable
            .load(Ordering::Acquire)
        {
            return ChainUnavailableAction::KeepServing;
        }
        self.pause_deal(token_contract, source);
        ChainUnavailableAction::Stop
    }

    /// A storage pause is mandatory even when chain availability policy is keep_serving.
    pub fn pause_deal(&self, token_contract: &str, source: &'static str) {
        if self
            .chain_unavailable
            .send_if_modified(|paused| paused.insert((token_contract.to_owned(), source)))
        {
            tracing::warn!(
                event = "seller_deal_paused",
                token_contract,
                source,
                "seller paused this deal while required reads or accounting recover"
            );
        }
    }

    pub fn resume_deal(&self, token_contract: &str, source: &'static str) {
        if self
            .chain_unavailable
            .send_if_modified(|paused| paused.remove(&(token_contract.to_owned(), source)))
        {
            tracing::info!(
                event = "seller_deal_dependency_recovered",
                token_contract,
                source,
                "seller recovered a required dependency for this deal"
            );
        }
    }

    fn deal_unavailable(&self, token_contract: &str) -> bool {
        self.chain_unavailable
            .borrow()
            .iter()
            .any(|(tc, _)| tc == token_contract)
    }

    #[cfg(test)]
    fn chain_unavailable(&self) -> bool {
        !self.chain_unavailable.borrow().is_empty()
    }

    fn subscribe_chain_unavailable(&self) -> watch::Receiver<DealPauses> {
        self.chain_unavailable.subscribe()
    }

    pub fn route_stream(&self, token_contract: &str, upstream: UpstreamConfig) {
        lock_or_recover(&self.upstreams, GATEWAY_UPSTREAMS_LOCK)
            .insert(token_contract.to_string(), upstream);
    }

    /// Pool lanes share this gateway, including across replenishment of a note.
    pub fn watch_model_uptime(&self, model: &str, upstream: &UpstreamConfig) {
        if crate::telemetry::enabled() {
            let mut tasks = lock_or_recover(&self.upstream_uptime_tasks, "upstream uptime tasks");
            tasks.entry(model.to_owned()).or_insert_with(|| {
                tokio::spawn(crate::telemetry::run_upstream_uptime(
                    model.to_owned(),
                    upstream.clone(),
                ))
            });
        }
    }

    /// Register mock/offline capacity with canonical bounds. Production supplies contract bounds below.
    pub fn register_stream(
        &self,
        token_contract: &str,
        buyer_pubkey: dexdo_core::note::NotePubkey,
        mock_token_count: u64,
        state: DealChainState,
        deal: DealSubscription,
    ) -> AnyResult<()> {
        self.register_stream_with_claim_bounds(
            token_contract,
            buyer_pubkey,
            mock_token_count,
            state,
            deal,
            dexdo_core::ClaimBounds::canonical(),
        )
    }

    /// Register production capacity with the per-deal bounds read from the contract.
    pub fn register_stream_with_claim_bounds(
        &self,
        token_contract: &str,
        buyer_pubkey: dexdo_core::note::NotePubkey,
        mock_token_count: u64,
        state: DealChainState,
        deal: DealSubscription,
        bounds: dexdo_core::ClaimBounds,
    ) -> AnyResult<()> {
        let token_contract_display = dexdo_core::address::display_self_dapp(token_contract);
        let snapshot = self
            .capacity
            .reconcile_deal(&token_contract.to_string(), state, deal)?
            .ok_or_else(|| anyhow!("TokenContract {token_contract_display} is terminal"))?;
        // The claim driver bills the deal's whole accepted usage, so a restarted gateway resumes
        // counting from all of it, not from the part `tokensPending` does not cover yet.
        let durable_delivered = snapshot
            .tokens_pending_anchor
            .checked_add(snapshot.local_delivered_after_anchor)
            .and_then(|delivered| u64::try_from(delivered).ok())
            .ok_or_else(|| {
                anyhow!(
                    "TokenContract {token_contract_display} durable delivery {} + {} exceeds gateway uint64",
                    snapshot.tokens_pending_anchor,
                    snapshot.local_delivered_after_anchor
                )
            })?;
        self.limits
            .lock()
            .map_err(|_| anyhow!("{POISONED_LOCK_MESSAGE}: {GATEWAY_LIMITS_LOCK}"))?
            .insert(
                token_contract.to_string(),
                StreamLimits {
                    mock_token_count,
                    deal,
                    retry: CapacityRetry {
                        bounds,
                        state,
                        next_attempt: tokio::time::Instant::now()
                            + if state.probe_accepted {
                                bounds.min_claim_interval
                            } else {
                                bounds.probe_window
                            },
                    },
                },
            );
        self.auth.register(token_contract, buyer_pubkey);
        self.delivery(token_contract)
            .count
            .store(durable_delivered, Ordering::Release);
        Ok(())
    }

    /// Remove only one terminal/failed deal from the shared listener.
    pub fn unregister_stream(&self, token_contract: &str) {
        crate::telemetry::forget(token_contract);
        if !self.deal_unavailable(token_contract) {
            self.auth.unregister(token_contract);
        }
        lock_or_recover(&self.limits, GATEWAY_LIMITS_LOCK).remove(token_contract);
        lock_or_recover(&self.delivered, GATEWAY_DELIVERED_LOCK).remove(token_contract);
        lock_or_recover(&self.upstreams, GATEWAY_UPSTREAMS_LOCK).remove(token_contract);
    }

    pub fn reconcile_subscription_capacity(
        &self,
        token_contract: &str,
        state: DealChainState,
        subscription: DealSubscription,
    ) -> AnyResult<Option<CapacitySnapshot>> {
        if !subscription.is_subscription() {
            let token_contract = dexdo_core::address::display_self_dapp(token_contract);
            return Err(anyhow!(
                "TokenContract {token_contract}: subscription keeper observed an ordinary deal shape"
            ));
        }
        self.reconcile_deal_capacity(token_contract, state, subscription)
    }

    pub fn reconcile_deal_capacity(
        &self,
        token_contract: &str,
        state: DealChainState,
        deal: DealSubscription,
    ) -> AnyResult<Option<CapacitySnapshot>> {
        let snapshot = self
            .capacity
            .reconcile_deal(&token_contract.to_string(), state, deal)?;
        if let Some(retry) = lock_or_recover(&self.limits, GATEWAY_LIMITS_LOCK)
            .get_mut(token_contract)
            .map(|limits| &mut limits.retry)
        {
            retry.state = state;
        }
        Ok(snapshot)
    }

    /// Read-only hint from the existing driver's actual sleep; does not change its cadence.
    pub fn schedule_capacity_retry(&self, token_contract: &str, delay: std::time::Duration) {
        if let Some(retry) = lock_or_recover(&self.limits, GATEWAY_LIMITS_LOCK)
            .get_mut(token_contract)
            .map(|limits| &mut limits.retry)
        {
            retry.next_attempt = tokio::time::Instant::now() + delay;
        }
    }

    fn reserve_status(&self, token_contract: &str, error: ReserveError) -> Status {
        // Reservations and the trial ceiling can hide paid remainder. Only accepted usage
        // equal to the whole ordinary purchase proves that reconciliation cannot reopen it.
        if matches!(error, ReserveError::Exhausted | ReserveError::OnchainLimit)
            && self
                .limits(token_contract)
                .is_some_and(|limits| !limits.deal.is_subscription())
            && self
                .capacity
                .snapshot(&token_contract.to_string())
                .ok()
                .flatten()
                .is_some_and(|snapshot| {
                    snapshot
                        .tokens_pending_anchor
                        .checked_add(snapshot.local_delivered_after_anchor)
                        == Some(snapshot.funded_tokens)
                })
        {
            let mut status = Status::resource_exhausted("the funded deal budget is exhausted");
            status
                .metadata_mut()
                .insert("dexdo-error-code", "deal_budget_exhausted".parse().unwrap());
            return status;
        }
        let default = dexdo_core::params::CAPACITY_RETRY_DEFAULT;
        let delay = if matches!(error, ReserveError::Exhausted | ReserveError::OnchainLimit) {
            self.limits(token_contract)
                .map(|limits| limits.retry)
                .map_or(default, |retry| {
                    retry.delay(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default(),
                        tokio::time::Instant::now(),
                    )
                })
        } else {
            default
        };
        reserve_status(error, delay)
    }

    pub fn prepare_probe_capacity(&self, token_contract: &str, delivered: u64) -> AnyResult<u64> {
        self.capacity
            .prepare_probe(&token_contract.to_string(), delivered)
    }

    pub fn reconcile_ordinary_capacity(
        &self,
        token_contract: &str,
        state: DealChainState,
    ) -> AnyResult<Option<CapacitySnapshot>> {
        let token_contract_display = dexdo_core::address::display_self_dapp(token_contract);
        let deal = self
            .limits(token_contract)
            .ok_or_else(|| {
                anyhow!("TokenContract {token_contract_display}: deal capacity is not registered")
            })?
            .deal;
        if deal.is_subscription() {
            return Err(anyhow!(
                "TokenContract {token_contract_display}: ordinary claim driver observed a subscription deal shape"
            ));
        }
        self.reconcile_deal_capacity(token_contract, state, deal)
    }

    pub fn mark_subscription_terminal(&self, token_contract: &str) -> AnyResult<()> {
        self.mark_deal_terminal(token_contract)
    }

    pub fn mark_deal_terminal(&self, token_contract: &str) -> AnyResult<()> {
        self.capacity.mark_terminal(&token_contract.to_string())?;
        // Terminal proof retires every role for this deal, including a sibling cancelled by the
        // subscription select. No stale pause may retain its authorization after unregister.
        self.chain_unavailable.send_if_modified(|paused| {
            let previous = paused.len();
            paused.retain(|(tc, _)| tc != token_contract);
            previous != paused.len()
        });
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn capacity_snapshot(
        &self,
        token_contract: &str,
    ) -> AnyResult<Option<CapacitySnapshot>> {
        self.capacity.snapshot(&token_contract.to_string())
    }

    #[cfg(test)]
    pub(crate) fn poison_limits_for_test(&self, panic_message: &'static str) {
        let _guard = self
            .limits
            .lock()
            .expect("gateway limits lock starts healthy");
        panic!("{panic_message}");
    }

    fn limits(&self, token_contract: &str) -> Option<StreamLimits> {
        lock_or_recover(&self.limits, GATEWAY_LIMITS_LOCK)
            .get(token_contract)
            .copied()
    }

    /// The per-deal [`DealDelivery`] tracker (created on first access, shared across the deal's streams). Each
    /// clean request terminal adds its checked billable total to cumulative `count`; `done` is not set here --
    /// it means "no more billable usage will ever arrive for this deal/session" and is owned by the buyer
    /// session lifecycle, never by a single stream. The seller driver reads both to bound finalized
    /// ticks by accepted billable usage.
    pub fn delivery(&self, token_contract: &str) -> DealDelivery {
        lock_or_recover(&self.delivered, GATEWAY_DELIVERED_LOCK)
            .entry(token_contract.to_string())
            .or_default()
            .clone()
    }

    pub(crate) fn upstream(&self, token_contract: &str) -> UpstreamConfig {
        lock_or_recover(&self.upstreams, GATEWAY_UPSTREAMS_LOCK)
            .get(token_contract)
            .cloned()
            .unwrap_or_else(|| self.upstream.clone())
    }

    pub async fn recv_upstream_failure(&self) -> Option<UpstreamFailure> {
        self.upstream_failure_rx.lock().await.recv().await
    }
}

impl Default for GatewayState {
    fn default() -> Self {
        Self::new()
    }
}

/// Relay the provider's head and bytes immediately, but hold terminal usage until a clean upstream EOF
/// proves that no duplicate usage or post-terminal content follows it. Only then is the complete
/// billable total committed durably and the typed usage frame released to the buyer.
#[cfg(test)]
pub(crate) async fn relay_counting<R>(
    up_rx: mpsc::Receiver<Result<UpstreamEvent, Status>>,
    tx: mpsc::Sender<Result<StreamFrame, Status>>,
    recorder: R,
    failure_context: Option<(
        String,
        Arc<AtomicU64>,
        mpsc::UnboundedSender<UpstreamFailure>,
    )>,
) where
    R: AuthoritativeDeliveryRecorder,
{
    relay_counting_with_chain_availability(
        up_rx,
        tx,
        recorder,
        failure_context,
        None,
        u64::MAX,
        None,
    )
    .await;
}

async fn relay_counting_with_chain_availability<R>(
    mut up_rx: mpsc::Receiver<Result<UpstreamEvent, Status>>,
    tx: mpsc::Sender<Result<StreamFrame, Status>>,
    recorder: R,
    failure_context: Option<(
        String,
        Arc<AtomicU64>,
        mpsc::UnboundedSender<UpstreamFailure>,
    )>,
    mut chain_unavailable: Option<(String, watch::Receiver<DealPauses>)>,
    billing_grant_tokens: u64,
    billing_metrics: Option<(String, &'static str)>,
) where
    R: AuthoritativeDeliveryRecorder,
{
    let mut saw_output = false;
    let mut head_status: Option<u32> = None;
    let mut terminal_usage: Option<BillingUsage> = None;
    let mut over_grant = false;
    let report_upstream_failure = |status, saw_output| {
        let status = dexdo_proto::upstream_failure_status(status, saw_output);
        if let Some((token_contract, event_sequence, failure_tx)) = &failure_context {
            let _ = failure_tx.send(UpstreamFailure::from_status(
                token_contract,
                &status,
                event_sequence.clone(),
            ));
        }
        status
    };
    let mut terminal_error = None;
    let finish = 'relay: loop {
        let event = if let Some((token_contract, unavailable)) = chain_unavailable.as_mut() {
            if unavailable
                .borrow()
                .iter()
                .any(|(tc, _)| tc == token_contract)
            {
                terminal_error = Some(chain_unavailable_status());
                break unfinished_delivery_finish(saw_output);
            }
            tokio::select! {
                biased;
                changed = unavailable.changed() => {
                    if changed.is_ok() && unavailable.borrow().iter().any(|(tc, _)| tc == token_contract) {
                        terminal_error = Some(chain_unavailable_status());
                        break unfinished_delivery_finish(saw_output);
                    }
                    if changed.is_err() {
                        up_rx.recv().await
                    } else {
                        continue;
                    }
                }
                event = up_rx.recv() => event,
            }
        } else {
            up_rx.recv().await
        };
        let Some(event) = event else {
            if let Some(status) = head_status.filter(|status| !(200..300).contains(status)) {
                // A provider error answer, relayed as received: nothing was delivered or billed.
                if let Some((token_contract, event_sequence, failure_tx)) = &failure_context {
                    let _ = failure_tx.send(UpstreamFailure::from_http_status(
                        token_contract,
                        u16::try_from(status).unwrap_or(u16::MAX),
                        event_sequence.clone(),
                    ));
                }
                break 'relay AuthoritativeDeliveryFinish::Interrupted;
            }
            let Some(mut usage) = terminal_usage.take() else {
                terminal_error = Some(report_upstream_failure(
                    Status::data_loss("upstream ended without terminal billing usage"),
                    saw_output,
                ));
                break unfinished_delivery_finish(saw_output);
            };
            let Some(tokens) = NonZeroU64::new(usage.non_cached_tokens().min(billing_grant_tokens))
            else {
                terminal_error = Some(Status::data_loss(
                    "terminal billing usage has zero total after delivered output",
                ));
                break unfinished_delivery_finish(saw_output);
            };
            let permit = match tx.reserve().await {
                Ok(permit) => permit,
                Err(_) => break unfinished_delivery_finish(saw_output),
            };
            let (charged, cumulative) = loop {
                match recorder.complete_response(tokens, over_grant) {
                    Ok(charged) => break charged,
                    Err(status) if storage_status_retryable(&status) => {
                        tokio::time::sleep(
                            dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                        )
                        .await;
                    }
                    Err(status) => {
                        permit.send(Err(dexdo_proto::upstream_failure_status(
                            status, saw_output,
                        )));
                        return;
                    }
                }
            };
            if let Some((model, backend)) = &billing_metrics {
                crate::telemetry::billed(model, backend, charged);
            }
            if recorder.shared_budget() || charged != usage.non_cached_tokens() {
                usage.charged_tokens = Some(charged);
            }
            usage.cumulative_billable_tokens = cumulative;
            permit.send(Ok(StreamFrame {
                usage: Some(usage),
                ..StreamFrame::default()
            }));
            return;
        };
        match event {
            Ok(UpstreamEvent::Head(head)) => {
                if head_status.is_some() {
                    terminal_error =
                        Some(Status::data_loss("upstream stated a second response head"));
                    break unfinished_delivery_finish(saw_output);
                }
                head_status = Some(head.status);
                let permit = match tx.reserve().await {
                    Ok(permit) => permit,
                    Err(_) => break unfinished_delivery_finish(saw_output),
                };
                permit.send(Ok(StreamFrame {
                    head: Some(head),
                    ..StreamFrame::default()
                }));
            }
            Ok(UpstreamEvent::Data { bytes, output }) => {
                if head_status.is_none() {
                    terminal_error = Some(Status::data_loss(
                        "upstream content arrived before its response head",
                    ));
                    break unfinished_delivery_finish(saw_output);
                }
                if terminal_usage.is_some() {
                    terminal_error = Some(Status::data_loss(
                        "upstream content continued after terminal billing usage",
                    ));
                    break unfinished_delivery_finish(saw_output);
                }
                let permit = match tx.reserve().await {
                    Ok(permit) => permit,
                    Err(_) => break unfinished_delivery_finish(saw_output),
                };
                permit.send(Ok(StreamFrame {
                    data: bytes,
                    ..StreamFrame::default()
                }));
                saw_output |= output;
            }
            Ok(UpstreamEvent::Usage(usage)) => {
                if terminal_usage.is_some() {
                    terminal_error = Some(Status::data_loss(
                        "upstream emitted duplicate terminal billing usage",
                    ));
                    break unfinished_delivery_finish(saw_output);
                }
                if let Err(error) = usage.validate() {
                    terminal_error = Some(Status::data_loss(error));
                    break unfinished_delivery_finish(saw_output);
                }
                if !head_status.is_some_and(|status| (200..300).contains(&status)) {
                    terminal_error = Some(Status::data_loss(
                        "terminal billing usage follows no successful response",
                    ));
                    break unfinished_delivery_finish(saw_output);
                }
                over_grant = usage.non_cached_tokens() > billing_grant_tokens;
                if !saw_output || usage.output_tokens == 0 {
                    terminal_error = Some(Status::data_loss(
                        "terminal billing usage has no preceding delivered output",
                    ));
                    break AuthoritativeDeliveryFinish::Interrupted;
                }
                terminal_usage = Some(usage);
            }
            Err(status) => {
                terminal_error = Some(report_upstream_failure(status, saw_output));
                break unfinished_delivery_finish(saw_output);
            }
        }
    };
    if recorder.shared_budget() {
        if let Some(status) = terminal_error.take() {
            let _ = tx.send(Err(status)).await;
        }
        drop(tx);
        while up_rx.recv().await.is_some() {}
        loop {
            match recorder
                .record_authoritative_delivery(AuthoritativeDeliveryEvent::Finished(finish))
            {
                Ok(()) => break,
                Err(status) if storage_status_retryable(&status) => {
                    tokio::time::sleep(
                        dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                    )
                    .await;
                }
                Err(status) => {
                    tracing::error!(%status, "shared request reconciliation failed after upstream drain");
                    break;
                }
            }
        }
        return;
    }
    if let Err(status) =
        recorder.record_authoritative_delivery(AuthoritativeDeliveryEvent::Finished(finish))
    {
        terminal_error.get_or_insert(status);
    }
    if let Some(status) = terminal_error {
        let _ = tx.send(Err(status)).await;
    }
}

fn chain_unavailable_status() -> Status {
    Status::failed_precondition(
        "SELLER_CHAIN_UNAVAILABLE: this deal is paused while required chain reads recover; retry on the same deal",
    )
}

fn capacity_status(error: anyhow::Error) -> Status {
    if super::storage_unavailable(&error) {
        let mut status = Status::unavailable(format!(
            "seller accounting storage temporarily unavailable: {error:#}"
        ));
        status
            .metadata_mut()
            .insert("dexdo-storage-unavailable", "true".parse().unwrap());
        status
    } else {
        Status::data_loss(format!("seller deal capacity persistence failed: {error}"))
    }
}

fn storage_status_retryable(status: &Status) -> bool {
    status
        .metadata()
        .get("dexdo-storage-unavailable")
        .is_some_and(|value| value == "true")
}

fn reserve_status(error: ReserveError, delay: std::time::Duration) -> Status {
    let mut status = match error {
        ReserveError::Exhausted | ReserveError::OnchainLimit => {
            if matches!(error, ReserveError::OnchainLimit) {
                let mut status = Status::resource_exhausted(error.to_string());
                status
                    .metadata_mut()
                    .insert("dexdo-limit", "onchain_deal_limit".parse().unwrap());
                status
            } else {
                Status::resource_exhausted("deal delivery capacity is exhausted")
            }
        }
        ReserveError::Concurrency => {
            let mut status = Status::resource_exhausted(error.to_string());
            status
                .metadata_mut()
                .insert("dexdo-error-code", "deal_busy".parse().unwrap());
            status
        }
        ReserveError::UnknownDeal | ReserveError::Terminal => {
            Status::failed_precondition(error.to_string())
        }
        ReserveError::InvalidState(error) => capacity_status(error),
    };
    if status.code() == tonic::Code::ResourceExhausted {
        let milliseconds = u64::try_from(delay.as_nanos().div_ceil(1_000_000))
            .unwrap_or(u64::MAX)
            .max(1);
        status.metadata_mut().insert(
            "dexdo-retry-after-ms",
            milliseconds.to_string().parse().unwrap(),
        );
    }
    status
}

#[allow(clippy::result_large_err)]
fn checked_authoritative_tokens(count: &AtomicU64, tokens: u64) -> Result<u64, Status> {
    debug_assert!(tokens > 0);
    count
        .load(Ordering::Acquire)
        .checked_add(tokens)
        .ok_or_else(|| Status::data_loss("authoritative billable-token high-water overflow"))
}

/// The consumer request as this upstream's provider receives it. The seller changes exactly what it
/// must: the model a request names must be the deal's and is replaced by the provider's id, a
/// streamed Chat Completions request asks for its terminal usage, and the client's credentials and
/// transport headers never travel. Everything else reaches the provider as the client sent it.
#[allow(clippy::result_large_err)]
fn provider_request(
    upstream: &UpstreamConfig,
    path: &str,
    body: &[u8],
    headers: Vec<dexdo_proto::Header>,
) -> Result<ProviderRequest, Status> {
    let format = ApiFormat::from_path(path)
        .filter(|format| upstream.api_formats().contains(format))
        .ok_or_else(|| {
            Status::invalid_argument(format!(
                "unsupported_api_path: this seller does not serve {path}"
            ))
        })?;
    if body.len() > BUYER_API_REQUEST_BODY_MAX_BYTES {
        return Err(Status::invalid_argument(format!(
            "request body exceeds the maximum of {BUYER_API_REQUEST_BODY_MAX_BYTES} bytes"
        )));
    }
    let mut body = RequestBody::parse(body).map_err(Status::invalid_argument)?;
    let Some(model) = body.model() else {
        return Err(Status::invalid_argument("request model is required"));
    };
    if let Some((deal_model, served_model)) = upstream.request_model() {
        if model != deal_model {
            return Err(Status::invalid_argument(format!(
                "model `{model}` is not this deal's model `{deal_model}`"
            )));
        }
        let served_model = served_model.to_string();
        body.set_model(&served_model);
    }
    if format == ApiFormat::ChatCompletions && body.stream() {
        body.require_stream_usage();
    }
    Ok(ProviderRequest {
        format,
        body,
        headers: forwarded_request_headers(headers),
    })
}

/// gRPC implementation of the gateway service.
pub struct GatewayService {
    state: Arc<GatewayState>,
}

impl GatewayService {
    pub fn new(state: Arc<GatewayState>) -> Self {
        Self { state }
    }

    /// Wrap into a tonic server for mounting in `Server::builder`.
    pub fn into_server(self) -> GatewayServer<Self> {
        GatewayServer::new(self).max_decoding_message_size(GATEWAY_REQUEST_MAX_BYTES)
    }
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<StreamFrame, Status>> + Send>>;

#[tonic::async_trait]
impl Gateway for GatewayService {
    /// Authorization step 1: issue a nonce bound to the token_contract.
    async fn get_challenge(
        &self,
        request: Request<ChallengeRequest>,
    ) -> Result<Response<Challenge>, Status> {
        let request = request.into_inner();
        let tc = request.token_contract;
        let mut nonce = Vec::new();
        if !request.capabilities_only {
            nonce.resize(32, 0);
            rand::rngs::OsRng.fill_bytes(&mut nonce);
            self.state.auth.issue_challenge(&tc, nonce.clone());
            if tc == HEALTH_CHALLENGE_TC {
                self.state.auth.discard_challenge(&tc, &nonce);
            }
        }
        let api_paths = self
            .state
            .upstream(&tc)
            .api_formats()
            .iter()
            .map(|format| format.path().to_string())
            .collect();
        Ok(Response::new(Challenge {
            nonce,
            token_contract: tc,
            api_paths,
        }))
    }

    type OpenStreamStream = FrameStream;

    /// Step 2: verify the signature against the pubkey from the contract. Without a valid
    /// signature the connection closes BEFORE forwarding. Otherwise -- an incremental stream (R6).
    async fn open_stream(
        &self,
        request: Request<StreamRequest>,
    ) -> Result<Response<Self::OpenStreamStream>, Status> {
        self.open_stream_request(request)
            .await
            .map_err(crate::proxy_status::seller_local_error)
    }
}

impl GatewayService {
    #[allow(clippy::result_large_err)]
    async fn open_stream_request(
        &self,
        request: Request<StreamRequest>,
    ) -> Result<Response<FrameStream>, Status> {
        let req = request.into_inner();
        // The billing-grant gate runs before signature verification consumes the single-use nonce
        // and before capacity or upstream observe the request.
        if req.billing_grant_tokens == 0 {
            return Err(Status::invalid_argument(
                "billing_grant_tokens must be nonzero",
            ));
        }
        // A buyer that predates request forwarding sends no path. `ResourceExhausted` is the one
        // refusal such a buyer answers request-scoped on every consumer path, Messages included: its
        // deal stays open until it updates.
        if req.path.is_empty() {
            return Err(crate::proxy_status::seller_error(Status::resource_exhausted(
                "this seller forwards the consumer request as received; update dexdo on the buyer",
            ), "http_request_error"));
        }
        if req.signature.len() != 64 {
            return Err(Status::unauthenticated("bad signature length"));
        }
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&req.signature);
        let signature = Signature(sig);

        // Authorization BEFORE any forwarding: a scan/address leak without a key = rejection.
        if !self
            .state
            .auth
            .verify_response(&req.token_contract, &req.nonce, &signature)
        {
            return Err(Status::unauthenticated("challenge-response failed"));
        }
        // (challenge_bytes is used both here and on the buyer's side -- the same domain.)
        let _ = challenge_bytes(&req.token_contract, &req.nonce);

        if self.state.deal_unavailable(&req.token_contract) {
            return Err(chain_unavailable_status());
        }

        let limits = self.state.limits(&req.token_contract).ok_or_else(|| {
            Status::failed_precondition("this deal is not registered on this gateway")
        })?;

        let upstream = self.state.upstream(&req.token_contract);
        let request = provider_request(&upstream, &req.path, &req.body, req.headers)?;
        if upstream.is_mock() && limits.mock_token_count == 0 {
            return Err(Status::invalid_argument(
                "this mock seller delivers no output",
            ));
        }
        // Per-deal admission is checked before the upstream task can observe the request. Shared
        // requests hold live slots; legacy exclusive requests durably reserve their token amount.
        // Both ordinary and subscription limits come only from the matched TC's strict chain snapshot.
        // Seller-local delivery since that snapshot is private, so the actual reservation may be below
        // the buyer's declared grant; that authoritative amount becomes the total-usage limit.
        let delivered = self.state.delivery(&req.token_contract);
        let reservation = {
            let _guard = delivered.update_lock.lock().map_err(|_| {
                capacity_status(anyhow!("{POISONED_LOCK_MESSAGE}: {DELIVERY_UPDATE_LOCK}"))
            })?;
            // A terminal subscription overrun closes admission while accepted work drains.
            // The same lock covers completion and its last-active-request check.
            if delivered.billing_exhausted.load(Ordering::Acquire) {
                return Err(self
                    .state
                    .reserve_status(&req.token_contract, ReserveError::Exhausted));
            }
            if req.shared_budget {
                self.state.capacity.admit_shared(
                    &req.token_contract,
                    req.billing_grant_tokens,
                    std::num::NonZeroU32::new(
                        self.state
                            .max_concurrent_requests_per_deal
                            .load(Ordering::Acquire),
                    )
                    .expect("positive seller concurrency limit"),
                )
            } else {
                self.state
                    .capacity
                    .reserve_exclusive(&req.token_contract, req.billing_grant_tokens)
            }
            .map_err(|error| self.state.reserve_status(&req.token_contract, error))?
        };
        let effective_billing_grant = reservation.amount();
        // The per-deal billable tracker is shared across all of this deal's streams (the gateway map returns
        // the same `DealDelivery`), so checked input-plus-output totals accumulate over sequential requests.
        let chain_unavailable = self.state.subscribe_chain_unavailable();
        let failure_context = (
            req.token_contract.clone(),
            delivered.event_sequence.clone(),
            self.state.upstream_failure_tx.clone(),
        );
        // Incremental relay (R6): the response is forwarded without buffering. Terminal provider usage is
        // held through clean EOF, validated against the grant, then atomically commits the request total
        // before the same typed record is released to the buyer.
        let (up_tx, up_rx) = mpsc::channel(GATEWAY_UPSTREAM_CHANNEL_CAPACITY);
        let (model, backend) = upstream.metric_labels();
        let billing_metrics = Some((model.to_owned(), backend));
        let mock_token_count = limits.mock_token_count;
        tokio::spawn(async move {
            upstream.run(request, mock_token_count, up_tx).await;
        });
        let (tx, rx) =
            mpsc::channel::<Result<StreamFrame, Status>>(GATEWAY_CLIENT_CHANNEL_CAPACITY);
        tokio::spawn(relay_counting_with_chain_availability(
            up_rx,
            tx,
            CapacityDeliveryRecorder {
                reservation,
                delivery: delivered,
            },
            Some(failure_context),
            Some((req.token_contract, chain_unavailable)),
            effective_billing_grant,
            billing_metrics,
        ));

        let stream = ReceiverStream::new(rx)
            .map(|item| item.map_err(crate::proxy_status::seller_local_error));
        Ok(Response::new(Box::pin(stream)))
    }
}

#[cfg(test)]
pub(crate) use tests::exercise_billing_metrics;

#[allow(clippy::result_large_err)]
#[cfg(test)]
mod tests {
    use super::*;
    use dexdo_core::{order_flags, LocalNote, Note, NotePubkey, SUBSCRIPTION_WEEKS, TICK_SIZE};
    use dexdo_proto::{Header, ResponseHead};
    use tokio_stream::StreamExt;

    #[tokio::test]
    async fn proxy_status_2303_gateway_rejects_bad_requests_auth_paused_and_unknown_deals() {
        for case in [
            "signature",
            "signature_length",
            "unknown",
            "paused",
            "grant",
            "path",
            "body",
            "capacity",
        ] {
            let state = Arc::new(GatewayState::new());
            let buyer = LocalNote::generate();
            let tc = "proxy-status-gateway";
            if case == "unknown" {
                state.auth.register(tc, buyer.pubkey());
            } else {
                state
                    .register_stream(
                        tc,
                        buyer.pubkey(),
                        1,
                        subscription_state(TICK_SIZE),
                        ordinary_shape(TICK_SIZE + 3),
                    )
                    .unwrap();
            }
            let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
            let mut held = None;
            let expected = match case {
                "signature" => {
                    request.signature[0] ^= 1;
                    "http_request_denied"
                }
                "signature_length" => {
                    request.signature.clear();
                    "http_request_denied"
                }
                "unknown" => "http_request_denied",
                "paused" => {
                    state.report_chain_unavailable(tc);
                    "http_request_denied"
                }
                "grant" => {
                    request.billing_grant_tokens = 0;
                    "http_request_error"
                }
                "path" => {
                    request.path.clear();
                    "http_request_error"
                }
                "body" => {
                    request.body = b"not JSON".to_vec();
                    "http_request_error"
                }
                "capacity" => {
                    held = Some(
                        state
                            .capacity
                            .reserve_exclusive(&tc.to_string(), 3)
                            .unwrap(),
                    );
                    "connection_limit_reached"
                }
                _ => unreachable!(),
            };
            let status = GatewayService::new(state)
                .open_stream(Request::new(request))
                .await
                .err()
                .expect(case);
            assert_eq!(
                status
                    .metadata()
                    .get(crate::proxy_status::NAME)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                format!("dexdo-seller; error={expected}"),
                "{case}"
            );
            drop(held);
        }
        for status in [
            capacity_status(anyhow::anyhow!("broken persistence")),
            Status::internal("recorder"),
        ] {
            let status = crate::proxy_status::seller_local_error(status);
            assert_eq!(
                status.metadata().get(crate::proxy_status::NAME).unwrap(),
                "dexdo-seller; error=proxy_internal_error"
            );
        }
    }

    fn recorder(count: Arc<AtomicU64>) -> DealDelivery {
        DealDelivery {
            count,
            ..DealDelivery::default()
        }
    }

    fn head(status: u32) -> Result<UpstreamEvent, Status> {
        Ok(UpstreamEvent::Head(ResponseHead {
            status,
            headers: Vec::new(),
        }))
    }

    fn output(text: &str) -> Result<UpstreamEvent, Status> {
        Ok(UpstreamEvent::Data {
            bytes: text.as_bytes().to_vec(),
            output: true,
        })
    }

    fn usage(input: u64, output: u64) -> Result<UpstreamEvent, Status> {
        Ok(UpstreamEvent::Usage(
            BillingUsage::new(input, output, None).unwrap(),
        ))
    }

    async fn relay_events<R: AuthoritativeDeliveryRecorder>(
        events: Vec<Result<UpstreamEvent, Status>>,
        recorder: R,
        billing_grant_tokens: u64,
    ) -> Vec<Result<StreamFrame, Status>> {
        let (up_tx, up_rx) = mpsc::channel(events.len().max(1));
        for event in events {
            up_tx.send(event).await.unwrap();
        }
        drop(up_tx);
        let (tx, mut rx) = mpsc::channel(64);
        relay_counting_with_chain_availability(
            up_rx,
            tx,
            recorder,
            None,
            None,
            billing_grant_tokens,
            None,
        )
        .await;
        let mut buyer = Vec::new();
        while let Some(item) = rx.recv().await {
            buyer.push(item);
        }
        buyer
    }

    // Driven by the process-global OTLP wire test, which checks each case's exported counters.
    pub(crate) async fn exercise_billing_metrics() {
        async fn relay<R: AuthoritativeDeliveryRecorder>(
            model: &str,
            recorder: R,
            disconnect: bool,
        ) -> Vec<Result<StreamFrame, Status>> {
            let (up_tx, up_rx) = mpsc::channel(3);
            crate::telemetry::request(model, "inference", "mock", async {
                for event in [head(200), output("full answer"), usage(2, 1)] {
                    crate::seller::upstream::send_event(&up_tx, event)
                        .await
                        .unwrap();
                }
            })
            .await;
            drop(up_tx);
            let (tx, mut rx) = mpsc::channel(1);
            let relaying = relay_counting_with_chain_availability(
                up_rx,
                tx,
                recorder,
                None,
                None,
                2,
                Some((model.into(), "mock")),
            );
            let receiving = async move {
                let mut frames = Vec::new();
                while let Some(frame) = rx.recv().await {
                    frames.push(frame);
                    if disconnect && frames.len() == 2 {
                        break; // Close after the head and output, before billing can be accepted.
                    }
                }
                frames
            };
            tokio::join!(relaying, receiving).1
        }
        let clamped = relay("telemetry-billing-clamp", EventRecorder::default(), false).await;
        let usage = clamped.last().unwrap().as_ref().unwrap().usage.unwrap();
        assert_eq!(usage.total_tokens, 3);
        assert_eq!(usage.charged_tokens, Some(2));

        let state = GatewayState::new();
        let tc = "0:telemetry-shared-budget";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + 2),
            )
            .unwrap();
        let limit = dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL;
        let first = state.capacity.admit_shared(&tc.into(), 2, limit).unwrap();
        let second = state.capacity.admit_shared(&tc.into(), 2, limit).unwrap();
        for (reservation, charged) in [(first, 2), (second, 0)] {
            let frames = relay(
                "telemetry-billing-shared",
                CapacityDeliveryRecorder {
                    reservation,
                    delivery: state.delivery(tc),
                },
                false,
            )
            .await;
            let usage = frames.last().unwrap().as_ref().unwrap().usage.unwrap();
            assert_eq!(usage.total_tokens, 3);
            assert_eq!(usage.charged_tokens, Some(charged));
        }

        struct RejectBilling;
        impl AuthoritativeDeliveryRecorder for RejectBilling {
            fn record_authoritative_delivery(
                &self,
                _: AuthoritativeDeliveryEvent,
            ) -> Result<(), Status> {
                Ok(())
            }
            fn complete_billing(&self, _: NonZeroU64, _: bool) -> Result<u64, Status> {
                Err(Status::internal("billing was not accepted"))
            }
        }
        let rejected = relay("telemetry-billing-rejected", RejectBilling, false).await;
        assert_eq!(
            rejected.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::Internal
        );
        let recorder = EventRecorder::default();
        let disconnected = relay("telemetry-billing-disconnected", recorder.clone(), true).await;
        assert_eq!(disconnected.len(), 2);
        assert!(!recorder
            .events()
            .iter()
            .any(|event| matches!(event, AuthoritativeDeliveryEvent::Completed(_))));
    }

    async fn relay_with_failure_seam(
        events: Vec<Result<UpstreamEvent, Status>>,
    ) -> (Vec<Result<StreamFrame, Status>>, Option<UpstreamFailure>) {
        let (up_tx, up_rx) = mpsc::channel(16);
        for event in events {
            up_tx.send(event).await.unwrap();
        }
        drop(up_tx);
        let (tx, mut rx) = mpsc::channel(16);
        let (failure_tx, mut failure_rx) = mpsc::unbounded_channel();
        relay_counting(
            up_rx,
            tx,
            recorder(Arc::new(AtomicU64::new(0))),
            Some((
                "0:deal".to_string(),
                Arc::new(AtomicU64::new(0)),
                failure_tx,
            )),
        )
        .await;
        let mut buyer = Vec::new();
        while let Some(item) = rx.recv().await {
            buyer.push(item);
        }
        let failure = failure_rx.try_recv().ok();
        assert!(failure_rx.try_recv().is_err(), "duplicate upstream event");
        (buyer, failure)
    }

    fn subscription_state(pending: u128) -> DealChainState {
        DealChainState {
            funded: true,
            opened: true,
            probe_accepted: true,
            disputed: false,
            deposit: 1,
            finalized_owed: 0,
            tokens_final: pending,
            tokens_pending: pending,
            probe_tick: 0,
            funded_time: Some(1),
            probe_time: 1,
            last_claim_time: 1,
            dispute_time: 0,
        }
    }

    fn subscription_shape() -> DealSubscription {
        DealSubscription {
            deal_flags: order_flags::SUBSCRIPTION,
            sub_weeks: 4,
            week_index: 0,
            tokens_per_week: 2 * TICK_SIZE,
            funded_tokens: 8 * TICK_SIZE,
            tokens_paid: 0,
            period_start: 1,
            week_base_tokens: 0,
        }
    }

    fn ordinary_shape(funded_tokens: u128) -> DealSubscription {
        DealSubscription {
            deal_flags: 0,
            sub_weeks: 0,
            week_index: 0,
            tokens_per_week: funded_tokens,
            funded_tokens,
            tokens_paid: 0,
            period_start: 0,
            week_base_tokens: 0,
        }
    }

    fn buyer_pubkey() -> NotePubkey {
        NotePubkey {
            x: [1; 32],
            ed: [2; 32],
        }
    }

    /// A Chat Completions body the mock serves: `prompt` as the one user message, at most
    /// `max_tokens` words of output.
    fn chat(prompt: &str, max_tokens: u64) -> serde_json::Value {
        let messages = if prompt.is_empty() {
            serde_json::json!([])
        } else {
            serde_json::json!([{ "role": "user", "content": prompt }])
        };
        serde_json::json!({
            "model": "mock-model",
            "messages": messages,
            "max_tokens": max_tokens,
            "stream": true,
        })
    }

    fn authorized_request(
        state: &GatewayState,
        buyer: &LocalNote,
        token_contract: &str,
        max_tokens: u64,
        billing_grant_tokens: u64,
    ) -> Request<StreamRequest> {
        authorized_body(
            state,
            buyer,
            token_contract,
            "/v1/chat/completions",
            chat("", max_tokens),
            billing_grant_tokens,
        )
    }

    fn authorized_body(
        state: &GatewayState,
        buyer: &LocalNote,
        token_contract: &str,
        path: &str,
        body: serde_json::Value,
        billing_grant_tokens: u64,
    ) -> Request<StreamRequest> {
        let nonce = vec![9; 32];
        state.auth.issue_challenge(token_contract, nonce.clone());
        let signature = buyer.sign(&challenge_bytes(token_contract, &nonce));
        Request::new(StreamRequest {
            shared_budget: false,
            token_contract: token_contract.to_string(),
            nonce,
            signature: signature.0.to_vec(),
            billing_grant_tokens,
            path: path.to_string(),
            body: serde_json::to_vec(&body).unwrap(),
            headers: Vec::new(),
        })
    }

    async fn drain(
        mut stream: <GatewayService as Gateway>::OpenStreamStream,
    ) -> (Vec<StreamFrame>, Option<Status>) {
        let mut frames = Vec::new();
        let mut error = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(frame) => frames.push(frame),
                Err(status) => error = Some(status),
            }
        }
        (frames, error)
    }

    fn terminal(frames: &[StreamFrame]) -> Option<BillingUsage> {
        frames.iter().find_map(|frame| frame.usage)
    }

    #[derive(Clone, Default)]
    struct EventRecorder(Arc<Mutex<Vec<AuthoritativeDeliveryEvent>>>);

    impl AuthoritativeDeliveryRecorder for EventRecorder {
        fn record_authoritative_delivery(
            &self,
            event: AuthoritativeDeliveryEvent,
        ) -> Result<(), Status> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }
    }

    impl EventRecorder {
        fn events(&self) -> Vec<AuthoritativeDeliveryEvent> {
            self.0.lock().unwrap().clone()
        }
    }

    #[derive(Clone, Default)]
    struct RecordingDelivery {
        delivery: DealDelivery,
        events: EventRecorder,
    }

    impl AuthoritativeDeliveryRecorder for RecordingDelivery {
        fn record_authoritative_delivery(
            &self,
            event: AuthoritativeDeliveryEvent,
        ) -> Result<(), Status> {
            self.delivery.record_authoritative_delivery(event)?;
            self.events.record_authoritative_delivery(event)
        }

        fn mark_billing_exhausted(&self) {
            self.delivery.mark_billing_exhausted();
        }
    }

    /// A one-shot HTTP provider: answers `status` with `body` and returns the raw request it read.
    async fn scripted_provider(
        status: &'static str,
        content_type: &'static str,
        body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let provider = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut next = [0_u8; 4096];
            loop {
                let read = socket.read(&mut next).await.unwrap();
                assert_ne!(read, 0, "fake provider received a truncated HTTP request");
                request.extend_from_slice(&next[..read]);
                let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = std::str::from_utf8(&request[..header_end]).unwrap();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let header = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\nset-cookie: provider=1\r\nx-ratelimit-remaining-requests: 7\r\n\r\n",
                body.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}"), provider)
    }

    fn openai_upstream(base_url: String) -> UpstreamConfig {
        UpstreamConfig::OpenAi(crate::seller::OpenAiConfig {
            base_url,
            model: "provider/served-model".into(),
            frame_model: "vendor--model--v1".into(),
            api_key_env: "PATH".into(),
            identity_aliases: Vec::new(),
            ..Default::default()
        })
    }

    async fn run_openai_through_relay(
        body: String,
    ) -> (
        u64,
        Vec<AuthoritativeDeliveryEvent>,
        Vec<Result<StreamFrame, Status>>,
        String,
    ) {
        let (base_url, provider) = scripted_provider("200 OK", "text/event-stream", body).await;
        let request = provider_request(
            &openai_upstream(base_url.clone()),
            "/v1/chat/completions",
            &serde_json::to_vec(&serde_json::json!({
                "model": "vendor--model--v1",
                "messages": [{ "role": "user", "content": "hello" }],
                "stream": true,
            }))
            .unwrap(),
            Vec::new(),
        )
        .unwrap();
        let (up_tx, up_rx) = mpsc::channel(8);
        let upstream = tokio::spawn(async move {
            openai_upstream(base_url).run(request, 0, up_tx).await;
        });
        let (buyer_tx, mut buyer_rx) = mpsc::channel(8);
        let recorder = RecordingDelivery::default();
        relay_counting(up_rx, buyer_tx, recorder.clone(), None).await;
        upstream.await.unwrap();
        let provider_request = provider.await.unwrap();
        let mut buyer_events = Vec::new();
        while let Some(event) = buyer_rx.recv().await {
            buyer_events.push(event);
        }
        (
            recorder.delivery.count.load(Ordering::Acquire),
            recorder.events.events(),
            buyer_events,
            provider_request,
        )
    }

    fn data_of(frames: &[Result<StreamFrame, Status>]) -> String {
        frames
            .iter()
            .filter_map(|frame| frame.as_ref().ok())
            .map(|frame| String::from_utf8_lossy(&frame.data).into_owned())
            .collect()
    }

    #[tokio::test]
    async fn upstream_401_is_forwarded_unchanged_and_reported_once_without_detail() {
        let message = "upstream HTTP 401 Unauthorized";
        let (buyer, failure) =
            relay_with_failure_seam(vec![Err(Status::unavailable(message))]).await;

        assert_eq!(buyer.len(), 1);
        assert!(buyer[0]
            .as_ref()
            .is_err_and(|status| status.message() == message));
        let failure = failure.unwrap();
        assert_eq!(failure.token_contract, "0:deal");
        assert_eq!(failure.error_class, "auth");
        assert!(!failure.retryable);
        assert_eq!(failure.grpc_status, "Unavailable");
        assert_eq!(failure.http_status, Some(401));
        let safe = format!("{failure:?}");
        assert!(!safe.contains("provider error"), "{safe}");
        assert!(!safe.contains("Authorization"), "{safe}");
    }

    #[tokio::test]
    async fn issue_2266_missing_terminal_billing_reports_data_loss_once() {
        let (buyer, failure) = relay_with_failure_seam(vec![
            head(200),
            Ok(UpstreamEvent::Data {
                bytes: b"partial answer".to_vec(),
                output: true,
            }),
        ])
        .await;
        assert_eq!(data_of(&buyer), "partial answer");
        let status = buyer.last().unwrap().as_ref().unwrap_err();
        assert_eq!(status.code(), tonic::Code::DataLoss);
        assert_eq!(dexdo_proto::upstream_output_started(status), Some(true));
        let failure = failure.unwrap();
        assert_eq!(failure.error_class, "upstream");
        assert_eq!(failure.grpc_status, "DataLoss");
        assert_eq!(failure.http_status, None);
    }

    /// A provider error answer reaches the buyer as received, bills nothing, releases the request and
    /// is reported once to the seller operator.
    #[tokio::test]
    async fn a_provider_error_answer_is_relayed_unbilled_and_reported_once() {
        for (status, retryable) in [(400, false), (429, true), (503, true)] {
            let (buyer, failure) = relay_with_failure_seam(vec![
                head(status),
                Ok(UpstreamEvent::Data {
                    bytes: b"{\"error\":{\"message\":\"provider says no\"}}".to_vec(),
                    output: false,
                }),
            ])
            .await;
            assert_eq!(
                buyer.len(),
                2,
                "{status}: head and body only, no error frame"
            );
            assert_eq!(
                buyer[0].as_ref().unwrap().head.as_ref().unwrap().status,
                status
            );
            assert_eq!(
                data_of(&buyer),
                "{\"error\":{\"message\":\"provider says no\"}}"
            );
            assert!(buyer
                .iter()
                .all(|frame| frame.as_ref().is_ok_and(|frame| frame.usage.is_none())));
            let failure = failure.unwrap();
            assert_eq!(failure.error_class, "http");
            assert_eq!(failure.retryable, retryable);
            assert_eq!(failure.http_status, Some(u16::try_from(status).unwrap()));
        }

        let events = EventRecorder::default();
        let buyer = relay_events(
            vec![
                head(400),
                Ok(UpstreamEvent::Data {
                    bytes: b"bad".to_vec(),
                    output: false,
                }),
            ],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert!(buyer.iter().all(Result::is_ok));
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::Interrupted
            )],
            "an error answer releases the request exactly"
        );
    }

    #[tokio::test]
    async fn usage_after_a_provider_error_head_is_never_billed() {
        let events = EventRecorder::default();
        let buyer = relay_events(
            vec![head(500), output("partial"), usage(1, 1)],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        assert!(!events
            .events()
            .iter()
            .any(|event| matches!(event, AuthoritativeDeliveryEvent::Completed(_))));
    }

    #[tokio::test]
    async fn content_without_a_head_or_a_second_head_is_refused_unbilled() {
        for events_in in [
            vec![output("no head"), usage(1, 1)],
            vec![head(200), head(200), output("x"), usage(1, 1)],
        ] {
            let events = EventRecorder::default();
            let buyer = relay_events(events_in, events.clone(), u64::MAX).await;
            assert_eq!(
                buyer.last().unwrap().as_ref().unwrap_err().code(),
                tonic::Code::DataLoss
            );
            assert!(!events
                .events()
                .iter()
                .any(|event| matches!(event, AuthoritativeDeliveryEvent::Completed(_))));
        }
    }

    /// Drive one gRPC stream through `relay_counting`: emit `n_ok` output frames followed by either one
    /// terminal usage record or an error, and return how many items reached the buyer.
    async fn run_one_stream(count: Arc<AtomicU64>, n_ok: usize, trailing_err: bool) -> usize {
        let (up_tx, up_rx) = mpsc::channel(16);
        let (tx, mut rx) = mpsc::channel::<Result<StreamFrame, Status>>(16);
        tokio::spawn(async move {
            up_tx.send(head(200)).await.unwrap();
            for _ in 0..n_ok {
                up_tx.send(output("word ")).await.unwrap();
            }
            if trailing_err {
                up_tx
                    .send(Err(Status::internal("upstream error")))
                    .await
                    .unwrap();
            } else if n_ok > 0 {
                up_tx.send(usage(1, n_ok as u64)).await.unwrap();
            }
        });
        let relay = tokio::spawn(relay_counting(up_rx, tx, recorder(count), None));
        let mut forwarded = 0;
        while rx.recv().await.is_some() {
            forwarded += 1;
        }
        relay.await.unwrap();
        forwarded
    }

    /// an errored request never advances the monetary count, while the deal-level `done` remains
    /// owned by the buyer session lifecycle rather than one gRPC request.
    #[tokio::test]
    async fn relay_rejects_unbilled_output_without_marking_deal_done() {
        let delivery = DealDelivery::default();
        let forwarded = run_one_stream(delivery.count.clone(), 3, true).await;
        assert_eq!(
            delivery.count.load(Ordering::Acquire),
            0,
            "content without a clean terminal usage record is not billable"
        );
        assert_eq!(
            forwarded, 5,
            "the head, three output frames and the terminal error reach the buyer"
        );
        assert!(
            !delivery.done.load(Ordering::Acquire),
            "a single stream ending must NOT mark the deal done (the session lifecycle owns `done`)"
        );
    }

    /// a deal/session serves MANY sequential streams on one `token_contract`. Fetching the
    /// tracker by tc returns the SAME per-deal counter, so `count` accumulates across streams, and no stream may
    /// prematurely mark the deal `done` -- otherwise the seller `drive_advance` would catch up to only the first
    /// request and exit, under-finalizing a sustained by-fact session.
    #[tokio::test]
    async fn two_sequential_streams_accumulate_count_and_never_mark_deal_done() {
        let state = GatewayState::new();
        let tc = "0:deal";
        let d1 = state.delivery(tc);
        run_one_stream(d1.count.clone(), 3, false).await;
        assert_eq!(
            d1.count.load(Ordering::Acquire),
            4,
            "the first request bills one input plus three output tokens"
        );
        assert!(
            !d1.done.load(Ordering::Acquire),
            "deal not done after the first stream"
        );
        let d2 = state.delivery(tc);
        assert_eq!(
            d2.count.load(Ordering::Acquire),
            4,
            "the tracker fetched by tc shares the first stream's count"
        );
        run_one_stream(d2.count.clone(), 2, false).await;
        assert_eq!(
            d2.count.load(Ordering::Acquire),
            7,
            "billable totals accumulate across streams ((1 + 3) + (1 + 2))"
        );
        assert_eq!(
            d1.count.load(Ordering::Acquire),
            7,
            "both handles observe the shared cumulative count"
        );
        assert!(
            !d2.done.load(Ordering::Acquire),
            "still not done -- only the session lifecycle sets it"
        );
    }

    #[test]
    fn ordinary_registration_uses_actual_funded_capacity_not_seller_configuration() {
        let state = GatewayState::new();
        let tc = "0:ordinary";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + 17),
            )
            .unwrap();
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.funded_tokens, TICK_SIZE + 17);
        assert_eq!(snapshot.available().unwrap(), 17);
        assert_eq!(
            state
                .capacity
                .reserve(&tc.to_string(), u64::MAX)
                .unwrap()
                .amount(),
            17
        );
    }

    #[test]
    fn ordinary_claim_state_reconciliation_opens_only_the_funded_remainder() {
        let state = GatewayState::new();
        let tc = "0:ordinary-probe-observer";
        let mut pre_probe = subscription_state(0);
        pre_probe.probe_accepted = false;
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                pre_probe,
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let probe = state.capacity.reserve(&tc.to_string(), u64::MAX).unwrap();
        probe.record_delivered(TICK_SIZE as u64).unwrap();
        probe.finish_exact().unwrap();

        let accepted = state
            .reconcile_ordinary_capacity(tc, subscription_state(TICK_SIZE))
            .unwrap()
            .unwrap();
        assert_eq!(accepted.authoritative_cap, 2 * TICK_SIZE);
        assert_eq!(accepted.available().unwrap(), TICK_SIZE);
    }

    /// The counter the claim driver reads must keep counting across requests, including across the
    /// probe. `record_delivered` on a bare reservation moves the capacity ledger only; the request
    /// path goes through `CapacityDeliveryRecorder`, and it is that path which also feeds
    /// `delivery(tc).count` and decides whether a seller bills what it served.
    #[test]
    fn delivery_after_the_probe_reaches_the_counter_the_claim_driver_reads() {
        let directory = tempfile::tempdir().unwrap();
        let state = GatewayState::with_upstream_and_deals_dir(
            UpstreamConfig::Mock,
            directory.path().to_path_buf(),
        );
        let tc = "0:ordinary-two-requests";
        let mut pre_probe = subscription_state(0);
        pre_probe.probe_accepted = false;
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                pre_probe,
                ordinary_shape(4 * TICK_SIZE),
            )
            .unwrap();

        let deliver = |tokens: u128| {
            let recorder = CapacityDeliveryRecorder {
                reservation: state.capacity.reserve(&tc.to_string(), u64::MAX).unwrap(),
                delivery: state.delivery(tc),
            };
            recorder
                .record_authoritative_delivery(AuthoritativeDeliveryEvent::Completed(
                    NonZeroU64::new(tokens as u64).unwrap(),
                ))
                .unwrap();
        };

        deliver(TICK_SIZE);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64,
            "the probe request is visible to the claim driver"
        );

        state
            .reconcile_ordinary_capacity(tc, subscription_state(TICK_SIZE))
            .unwrap()
            .unwrap();

        deliver(2 * TICK_SIZE);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            (3 * TICK_SIZE) as u64,
            "two ticks served after the probe must reach the counter the claim driver reads, or \
             the seller delivers them and never bills them"
        );
    }

    #[test]
    fn probe_acceptance_preserves_delivery_after_the_decision_2046() {
        let directory = tempfile::tempdir().unwrap();
        let state = GatewayState::with_upstream_and_deals_dir(
            UpstreamConfig::Mock,
            directory.path().to_path_buf(),
        );
        let tc = "0:probe-decision-race-2046";
        let mut pre_probe = subscription_state(0);
        pre_probe.probe_accepted = false;
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                pre_probe,
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let deliver = |tokens| {
            CapacityDeliveryRecorder {
                reservation: state.capacity.reserve(&tc.to_string(), u64::MAX).unwrap(),
                delivery: state.delivery(tc),
            }
            .record_authoritative_delivery(AuthoritativeDeliveryEvent::Completed(
                NonZeroU64::new(tokens).unwrap(),
            ))
            .unwrap();
        };
        deliver(57);
        let delivery_at_probe = state.delivery(tc).count.load(Ordering::Acquire);
        assert_eq!(delivery_at_probe, 57);
        assert_eq!(
            state.prepare_probe_capacity(tc, delivery_at_probe).unwrap(),
            57
        );
        // Another request finishes while acceptProbe is awaiting its chain response.
        deliver(196);
        let accepted = state
            .reconcile_ordinary_capacity(tc, subscription_state(TICK_SIZE))
            .unwrap()
            .unwrap();
        // both requests sit inside the paid probe tick; none of it is debt beyond the chain.
        assert_eq!(accepted.tokens_pending_anchor, 57 + 196);
        assert_eq!(accepted.local_delivered_after_anchor, 0);
        deliver(TICK_SIZE as u64);
        let usage = u128::from(state.delivery(tc).count.load(Ordering::Acquire));
        assert_eq!(usage, TICK_SIZE + 57 + 196);
        let unclaimed = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(
            unclaimed.local_delivered_after_anchor, TICK_SIZE,
            "only usage beyond the paid tick awaits a claim"
        );
        let reconciled = state
            .reconcile_ordinary_capacity(tc, subscription_state(usage))
            .unwrap()
            .unwrap();
        assert_eq!(reconciled.tokens_pending_anchor, usage);
        assert_eq!(reconciled.local_delivered_after_anchor, 0);
    }

    /// a restarted gateway resumes the claim counter from the deal's whole durable usage, so the
    /// resumed driver bills `max(one tick, usage)` exactly as the process before the restart would have.
    #[test]
    fn restart_restores_the_whole_usage_inside_and_beyond_the_probe_tick_2185() {
        let directory = tempfile::tempdir().unwrap();
        let tc = "0:restart-whole-usage-2185";
        let deliver = |state: &GatewayState, tokens: u64| {
            CapacityDeliveryRecorder {
                reservation: state.capacity.reserve(&tc.to_string(), tokens).unwrap(),
                delivery: state.delivery(tc),
            }
            .record_authoritative_delivery(AuthoritativeDeliveryEvent::Completed(
                NonZeroU64::new(tokens).unwrap(),
            ))
            .unwrap();
        };
        let restart = |pending: u128| {
            let state = GatewayState::with_upstream_and_deals_dir(
                UpstreamConfig::Mock,
                directory.path().to_path_buf(),
            );
            state
                .register_stream(
                    tc,
                    buyer_pubkey(),
                    u64::MAX,
                    subscription_state(pending),
                    ordinary_shape(10 * TICK_SIZE),
                )
                .unwrap();
            state
        };

        let mut pre_probe = subscription_state(0);
        pre_probe.probe_accepted = false;
        let first = GatewayState::with_upstream_and_deals_dir(
            UpstreamConfig::Mock,
            directory.path().to_path_buf(),
        );
        first
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                pre_probe,
                ordinary_shape(10 * TICK_SIZE),
            )
            .unwrap();
        deliver(&first, 21_977);
        first
            .reconcile_ordinary_capacity(tc, subscription_state(TICK_SIZE))
            .unwrap();
        deliver(&first, 500_000);
        drop(first);

        let inside_tick = restart(TICK_SIZE);
        assert_eq!(
            inside_tick.delivery(tc).count.load(Ordering::Acquire),
            521_977,
            "usage inside the paid tick survives the restart"
        );
        deliver(&inside_tick, 1_758_240);
        drop(inside_tick);

        let beyond_tick = restart(TICK_SIZE);
        assert_eq!(
            beyond_tick.delivery(tc).count.load(Ordering::Acquire),
            2_280_217,
            "the resumed claim counter is the whole usage, not the debt beyond the probe tick"
        );
        let snapshot = beyond_tick.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.tokens_pending_anchor, TICK_SIZE);
        assert_eq!(snapshot.local_delivered_after_anchor, 1_280_217);
        drop(beyond_tick);

        let claimed = restart(2 * TICK_SIZE);
        assert_eq!(
            claimed.delivery(tc).count.load(Ordering::Acquire),
            2_280_217
        );
        let snapshot = claimed.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.tokens_pending_anchor, 2 * TICK_SIZE);
        assert_eq!(snapshot.local_delivered_after_anchor, 280_217);
    }

    #[test]
    fn subscription_reservation_uses_authoritative_week_not_advertised_maximum() {
        let state = GatewayState::new();
        let tc = "0:subscription";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                subscription_shape(),
            )
            .unwrap();
        let reservation = state.capacity.reserve(&tc.to_string(), u64::MAX).unwrap();
        assert_eq!(
            reservation.amount(),
            TICK_SIZE as u64,
            "the current week has only one tick left after the accepted probe"
        );
    }

    #[tokio::test]
    async fn missing_anthropic_usage_retains_the_durable_request_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let state = GatewayState::with_upstream_and_deals_dir(
            UpstreamConfig::Mock,
            directory.path().to_path_buf(),
        );
        let tc = "0:anthropic-ambiguous";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                100,
                subscription_state(TICK_SIZE),
                subscription_shape(),
            )
            .unwrap();
        let reservation = state.capacity.reserve(&tc.to_string(), 100).unwrap();
        let buyer = relay_events(
            vec![head(200), output("forwarded before usage")],
            CapacityDeliveryRecorder {
                reservation,
                delivery: state.delivery(tc),
            },
            100,
        )
        .await;
        assert_eq!(data_of(&buyer), "forwarded before usage");
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.local_delivered_after_anchor, 0);
        assert_eq!(snapshot.outstanding_reservation, 100);
        assert_eq!(snapshot.available().unwrap(), TICK_SIZE - 100);
    }

    /// terminal usage is tentative until clean EOF. A later duplicate invalidates the request and
    /// cannot advance either the claim-driving counter or durable billable delivery.
    #[tokio::test]
    async fn duplicate_terminal_usage_after_output_has_no_accounting_delta() {
        let state = GatewayState::new();
        let tc = "0:expose-after-exhaustion";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                100,
                subscription_state(TICK_SIZE),
                subscription_shape(),
            )
            .unwrap();
        let reservation = state.capacity.reserve(&tc.to_string(), 4).unwrap();
        assert_eq!(reservation.amount(), 4);
        let buyer = relay_events(
            vec![head(200), output("billable"), usage(3, 1), usage(3, 1)],
            CapacityDeliveryRecorder {
                reservation,
                delivery: state.delivery(tc),
            },
            4,
        )
        .await;
        assert_eq!(data_of(&buyer), "billable");
        let refusal = buyer
            .last()
            .expect("the refused request terminates the stream")
            .as_ref()
            .expect_err("the request is refused, not silently truncated");
        assert_eq!(refusal.code(), tonic::Code::DataLoss);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64,
            "duplicate terminal usage cannot become claimable"
        );
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.local_delivered_after_anchor, 0);
        assert_eq!(snapshot.outstanding_reservation, 4);
    }

    #[tokio::test]
    async fn provider_error_before_output_releases_subscription_reservation() {
        let state = GatewayState::new();
        let tc = "0:provider-error";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                100,
                subscription_state(TICK_SIZE),
                subscription_shape(),
            )
            .unwrap();
        let reservation = state.capacity.reserve(&tc.to_string(), 100).unwrap();
        let buyer = relay_events(
            vec![Err(Status::unavailable("provider unavailable"))],
            CapacityDeliveryRecorder {
                reservation,
                delivery: state.delivery(tc),
            },
            100,
        )
        .await;
        assert_eq!(
            buyer[0].as_ref().unwrap_err().code(),
            tonic::Code::Unavailable
        );
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.outstanding_reservation, 0);
        assert_eq!(snapshot.available().unwrap(), TICK_SIZE);
    }

    #[tokio::test]
    async fn terminal_total_above_reservation_delivers_the_full_response_and_caps_billing() {
        let state = GatewayState::new();
        let tc = "0:overrun";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + 2),
            )
            .unwrap();
        let reservation = state.capacity.reserve(&tc.to_string(), u64::MAX).unwrap();
        assert_eq!(reservation.amount(), 2);
        let buyer = relay_events(
            vec![head(200), output("full provider response"), usage(0, 3)],
            CapacityDeliveryRecorder {
                reservation,
                delivery: state.delivery(tc),
            },
            2,
        )
        .await;
        assert_eq!(data_of(&buyer), "full provider response");
        let usage = buyer.last().unwrap().as_ref().unwrap().usage.unwrap();
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.total_tokens, 3);
        assert_eq!(usage.billable_tokens(), 2);
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.local_delivered_after_anchor, 2);
        assert_eq!(snapshot.outstanding_reservation, 0);
        assert_eq!(snapshot.available().unwrap(), 0);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64 + 2
        );
        assert!(!state.delivery(tc).done.load(Ordering::Acquire));
        assert!(!state.delivery(tc).billing_exhausted.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn capacity_recorder_overflow_changes_no_state_and_exposes_no_usage() {
        let directory = tempfile::tempdir().unwrap();
        let state = GatewayState::with_upstream_and_deals_dir(
            UpstreamConfig::Mock,
            directory.path().to_path_buf(),
        );
        let tc = "0:capacity-recorder-overflow";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + 2),
            )
            .unwrap();
        let reservation = state.capacity.reserve(&tc.to_string(), u64::MAX).unwrap();
        assert_eq!(reservation.amount(), 2);
        let delivery = state.delivery(tc);
        delivery.count.store(u64::MAX, Ordering::Relaxed);
        let buyer = relay_events(
            vec![head(200), output("one"), usage(2, 1)],
            CapacityDeliveryRecorder {
                reservation,
                delivery: delivery.clone(),
            },
            2,
        )
        .await;
        assert_eq!(data_of(&buyer), "one");
        let status = buyer.last().unwrap().as_ref().unwrap_err();
        assert_eq!(status.code(), tonic::Code::DataLoss);
        assert_eq!(
            status.message(),
            "authoritative billable-token high-water overflow"
        );
        assert!(buyer
            .iter()
            .all(|frame| frame.as_ref().map_or(true, |frame| frame.usage.is_none())));
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.local_delivered_after_anchor, 0);
        assert_eq!(snapshot.outstanding_reservation, 2);
        assert_eq!(snapshot.available().unwrap(), 0);
        assert_eq!(delivery.count.load(Ordering::Acquire), u64::MAX);
        assert!(!delivery.done.load(Ordering::Acquire));
        assert!(!delivery.billing_exhausted.load(Ordering::Acquire));
    }

    /// The buyer's grant is reduced to the seller's private remainder; the provider's answer is not
    /// cut, and the charge for its overrun is capped to that remainder.
    #[tokio::test]
    async fn terminal_total_above_the_private_capacity_caps_charges_and_exhausts_admission() {
        let state = Arc::new(GatewayState::new());
        let buyer = LocalNote::generate();
        let tc = "0:open-stream-private-cap-overflow";
        state
            .register_stream(
                tc,
                buyer.pubkey(),
                100,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + 3),
            )
            .unwrap();
        assert_eq!(
            state
                .capacity_snapshot(tc)
                .unwrap()
                .unwrap()
                .available()
                .unwrap(),
            3,
            "only the seller knows its three-token authoritative remainder"
        );
        let service = GatewayService::new(state.clone());
        let request = authorized_body(
            &state,
            &buyer,
            tc,
            "/v1/chat/completions",
            chat("one", 100),
            100,
        );
        let response = service
            .open_stream(request)
            .await
            .expect("a larger buyer grant is reduced to the remainder, not rejected");
        let (frames, error) = drain(response.into_inner()).await;
        assert!(error.is_none(), "{error:?}");
        let usage =
            terminal(&frames).expect("the buyer receives native usage with a capped charge");
        usage.validate().unwrap();
        assert_eq!(usage.input_tokens, 1);
        assert_eq!(
            usage.output_tokens, 100,
            "the provider answers the whole requested length"
        );
        assert_eq!(usage.total_tokens, 101);
        assert_eq!(usage.billable_tokens(), 3);
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(
            snapshot.local_delivered_after_anchor, 3,
            "only the authorized reservation becomes durable billable delivery"
        );
        assert_eq!(snapshot.outstanding_reservation, 0);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64 + 3
        );
        assert!(!state.delivery(tc).billing_exhausted.load(Ordering::Acquire));
        state
            .reconcile_ordinary_capacity(tc, subscription_state(TICK_SIZE + 3))
            .unwrap();
        let next = authorized_request(&state, &buyer, tc, 1, 100);
        let refusal = service.open_stream(next).await.err().unwrap();
        assert_eq!(refusal.code(), tonic::Code::ResourceExhausted);
        assert!(!refusal.metadata().contains_key("dexdo-limit"));
    }

    #[tokio::test]
    async fn capability_queries_declare_api_paths_and_leave_authorization_nonces_untouched() {
        let state = Arc::new(GatewayState::new());
        let buyer = LocalNote::generate();
        let tc = "0:capability-query";
        state.auth.register(tc, buyer.pubkey());
        let service = GatewayService::new(state.clone());
        let challenge = service
            .get_challenge(Request::new(ChallengeRequest {
                token_contract: tc.into(),
                capabilities_only: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!challenge.nonce.is_empty());
        assert_eq!(
            challenge.api_paths,
            ["/v1/chat/completions", "/v1/responses", "/v1/messages"],
            "the mock serves every consumer path"
        );
        assert_eq!(state.auth.outstanding_challenge_count(tc), 1);
        for _ in 0..3 {
            let query = service
                .get_challenge(Request::new(ChallengeRequest {
                    token_contract: tc.into(),
                    capabilities_only: true,
                }))
                .await
                .unwrap()
                .into_inner();
            assert!(query.nonce.is_empty());
            assert_eq!(query.token_contract, tc);
            assert_eq!(query.api_paths, challenge.api_paths);
            assert_eq!(state.auth.outstanding_challenge_count(tc), 1);
            let signature = buyer.sign(&challenge_bytes(tc, &query.nonce));
            assert!(!state.auth.verify_response(tc, &query.nonce, &signature));
        }
        let signature = buyer.sign(&challenge_bytes(tc, &challenge.nonce));
        assert!(state.auth.verify_response(tc, &challenge.nonce, &signature));
        assert_eq!(state.auth.outstanding_challenge_count(tc), 0);

        let openai = openai_upstream("http://127.0.0.1:1".into());
        state.route_stream(tc, openai);
        let routed = service
            .get_challenge(Request::new(ChallengeRequest {
                token_contract: tc.into(),
                capabilities_only: true,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(routed.api_paths, ["/v1/chat/completions", "/v1/responses"]);
        state.route_stream(
            tc,
            UpstreamConfig::Anthropic(crate::seller::AnthropicConfig {
                base_url: "http://127.0.0.1:1".into(),
                model: "claude-provider-model".into(),
                frame_model: "anthropic--claude--x".into(),
                api_key_env: "PATH".into(),
                first_output_timeout: std::time::Duration::from_secs(
                    dexdo_core::params::SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS.get(),
                ),
                response_timeout: dexdo_core::params::UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT,
            }),
        );
        let routed = service
            .get_challenge(Request::new(ChallengeRequest {
                token_contract: tc.into(),
                capabilities_only: true,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(routed.api_paths, ["/v1/messages"]);
    }

    /// The four seller edits, and everything else unchanged: the deal model is replaced by the
    /// provider's id, a streamed Chat Completions request asks for usage, the client's credentials and
    /// transport headers do not travel, and unknown fields, limits and reasoning controls arrive as sent.
    #[test]
    fn the_provider_request_differs_from_the_consumer_request_only_by_the_seller_edits() {
        let upstream = openai_upstream("http://127.0.0.1:1".into());
        let consumer = serde_json::json!({
            "model": "vendor--model--v1",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
            "stream_options": { "continuous_usage_stats": true, "include_obfuscation": false },
            "max_tokens": 9_000_000,
            "max_completion_tokens": 7,
            "reasoning_effort": "high",
            "tools": [{ "type": "function", "function": { "name": "f" } }],
            "temperature": 0.3,
            "x_unknown": { "kept": [1, 2] },
        });
        let headers = [
            ("authorization", "Bearer client-secret"),
            ("x-api-key", "client-anthropic-secret"),
            ("api-key", "client-azure-secret"),
            ("openai-organization", "org-client"),
            ("openai-project", "proj-client"),
            ("cookie", "client=1"),
            ("host", "127.0.0.1:8080"),
            ("content-length", "12"),
            ("content-type", "text/plain"),
            ("connection", "keep-alive"),
            ("transfer-encoding", "chunked"),
            ("accept-encoding", "gzip"),
            ("session_id", "agent-session"),
            ("user-agent", "OpenAI/Python 1.40.0"),
            ("anthropic-beta", "tools-2024"),
        ]
        .map(|(name, value)| Header {
            name: name.to_string(),
            value: value.as_bytes().to_vec(),
        })
        .to_vec();
        let request = provider_request(
            &upstream,
            "/v1/chat/completions",
            &serde_json::to_vec(&consumer).unwrap(),
            headers,
        )
        .unwrap();
        let mut expected = consumer.clone();
        expected["model"] = "provider/served-model".into();
        expected["stream_options"] =
            serde_json::json!({ "include_obfuscation": false, "include_usage": true });
        // The fields keep the client's order on the wire, which a `Value` comparison cannot see.
        let sent = String::from_utf8(request.body.to_vec()).unwrap();
        let order = [
            "\"model\"",
            "\"messages\"",
            "\"stream\"",
            "\"stream_options\"",
            "\"max_tokens\"",
            "\"max_completion_tokens\"",
            "\"reasoning_effort\"",
            "\"tools\"",
            "\"temperature\"",
            "\"x_unknown\"",
        ]
        .map(|key| sent.find(key).unwrap_or_else(|| panic!("{key} in {sent}")));
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{sent}");
        assert_eq!(serde_json::Value::Object(request.body.0), expected);
        let forwarded: Vec<&str> = request
            .headers
            .iter()
            .map(|header| header.name.as_str())
            .collect();
        assert_eq!(forwarded, ["session_id", "user-agent", "anthropic-beta"]);

        // A non-streamed request and the other formats get no usage opt-in.
        for (path, body) in [
            (
                "/v1/chat/completions",
                serde_json::json!({"model": "vendor--model--v1", "messages": []}),
            ),
            (
                "/v1/responses",
                serde_json::json!({"model": "vendor--model--v1", "input": "hi", "stream": true}),
            ),
        ] {
            let request = provider_request(
                &upstream,
                path,
                &serde_json::to_vec(&body).unwrap(),
                Vec::new(),
            )
            .unwrap();
            assert!(request.body.0.get("stream_options").is_none(), "{path}");
            assert_eq!(request.body.0["model"], "provider/served-model");
        }
    }

    #[test]
    fn the_seller_refuses_what_it_must_not_forward() {
        let upstream = openai_upstream("http://127.0.0.1:1".into());
        let body = |value: serde_json::Value| serde_json::to_vec(&value).unwrap();
        let cases = [
            (
                "/v1/messages",
                body(serde_json::json!({"model": "vendor--model--v1"})),
                "unsupported_api_path",
            ),
            (
                "/v1/embeddings",
                body(serde_json::json!({"model": "vendor--model--v1"})),
                "unsupported_api_path",
            ),
            (
                "/v1/chat/completions",
                body(serde_json::json!({"messages": []})),
                "request model is required",
            ),
            (
                "/v1/chat/completions",
                body(serde_json::json!({"model": "", "messages": []})),
                "request model is required",
            ),
            (
                "/v1/chat/completions",
                body(serde_json::json!({"model": "other--model--v1"})),
                "is not this deal's model",
            ),
            (
                "/v1/chat/completions",
                body(serde_json::json!({"model": "provider/served-model"})),
                "is not this deal's model",
            ),
            ("/v1/chat/completions", b"[1,2]".to_vec(), "JSON object"),
            ("/v1/chat/completions", b"{".to_vec(), "not valid JSON"),
        ];
        for (path, bytes, reason) in cases {
            let error = provider_request(&upstream, path, &bytes, Vec::new()).unwrap_err();
            assert_eq!(
                error.code(),
                tonic::Code::InvalidArgument,
                "{path} {reason}"
            );
            assert!(error.message().contains(reason), "{}", error.message());
        }
        let limit = dexdo_core::params::BUYER_API_REQUEST_BODY_MAX_BYTES;
        let mut at_limit = br#"{"model":"vendor--model--v1","pad":""#.to_vec();
        at_limit.resize(limit - 2, b'x');
        at_limit.extend_from_slice(b"\"}");
        assert_eq!(at_limit.len(), limit);
        assert!(provider_request(&upstream, "/v1/chat/completions", &at_limit, Vec::new()).is_ok());
        let mut above = at_limit.clone();
        above.insert(above.len() - 2, b'x');
        let error =
            provider_request(&upstream, "/v1/chat/completions", &above, Vec::new()).unwrap_err();
        assert!(
            error.message().contains("request body exceeds the maximum"),
            "{}",
            error.message()
        );
    }

    /// An older buyer sends no path: its request is refused the way it keeps its deal open, before
    /// authorization consumes a nonce or capacity is reserved.
    #[tokio::test]
    async fn an_older_buyer_request_is_refused_without_touching_the_deal() {
        let state = Arc::new(GatewayState::new());
        let buyer = LocalNote::generate();
        let tc = "0:older-buyer";
        state
            .register_stream(
                tc,
                buyer.pubkey(),
                100,
                subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
        request.path.clear();
        request.body.clear();
        let error = GatewayService::new(state.clone())
            .open_stream(Request::new(request))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert!(error.message().contains("update dexdo on the buyer"));
        assert_eq!(state.auth.outstanding_challenge_count(tc), 1);
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.outstanding_reservation, 0);
        assert_eq!(state.active_requests(tc), 0);
    }

    /// The whole seller path against a real HTTP provider: the provider receives exactly the edited
    /// request with the seller's own key, and the buyer receives the provider's status, headers and
    /// bytes unchanged, then the billing record.
    #[tokio::test]
    async fn the_gateway_relays_the_provider_answer_as_produced() {
        let body = concat!(
            "data: {\"model\":\"provider/served-model\",\"choices\":[{\"delta\":{\"content\":\"forwarded\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let (base_url, provider) =
            scripted_provider("200 OK", "text/event-stream", body.clone()).await;
        let state = Arc::new(GatewayState::with_upstream(openai_upstream(base_url)));
        let buyer = LocalNote::generate();
        let tc = "0:relayed-as-produced";
        state
            .register_stream(
                tc,
                buyer.pubkey(),
                0,
                subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let mut request = authorized_body(
            &state,
            &buyer,
            tc,
            "/v1/chat/completions",
            serde_json::json!({
                "model": "vendor--model--v1",
                "messages": [{"role": "user", "content": "hello"}],
                "stream": true,
                "x_unknown": "kept",
            }),
            100,
        )
        .into_inner();
        request.headers = vec![
            Header {
                name: "authorization".into(),
                value: b"Bearer client-secret".to_vec(),
            },
            Header {
                name: "session_id".into(),
                value: b"agent-session".to_vec(),
            },
        ];
        let (frames, error) = drain(
            GatewayService::new(state.clone())
                .open_stream(Request::new(request))
                .await
                .unwrap()
                .into_inner(),
        )
        .await;
        assert!(error.is_none(), "{error:?}");
        let provider_request = provider.await.unwrap();
        let (head_text, sent_body) = provider_request.split_once("\r\n\r\n").unwrap();
        let sent: serde_json::Value = serde_json::from_str(sent_body).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "model": "provider/served-model",
                "messages": [{"role": "user", "content": "hello"}],
                "stream": true,
                "x_unknown": "kept",
                "stream_options": { "include_usage": true },
            })
        );
        let head_lower = head_text.to_ascii_lowercase();
        assert!(
            head_lower.starts_with("post /chat/completions "),
            "{head_text}"
        );
        assert!(!head_text.contains("client-secret"), "{head_text}");
        assert!(
            head_lower.contains("session_id: agent-session"),
            "{head_text}"
        );
        assert!(
            head_lower.contains("authorization: bearer "),
            "the seller sends its own key: {head_text}"
        );

        let response_head = frames[0].head.as_ref().unwrap();
        assert_eq!(response_head.status, 200);
        let names: Vec<&str> = response_head
            .headers
            .iter()
            .map(|header| header.name.as_str())
            .collect();
        assert!(names.contains(&"content-type"));
        assert!(names.contains(&"x-ratelimit-remaining-requests"));
        for transport in ["content-length", "connection", "set-cookie"] {
            assert!(!names.contains(&transport), "{transport} must not travel");
        }
        let relayed: Vec<u8> = frames.iter().flat_map(|frame| frame.data.clone()).collect();
        assert_eq!(
            relayed,
            body.as_bytes(),
            "the provider bytes arrive unchanged"
        );
        assert_eq!(terminal(&frames).unwrap().total_tokens, 5);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64 + 5
        );
    }

    #[tokio::test]
    async fn a_provider_error_answer_reaches_the_buyer_and_releases_the_deal() {
        let error_body = "{\"error\":{\"message\":\"context length exceeded\",\"type\":\"invalid_request_error\"}}".to_string();
        let (base_url, provider) =
            scripted_provider("400 Bad Request", "application/json", error_body.clone()).await;
        let state = Arc::new(GatewayState::with_upstream(openai_upstream(base_url)));
        let buyer = LocalNote::generate();
        let tc = "0:provider-error-answer";
        state
            .register_stream(
                tc,
                buyer.pubkey(),
                0,
                subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let request = authorized_body(
            &state,
            &buyer,
            tc,
            "/v1/chat/completions",
            serde_json::json!({"model": "vendor--model--v1", "messages": []}),
            100,
        );
        let (frames, error) = drain(
            GatewayService::new(state.clone())
                .open_stream(request)
                .await
                .unwrap()
                .into_inner(),
        )
        .await;
        provider.await.unwrap();
        assert!(error.is_none(), "{error:?}");
        assert_eq!(frames[0].head.as_ref().unwrap().status, 400);
        let relayed: Vec<u8> = frames.iter().flat_map(|frame| frame.data.clone()).collect();
        assert_eq!(relayed, error_body.as_bytes());
        assert!(terminal(&frames).is_none());
        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.outstanding_reservation, 0);
        assert_eq!(snapshot.local_delivered_after_anchor, 0);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64
        );
        let failure = state.recv_upstream_failure().await.unwrap();
        assert_eq!(failure.http_status, Some(400));
    }

    #[tokio::test]
    async fn a_refused_seller_credential_never_carries_the_provider_body() {
        let (base_url, provider) = scripted_provider(
            "401 Unauthorized",
            "application/json",
            "{\"error\":{\"message\":\"Incorrect API key provided: sk-abc***xyz\"}}".to_string(),
        )
        .await;
        let state = Arc::new(GatewayState::with_upstream(openai_upstream(base_url)));
        let buyer = LocalNote::generate();
        let tc = "0:provider-401";
        state
            .register_stream(
                tc,
                buyer.pubkey(),
                0,
                subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let request = authorized_body(
            &state,
            &buyer,
            tc,
            "/v1/chat/completions",
            serde_json::json!({"model": "vendor--model--v1", "messages": []}),
            100,
        );
        let (frames, error) = drain(
            GatewayService::new(state.clone())
                .open_stream(request)
                .await
                .unwrap()
                .into_inner(),
        )
        .await;
        provider.await.unwrap();
        assert!(
            frames.is_empty(),
            "no provider head or byte reaches the buyer"
        );
        let error = error.unwrap();
        assert_eq!(error.message(), "upstream HTTP 401 Unauthorized");
        assert!(!format!("{error:?}").contains("sk-abc"));
    }

    #[tokio::test]
    async fn exhausted_subscription_rejects_before_upstream_task_creation() {
        let state = Arc::new(GatewayState::new());
        let buyer = LocalNote::generate();
        let tc = "0:open-stream-exhausted";
        state
            .register_stream(
                tc,
                buyer.pubkey(),
                100,
                subscription_state(2 * TICK_SIZE),
                subscription_shape(),
            )
            .unwrap();
        let service = GatewayService::new(state.clone());
        let error = service
            .open_stream(authorized_request(&state, &buyer, tc, 100, 100))
            .await
            .err()
            .expect("zero weekly remainder must be rejected synchronously");
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            2 * TICK_SIZE as u64,
            "no upstream delivery tracker changed"
        );
    }

    #[tokio::test]
    async fn post_term_subscription_rejects_before_upstream_task_creation() {
        let state = Arc::new(GatewayState::new());
        let buyer = LocalNote::generate();
        let tc = "0:post-term-open-stream";
        let pending = 3 * TICK_SIZE;
        let mut shape = subscription_shape();
        shape.week_index = SUBSCRIPTION_WEEKS;
        shape.tokens_paid = shape.funded_tokens;
        shape.week_base_tokens = pending;
        state
            .register_stream(tc, buyer.pubkey(), 100, subscription_state(pending), shape)
            .unwrap();

        let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
        assert_eq!(snapshot.authoritative_cap, pending);
        assert_eq!(snapshot.available().unwrap(), 0);
        let service = GatewayService::new(state.clone());
        let error = service
            .open_stream(authorized_request(&state, &buyer, tc, 100, 100))
            .await
            .err()
            .expect("post-term request must be rejected before upstream");
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            pending as u64
        );
    }

    #[tokio::test]
    async fn relay_bills_authoritative_usage_not_frames() {
        let count = Arc::new(AtomicU64::new(0));
        let buyer = relay_events(
            vec![head(200), output("Hello"), output(" world"), usage(7, 5)],
            recorder(count.clone()),
            u64::MAX,
        )
        .await;
        assert_eq!(buyer.len(), 4, "head, two frames and the usage record");
        assert_eq!(count.load(Ordering::Acquire), 12);
    }

    #[tokio::test]
    async fn buyer_disconnect_before_delivery_does_not_advance_count() {
        let count = Arc::new(AtomicU64::new(0));
        let (up_tx, up_rx) = mpsc::channel(3);
        let (tx, rx) = mpsc::channel::<Result<StreamFrame, Status>>(1);
        drop(rx);
        up_tx.send(head(200)).await.unwrap();
        up_tx.send(output("one")).await.unwrap();
        up_tx.send(usage(1, 1)).await.unwrap();
        drop(up_tx);
        relay_counting(up_rx, tx, recorder(count.clone()), None).await;
        assert_eq!(
            count.load(Ordering::Acquire),
            0,
            "only output successfully accepted by the buyer stream is billable"
        );
    }

    #[tokio::test]
    async fn high_water_overflow_is_explicit_and_does_not_wrap() {
        let count = Arc::new(AtomicU64::new(u64::MAX));
        let buyer = relay_events(
            vec![head(200), output("one"), usage(1, 1)],
            recorder(count.clone()),
            u64::MAX,
        )
        .await;
        assert_eq!(data_of(&buyer), "one");
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        assert_eq!(count.load(Ordering::Acquire), u64::MAX);
    }

    #[tokio::test]
    async fn accepted_output_is_forwarded_once_and_recorded_once() {
        let events = EventRecorder::default();
        let buyer = relay_events(
            vec![head(200), output("abc"), usage(2, 3)],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert_eq!(buyer.len(), 3);
        assert_eq!(data_of(&buyer), "abc");
        assert_eq!(buyer[2].as_ref().unwrap().usage.unwrap().total_tokens, 5);
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Completed(
                NonZeroU64::new(5).unwrap()
            )]
        );
    }

    /// E2E-UPS-07: a provider stream that dies before its terminal native usage forwards its output but
    /// records no delivery at all -- the request is never cleanly releasable and never billable.
    #[tokio::test]
    async fn truncated_openai_eof_records_no_delivery_and_never_clean() {
        let events = EventRecorder::default();
        let buyer = relay_events(
            vec![
                head(200),
                output("forwarded"),
                Err(Status::data_loss(
                    "provider stream ended before its final event",
                )),
            ],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert_eq!(data_of(&buyer), "forwarded");
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::AmbiguousUsage
            )],
            "a truncated provider request is never cleanly releasable and bills nothing"
        );
    }

    #[tokio::test]
    async fn closed_receiver_before_permit_records_no_delivery() {
        let events = EventRecorder::default();
        let (up_tx, up_rx) = mpsc::channel(2);
        let (tx, rx) = mpsc::channel::<Result<StreamFrame, Status>>(1);
        drop(rx);
        up_tx.send(head(200)).await.unwrap();
        up_tx.send(output("not accepted")).await.unwrap();
        drop(up_tx);
        relay_counting(up_rx, tx, events.clone(), None).await;
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::Interrupted
            )],
            "buyer disconnect is distinct from provider truncation and records no delivery"
        );
    }

    #[tokio::test]
    async fn separate_usage_after_buyer_disconnect_never_records_delivery() {
        let events = EventRecorder::default();
        let (up_tx, up_rx) = mpsc::channel(3);
        let (tx, rx) = mpsc::channel::<Result<StreamFrame, Status>>(1);
        drop(rx);
        up_tx.send(head(200)).await.unwrap();
        up_tx.send(output("not accepted")).await.unwrap();
        up_tx.send(usage(1, 1)).await.unwrap();
        drop(up_tx);
        relay_counting(up_rx, tx, events.clone(), None).await;
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::Interrupted
            )],
            "terminal usage cannot monetize output the buyer channel rejected"
        );
    }

    /// E2E-UPS-01/02 through the whole relay: a provider that returns no optional log-probability data
    /// still serves the buyer, and its terminal native total is the exact delivered amount.
    #[tokio::test]
    async fn openai_terminal_usage_authorizes_text_without_logprobs_through_relay() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"forwarded\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5},",
            "\"x_groq\":{\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,",
            "\"total_tokens\":5}}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let (count, events, buyer_events, provider_request) =
            run_openai_through_relay(body.clone()).await;
        assert!(provider_request.starts_with("POST "));
        assert!(
            provider_request.contains("\"include_usage\":true"),
            "the seller must ask for the record it bills by: {provider_request}"
        );
        assert_eq!(data_of(&buyer_events), body);
        assert_eq!(
            buyer_events
                .last()
                .unwrap()
                .as_ref()
                .unwrap()
                .usage
                .unwrap()
                .total_tokens,
            5
        );
        assert_eq!(count, 5, "prompt plus completion is the delivered amount");
        assert_eq!(
            events,
            vec![AuthoritativeDeliveryEvent::Completed(
                NonZeroU64::new(5).unwrap()
            )]
        );
    }

    /// A corrupt complete provider frame kills the request before it can reach a terminal aggregate, so
    /// nothing is delivered and nothing is billable (E2E-UPS-07/18).
    #[tokio::test]
    async fn malformed_complete_openai_sse_is_data_loss_and_bills_nothing() {
        let first = "data: {\"choices\":[{\"delta\":{\"content\":\"forwarded\"}}]}\n\n";
        let body = format!(
            "{first}data: {{\"choices\":[\n\ndata: {{\"choices\":[],\"usage\":{{\"completion_tokens\":3}}}}\n\ndata: [DONE]\n\n"
        );
        let (count, events, buyer_events, provider_request) = run_openai_through_relay(body).await;
        assert!(provider_request.starts_with("POST "));
        assert_eq!(data_of(&buyer_events), first);
        let status = buyer_events.last().unwrap().as_ref().unwrap_err();
        assert_eq!(status.code(), tonic::Code::DataLoss);
        assert!(
            status.message().starts_with("malformed provider SSE JSON:"),
            "{}",
            status.message()
        );
        assert_eq!(
            count, 0,
            "no terminal aggregate was ever reached, so no amount is authorized"
        );
        assert_eq!(
            events,
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::AmbiguousUsage
            )],
            "a corrupt complete provider frame is never a clean request"
        );
    }

    #[tokio::test]
    async fn separate_usage_missing_after_forward_remains_ambiguous() {
        let events = EventRecorder::default();
        let buyer = relay_events(
            vec![head(200), output("forwarded")],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert_eq!(data_of(&buyer), "forwarded");
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::AmbiguousUsage
            )]
        );
    }

    #[tokio::test]
    async fn request_recorder_marks_output_then_error_ambiguous() {
        let events = EventRecorder::default();
        relay_events(
            vec![
                head(200),
                output("one"),
                Err(Status::unavailable("provider stopped")),
            ],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert_eq!(
            events.events(),
            vec![AuthoritativeDeliveryEvent::Finished(
                AuthoritativeDeliveryFinish::AmbiguousUsage
            )]
        );
    }

    /// A provider total at the billing grant is charged in full; one above it is still delivered,
    /// charged at the grant, and closes the deal's billing.
    /// E2E-ROW: E2E-UPS-23/L0
    #[tokio::test]
    async fn relay_accepts_total_equal_to_grant_and_caps_grant_plus_one() {
        for (input_tokens, exhausted) in [(3, false), (4, true)] {
            let recorder = RecordingDelivery::default();
            let buyer = relay_events(
                vec![head(200), output("one"), usage(input_tokens, 1)],
                recorder.clone(),
                4,
            )
            .await;
            assert_eq!(data_of(&buyer), "one");
            let usage = buyer.last().unwrap().as_ref().unwrap().usage.unwrap();
            assert_eq!(usage.input_tokens, input_tokens);
            assert_eq!(usage.output_tokens, 1);
            assert_eq!(usage.total_tokens, input_tokens + 1);
            assert_eq!(usage.billable_tokens(), 4);
            assert_eq!(
                recorder.events.events(),
                vec![AuthoritativeDeliveryEvent::Completed(
                    NonZeroU64::new(4).unwrap()
                )]
            );
            assert_eq!(
                recorder.delivery.billing_exhausted.load(Ordering::Acquire),
                exhausted
            );
            assert_eq!(recorder.delivery.done.load(Ordering::Acquire), exhausted);
        }
    }

    #[tokio::test]
    async fn over_grant_terminal_before_output_releases_the_capacity_reservation() {
        const GRANT: u64 = 8;
        let directory = tempfile::tempdir().unwrap();
        let state = GatewayState::with_upstream_and_deals_dir(
            UpstreamConfig::Mock,
            directory.path().to_path_buf(),
        );
        let tc = "0:pre-output-invalid-usage".to_string();
        state
            .register_stream(
                &tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + u128::from(GRANT)),
            )
            .unwrap();
        let delivery = state.delivery(&tc);
        let recorder = CapacityDeliveryRecorder {
            reservation: state.capacity.reserve(&tc, GRANT).unwrap(),
            delivery: delivery.clone(),
        };
        let buyer = relay_events(vec![head(200), usage(GRANT, 1)], recorder, GRANT).await;
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        let snapshot = state.capacity_snapshot(&tc).unwrap().unwrap();
        assert_eq!(snapshot.local_delivered_after_anchor, 0);
        assert_eq!(snapshot.outstanding_reservation, 0);
        assert_eq!(snapshot.available().unwrap(), u128::from(GRANT));
        assert_eq!(delivery.count.load(Ordering::Acquire), TICK_SIZE as u64);
    }

    #[tokio::test]
    async fn content_after_terminal_usage_never_commits_it() {
        let events = EventRecorder::default();
        let buyer = relay_events(
            vec![head(200), output("first"), usage(1, 2), output("late")],
            events.clone(),
            u64::MAX,
        )
        .await;
        assert_eq!(data_of(&buyer), "first");
        assert_eq!(
            buyer.last().unwrap().as_ref().unwrap_err().code(),
            tonic::Code::DataLoss
        );
        assert!(!events
            .events()
            .iter()
            .any(|event| matches!(event, AuthoritativeDeliveryEvent::Completed(_))));
    }

    /// E2E-ROW: E2E-USAGE-14/L0
    #[tokio::test]
    async fn cache_usage_2132_gateway_preserves_native_counts_and_caps_only_payment() {
        use crate::seller::AnthropicConfig;

        for anthropic in [false, true] {
            for shared in [false, true] {
                for (grant, invalid) in [(5, false), (12, false), (5, true)] {
                    let write = if invalid { -1 } else { 3 };
                    let wire = if anthropic {
                        format!("event: message_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                            serde_json::json!({"type":"message_start","message":{"usage":{
                                "input_tokens":0,"cache_read_input_tokens":4,"cache_creation_input_tokens":write}}}),
                            serde_json::json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"answer"}}),
                            serde_json::json!({"type":"message_delta","usage":{"output_tokens":5}}))
                    } else {
                        format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            serde_json::json!({"choices":[{"delta":{"content":"answer"}}]}),
                            serde_json::json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":5,
                                "total_tokens":12,"prompt_tokens_details":{"cached_tokens":4,"cache_write_tokens":write}}})
                        )
                    };
                    let (base_url, server) =
                        scripted_provider("200 OK", "text/event-stream", wire).await;
                    let (upstream, path) = if anthropic {
                        (
                            UpstreamConfig::Anthropic(AnthropicConfig {
                                base_url,
                                model: "scripted".into(),
                                frame_model: "m".into(),
                                api_key_env: "PATH".into(),
                                first_output_timeout: std::time::Duration::from_secs(
                                    dexdo_core::params::SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS
                                        .get(),
                                ),
                                response_timeout:
                                    dexdo_core::params::UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT,
                            }),
                            "/v1/messages",
                        )
                    } else {
                        (
                            UpstreamConfig::OpenAi(crate::seller::OpenAiConfig {
                                base_url,
                                frame_model: "m".into(),
                                api_key_env: "PATH".into(),
                                ..Default::default()
                            }),
                            "/v1/chat/completions",
                        )
                    };
                    let state = Arc::new(GatewayState::with_upstream(upstream));
                    let buyer = LocalNote::generate();
                    let tc = "0:cache-usage-2132";
                    state
                        .register_stream(
                            tc,
                            buyer.pubkey(),
                            5,
                            subscription_state(TICK_SIZE),
                            ordinary_shape(TICK_SIZE + 20),
                        )
                        .unwrap();
                    let mut request = authorized_body(
                        &state,
                        &buyer,
                        tc,
                        path,
                        serde_json::json!({"model": "m", "messages": [], "max_tokens": 5, "stream": true}),
                        grant,
                    );
                    request.get_mut().shared_budget = shared;
                    let (frames, error) = drain(
                        GatewayService::new(state.clone())
                            .open_stream(request)
                            .await
                            .unwrap()
                            .into_inner(),
                    )
                    .await;
                    server.await.unwrap();
                    let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
                    if invalid {
                        assert!(terminal(&frames).is_none());
                        assert_eq!(error.unwrap().code(), tonic::Code::DataLoss);
                        assert_eq!(snapshot.local_delivered_after_anchor, 0);
                        assert_eq!(
                            state.delivery(tc).count.load(Ordering::Acquire),
                            TICK_SIZE as u64
                        );
                    } else {
                        assert!(error.is_none(), "{error:?}");
                        let usage = terminal(&frames).unwrap();
                        usage.validate().unwrap();
                        assert_eq!(
                            (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                            (7, 5, 12)
                        );
                        assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens), (4, 3));
                        assert_eq!(usage.billable_tokens(), 5);
                        assert_eq!(snapshot.local_delivered_after_anchor, 5);
                        assert_eq!(snapshot.outstanding_reservation, 0);
                        assert_eq!(
                            state.delivery(tc).count.load(Ordering::Acquire),
                            TICK_SIZE as u64 + 5
                        );
                        assert!(!state.delivery(tc).billing_exhausted.load(Ordering::Acquire));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn cache_2234_unknown_nested_cache_does_not_change_delivery_or_payment() {
        use crate::api_format::ApiFormat;
        for (format, mirror, details) in [
            (ApiFormat::ChatCompletions, false, "input_tokens_details"),
            (ApiFormat::Responses, false, "prompt_tokens_details"),
            (ApiFormat::Messages, false, "output_tokens_details"),
            (ApiFormat::ChatCompletions, true, "input_tokens_details"),
        ] {
            for streamed in [false, true] {
                for cached in [false, true] {
                    let mut usage = match format {
                        ApiFormat::ChatCompletions => {
                            serde_json::json!({"prompt_tokens":1000,"completion_tokens":100})
                        }
                        _ => serde_json::json!({"input_tokens":1000,"output_tokens":100}),
                    };
                    usage[details] = if cached {
                        serde_json::json!({"cached_tokens":500})
                    } else {
                        serde_json::json!({"reasoning_tokens":70,"tool_tokens":20})
                    };
                    let mut payload = serde_json::json!({"usage":usage});
                    if mirror {
                        payload["x_groq"] = serde_json::json!({"usage":payload["usage"]});
                        payload["usage"].as_object_mut().unwrap().remove(details);
                    }
                    let wire = if streamed {
                        match format {
                            ApiFormat::ChatCompletions => format!("data: {}\n\ndata: {payload}\n\ndata: [DONE]\n\n",
                                serde_json::json!({"choices":[{"delta":{"content":"answer"}}]})),
                            ApiFormat::Responses => format!("event: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                                serde_json::json!({"type":"response.output_text.delta","delta":"answer"}),
                                serde_json::json!({"type":"response.completed","response":payload})),
                            ApiFormat::Messages => format!("event: message_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                                serde_json::json!({"type":"message_start","message":payload}),
                                serde_json::json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"answer"}}),
                                serde_json::json!({"type":"message_delta","usage":payload["usage"]})),
                        }
                    } else {
                        match format {
                            ApiFormat::ChatCompletions => {
                                payload["choices"] = serde_json::json!([{"message":{"role":"assistant","content":"answer"}}])
                            }
                            ApiFormat::Responses => {
                                payload["output"] = serde_json::json!([{"type":"message","content":[{"type":"output_text","text":"answer"}]}])
                            }
                            ApiFormat::Messages => {
                                payload["content"] =
                                    serde_json::json!([{"type":"text","text":"answer"}])
                            }
                        }
                        payload.to_string()
                    };
                    let content_type = if streamed {
                        "text/event-stream"
                    } else {
                        "application/json"
                    };
                    let (base_url, server) = scripted_provider("200 OK", content_type, wire).await;
                    let upstream = if format == ApiFormat::Messages {
                        UpstreamConfig::Anthropic(crate::seller::AnthropicConfig {
                            base_url,
                            model: "scripted".into(),
                            frame_model: "m".into(),
                            api_key_env: "PATH".into(),
                            first_output_timeout: std::time::Duration::from_secs(
                                dexdo_core::params::SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS.get(),
                            ),
                            response_timeout:
                                dexdo_core::params::UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT,
                        })
                    } else {
                        UpstreamConfig::OpenAi(crate::seller::OpenAiConfig {
                            base_url,
                            frame_model: "m".into(),
                            api_key_env: "PATH".into(),
                            ..Default::default()
                        })
                    };
                    let state = Arc::new(GatewayState::with_upstream(upstream));
                    let buyer = LocalNote::generate();
                    let tc = "0:cache-review-2223";
                    state
                        .register_stream(
                            tc,
                            buyer.pubkey(),
                            100,
                            subscription_state(TICK_SIZE),
                            ordinary_shape(TICK_SIZE + 1100),
                        )
                        .unwrap();
                    let mut request = authorized_body(
                        &state,
                        &buyer,
                        tc,
                        format.path(),
                        serde_json::json!({"model":"m","messages":[],"input":"prompt","max_tokens":100,"stream":streamed}),
                        1100,
                    );
                    request.get_mut().shared_budget = true;
                    let (frames, error) = drain(
                        GatewayService::new(state.clone())
                            .open_stream(request)
                            .await
                            .unwrap()
                            .into_inner(),
                    )
                    .await;
                    server.await.unwrap();
                    let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
                    assert!(
                        error.is_none(),
                        "{format:?} stream={streamed} mirror={mirror} cached={cached}: {error:?}"
                    );
                    let usage = terminal(&frames).unwrap();
                    usage.validate().unwrap();
                    assert_eq!(
                        (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                        (1000, 100, 1100)
                    );
                    assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens), (0, 0));
                    assert_eq!(usage.billable_tokens(), 1100);
                    let paid = 1100;
                    assert_eq!(snapshot.local_delivered_after_anchor, paid);
                    assert_eq!(snapshot.outstanding_reservation, 0);
                    assert_eq!(
                        state.delivery(tc).count.load(Ordering::Acquire),
                        TICK_SIZE as u64 + paid as u64
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn probe_backpressure_2194_drains_65_requests_and_resumes_after_claim_readback() {
        probe_backpressure_after_last_request(Some(3)).await;
    }

    #[tokio::test]
    async fn probe_backpressure_2194_resumes_when_the_last_request_finishes_without_billing() {
        probe_backpressure_after_last_request(None).await;
    }

    async fn probe_backpressure_after_last_request(late_charge: Option<u64>) {
        let state = Arc::new(GatewayState::new());
        let buyer = LocalNote::generate();
        let tc = "0:probe-backpressure";
        let tick = TICK_SIZE as u64;
        let deal = ordinary_shape(10 * TICK_SIZE);
        let trial = DealChainState {
            probe_accepted: false,
            probe_tick: 1,
            ..subscription_state(0)
        };
        let limit = std::num::NonZeroU32::new(65).unwrap();
        state.set_max_concurrent_requests_per_deal(limit);
        state
            .register_stream(tc, buyer.pubkey(), 1, trial, deal)
            .unwrap();

        let reservations = (1..limit.get())
            .map(|_| {
                state
                    .capacity
                    .admit_shared(&tc.into(), tick, limit)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let late_grant = late_charge.unwrap_or(3);
        let late = state
            .capacity
            .admit_shared(&tc.into(), late_grant, limit)
            .unwrap();
        assert_eq!(state.active_requests(tc), 65);
        let delivery = state.delivery(tc);
        let usage_per_request = NonZeroU64::new(tick / reservations.len() as u64 + 1).unwrap();
        let charged = reservations
            .into_iter()
            .map(|reservation| {
                CapacityDeliveryRecorder {
                    reservation,
                    delivery: delivery.clone(),
                }
                .complete_billing(usage_per_request, false)
                .unwrap()
            })
            .sum::<u64>();
        assert!(usage_per_request.get() * u64::from(limit.get() - 1) > tick);
        assert_eq!(charged, tick, "the probe pays at most one tick");
        assert!(
            !delivery.billing_exhausted.load(Ordering::Acquire),
            "a probe overrun must not terminate the deal"
        );

        let service = GatewayService::new(state.clone());
        let open = || {
            let mut request = authorized_request(&state, &buyer, tc, 1, tick).into_inner();
            request.shared_budget = true;
            service.open_stream(Request::new(request))
        };
        let assert_backpressure = |status: Status| {
            assert_eq!(status.code(), tonic::Code::ResourceExhausted);
            assert_eq!(
                status.metadata().get("dexdo-limit").unwrap(),
                "onchain_deal_limit"
            );
            assert!(status.metadata().contains_key("dexdo-retry-after-ms"));
        };
        assert_backpressure(open().await.err().unwrap());
        state.reconcile_ordinary_capacity(tc, trial).unwrap();
        assert_backpressure(open().await.err().unwrap());

        let accepted = subscription_state(TICK_SIZE);
        state.reconcile_ordinary_capacity(tc, accepted).unwrap();
        assert_backpressure(open().await.err().unwrap());
        let late_response = match late_charge {
            Some(charge) => vec![head(200), output("late response"), usage(0, charge + 1)],
            None => vec![head(503)],
        };
        let frames = relay_events(
            late_response,
            CapacityDeliveryRecorder {
                reservation: late,
                delivery: delivery.clone(),
            },
            late_grant,
        )
        .await;
        assert_eq!(
            frames
                .into_iter()
                .filter_map(|frame| frame.unwrap().usage)
                .map(|usage| usage.billable_tokens())
                .next(),
            late_charge
        );
        assert!(!delivery.done.load(Ordering::Acquire));
        assert!(!delivery.billing_exhausted.load(Ordering::Acquire));
        assert_eq!(state.active_requests(tc), 0);

        if let Some(charge) = late_charge {
            assert_backpressure(open().await.err().unwrap());
            state.reconcile_ordinary_capacity(tc, accepted).unwrap();
            assert_backpressure(open().await.err().unwrap());
            state
                .reconcile_ordinary_capacity(tc, subscription_state(TICK_SIZE + u128::from(charge)))
                .unwrap();
        }
        let resumed = open()
            .await
            .expect("the same deal must reopen after its last request and claim readback");
        let (frames, error) = drain(resumed.into_inner()).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(terminal(&frames).unwrap().billable_tokens(), 1);
        assert_eq!(
            delivery.count.load(Ordering::Acquire),
            tick + late_charge.unwrap_or(0) + 1
        );
    }

    /// E2E-ROW: E2E-UPS-23/L0
    #[tokio::test]
    async fn ordinary_2271_request_overrun_resumes_the_same_funded_deal() {
        const GRANT: u64 = 98_011;
        const INPUT: u64 = 248_126;
        const OUTPUT: u64 = 368;
        let deal = DealSubscription {
            deal_flags: order_flags::AON,
            ..ordinary_shape(7_484 * TICK_SIZE)
        };
        for shared in [false, true] {
            let state = Arc::new(GatewayState::new());
            let buyer = LocalNote::generate();
            let tc = "0:ordinary-request-overrun";
            let delivery = state.delivery(tc);
            let service = GatewayService::new(state.clone());
            state
                .register_stream(tc, buyer.pubkey(), 1, subscription_state(TICK_SIZE), deal)
                .unwrap();
            let limit = dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL;
            let (reservation, late) = if shared {
                (
                    state
                        .capacity
                        .admit_shared(&tc.into(), GRANT, limit)
                        .unwrap(),
                    Some(state.capacity.admit_shared(&tc.into(), 1, limit).unwrap()),
                )
            } else {
                (
                    state.capacity.reserve_exclusive(&tc.into(), GRANT).unwrap(),
                    None,
                )
            };
            let frames = relay_events(
                vec![head(200), output("full answer"), usage(INPUT, OUTPUT)],
                CapacityDeliveryRecorder {
                    reservation,
                    delivery: delivery.clone(),
                },
                GRANT,
            )
            .await;
            assert_eq!(data_of(&frames), "full answer");
            let bill = frames.last().unwrap().as_ref().unwrap().usage.unwrap();
            assert_eq!(bill.total_tokens, INPUT + OUTPUT);
            assert_eq!(bill.billable_tokens(), GRANT);
            let claimed = TICK_SIZE + u128::from(GRANT);
            let capacity = state.capacity_snapshot(tc).unwrap().unwrap();
            assert_eq!(capacity.available().unwrap(), deal.funded_tokens - claimed);
            assert_eq!(u128::from(delivery.count.load(Ordering::Acquire)), claimed);
            assert!(!delivery.billing_exhausted.load(Ordering::Acquire));
            assert!(!delivery.done.load(Ordering::Acquire));

            let open = || {
                let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
                request.shared_budget = shared;
                service.open_stream(Request::new(request))
            };
            let assert_paused = |error: Status| {
                assert_eq!(error.code(), tonic::Code::ResourceExhausted);
                assert_eq!(
                    error.message(),
                    "deal admission is temporarily paused. Retry after accepted requests finish and billing is reconciled"
                );
                assert_eq!(
                    error.metadata().get("dexdo-limit").unwrap(),
                    "onchain_deal_limit"
                );
                assert!(error.metadata().contains_key("dexdo-retry-after-ms"));
            };
            assert_paused(open().await.err().unwrap());
            state
                .reconcile_ordinary_capacity(tc, subscription_state(claimed))
                .unwrap();
            if let Some(late) = late {
                assert_paused(open().await.err().unwrap());
                CapacityDeliveryRecorder {
                    reservation: late,
                    delivery: delivery.clone(),
                }
                .record_authoritative_delivery(AuthoritativeDeliveryEvent::Completed(
                    NonZeroU64::MIN,
                ))
                .unwrap();
                assert_paused(open().await.err().unwrap());
                state
                    .reconcile_ordinary_capacity(tc, subscription_state(claimed + 1))
                    .unwrap();
            }
            let response = open()
                .await
                .expect("same funded deal resumes after claim readback");
            let (frames, error) = drain(response.into_inner()).await;
            assert!(error.is_none(), "{error:?}");
            assert_eq!(terminal(&frames).unwrap().billable_tokens(), 1);
            assert!(!delivery.done.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn shared_budget_2091_preserves_full_usage_and_a_zero_charge_answer() {
        let state = GatewayState::new();
        let tc = "0:shared-zero-charge";
        state
            .register_stream(
                tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(TICK_SIZE + 2),
            )
            .unwrap();
        let limit = dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL;
        let first = state
            .capacity
            .admit_shared(&tc.to_string(), 2, limit)
            .unwrap();
        let second = state
            .capacity
            .admit_shared(&tc.to_string(), 2, limit)
            .unwrap();
        for (index, reservation) in [first, second].into_iter().enumerate() {
            let buyer = relay_events(
                vec![head(200), output("full answer"), usage(1, 1)],
                CapacityDeliveryRecorder {
                    reservation,
                    delivery: state.delivery(tc),
                },
                2,
            )
            .await;
            assert_eq!(data_of(&buyer), "full answer");
            let usage = buyer.last().unwrap().as_ref().unwrap().usage.unwrap();
            assert_eq!(usage.total_tokens, 2);
            assert_eq!(usage.billable_tokens(), if index == 0 { 2 } else { 0 });
            assert!(!state.delivery(tc).done.load(Ordering::Acquire));
        }
        assert_eq!(
            state.delivery(tc).count.load(Ordering::Acquire),
            TICK_SIZE as u64 + 2
        );
        assert_eq!(state.active_requests(tc), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscription_overrun_closes_admission_before_draining() {
        for finish in [
            AuthoritativeDeliveryEvent::Completed(NonZeroU64::MIN),
            AuthoritativeDeliveryEvent::Finished(AuthoritativeDeliveryFinish::Interrupted),
            AuthoritativeDeliveryEvent::Finished(AuthoritativeDeliveryFinish::AmbiguousUsage),
        ] {
            let expected_charge = if matches!(finish, AuthoritativeDeliveryEvent::Completed(_)) {
                2
            } else {
                1
            };
            let state = Arc::new(GatewayState::new());
            let buyer = LocalNote::generate();
            let tc = "0:shared-overrun-drain";
            state
                .register_stream(
                    tc,
                    buyer.pubkey(),
                    u64::MAX,
                    subscription_state(TICK_SIZE),
                    subscription_shape(),
                )
                .unwrap();
            let limit = dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL;
            let first = state.capacity.admit_shared(&tc.into(), 1, limit).unwrap();
            let second = state.capacity.admit_shared(&tc.into(), 16, limit).unwrap();
            let delivery = state.delivery(tc);
            let relayed = relay_events(
                vec![head(200), output("full answer"), usage(1, 1)],
                CapacityDeliveryRecorder {
                    reservation: first,
                    delivery: delivery.clone(),
                },
                1,
            )
            .await;
            assert_eq!(data_of(&relayed), "full answer");
            assert_eq!(
                relayed
                    .last()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .usage
                    .unwrap()
                    .charged_tokens,
                Some(1)
            );
            assert!(delivery.billing_exhausted.load(Ordering::Acquire));
            assert!(!delivery.done.load(Ordering::Acquire));
            assert_eq!(state.active_requests(tc), 1);
            assert!(
                state
                    .capacity_snapshot(tc)
                    .unwrap()
                    .unwrap()
                    .available()
                    .unwrap()
                    > 0
            );
            let service = GatewayService::new(state.clone());
            // A slot and paid capacity remain, but neither protocol may enter a draining deal.
            for shared in [true, false] {
                let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
                request.shared_budget = shared;
                let error = service
                    .open_stream(Request::new(request))
                    .await
                    .err()
                    .expect("an overrun must stop new work before draining accepted work");
                assert_eq!(error.code(), tonic::Code::ResourceExhausted);
            }
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let finish_barrier = barrier.clone();
            let finish_delivery = delivery.clone();
            let task = tokio::spawn(async move {
                finish_barrier.wait().await;
                CapacityDeliveryRecorder {
                    reservation: second,
                    delivery: finish_delivery,
                }
                .record_authoritative_delivery(finish)
                .unwrap();
            });
            let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
            request.shared_budget = true;
            barrier.wait().await;
            assert_eq!(
                service
                    .open_stream(Request::new(request))
                    .await
                    .err()
                    .unwrap()
                    .code(),
                tonic::Code::ResourceExhausted
            );
            task.await.unwrap();
            assert!(delivery.done.load(Ordering::Acquire));
            assert_eq!(state.active_requests(tc), 0);
            assert_eq!(
                delivery.count.load(Ordering::Acquire),
                TICK_SIZE as u64 + expected_charge
            );
            // A normal terminal, a cancellation and ambiguous usage must all preserve the closure.
            for shared in [true, false] {
                let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
                request.shared_budget = shared;
                assert_eq!(
                    service
                        .open_stream(Request::new(request))
                        .await
                        .err()
                        .unwrap()
                        .code(),
                    tonic::Code::ResourceExhausted
                );
            }
            assert!(
                state
                    .capacity_snapshot(tc)
                    .unwrap()
                    .unwrap()
                    .available()
                    .unwrap()
                    > 0
            );
        }
    }

    #[tokio::test]
    async fn shared_budget_2091_gateway_enforces_configuration_and_legacy_cannot_bypass_it() {
        for count in [1_u32, 4] {
            let state = Arc::new(GatewayState::new());
            let buyer = LocalNote::generate();
            let limit = std::num::NonZeroU32::new(count).unwrap();
            state.set_max_concurrent_requests_per_deal(limit);
            let tc = "0:shared-limit";
            state
                .register_stream(
                    tc,
                    buyer.pubkey(),
                    u64::MAX,
                    subscription_state(TICK_SIZE),
                    ordinary_shape(2 * TICK_SIZE),
                )
                .unwrap();
            let service = GatewayService::new(state.clone());
            // Keep each real gateway response open beyond its bounded channel capacity. The
            // terminal cannot commit until we read, so all configured slots stay occupied.
            let output = u64::try_from(GATEWAY_CLIENT_CHANNEL_CAPACITY + 1).unwrap();
            let mut requests = Vec::new();
            for _ in 0..count {
                let mut request = authorized_request(&state, &buyer, tc, output, 100).into_inner();
                request.shared_budget = true;
                requests.push(
                    service
                        .open_stream(Request::new(request))
                        .await
                        .unwrap()
                        .into_inner(),
                );
            }
            assert_eq!(state.active_requests(tc), count);
            for shared in [true, false] {
                let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
                request.shared_budget = shared;
                let error = service
                    .open_stream(Request::new(request))
                    .await
                    .err()
                    .expect("full deal must reject before upstream");
                assert_eq!(error.code(), tonic::Code::ResourceExhausted);
            }
            for request in requests {
                let (frames, error) = drain(request).await;
                assert!(error.is_none(), "{error:?}");
                assert_eq!(terminal(&frames).unwrap().billable_tokens(), output);
            }
            assert_eq!(state.active_requests(tc), 0);
            let legacy = state
                .capacity
                .reserve_exclusive(&tc.to_string(), 100)
                .unwrap();
            let mut request = authorized_request(&state, &buyer, tc, 1, 100).into_inner();
            request.shared_budget = true;
            assert_eq!(
                service
                    .open_stream(Request::new(request))
                    .await
                    .err()
                    .unwrap()
                    .code(),
                tonic::Code::ResourceExhausted
            );
            assert!(state
                .capacity
                .reserve_exclusive(&tc.to_string(), 100)
                .is_err());
            legacy.finish_exact().unwrap();
        }
    }

    fn qwen_request(state: &GatewayState, buyer: &LocalNote, tc: &str) -> StreamRequest {
        authorized_body(
            state,
            buyer,
            tc,
            "/v1/chat/completions",
            serde_json::json!({"model": "qwen/qwen3-32b", "messages": [], "stream": true}),
            100,
        )
        .into_inner()
    }

    #[tokio::test]
    async fn shared_budget_2155_gateway_reuses_the_deal_after_repeated_interruptions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for failure in [
            "before_output",
            "provider_error",
            "missing_usage",
            "disconnect",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let release = Arc::new(tokio::sync::Notify::new());
            let provider_release = release.clone();
            let provider = tokio::spawn(async move {
                for attempt in 0..6 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    loop {
                        let read = socket.read(&mut buffer).await.unwrap();
                        assert_ne!(read, 0, "provider request must be complete");
                        request.extend_from_slice(&buffer[..read]);
                        let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n")
                        else {
                            continue;
                        };
                        let headers = std::str::from_utf8(&request[..end]).unwrap();
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                    let clean = attempt == 0 || attempt >= 4;
                    let prefix = if !clean && failure == "before_output" {
                        ""
                    } else {
                        "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n"
                    };
                    let suffix = if clean {
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\ndata: [DONE]\n\n"
                    } else if failure == "provider_error" {
                        "data: {\"error\":{\"message\":\"scripted provider failure\",\"type\":\"server_error\"}}\n\n"
                    } else if failure == "disconnect" {
                        // The relay still observes the upstream after the receiver disappears.
                        // Charging this cut-off request remains outside this PR.
                        "data: {\"choices\":[{\"delta\":{\"content\":\"tail\"}}]}\n\ndata: [DONE]\n\n"
                    } else {
                        "data: [DONE]\n\n"
                    };
                    let header = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", prefix.len() + suffix.len());
                    socket.write_all(header.as_bytes()).await.unwrap();
                    socket.write_all(prefix.as_bytes()).await.unwrap();
                    if !clean && failure == "disconnect" {
                        provider_release.notified().await;
                    }
                    socket.write_all(suffix.as_bytes()).await.unwrap();
                }
            });
            let state = Arc::new(GatewayState::with_upstream(UpstreamConfig::OpenAi(
                crate::seller::OpenAiConfig {
                    base_url: format!("http://{address}"),
                    api_key_env: "PATH".into(),
                    ..Default::default()
                },
            )));
            state.set_max_concurrent_requests_per_deal(std::num::NonZeroU32::MIN);
            let buyer = LocalNote::generate();
            let tc = "0:shared-2155-gateway";
            state
                .register_stream(
                    tc,
                    buyer.pubkey(),
                    u64::MAX,
                    subscription_state(TICK_SIZE),
                    ordinary_shape(TICK_SIZE + 9),
                )
                .unwrap();
            let service = GatewayService::new(state.clone());
            let mut charged = 0;
            for attempt in 0..6 {
                let clean = attempt == 0 || attempt >= 4;
                let mut request = qwen_request(&state, &buyer, tc);
                request.shared_budget = true;
                let mut response = service
                    .open_stream(Request::new(request))
                    .await
                    .unwrap()
                    .into_inner();
                if !clean && failure == "disconnect" {
                    assert!(response.next().await.unwrap().unwrap().head.is_some());
                    assert!(
                        String::from_utf8(response.next().await.unwrap().unwrap().data)
                            .unwrap()
                            .contains("answer")
                    );
                    drop(response);
                    assert_eq!(state.active_requests(tc), 1);
                    let mut blocked = qwen_request(&state, &buyer, tc);
                    blocked.shared_budget = true;
                    assert_eq!(
                        service
                            .open_stream(Request::new(blocked))
                            .await
                            .err()
                            .unwrap()
                            .code(),
                        tonic::Code::ResourceExhausted
                    );
                    release.notify_one();
                } else {
                    let mut terminal = None;
                    let mut error = false;
                    while let Some(chunk) = response.next().await {
                        match chunk {
                            Ok(chunk) => {
                                terminal = chunk.usage.or(terminal);
                            }
                            Err(_) => {
                                error = true;
                            }
                        }
                    }
                    if clean {
                        assert!(!error, "{failure}: clean request failed");
                        assert_eq!(terminal.unwrap().billable_tokens(), 3);
                        charged += 3;
                    } else {
                        assert!(error, "{failure}: interrupted request must report failure");
                        assert!(terminal.is_none());
                    }
                }
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while state.active_requests(tc) != 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("upstream drain must release the live slot");
                let snapshot = state.capacity_snapshot(tc).unwrap().unwrap();
                assert_eq!(snapshot.local_delivered_after_anchor, charged);
                assert_eq!(snapshot.outstanding_reservation, 0);
                assert_eq!(snapshot.available().unwrap(), 9 - charged);
                assert_eq!(
                    u128::from(state.delivery(tc).count.load(Ordering::Acquire)),
                    TICK_SIZE + charged
                );
                assert!(!state.delivery(tc).done.load(Ordering::Acquire));
            }
            let mut exhausted = qwen_request(&state, &buyer, tc);
            exhausted.shared_budget = true;
            assert_eq!(
                service
                    .open_stream(Request::new(exhausted))
                    .await
                    .err()
                    .unwrap()
                    .code(),
                tonic::Code::ResourceExhausted
            );
            provider.await.unwrap();
        }
    }

    #[tokio::test]
    async fn shared_budget_2091_disconnect_holds_the_slot_until_upstream_really_ends() {
        let state = Arc::new(GatewayState::new());
        let tc = "0:shared-drain".to_string();
        state
            .register_stream(
                &tc,
                buyer_pubkey(),
                u64::MAX,
                subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        let one = std::num::NonZeroU32::MIN;
        let reservation = state.capacity.admit_shared(&tc, 100, one).unwrap();
        let (up_tx, up_rx) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let delivery = state.delivery(&tc);
        let relay = tokio::spawn(relay_counting_with_chain_availability(
            up_rx,
            tx,
            CapacityDeliveryRecorder {
                reservation,
                delivery,
            },
            None,
            None,
            100,
            None,
        ));
        // With a one-event channel, all sends can finish only if the relay keeps consuming the
        // real upstream after discovering that the client disappeared.
        up_tx
            .send(head(200))
            .await
            .expect("upstream must remain observed through completion");
        for _ in 0..3 {
            up_tx
                .send(output("provider work"))
                .await
                .expect("upstream must remain observed through completion");
        }
        assert_eq!(state.active_requests(&tc), 1);
        assert!(matches!(
            state.capacity.admit_shared(&tc, 100, one),
            Err(ReserveError::Concurrency)
        ));
        drop(up_tx);
        relay.await.unwrap();
        assert_eq!(state.active_requests(&tc), 0);
        state
            .capacity
            .admit_shared(&tc, 100, one)
            .unwrap()
            .finish_exact()
            .unwrap();
    }
    #[test]
    fn capacity_2155_spent_ordinary_budget_is_not_reconciliation_backpressure() {
        let state = GatewayState::new();
        let tc = "0:capacity-2155-spent".to_string();
        state
            .register_stream(
                &tc,
                buyer_pubkey(),
                1,
                subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            )
            .unwrap();
        state
            .capacity
            .admit_shared(&tc, TICK_SIZE as u64, std::num::NonZeroU32::MIN)
            .unwrap()
            .finish_with_delivery(TICK_SIZE as u64)
            .unwrap();

        // The entire funded amount is spent both before and after the last claim's readback.
        for pending in [TICK_SIZE, 2 * TICK_SIZE] {
            state
                .reconcile_ordinary_capacity(&tc, subscription_state(pending))
                .unwrap();
            let refusal = state
                .capacity
                .admit_shared(&tc, 1, std::num::NonZeroU32::MIN)
                .err()
                .expect("a spent deal must remain refused");
            let status = state.reserve_status(&tc, refusal);
            assert_eq!(status.code(), tonic::Code::ResourceExhausted);
            assert_eq!(
                status.metadata().get("dexdo-error-code").unwrap(),
                "deal_budget_exhausted"
            );
            assert!(!status.metadata().contains_key("dexdo-retry-after-ms"));
            assert!(!status.metadata().contains_key("dexdo-limit"));
        }
    }

    #[test]
    fn capacity_2155_trial_and_subscription_limits_keep_retry_guidance() {
        for subscription in [false, true] {
            let state = GatewayState::new();
            let tc = "0:capacity-2155-temporary".to_string();
            let mut chain = subscription_state(if subscription { TICK_SIZE } else { 0 });
            chain.probe_accepted = subscription;
            state
                .register_stream(
                    &tc,
                    buyer_pubkey(),
                    1,
                    chain,
                    if subscription {
                        subscription_shape()
                    } else {
                        ordinary_shape(2 * TICK_SIZE)
                    },
                )
                .unwrap();
            state
                .capacity
                .admit_shared(&tc, TICK_SIZE as u64, std::num::NonZeroU32::MIN)
                .unwrap()
                .finish_with_delivery(TICK_SIZE as u64)
                .unwrap();
            let refusal = state
                .capacity
                .admit_shared(&tc, 1, std::num::NonZeroU32::MIN)
                .err()
                .expect("the current authoritative ceiling is spent");
            let status = state.reserve_status(&tc, refusal);
            assert!(!status.metadata().contains_key("dexdo-error-code"));
            assert!(status.metadata().contains_key("dexdo-retry-after-ms"));
        }
    }

    #[test]
    fn retry_after_2231_labels_only_the_onchain_backlog() {
        for (error, label) in [
            (ReserveError::Concurrency, false),
            (ReserveError::Exhausted, false),
            (ReserveError::OnchainLimit, true),
        ] {
            let status = reserve_status(error, dexdo_core::params::CAPACITY_RETRY_DEFAULT);
            assert_eq!(status.code(), tonic::Code::ResourceExhausted);
            assert_eq!(
                status
                    .metadata()
                    .get("dexdo-retry-after-ms")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .parse::<u128>()
                    .unwrap(),
                dexdo_core::params::CAPACITY_RETRY_DEFAULT.as_millis()
            );
            assert_eq!(status.metadata().contains_key("dexdo-limit"), label);
        }
        for error in [
            ReserveError::UnknownDeal,
            ReserveError::Terminal,
            ReserveError::InvalidState(anyhow!("bad state")),
        ] {
            let status = reserve_status(error, dexdo_core::params::CAPACITY_RETRY_DEFAULT);
            assert!(!status.metadata().contains_key("dexdo-retry-after-ms"));
            assert!(!status.metadata().contains_key("dexdo-limit"));
        }
    }

    #[test]
    fn retry_after_2231_before_open_readback_uses_a_full_probe_window() {
        let bounds = dexdo_core::ClaimBounds::canonical();
        let now = tokio::time::Instant::now();
        let mut state = subscription_state(0);
        state.probe_accepted = false;
        state.probe_time = 0;
        let hint = CapacityRetry {
            bounds,
            state,
            next_attempt: now,
        }
        .delay(std::time::Duration::from_secs(1000), now);
        assert!(
            hint >= bounds.probe_window
                + dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval
        );
    }

    proptest::proptest! {
        #[test]
        fn capacity_2155_reservations_cannot_be_mistaken_for_spent_budget(
            charged in 0u64..=TICK_SIZE as u64,
        ) {
            let state = GatewayState::new();
            let tc = "0:capacity-2155-reserved".to_string();
            state.register_stream(
                &tc, buyer_pubkey(), 1, subscription_state(TICK_SIZE),
                ordinary_shape(2 * TICK_SIZE),
            ).unwrap();
            if charged > 0 {
                state.capacity.reserve(&tc, charged).unwrap()
                    .finish_with_delivery(charged).unwrap();
            }
            let remainder = TICK_SIZE as u64 - charged;
            let held = (remainder > 0).then(|| state.capacity.reserve(&tc, remainder).unwrap());
            let refusal = state.capacity.admit_shared(&tc, 1, std::num::NonZeroU32::MIN)
                .err().expect("charged usage and the reservation occupy the whole budget");
            let status = state.reserve_status(&tc, refusal);
            proptest::prop_assert_eq!(
                status.metadata().get("dexdo-error-code").is_some_and(|code| code == "deal_budget_exhausted"),
                remainder == 0,
            );
            if let Some(held) = held {
                proptest::prop_assert!(status.metadata().contains_key("dexdo-retry-after-ms"));
                held.finish_exact().unwrap();
                state.capacity.admit_shared(&tc, 1, std::num::NonZeroU32::MIN).unwrap()
                    .finish_exact().unwrap();
            }
        }

        #[test]
        fn retry_after_2231_respects_contract_schedule_and_readback_margin(
            elapsed in 0u64..=500,
            scheduled in 0u64..=300,
            probe in proptest::bool::ANY,
            interval in 1u64..=180,
            rate_floor in 1u64..=180,
            probe_window in 1u64..=500,
        ) {
            use std::time::Duration;
            let bounds = dexdo_core::ClaimBounds {
                min_claim_interval: Duration::from_secs(interval),
                min_seconds_per_tick: Duration::from_secs(rate_floor),
                probe_window: Duration::from_secs(probe_window),
                ..dexdo_core::ClaimBounds::canonical()
            };
            let now = tokio::time::Instant::now();
            let mut state = subscription_state(TICK_SIZE);
            state.probe_accepted = !probe;
            state.probe_time = 1000;
            state.last_claim_time = 1000;
            let hint = CapacityRetry { bounds, state, next_attempt: now + Duration::from_secs(scheduled) }
                .delay(Duration::from_secs(1000 + elapsed), now);
            let floor = if probe { bounds.probe_window } else { bounds.min_claim_interval.max(bounds.min_seconds_per_tick) };
            let margin = dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval;
            proptest::prop_assert!(hint >= floor.saturating_sub(Duration::from_secs(elapsed)).saturating_add(margin));
            proptest::prop_assert!(hint >= Duration::from_secs(scheduled).saturating_add(margin));
        }
    }
}

#[cfg(test)]
#[path = "gateway_1046_tests.rs"]
mod issue_1046_tests;

#[cfg(test)]
#[path = "gateway_1196_tests.rs"]
mod issue_1196_tests;
