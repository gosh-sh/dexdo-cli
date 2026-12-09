#[tokio::test(start_paused = true)]
async fn issue_2299_claim_retries_every_error_without_dropping_paid_capacity() {
    use super::super::gateway::GatewayState;
    for error in [
        ChainError::Chain("NOT_BLOCK_PRODUCER".into()),
        ChainError::Contract("BAD_TOKEN: Ext message auth token not found".into()),
        ChainError::MoneySubmitRejected("NOT_BLOCK_PRODUCER".into()),
        ChainError::MoneySubmitPreparation("BAD_TOKEN".into()),
        ChainError::Chain("could not obtain a coherent TokenContract snapshot after 3 attempts".into()),
        ChainError::Chain("ECC[2] reserve could not cover the operation".into()),
    ] {
        let backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
        backend.claim_failures.lock().unwrap().push_back(error);
        let gateway = Arc::new(GatewayState::new());
        let tc = "tc-2299".to_owned();
        let note = LocalNote::generate();
        gateway.register_stream(
            &tc, note.pubkey(), 1, claim_state(true, TICK_SIZE, TICK_SIZE),
            dexdo_core::DealSubscription {
                deal_flags: 0, sub_weeks: 0, week_index: 0,
                tokens_per_week: 3 * TICK_SIZE, funded_tokens: 3 * TICK_SIZE,
                tokens_paid: 0, period_start: 0, week_base_tokens: 0,
            },
        ).unwrap();
        let capacity = gateway.capacity_snapshot(&tc).unwrap();
        let delivery = gateway.delivery(&tc);
        delivery.count.store((TICK_SIZE + 1) as u64, Ordering::Release);
        delivery.done.store(true, Ordering::Release);
        let observer = RecordingStateObserver { gateway: Some(gateway.clone()), ..Default::default() };
        let drive = drive_advance_with_observer(
            &backend, &tc, &note, instant(), 3, TICK_SIZE as u64, false,
            delivery.count.clone(), delivery.done.clone(), &observer,
        );
        tokio::pin!(drive);
        tokio::select! {
            result = &mut drive => panic!("a failed claim ended the paid deal: {result:?}"),
            () = tokio::time::sleep(ClaimConfirmationParams::canonical().poll_interval / 2) => {},
        }
        assert_eq!(backend.attempts(), [TICK_SIZE + 1]);
        assert_eq!(gateway.capacity_snapshot(&tc).unwrap(), capacity);
        assert!(Arc::ptr_eq(&delivery.count, &gateway.delivery(&tc).count));
        assert_eq!(observer.terminals.load(Ordering::Relaxed), 0);
        assert_eq!(drive.await.unwrap(), TICK_SIZE + 1);
        assert_eq!(backend.attempts(), [TICK_SIZE + 1; 2]);
        assert_eq!(backend.claims(), [TICK_SIZE + 1]);
        assert_eq!(backend.accepts.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2299_probe_reconciles_every_refusal_before_resubmitting() {
    for applied in [false, true] {
        let backend = RecordingBackend::new();
        backend.probe_errors.lock().unwrap().push_back((applied, ChainError::Contract("BAD_TOKEN".into())));
        let claimed = drive_advance(
            &backend, &"tc-probe-2299".into(), &LocalNote::generate(), instant(),
            3, TICK_SIZE as u64, false, Arc::new(AtomicU64::new(1)), Arc::new(AtomicBool::new(true)),
        ).await.unwrap();
        assert_eq!(claimed, TICK_SIZE);
        assert_eq!(backend.accepts.load(Ordering::Relaxed), if applied { 1 } else { 2 });
        assert!(backend.claims().is_empty());
    }
}

proptest::proptest! {
    #[test]
    fn issue_2299_arbitrary_refusal_sequences_keep_cumulative_claim_bounds(
        failures in proptest::collection::vec(proptest::bool::ANY, 0..64),
        delivered in (TICK_SIZE as u64 + 1)..(4 * TICK_SIZE as u64),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        let backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
        let failure_count = failures.len();
        backend.claim_failures.lock().unwrap().extend(failures.into_iter().map(|bad_token| {
            if bad_token { ChainError::Contract("BAD_TOKEN".into()) }
            else { ChainError::Chain("NOT_BLOCK_PRODUCER".into()) }
        }));
        let claimed = runtime.block_on(drive_advance(
            &backend, &"tc-property-2299".into(), &LocalNote::generate(), instant(),
            5, TICK_SIZE as u64, true,
            Arc::new(AtomicU64::new(delivered)), Arc::new(AtomicBool::new(true)),
        )).unwrap();
        proptest::prop_assert_eq!(claimed, u128::from(delivered));
        let claims = backend.claims();
        proptest::prop_assert_eq!(backend.attempts().len(), failure_count + claims.len());
        let mut previous = TICK_SIZE;
        for next in claims {
            proptest::prop_assert!(next > previous);
            proptest::prop_assert!(next - previous <= dexdo_core::params::MAX_CLAIM_DELTA);
            proptest::prop_assert!(next <= u128::from(delivered));
            previous = next;
        }
        proptest::prop_assert_eq!(previous, u128::from(delivered));
        proptest::prop_assert_eq!(backend.state.lock().unwrap().tokens_final, claimed);
        proptest::prop_assert_eq!(backend.accepts.load(Ordering::Relaxed), 0);
    }
}
