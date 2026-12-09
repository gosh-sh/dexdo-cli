#[tokio::test(start_paused = true)]
async fn issue_2299_startup_expiry_reconciles_before_resubmit() {
    use std::cell::Cell;
    for applied_reply_lost in [false, true] {
        let reads = Cell::new(0);
        let calls = Cell::new(0);
        let removed = Cell::new(false);
        remove_expired_seller_order("expiry-2299", async || {
            reads.set(reads.get() + 1);
            if reads.get() <= 2 { return Err(ChainError::Contract("NOT_BLOCK_PRODUCER".into()).into()); }
            Ok(Some(removed.get()))
        }, async || {
            calls.set(calls.get() + 1);
            if applied_reply_lost || calls.get() == 3 { removed.set(true); }
            if calls.get() <= 2 { return Err(ChainError::Contract("BAD_TOKEN".into()).into()); }
            Ok(())
        }).await.unwrap();
        assert_eq!(calls.get(), if applied_reply_lost { 1 } else { 3 });
        assert!(removed.get());
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2299_startup_expiry_shutdown_never_writes_on_unproven_state() {
    let writes = AtomicU64::new(0);
    let shutdown = tokio::time::sleep(dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval);
    tokio::pin!(shutdown);
    let result = seller_startup_read(shutdown.as_mut(), remove_expired_seller_order("expiry-2299", async || {
        Err(ChainError::Contract("BAD_TOKEN".into()).into())
    }, async || { writes.fetch_add(1, Ordering::Relaxed); Ok(()) })).await;
    assert!(result.unwrap_err().to_string().contains("shutdown"));
    assert_eq!(writes.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn issue_2299_note_checks_retry_reads_but_refuse_successful_invalid_data() {
    use std::cell::Cell;
    for validation in [None, Some("withdrawn note"), Some("foreign note"), Some("insufficient bond")] {
        let calls = Cell::new(0);
        let result = dexdo::seller::retry_seller_note_check("note-2299", || {
            calls.set(calls.get() + 1);
            futures::future::ready(if calls.get() <= 2 {
                Err(ChainError::Transport("BAD_TOKEN".into()))
            } else if let Some(message) = validation {
                Err(ChainError::Chain(message.into()))
            } else { Ok(()) })
        }).await;
        assert_eq!(calls.get(), 3);
        assert_eq!(result.is_err(), validation.is_some());
    }
}

pub(super) async fn exercise_2299_read_retry_metrics() {
    use std::cell::Cell;
    const MODEL: &str = "cli-read-retry-2299";
    let mut pool = issue_1057_pool(8).await;
    let tc = &pool.parent.token_contract;
    dexdo::telemetry::register(tc, MODEL);
    pool.parent.opened.store(true, Ordering::Relaxed);
    let state_reads = Cell::new(0);
    let handover_reads = Cell::new(0);
    let handover = read_open_seller_handover(tc, async || {
        state_reads.set(state_reads.get() + 1);
        if state_reads.get() <= 2 { return Err(ChainError::Contract("BAD_TOKEN SECRET".into()).into()); }
        Ok(pool.parent.deal_state(tc).await?)
    }, async || {
        handover_reads.set(handover_reads.get() + 1);
        if handover_reads.get() <= 2 { return Err(anyhow::anyhow!("NOT_BLOCK_PRODUCER SECRET")); }
        Ok(Some(vec![1]))
    }).await.unwrap();
    assert_eq!(handover, Some(vec![1]));
    assert_eq!(state_reads.get(), 3);
    assert_eq!(handover_reads.get(), 3);

    let market = issue_1057_market(pool.frame_model.to_owned(), 11, pool.parent.price_per_tick,
        pool.successor.offered_ticks, &pool.note_addr, pool.successor.clone()).0;
    persist_provision_deal_handle(Some(pool.root.path()), &market, pool.context().contracts, false).unwrap();
    let restores = Cell::new(0);
    let restored = load_seller_pool_deals(&pool.context(), pool.deal.clone(), 8, |_| {
        restores.set(restores.get() + 1);
        if restores.get() <= 2 { return Err(ChainError::Contract("BAD_TOKEN SECRET".into()).into()); }
        Ok((pool.successor.clone(), dexdo::seller::UpstreamConfig::Mock))
    }).await.unwrap();
    assert_eq!(restored.len(), 2);
    assert_eq!(restores.get(), 3);

    let preflights = Cell::new(0);
    dexdo::seller::retry_seller_read_operation(tc, "preflight", || async {
        preflights.set(preflights.get() + 1);
        if preflights.get() <= 2 { return Err(ChainError::Contract("BAD_TOKEN SECRET".into()).into()); }
        Ok(())
    }).await.unwrap();
    assert_eq!(preflights.get(), 3);

    let reads = Cell::new(0);
    let removed = Cell::new(false);
    remove_expired_seller_order(tc, async || {
        reads.set(reads.get() + 1);
        if reads.get() <= 2 { return Err(ChainError::Contract("BAD_TOKEN SECRET".into()).into()); }
        Ok(Some(removed.get()))
    }, async || { removed.set(true); Err(ChainError::Contract("reply lost SECRET".into()).into()) }).await.unwrap();
    pool.seller.server_task.abort();
    let _ = (&mut pool.seller.server_task).await;
}

#[tokio::test(start_paused = true)]
async fn issue_2299_handover_read_recovery_keeps_successful_missing_data_validation() {
    use std::cell::Cell;
    for terminal_after_read in [false, true] {
        let backend = PoolTestBackend::new(Arc::new(Mutex::new(Vec::new())),
            "0:handover-2299".into(), 8, 8, true, 1);
        backend.opened.store(true, Ordering::Relaxed);
        let state_reads = Cell::new(0);
        let handover_reads = Cell::new(0);
        let result = read_open_seller_handover(&backend.token_contract, async || {
            state_reads.set(state_reads.get() + 1);
            if matches!(state_reads.get(), 1 | 3) { return Err(anyhow::anyhow!("BAD_TOKEN")); }
            if state_reads.get() >= 4 && terminal_after_read { return Ok(None); }
            Ok(backend.deal_state(&backend.token_contract).await?)
        }, async || {
            handover_reads.set(handover_reads.get() + 1);
            if handover_reads.get() == 1 { return Err(anyhow::anyhow!("NOT_BLOCK_PRODUCER")); }
            Ok(None)
        }).await;
        assert_eq!(state_reads.get(), 4);
        assert_eq!(handover_reads.get(), 2);
        if terminal_after_read { assert_eq!(result.unwrap(), None); }
        else { assert!(result.unwrap_err().to_string().contains("no readable handover")); }
        assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.claimed.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn issue_2299_rereview_natural_exit_waits_for_owner_fill_classification() {
    for terminal_unknown in [true, false] {
        let pool = issue_1057_pool(8).await;
        let parent_delivery = pool.seller.state.delivery(&pool.parent.token_contract);
        let unknown = format!("0:{}", "9".repeat(64));
        pool.parent
            .unknown_fill_outage
            .store(true, Ordering::Relaxed);
        pool.parent
            .unknown_fill_survives_parent
            .store(true, Ordering::Relaxed);
        pool.parent.owner_fills.lock().unwrap().push((
            2,
            MatchedFill {
                order_id: 2299,
                token_contract: unknown.clone(),
                ticks: 2,
                price_per_tick: u128::from(pool.parent.price_per_tick),
            },
        ));
        let runtime = pool_test_policy(1);
        let policy = SellerStartupPolicy {
            runtime: &runtime,
            retained_deals: 1,
            owns_gateway: false,
        };
        let shutdown = std::future::pending::<()>().fuse();
        tokio::pin!(shutdown);
        let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
            futures::future::ready(Err(anyhow::anyhow!("no new provision")))
        };
        let mut stopped = false;
        let run = run_seller_pool(
            &pool.seller,
            vec![pool.deal.clone()],
            pool.context(),
            &policy,
            &mut provision,
            shutdown.as_mut(),
            &mut stopped,
        );
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("paid service must start before pool completion: {result:?}"),
            _ = async { while pool.parent.open_calls.load(Ordering::Relaxed) == 0
                || pool.parent.unknown_fill_reads.load(Ordering::Relaxed) == 0
                || Arc::strong_count(&parent_delivery.count) <= 2 { tokio::task::yield_now().await; } } => {},
        }
        assert_eq!(pool.parent.open_calls.load(Ordering::Relaxed), 1);
        *pool.parent.terminal_settlement.lock().unwrap() =
            Some(dexdo_core::DealTerminalSettlement::StreamStopped {
                to_seller: 0,
                refund_to_buyer: 0,
            });
        pool.parent.exists.store(false, Ordering::Relaxed);
        tokio::time::pause();
        let receipt_wait = SELLER_TERMINAL_RECEIPT_TIMEOUT
            + dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval * 2;
        tokio::select! {
            result = &mut run => panic!("unclassified owner fill allowed pool idle: {result:?}"),
            _ = tokio::time::sleep(receipt_wait) => {},
        }
        if terminal_unknown {
            pool.parent.mark_owner_fill_terminal(&unknown);
        }
        pool.parent
            .unknown_fill_outage
            .store(false, Ordering::Relaxed);
        let result = tokio::time::timeout(
            dexdo_core::params::MATCH_OPEN_TIMEOUT * 3 + receipt_wait,
            &mut run,
        )
        .await
        .expect("same run must finish after authoritative recovery");
        if terminal_unknown {
            result.unwrap();
        } else {
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<dexdo_core::DexdoError>()
                    .unwrap()
                    .code(),
                dexdo_core::error_codes::E_POOL_UNKNOWN_OWNER_FILL.code()
            );
        }
        tokio::time::resume();
        assert!(
            !pool.seller.server_task.is_finished(),
            "replenishment must keep its shared gateway"
        );
        pool.seller.server_task.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2299_rereview_startup_sweep_proves_terminal_without_latch() {
    for (state_failed, posted_latch) in [(false, false), (true, false), (false, true)] {
        let backend = PoolTestBackend::new(
            Arc::new(Mutex::new(Vec::new())),
            format!("0:{}", "8".repeat(64)),
            8,
            8,
            false,
            1,
        );
        backend.rests.store(true, Ordering::Relaxed);
        backend.retire_row_on_read.store(true, Ordering::Relaxed);
        backend.exists.store(false, Ordering::Relaxed);
        backend
            .state_read_failure
            .store(state_failed, Ordering::Relaxed);
        backend.posted_latch.store(posted_latch, Ordering::Relaxed);
        let sweep = sweep_expired_seller_offer(
            &backend,
            &backend.token_contract,
            &backend.resting_owner,
            "mock",
        );
        tokio::pin!(sweep);
        let result = tokio::time::timeout(
            dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval * 2,
            &mut sweep,
        )
        .await;
        if state_failed || posted_latch {
            assert!(
                result.is_err(),
                "unproven or posted latch must retain cleanup"
            );
            backend.state_read_failure.store(false, Ordering::Relaxed);
            backend.posted_latch.store(false, Ordering::Relaxed);
            tokio::time::timeout(
                dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval * 2,
                &mut sweep,
            )
            .await
            .unwrap()
            .unwrap();
        } else {
            result
                .expect("authoritative TC absence must finish the production sweep")
                .unwrap();
        }
        assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn issue_2299_rereview_other_deal_completion_preserves_recovery_and_hold() {
    for hold in [false, true] {
        let pool = issue_1057_pool(8).await;
        let seller_note = pool
            .seller
            .signing_note_handle(pool.parent.as_ref())
            .clone();
        let buyer_note = Arc::new(LocalNote::generate());
        let make_paid = |digit: char, nonce| {
            let mut backend = PoolTestBackend::new(
                pool.parent.owner_fills.clone(),
                format!("0:{}", digit.to_string().repeat(64)),
                8,
                8,
                true,
                nonce,
            );
            backend.signing_note = Some(seller_note.clone());
            backend.buyer_pubkey = buyer_note.pubkey();
            backend.opened.store(true, Ordering::Relaxed);
            backend.probe_accepted.store(true, Ordering::Relaxed);
            backend.clock_started = Some(tokio::time::Instant::now());
            let backend = Arc::new(backend);
            let mut deal = pool.deal.clone();
            deal.chain = backend.clone();
            deal.nonce = nonce as u64;
            deal.cfg.token_contract = backend.token_contract.clone();
            deal.cfg.mock_token_count = 1;
            deal.watch.cursor_path = pool.root.path().join(format!("{digit}.cursor.json"));
            (backend, deal)
        };
        let (finished, finished_deal) = make_paid('2', 20);
        let (healthy, healthy_deal) = make_paid('3', 21);
        let healthy_delivery = pool.seller.state.delivery(&healthy.token_contract);
        let held_delivery = pool.seller.state.delivery(&pool.parent.token_contract);
        let mut recovering = pool.deal.clone();
        let (_refusing, address) = crate::test_refusing_endpoint::refusing_endpoint();
        if hold {
            recovering.chain = Arc::new(Issue1057ActiveBackend {
                inner: pool.parent.clone(),
                started: AtomicU64::new(0),
                post_open_faults: AtomicU64::new(0),
                preparation_failure: Some(OpenedPreparationFailure::DisputeAfterOpen),
                post_open_bounds_reads: AtomicU64::new(0),
            });
        } else {
            std::fs::remove_file(&recovering.watch.cursor_path).unwrap();
            pool.parent.matched.store(false, Ordering::Relaxed);
            pool.parent.rests.store(true, Ordering::Relaxed);
            pool.parent.never_expires.store(true, Ordering::Relaxed);
            pool.parent.reject_cancel.store(true, Ordering::Relaxed);
            pool.parent
                .owner_fills
                .lock()
                .unwrap()
                .retain(|(_, fill)| fill.token_contract != pool.parent.token_contract);
            recovering.cfg.gateway_advertise = address;
        }
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let shutdown = async {
            let _ = stopped.await;
        }
        .fuse();
        tokio::pin!(shutdown);
        let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
            futures::future::ready(Err(anyhow::anyhow!("no new provision")))
        };
        let mut runtime = pool_test_policy(3);
        runtime.dispute_against_me = policy::SellerDisputeAgainstMeAction::Hold;
        let policy = SellerStartupPolicy {
            runtime: &runtime,
            retained_deals: 3,
            owns_gateway: false,
        };
        let mut requested = false;
        let run = run_seller_pool(
            &pool.seller,
            vec![healthy_deal, finished_deal, recovering],
            pool.context(),
            &policy,
            &mut provision,
            shutdown.as_mut(),
            &mut requested,
        );
        tokio::pin!(run);
        let scenario = async {
            while Arc::strong_count(&healthy_delivery.count) <= 2 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            if hold {
                while Arc::ptr_eq(
                    &held_delivery.count,
                    &pool
                        .seller
                        .state
                        .delivery(&pool.parent.token_contract)
                        .count,
                ) {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            } else {
                while !pool.parent.cancel_submitted.load(Ordering::Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                // Let the completed cancellation and admission result reach the control loop.
                for _ in 0..5 {
                    tokio::task::yield_now().await;
                }
            }
            tokio::time::pause();
            let finished_delivery = pool.seller.state.delivery(&finished.token_contract);
            *finished.terminal_settlement.lock().unwrap() =
                Some(dexdo_core::DealTerminalSettlement::StreamStopped {
                    to_seller: 0,
                    refund_to_buyer: 0,
                });
            finished.exists.store(false, Ordering::Relaxed);
            while Arc::ptr_eq(
                &finished_delivery.count,
                &pool.seller.state.delivery(&finished.token_contract).count,
            ) {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            tokio::task::yield_now().await;
            tokio::time::resume();
            assert!(!pool.seller.server_task.is_finished());
            let handover = dexdo_core::Handover {
                endpoint: format!("https://{}", pool.gateway),
                tls_fingerprint: pool.seller.tls_fingerprint.clone(),
            };
            let response = dexdo::buyer::Buyer::from_note(buyer_note)
                .connect_and_stream(&handover, &healthy.token_contract, "mock", 1)
                .await
                .unwrap();
            assert_eq!(response.received, 1, "C must still serve after B completes");
            assert_eq!(pool.parent.release_calls.load(Ordering::Relaxed), 0);
            if !hold {
                assert!(pool.parent.rests.load(Ordering::Relaxed));
                pool.parent.cancel_confirms.store(true, Ordering::Relaxed);
            }
            stop.send(()).unwrap();
        };
        tokio::pin!(scenario);
        tokio::select! {
            result = &mut run => panic!("another deal's result stopped recovery/Hold: {result:?}"),
            _ = &mut scenario => {},
        }
        tokio::time::pause();
        let _ = tokio::time::timeout(
            dexdo_core::params::MATCH_OPEN_TIMEOUT + SELLER_TERMINAL_RECEIPT_TIMEOUT * 2,
            &mut run,
        )
        .await
        .unwrap();
        tokio::time::resume();
        pool.seller.server_task.abort();
    }
}
