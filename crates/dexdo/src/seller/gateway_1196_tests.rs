use super::*;
use crate::seller::{drive_advance_with_observer, AdvanceWindows, ClaimStateObserver};
use dexdo_core::{
    order_flags, ChainBackend, ChainError, DealChainState, DealSubscription, LocalNote, Match,
    Note, OfferListing, SellOffer, Settlement, StreamSnapshot, CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX,
    TICK_SIZE,
};
use std::sync::Arc;
use std::time::Duration;

const TC: &str = "0:1196";

#[derive(Clone, Copy)]
enum ReadFailure {
    ExhaustedBudget,
    OneAttempt,
}

struct RequiredReadFailure {
    failure: ReadFailure,
    replay_posts: Option<AtomicU64>,
}

#[async_trait::async_trait]
impl ChainBackend for RequiredReadFailure {
    async fn discover_offers(&self) -> Result<Vec<OfferListing>, ChainError> {
        unimplemented!()
    }

    async fn post_offer(&self, _: SellOffer, _: &dyn Note) -> Result<(), ChainError> {
        unimplemented!()
    }

    async fn place_buy(&self, _: &String, _: &dyn Note) -> Result<(), ChainError> {
        unimplemented!()
    }

    async fn read_match(&self, _: &String) -> Result<Match, ChainError> {
        unimplemented!()
    }

    async fn open_stream(&self, _: &String, _: Vec<u8>, _: &dyn Note) -> Result<(), ChainError> {
        unimplemented!()
    }

    async fn read_handover(&self, _: &String) -> Result<Option<Vec<u8>>, ChainError> {
        unimplemented!()
    }

    async fn accept_probe(&self, _: &String) -> Result<(), ChainError> {
        unimplemented!()
    }

    async fn claim_tokens(&self, _: &String, _: &dyn Note, _: u128) -> Result<(), ChainError> {
        self.replay_posts
            .as_ref()
            .unwrap()
            .fetch_add(1, Ordering::Relaxed);
        Err(ChainError::ClaimReplayRecovery {
            message: "TVM_ERROR exit_code=52".into(),
            observed: Some(TICK_SIZE),
            read_failure: None,
        })
    }

    async fn deal_state(&self, _: &String) -> Result<Option<DealChainState>, ChainError> {
        if self
            .replay_posts
            .as_ref()
            .is_some_and(|posts| posts.load(Ordering::Relaxed) == 0)
        {
            return Ok(Some(open_state(TICK_SIZE)));
        }
        Err(match self.failure {
            ReadFailure::ExhaustedBudget => ChainError::Chain(format!(
                "TokenContract 0:1196: could not obtain a coherent TokenContract snapshot after 3 attempts: attempt 3: bracketed read failed: {}5 attempt(s) in 45s",
                CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX
            )),
            ReadFailure::OneAttempt => {
                ChainError::Transport("chain read exceeded 20s on attempt 1".to_string())
            }
        })
    }

    async fn stop(&self, _: &String, _: &dyn Note) -> Result<Settlement, ChainError> {
        unimplemented!()
    }

    async fn snapshot(&self, _: &String) -> Option<StreamSnapshot> {
        None
    }
}

struct GatewayAvailabilityObserver<'a> {
    state: Arc<GatewayState>,
    claim_retry: Option<&'a tokio::sync::Notify>,
}

impl ClaimStateObserver for GatewayAvailabilityObserver<'_> {
    fn observe(&self, tc: &String, state: DealChainState) -> Result<(), ChainError> {
        self.state
            .reconcile_ordinary_capacity(tc, state)
            .map(|_| ())
            .map_err(|error| ChainError::Chain(error.to_string()))
    }

    fn observe_chain_unavailable(
        &self,
        token_contract: &String,
        _: &ChainError,
    ) -> ChainUnavailableAction {
        self.state.report_chain_unavailable(token_contract)
    }

    fn observe_retry_after(&self, _: &String, _: Duration) {
        if let Some(retry) = self.claim_retry {
            retry.notify_one();
        }
    }
}

fn instant_windows() -> AdvanceWindows {
    AdvanceWindows {
        claim_interval: Duration::ZERO,
        seconds_per_tick: Duration::ZERO,
        promote: Duration::ZERO,
        probe: Duration::ZERO,
    }
}

async fn fail_required_read(state: Arc<GatewayState>, failure: ReadFailure) {
    let delivery = state.delivery(TC);
    let backend = RequiredReadFailure {
        failure,
        replay_posts: None,
    };
    let tc = TC.to_string();
    let note = LocalNote::generate();
    let observer = GatewayAvailabilityObserver {
        state,
        claim_retry: None,
    };
    let drive = drive_advance_with_observer(
        &backend,
        &tc,
        &note,
        instant_windows(),
        2,
        TICK_SIZE as u64,
        true,
        delivery.count,
        delivery.done,
        &observer,
    );
    tokio::pin!(drive);
    tokio::select! {
        result = &mut drive => panic!("required read recovery must remain supervised: {result:?}"),
        () = tokio::time::sleep(dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval / 10) => {}
    }
}

fn chunk(text: &str) -> UpstreamEvent {
    UpstreamEvent::Data {
        bytes: text.as_bytes().to_vec(),
        output: true,
    }
}

fn head() -> UpstreamEvent {
    UpstreamEvent::Head(dexdo_proto::ResponseHead {
        status: 200,
        headers: Vec::new(),
    })
}

fn text(frame: StreamFrame) -> String {
    String::from_utf8(frame.data).unwrap()
}

async fn controlled_relay(
    state: &Arc<GatewayState>,
    token_contract: &str,
) -> (
    mpsc::Sender<Result<UpstreamEvent, Status>>,
    mpsc::Receiver<Result<StreamFrame, Status>>,
    tokio::task::JoinHandle<()>,
) {
    let delivery = state.delivery(token_contract);
    let unavailable = state.subscribe_chain_unavailable();
    let (up_tx, up_rx) = mpsc::channel(4);
    let (buyer_tx, buyer_rx) = mpsc::channel(4);
    let relay = tokio::spawn(relay_counting_with_chain_availability(
        up_rx,
        buyer_tx,
        delivery,
        None,
        Some((token_contract.to_string(), unavailable)),
        u64::MAX,
        None,
    ));
    up_tx.send(Ok(head())).await.unwrap();
    (up_tx, buyer_rx, relay)
}

#[tokio::test]
async fn exhausted_read_budget_stop_terminates_inflight_stream_as_buyer_error() {
    let state = Arc::new(GatewayState::new());
    let (up_tx, mut buyer_rx, relay) = controlled_relay(&state, TC).await;
    let (other_up_tx, mut other_buyer_rx, other_relay) =
        controlled_relay(&state, "0:other-open-deal").await;
    assert!(buyer_rx.recv().await.unwrap().unwrap().head.is_some());
    assert!(other_buyer_rx.recv().await.unwrap().unwrap().head.is_some());
    up_tx.send(Ok(chunk("first"))).await.unwrap();
    other_up_tx.send(Ok(chunk("other"))).await.unwrap();
    assert_eq!(text(buyer_rx.recv().await.unwrap().unwrap()), "first");
    assert_eq!(text(other_buyer_rx.recv().await.unwrap().unwrap()), "other");

    fail_required_read(state, ReadFailure::ExhaustedBudget).await;
    drop(up_tx);

    let status = buyer_rx
        .recv()
        .await
        .expect("chain-unavailable stop must be an explicit item, not clean EOF")
        .expect_err("chain-unavailable stop must reach the buyer as an error");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert!(status.message().starts_with("SELLER_CHAIN_UNAVAILABLE"));
    assert_eq!(
        crate::buyer::api::stream_error_policy_action(&status.to_string(), 1),
        crate::buyer::api::StreamErrorPolicyAction::SellerStallsMidStream,
        "the buyer classifies a post-token terminal status as an error, never stop/end_turn"
    );
    assert!(buyer_rx.recv().await.is_none());
    relay.await.unwrap();

    assert!(
        !other_relay.is_finished(),
        "an unrelated deal must remain available"
    );
    // A single deal's unavailable required read does not invalidate another deal's accounting.
    other_up_tx
        .send(Ok(UpstreamEvent::Usage(
            BillingUsage::new(0, 1, None).unwrap(),
        )))
        .await
        .unwrap();
    drop(other_up_tx);
    assert!(other_buyer_rx
        .recv()
        .await
        .unwrap()
        .unwrap()
        .usage
        .is_some());
    assert!(other_buyer_rx.recv().await.is_none());
    other_relay.await.unwrap();
}

#[tokio::test]
async fn one_failed_attempt_inside_the_budget_does_not_stop_serving() {
    let state = Arc::new(GatewayState::new());
    let (up_tx, mut buyer_rx, relay) = controlled_relay(&state, TC).await;
    assert!(buyer_rx.recv().await.unwrap().unwrap().head.is_some());
    up_tx.send(Ok(chunk("first"))).await.unwrap();
    assert_eq!(text(buyer_rx.recv().await.unwrap().unwrap()), "first");

    fail_required_read(state, ReadFailure::OneAttempt).await;
    up_tx.send(Ok(chunk("second"))).await.unwrap();
    up_tx
        .send(Ok(UpstreamEvent::Usage(
            BillingUsage::new(0, 2, None).unwrap(),
        )))
        .await
        .unwrap();
    drop(up_tx);

    assert_eq!(text(buyer_rx.recv().await.unwrap().unwrap()), "second");
    assert_eq!(
        buyer_rx.recv().await.unwrap().unwrap().usage,
        Some(BillingUsage::new(0, 2, None).unwrap())
    );
    assert!(buyer_rx.recv().await.is_none());
    relay.await.unwrap();
}

#[tokio::test]
async fn keep_serving_preserves_the_existing_clean_relay_behavior() {
    let state = Arc::new(GatewayState::new());
    state.set_chain_unavailable_action(ChainUnavailableAction::KeepServing);
    let (up_tx, mut buyer_rx, relay) = controlled_relay(&state, TC).await;
    assert!(buyer_rx.recv().await.unwrap().unwrap().head.is_some());
    up_tx.send(Ok(chunk("first"))).await.unwrap();
    assert_eq!(text(buyer_rx.recv().await.unwrap().unwrap()), "first");

    fail_required_read(state, ReadFailure::ExhaustedBudget).await;
    up_tx.send(Ok(chunk("second"))).await.unwrap();
    up_tx
        .send(Ok(UpstreamEvent::Usage(
            BillingUsage::new(0, 2, None).unwrap(),
        )))
        .await
        .unwrap();
    drop(up_tx);

    assert_eq!(text(buyer_rx.recv().await.unwrap().unwrap()), "second");
    assert_eq!(
        buyer_rx.recv().await.unwrap().unwrap().usage,
        Some(BillingUsage::new(0, 2, None).unwrap())
    );
    assert!(buyer_rx.recv().await.is_none());
    relay.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn claim_replay_recovery_keeps_serving_after_exhausted_reads() {
    for action in [
        ChainUnavailableAction::Stop,
        ChainUnavailableAction::KeepServing,
    ] {
        let state = Arc::new(GatewayState::new());
        state.set_chain_unavailable_action(action);
        let tc = TC.to_owned();
        let buyer = LocalNote::generate();
        state
            .register_stream(
                TC,
                buyer.pubkey(),
                1,
                open_state(TICK_SIZE),
                ordinary_shape(),
            )
            .unwrap();
        let capacity = state
            .capacity_snapshot(TC)
            .unwrap()
            .expect("registered deal capacity");
        let (up_tx, mut buyer_rx, relay) = controlled_relay(&state, TC).await;
        assert!(buyer_rx.recv().await.unwrap().unwrap().head.is_some());

        let backend = RequiredReadFailure {
            failure: ReadFailure::ExhaustedBudget,
            replay_posts: Some(AtomicU64::new(0)),
        };
        let seller = LocalNote::generate();
        let delivery = state.delivery(TC);
        delivery
            .count
            .store(TICK_SIZE as u64 + 1, Ordering::Relaxed);
        let retry = tokio::sync::Notify::new();
        let observer = GatewayAvailabilityObserver {
            state: state.clone(),
            claim_retry: Some(&retry),
        };
        let recovery = drive_advance_with_observer(
            &backend,
            &tc,
            &seller,
            instant_windows(),
            2,
            TICK_SIZE as u64,
            true,
            delivery.count,
            delivery.done,
            &observer,
        );
        tokio::pin!(recovery);
        let poll = dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval;
        for _ in 0..2 {
            tokio::select! {
                _ = retry.notified() => {},
                result = &mut recovery => panic!("exhaustion must not isolate the deal: {result:?}"),
                _ = tokio::time::sleep(2 * poll) => {
                    panic!("recovery must keep polling for a coherent claim state");
                }
            }
        }
        assert!(
            !state.chain_unavailable(),
            "{action:?} must not stop claim recovery"
        );
        assert_eq!(
            backend
                .replay_posts
                .as_ref()
                .unwrap()
                .load(Ordering::Relaxed),
            1
        );
        assert!(state.limits(TC).is_some());
        assert_eq!(state.capacity_snapshot(TC).unwrap(), Some(capacity));

        up_tx.send(Ok(chunk("still serving"))).await.unwrap();
        up_tx
            .send(Ok(UpstreamEvent::Usage(
                BillingUsage::new(0, 1, None).unwrap(),
            )))
            .await
            .unwrap();
        drop(up_tx);
        assert_eq!(
            text(buyer_rx.recv().await.unwrap().unwrap()),
            "still serving"
        );
        assert_eq!(
            buyer_rx.recv().await.unwrap().unwrap().usage,
            Some(BillingUsage::new(0, 1, None).unwrap())
        );
        assert!(buyer_rx.recv().await.is_none());
        relay.await.unwrap();
    }
}

fn authorized_request(
    state: &GatewayState,
    buyer: &LocalNote,
    token_contract: &str,
) -> Request<StreamRequest> {
    let nonce = vec![9; 32];
    state.auth.issue_challenge(token_contract, nonce.clone());
    let signature = buyer.sign(&challenge_bytes(token_contract, &nonce));
    Request::new(StreamRequest {
        shared_budget: false,
        token_contract: token_contract.to_string(),
        nonce,
        signature: signature.0.to_vec(),
        billing_grant_tokens: 8,
        path: "/v1/chat/completions".to_string(),
        body: br#"{"model":"mock-model","messages":[],"max_tokens":1}"#.to_vec(),
        headers: Vec::new(),
    })
}

fn open_state(pending: u128) -> DealChainState {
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

fn ordinary_shape() -> DealSubscription {
    DealSubscription {
        deal_flags: 0,
        sub_weeks: 0,
        week_index: 0,
        tokens_per_week: 2 * TICK_SIZE,
        funded_tokens: 2 * TICK_SIZE,
        tokens_paid: 0,
        period_start: 0,
        week_base_tokens: 0,
    }
}

fn exhausted_subscription_shape() -> DealSubscription {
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

#[tokio::test]
async fn chain_unavailable_refusal_stays_distinct_from_capacity_auth_and_upstream() {
    let state = Arc::new(GatewayState::new());
    let buyer = LocalNote::generate();
    state
        .register_stream(
            TC,
            buyer.pubkey(),
            1,
            open_state(TICK_SIZE),
            ordinary_shape(),
        )
        .unwrap();
    state.report_chain_unavailable(TC);
    state.unregister_stream(TC);
    let service = GatewayService::new(state.clone());

    let chain_status = match service
        .open_stream(authorized_request(&state, &buyer, TC))
        .await
    {
        Err(status) => status,
        Ok(_) => panic!("an unavailable deal must refuse every later authorized request"),
    };
    assert_eq!(chain_status.code(), tonic::Code::FailedPrecondition);
    assert!(
        chain_status
            .message()
            .starts_with("SELLER_CHAIN_UNAVAILABLE"),
        "the operator-visible status is named"
    );

    let mut unauthorized = authorized_request(&state, &buyer, TC);
    unauthorized.get_mut().signature.clear();
    let auth_status = match service.open_stream(unauthorized).await {
        Err(status) => status,
        Ok(_) => panic!("an invalid signature must be refused"),
    };
    assert_eq!(auth_status.code(), tonic::Code::Unauthenticated);

    let capacity_state = Arc::new(GatewayState::new());
    capacity_state
        .register_stream(
            "0:capacity",
            buyer.pubkey(),
            1,
            open_state(2 * TICK_SIZE),
            exhausted_subscription_shape(),
        )
        .unwrap();
    let capacity_status = match GatewayService::new(capacity_state.clone())
        .open_stream(authorized_request(&capacity_state, &buyer, "0:capacity"))
        .await
    {
        Err(status) => status,
        Ok(_) => panic!("exhausted capacity must be refused"),
    };
    assert_eq!(capacity_status.code(), tonic::Code::ResourceExhausted);

    let upstream_state = Arc::new(GatewayState::new());
    let (up_tx, mut buyer_rx, relay) = controlled_relay(&upstream_state, TC).await;
    up_tx
        .send(Err(Status::unavailable("upstream provider unavailable")))
        .await
        .unwrap();
    drop(up_tx);
    assert!(buyer_rx.recv().await.unwrap().unwrap().head.is_some());
    let upstream_status = buyer_rx
        .recv()
        .await
        .expect("upstream fault must be an explicit relay item")
        .expect_err("upstream fault must stay an error");
    assert!(buyer_rx.recv().await.is_none());
    relay.await.unwrap();
    assert_eq!(upstream_status.code(), tonic::Code::Unavailable);
    assert_ne!(chain_status.code(), capacity_status.code());
    assert_ne!(chain_status.code(), auth_status.code());
    assert_ne!(chain_status.code(), upstream_status.code());
    assert!(!upstream_status
        .message()
        .starts_with("SELLER_CHAIN_UNAVAILABLE"));
}

#[test]
fn issue_2294_one_recovered_driver_cannot_clear_another_pause() {
    let state = GatewayState::new();
    state.pause_deal(TC, "claim");
    state.pause_deal(TC, "subscription");
    assert!(state.deal_unavailable(TC));
    assert!(!state.deal_unavailable("other-paid-deal"));
    state.resume_deal(TC, "claim");
    assert!(state.deal_unavailable(TC));
    state.resume_deal(TC, "subscription");
    assert!(!state.deal_unavailable(TC));
    state.set_chain_unavailable_action(ChainUnavailableAction::KeepServing);
    state.pause_deal(TC, "storage");
    assert!(
        state.deal_unavailable(TC),
        "storage safety is independent of chain policy"
    );
}

#[tokio::test(start_paused = true)]
async fn issue_2294_gateway_retries_only_the_validated_bill_after_storage_recovers() {
    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(GatewayState::with_upstream_and_deals_dir(
        UpstreamConfig::Mock,
        directory.path().into(),
    ));
    let tc = format!("0:{}", "a".repeat(64));
    state
        .register_stream(
            &tc,
            LocalNote::generate().pubkey(),
            1,
            open_state(TICK_SIZE),
            ordinary_shape(),
        )
        .unwrap();
    let reservation = state
        .capacity
        .admit_shared(
            &tc,
            100,
            dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL,
        )
        .unwrap();
    let delivery = state.delivery(&tc);
    crate::seller::capacity::inject_storage_failure(directory.path(), &tc, true);
    let (up_tx, up_rx) = mpsc::channel(4);
    let (tx, mut rx) = mpsc::channel(4);
    let relay = tokio::spawn(relay_counting_with_chain_availability(
        up_rx,
        tx,
        CapacityDeliveryRecorder {
            reservation,
            delivery: delivery.clone(),
        },
        None,
        Some((tc.clone(), state.subscribe_chain_unavailable())),
        100,
        None,
    ));
    up_tx.send(Ok(head())).await.unwrap();
    up_tx.send(Ok(chunk("answer"))).await.unwrap();
    up_tx
        .send(Ok(UpstreamEvent::Usage(
            BillingUsage::new(0, 7, None).unwrap(),
        )))
        .await
        .unwrap();
    drop(up_tx);
    assert!(rx.recv().await.unwrap().unwrap().head.is_some());
    assert_eq!(text(rx.recv().await.unwrap().unwrap()), "answer");
    let bill = rx.recv().await.unwrap().unwrap().usage.unwrap();
    assert_eq!(bill.charged_tokens, Some(7));
    assert_eq!(bill.cumulative_billable_tokens, Some(TICK_SIZE as u64 + 7));
    assert!(rx.recv().await.is_none());
    relay.await.unwrap();
    assert_eq!(delivery.count.load(Ordering::Acquire), TICK_SIZE as u64 + 7);
    assert_eq!(state.capacity.active_shared_requests(&tc), 0);
}

#[test]
fn issue_2294_confirmed_terminal_clears_only_its_own_role_pauses() {
    let state = GatewayState::new();
    state.pause_deal(TC, "claim");
    state.pause_deal(TC, "subscription");
    state.pause_deal("0:healthy-other", "setup");
    state.mark_deal_terminal(TC).unwrap();
    assert!(!state.deal_unavailable(TC));
    assert!(state.deal_unavailable("0:healthy-other"));
}
