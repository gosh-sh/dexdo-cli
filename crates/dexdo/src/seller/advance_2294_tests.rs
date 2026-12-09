// Funded-deal availability regressions for. Uses the existing claim fixture.

#[tokio::test(start_paused = true)]
async fn issue_2294_stop_recovers_after_repeated_chain_time_read_exhaustion() {
    let started = tokio::time::Instant::now();
    let mut backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
    backend.chain_started = Some(started);
    for _ in 0..3 {
        backend.clock_reads.lock().unwrap().push_back(Err(ChainError::Transport(format!(
            "{CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX}5 attempt(s): GraphQL chain-time errors: attempted to acquire a connection on a closed pool"
        ))));
    }
    let observer = RecordingStateObserver::default();
    let claimed = drive_advance_with_observer(
        &backend,
        &"tc-paid-2294".into(),
        &LocalNote::generate(),
        AdvanceWindows::canonical(),
        3,
        TICK_SIZE as u64,
        false,
        Arc::new(AtomicU64::new((2 * TICK_SIZE) as u64)),
        Arc::new(AtomicBool::new(true)),
        &observer,
    )
    .await
    .expect("a paid deal must resume after its required chain time recovers");
    assert_eq!(claimed, 2 * TICK_SIZE);
    assert_eq!(backend.attempts(), vec![2 * TICK_SIZE]);
    assert_eq!(observer.unavailable.load(Ordering::Relaxed), 3);
    assert_eq!(backend.accepts.load(Ordering::Relaxed), 0);
    assert_eq!(backend.finalized.load(Ordering::Relaxed), 0);
    assert_eq!(observer.terminals.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn issue_2299_clock_errors_recover_without_classification() {
    let mut backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
    backend.chain_started = Some(tokio::time::Instant::now());
    backend
        .clock_reads
        .lock()
        .unwrap()
        .push_back(Err(ChainError::Contract(
            "permanent clock configuration fault".into(),
        )));
    let result = drive_advance_with_observer(
        &backend,
        &"tc-paid-2294".into(),
        &LocalNote::generate(),
        AdvanceWindows::canonical(),
        3,
        TICK_SIZE as u64,
        false,
        Arc::new(AtomicU64::new((2 * TICK_SIZE) as u64)),
        Arc::new(AtomicBool::new(true)),
        &RecordingStateObserver::default(),
    )
    .await;
    assert_eq!(result.unwrap(), 2 * TICK_SIZE);
    assert_eq!(backend.attempts(), [2 * TICK_SIZE]);
}

#[tokio::test(start_paused = true)]
async fn issue_2294_required_state_outage_and_finalize_resume_without_repeating_probe() {
    let backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
    backend.initial_reads.lock().unwrap().extend([
        Err(ChainError::Transport(
            CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX.into(),
        )),
        Err(ChainError::Transport(
            CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX.into(),
        )),
    ]);
    backend.finalize_errors.lock().unwrap().extend([
        ChainError::Transport("finalize readback unavailable".into()),
        ChainError::Transport("finalize still unavailable".into()),
    ]);
    let observer = RecordingStateObserver::default();
    let claimed = drive_advance_with_observer(
        &backend,
        &"tc-paid-2294".into(),
        &LocalNote::generate(),
        instant(),
        3,
        TICK_SIZE as u64,
        true,
        Arc::new(AtomicU64::new((2 * TICK_SIZE) as u64)),
        Arc::new(AtomicBool::new(true)),
        &observer,
    )
    .await
    .unwrap();
    assert_eq!(claimed, 2 * TICK_SIZE);
    assert_eq!(backend.claims(), vec![2 * TICK_SIZE]);
    assert_eq!(backend.accepts.load(Ordering::Relaxed), 0);
    assert_eq!(backend.finalized.load(Ordering::Relaxed), 3);
    assert_eq!(backend.state.lock().unwrap().tokens_final, claimed);
}

proptest::proptest! {
    #[test]
    fn issue_2294_outage_interleavings_preserve_cumulative_claim_bounds(
        initial_failures in 0usize..8,
        confirmation_failures in 0usize..8,
        delivered in (TICK_SIZE as u64 + 1)..(3 * TICK_SIZE as u64),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        let backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
        for _ in 0..initial_failures {
            backend.initial_reads.lock().unwrap().push_back(Err(ChainError::Transport(
                CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX.into(),
            )));
        }
        for _ in 0..confirmation_failures {
            backend.replay_reads.lock().unwrap().push_back(Err(ChainError::Transport(
                CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX.into(),
            )));
        }
        let claimed = runtime.block_on(drive_advance_with_observer(
            &backend, &"tc-property-2294".into(), &LocalNote::generate(), instant(), 4,
            TICK_SIZE as u64, false,
            Arc::new(AtomicU64::new(delivered)), Arc::new(AtomicBool::new(true)),
            &RecordingStateObserver::default(),
        )).unwrap();
        proptest::prop_assert_eq!(claimed, u128::from(delivered));
        let mut previous = TICK_SIZE;
        for next in backend.claims() {
            proptest::prop_assert!(next > previous);
            proptest::prop_assert!(next - previous <= dexdo_core::params::MAX_CLAIM_DELTA);
            proptest::prop_assert!(next <= u128::from(delivered));
            previous = next;
        }
        proptest::prop_assert_eq!(previous, u128::from(delivered));
        proptest::prop_assert_eq!(backend.accepts.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_probe_recovery_reconciles_applied_and_unapplied_responses() {
    for applied in [false, true] {
        let backend = RecordingBackend::new();
        backend.probe_errors.lock().unwrap().push_back((
            applied,
            ChainError::Transport("probe result unavailable".into()),
        ));
        let claimed = drive_advance_with_observer(
            &backend,
            &"tc-probe-2294".into(),
            &LocalNote::generate(),
            instant(),
            3,
            TICK_SIZE as u64,
            false,
            Arc::new(AtomicU64::new(57)),
            Arc::new(AtomicBool::new(true)),
            &RecordingStateObserver::default(),
        )
        .await
        .unwrap();
        assert_eq!(claimed, TICK_SIZE);
        assert_eq!(
            backend.accepts.load(Ordering::Relaxed),
            if applied { 1 } else { 2 }
        );
        assert!(backend.claims().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2299_claim_refusal_recovers_without_classification() {
    let backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
    backend
        .claim_failures
        .lock()
        .unwrap()
        .push_back(ChainError::Contract("ERR_INVALID_SENDER".into()));
    let claimed = drive_advance_with_observer(
        &backend,
        &"tc-foreign-2294".into(),
        &LocalNote::generate(),
        instant(),
        3,
        TICK_SIZE as u64,
        true,
        Arc::new(AtomicU64::new((TICK_SIZE + 1) as u64)),
        Arc::new(AtomicBool::new(true)),
        &RecordingStateObserver::default(),
    )
    .await
    .unwrap();
    assert_eq!(claimed, TICK_SIZE + 1);
    assert_eq!(backend.attempts(), vec![TICK_SIZE + 1; 2]);
    assert_eq!(backend.claims(), [TICK_SIZE + 1]);
    assert_eq!(backend.finalized.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn issue_2294_confirmed_terminal_cleanup_retries_only_local_storage() {
    struct TerminalStorage {
        calls: AtomicU64,
    }
    impl ClaimStateObserver for TerminalStorage {
        fn observe(&self, _: &TokenContract, _: DealChainState) -> Result<(), ChainError> {
            Ok(())
        }
        fn observe_terminal(&self, _: &TokenContract) -> Result<(), ChainError> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                Err(ChainError::StorageUnavailable("test disk full".into()))
            } else {
                Ok(())
            }
        }
    }
    let observer = TerminalStorage {
        calls: AtomicU64::new(0),
    };
    let backend = RecordingBackend::resumed(TICK_SIZE, TICK_SIZE);
    backend.closed.store(true, Ordering::Release);
    assert!(
        deal_closed_observed(&backend, &"tc-terminal-storage".into(), &observer)
            .await
            .unwrap()
    );
    assert_eq!(observer.calls.load(Ordering::Relaxed), 2);
    assert_eq!(backend.accepts.load(Ordering::Relaxed), 0);
    assert_eq!(backend.finalized.load(Ordering::Relaxed), 0);
    assert!(backend.attempts().is_empty());
}

#[test]
fn issue_2294_storage_recovery_requires_a_typed_io_cause() {
    for kind in [
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::ReadOnlyFilesystem,
        std::io::ErrorKind::WouldBlock,
    ] {
        let error = anyhow::Error::new(std::io::Error::new(kind, "store unavailable"))
            .context("persist saved deal");
        assert!(crate::seller::recoverable_seller_read(&error));
        assert!(matches!(
            crate::seller::local_accounting_error(error),
            ChainError::StorageUnavailable(_)
        ));
    }
    for error in [
        anyhow::anyhow!("corrupt accounting: permission denied"),
        anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid record",
        )),
    ] {
        assert!(!crate::seller::recoverable_seller_read(&error));
        assert!(!matches!(
            crate::seller::local_accounting_error(error),
            ChainError::StorageUnavailable(_)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2299_probe_refusal_is_retried_without_classification() {
    let backend = RecordingBackend::new();
    backend
        .probe_errors
        .lock()
        .unwrap()
        .push_back((false, ChainError::Contract("ERR_INVALID_SENDER".into())));
    let result = drive_advance_with_observer(
        &backend,
        &"tc-probe-refused-2294".into(),
        &LocalNote::generate(),
        instant(),
        3,
        TICK_SIZE as u64,
        false,
        Arc::new(AtomicU64::new(57)),
        Arc::new(AtomicBool::new(true)),
        &RecordingStateObserver::default(),
    )
    .await;
    assert_eq!(result.unwrap(), TICK_SIZE);
    assert_eq!(backend.accepts.load(Ordering::Relaxed), 2);
    assert!(backend.claims().is_empty());
    assert_eq!(backend.finalized.load(Ordering::Relaxed), 0);
}
