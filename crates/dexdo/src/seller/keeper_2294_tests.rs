struct RecoveringStorageObserver {
    calls: std::sync::atomic::AtomicUsize,
    fail_on: usize,
}

#[async_trait]
impl SubscriptionKeeperObserver for RecoveringStorageObserver {
    async fn observe(
        &self,
        _: &TokenContract,
        _: Option<&DealChainSnapshot>,
    ) -> Result<(), ChainError> {
        let ordinal = self
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if ordinal == self.fail_on {
            Err(ChainError::StorageUnavailable(
                "test disk unavailable".into(),
            ))
        } else {
            Ok(())
        }
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_subscription_recovers_reads_and_storage_without_replaying_an_applied_week() {
    for ordinal in 1..=3 {
        for storage in [false, true] {
            let before = snapshot(1, 1, 0);
            let mut after = before;
            after.subscription.week_index = 1;
            after.subscription.tokens_paid = after.subscription.tokens_per_week;
            let backend = ScriptedBackend::new(before);
            backend.push_settle(Effect::ReplaceAndLoseResponse(Some(after)));
            let observer = RecoveringStorageObserver {
                calls: Default::default(),
                fail_on: if storage { ordinal } else { usize::MAX },
            };
            if !storage {
                backend.state.lock().unwrap().snapshot_errors.insert(
                    ordinal,
                    ChainError::Transport(dexdo_core::CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX.into()),
                );
            }
            let mut cursor = KeeperCursor::default();
            assert!(matches!(
                step_with_cursor(
                    &backend,
                    START + SUB_WEEK_LEN.as_secs(),
                    &mut cursor,
                    &observer
                )
                .await
                .unwrap(),
                KeeperStep::Progress
            ));
            assert_eq!(backend.calls(), (0, 1));
            assert!(matches!(
                step_with_cursor(
                    &backend,
                    START + SUB_WEEK_LEN.as_secs() + 1,
                    &mut cursor,
                    &observer
                )
                .await
                .unwrap(),
                KeeperStep::Wait(_)
            ));
            backend.set_current(Some(before));
            let error = step_with_cursor(
                &backend,
                START + SUB_WEEK_LEN.as_secs() + 2,
                &mut cursor,
                &observer,
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains("regressing accepted state"),
                "{error}"
            );
            assert_eq!(
                backend.calls(),
                (0, 1),
                "recovery must retain the keeper high-water"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_subscription_retries_an_unapplied_transition_only_after_readback() {
    let before = snapshot(1, 1, 0);
    let mut after = before;
    after.subscription.week_index = 1;
    after.subscription.tokens_paid = after.subscription.tokens_per_week;
    let backend = ScriptedBackend::new(before);
    backend.push_settle(Effect::Unavailable);
    backend.push_settle(Effect::Replace(Some(after)));
    let mut cursor = KeeperCursor::default();
    let now = START + SUB_WEEK_LEN.as_secs();
    assert!(matches!(
        step_with_cursor(&backend, now, &mut cursor, &())
            .await
            .unwrap(),
        KeeperStep::Wait(_)
    ));
    assert_eq!(backend.calls(), (0, 1));
    assert!(matches!(
        step_with_cursor(&backend, now, &mut cursor, &())
            .await
            .unwrap(),
        KeeperStep::Progress
    ));
    assert_eq!(backend.calls(), (0, 2));
    assert_eq!(
        backend
            .state
            .lock()
            .unwrap()
            .current
            .unwrap()
            .subscription
            .week_index,
        1
    );
}

#[tokio::test(start_paused = true)]
async fn issue_2294_subscription_terminal_cleanup_recovers_storage_without_a_second_write() {
    let backend = ScriptedBackend::new(snapshot(1, 1, 0));
    backend.push_settle(Effect::Replace(None));
    let observer = RecoveringStorageObserver {
        calls: Default::default(),
        fail_on: 3,
    };
    assert!(matches!(
        step_with_observer(&backend, START + SUB_WEEK_LEN.as_secs(), &observer)
            .await
            .unwrap(),
        KeeperStep::Terminal(_)
    ));
    assert_eq!(backend.calls(), (0, 1));
    assert_eq!(observer.calls.load(std::sync::atomic::Ordering::Relaxed), 4);
}

struct WeekCrossingClock {
    started: tokio::time::Instant,
    initial: u64,
    waiting: std::sync::atomic::AtomicBool,
    wake: tokio::sync::Notify,
}

#[async_trait]
impl KeeperClock for WeekCrossingClock {
    fn now_unix(&self) -> Result<u64, ChainError> {
        Ok(self.initial + self.started.elapsed().as_secs())
    }
    async fn sleep(&self, _: Duration) {
        self.waiting
            .store(true, std::sync::atomic::Ordering::Release);
        self.wake.notified().await;
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_review_keeper_refreshes_time_after_scheduling_and_prewrite_recovery() {
    for ordinal in [1, 2] {
        for storage in [false, true] {
            let before = snapshot(1, 1, 0);
            let mut after = before;
            after.subscription.week_index = 2;
            after.subscription.tokens_paid = 2 * after.subscription.tokens_per_week;
            let backend = Arc::new(ScriptedBackend::new(before));
            backend.push_settle(Effect::Replace(Some(after)));
            if !storage {
                backend.state.lock().unwrap().snapshot_errors.insert(
                    ordinal,
                    ChainError::Transport("temporary scheduling/prewrite read outage".into()),
                );
            }
            let observer = RecoveringStorageObserver {
                calls: Default::default(),
                fail_on: if storage { ordinal } else { usize::MAX },
            };
            let clock = Arc::new(WeekCrossingClock {
                started: tokio::time::Instant::now(),
                initial: START + 2 * SUB_WEEK_LEN.as_secs() - 1,
                waiting: Default::default(),
                wake: Default::default(),
            });
            let token_contract = TC.to_string();
            let keeper = drive_subscription_keeper_with_clock_and_observer(
                backend.as_ref(),
                &token_contract,
                bounds(),
                clock.as_ref(),
                &observer,
            );
            tokio::pin!(keeper);
            assert!(futures::poll!(keeper.as_mut()).is_pending());
            tokio::time::timeout(SUB_WEEK_LEN, async {
                while !clock.waiting.load(std::sync::atomic::Ordering::Acquire) {
                    tokio::select! {
                        result = keeper.as_mut() => panic!(
                            "catch-up across a recovered read must keep the same keeper alive: {result:?}"
                        ),
                        _ = tokio::time::sleep(
                            dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                        ) => {}
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(
                backend.calls(),
                (0, 1),
                "the applied catch-up must not be replayed"
            );
            assert!(clock.now_unix().unwrap() >= START + 2 * SUB_WEEK_LEN.as_secs());
            assert_eq!(
                backend
                    .state
                    .lock()
                    .unwrap()
                    .current
                    .unwrap()
                    .subscription
                    .week_index,
                2
            );
            // The surviving keeper must still reject a rollback against its accepted cursor.
            backend.set_current(Some(before));
            clock.wake.notify_one();
            let error = keeper.await.unwrap_err();
            assert!(
                error.to_string().contains("regressing accepted state"),
                "{error}"
            );
            assert_eq!(backend.calls(), (0, 1));
        }
    }
}
